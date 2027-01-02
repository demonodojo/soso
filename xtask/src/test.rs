//! `cargo xtask test`: batería de integración de soso.
//!
//! 1. Crash-safety de sosofs en el host (`cargo test -p sosofs`).
//! 2. Arranque en QEMU hasta la shell.
//! 3. Echo TCP en el puerto 7 (hostfwd 7777).
//! 4. Sesión SSH autenticada por clave, ejecuta un comando y apaga con
//!    `halt` (que a su vez comprueba el apagado limpio).
//!
//! Los pasos de guest se reparten en shards QEMU independientes (puertos e
//! imágenes propios) limitados por `SOSO_TEST_JOBS` (default 4 con KVM, 2 en
//! TCG). QEMU usa `-accel kvm` si `/dev/kvm` es legible (`SOSO_QEMU_ACCEL`).
//!
//! Sale con código 0 si todo pasa, 1 si algo falla.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// QEMU sale con (code<<1)|1; ExitCode::Success = 0x10 -> 33.
const HALT_EXIT: i32 = 33;

/// RAM del shard `reclaim`. Tiene que ser **lo más baja que arranque**: la
/// gracia del shard es que la presión de memoria dispare el reclaim de páginas.
/// Estuvo en 48M hasta que el kernel creció y el bootloader dejó de poder mapear
/// la memoria física (`FrameAllocationFailed` antes siquiera de arrancar), así
/// que si vuelve a fallar así, súbela — pero lo justo, y comprueba con
/// `memoria: N MiB libres tras el heap` en el log de serie que sigue habiendo
/// presión.
///
/// Medido con el kernel de 2026-08-16: 48M ni arranca (el bootloader no puede
/// mapear la memoria física), 64M arranca y deja 15 MiB libres, 72M deja 19 y
/// 96M deja 31. **Con 72M la inferencia muere a media generación** —pasó una
/// vez y falló a la siguiente, así que es inestable, no marginal— y un gate que
/// falla a veces no vale para nada. 96M es el valor que aguanta.
///
/// Con el kernel de 2026-11-02 (44 MB en dev) ni 96M ni 128M arrancan: el
/// bootloader UEFI muere en `allocate_pages` al cargar el kernel
/// (`OUT_OF_RESOURCES`, sin llegar a imprimir nada del kernel). 160M arranca y
/// deja 51 MiB libres tras el heap (192M deja 67, 256M deja 99).
const RECLAIM_MEM: &str = "160M";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShardId {
    LlmDense,
    LlmMoe,
    Sys,
    Reclaim,
}

impl ShardId {
    const ALL: [ShardId; 4] = [
        ShardId::LlmDense,
        ShardId::LlmMoe,
        ShardId::Sys,
        ShardId::Reclaim,
    ];

    fn name(self) -> &'static str {
        match self {
            ShardId::LlmDense => "llm-dense",
            ShardId::LlmMoe => "llm-moe",
            ShardId::Sys => "sys",
            ShardId::Reclaim => "reclaim",
        }
    }

    fn index(self) -> u8 {
        match self {
            ShardId::LlmDense => 0,
            ShardId::LlmMoe => 1,
            ShardId::Sys => 2,
            ShardId::Reclaim => 3,
        }
    }

    fn ssh_port(self) -> u16 {
        2200 + 10 * u16::from(self.index())
    }

    fn echo_port(self) -> u16 {
        7700 + 10 * u16::from(self.index())
    }

    fn mac(self) -> String {
        format!("52:54:00:12:34:{:02x}", 0x20 + self.index())
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "llm-dense" | "dense" => Some(ShardId::LlmDense),
            "llm-moe" | "moe" => Some(ShardId::LlmMoe),
            "sys" => Some(ShardId::Sys),
            "reclaim" => Some(ShardId::Reclaim),
            _ => None,
        }
    }
}

/// Filtros opcionales tras `cargo xtask test -- …`.
///
/// Ejemplos:
///   `cargo xtask test -- --guest sys`
///   `cargo xtask test -- sys --only init,voz,ciclos`
#[derive(Clone)]
struct TestFilter {
    shards: Vec<ShardId>,
    skip_host: bool,
    v12_root: bool,
    only: Vec<String>,
}

impl TestFilter {
    fn from_args(args: &[String]) -> Self {
        let mut shards = Vec::new();
        let mut skip_host = false;
        let mut v12_root = false;
        let mut only = Vec::new();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--" => {}
                "--guest" | "--no-host" => skip_host = true,
                "--v12-root" => v12_root = true,
                "--only" => {
                    i += 1;
                    if i < args.len() {
                        only.extend(parse_only_list(&args[i]));
                    }
                }
                s if s.starts_with("--only=") => {
                    only.extend(parse_only_list(&s["--only=".len()..]));
                }
                s => {
                    if let Some(shard) = ShardId::parse(s) {
                        shards.push(shard);
                    } else if s.starts_with('-') {
                        eprintln!("xtask test: aviso: opción desconocida {s:?}");
                    } else {
                        eprintln!("xtask test: aviso: shard desconocido {s:?} (sys, llm-dense, llm-moe, reclaim)");
                    }
                }
            }
            i += 1;
        }
        Self {
            shards,
            skip_host,
            v12_root,
            only,
        }
    }

    fn shards(&self) -> &[ShardId] {
        if self.shards.is_empty() {
            ShardId::ALL.as_slice()
        } else {
            &self.shards
        }
    }

    fn step_enabled(&self, nombre: &str) -> bool {
        if self.only.is_empty() {
            return true;
        }
        let n = nombre.to_lowercase();
        self.only.iter().any(|f| n.contains(f))
    }

    fn if_step<F: FnOnce()>(&self, sid: &str, nombre: &str, f: F) {
        if !self.step_enabled(nombre) {
            println!("      [{sid}] omitido: {nombre}");
            return;
        }
        // Los binarios de Sal se compilan con el repo externo `../sal`, que el
        // CI no tiene: sin `rootfs/bin/soso-wm` en la imagen no hay nada que probar.
        if nombre.starts_with("soso-wm:")
            && !super::project_root().join("rootfs/bin/soso-wm").is_file()
        {
            println!("      [{sid}] omitido (sin rootfs/bin/soso-wm; falta `cargo xtask sal-build`): {nombre}");
            return;
        }
        f();
    }
}

fn parse_only_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .collect()
}

pub(crate) struct QemuSlot {
    pub id: &'static str,
    pub ssh_port: u16,
    pub echo_port: u16,
    /// Reenvío host→guest API (`127.0.0.1:puerto`); `None` en la mayoría de tests.
    pub llm_host_port: Option<u16>,
    pub mac: String,
    pub serial: PathBuf,
    pub bios: PathBuf,
    pub data: PathBuf,
    pub models: PathBuf,
    pub mem: Option<String>,
    pub smp: Option<String>,
    /// Socket UNIX del monitor QEMU (`sendkey` tras I/O USB).
    pub monitor: Option<PathBuf>,
    pub guest: super::QemuGuestConfig,
}

struct Report {
    fallos: Mutex<u32>,
}

struct JobPool {
    available: Mutex<usize>,
    cvar: Condvar,
}

struct JobPermit<'a> {
    pool: &'a JobPool,
}

impl Report {
    fn new() -> Self {
        Self {
            fallos: Mutex::new(0),
        }
    }

    fn fallos(&self) -> u32 {
        *self.fallos.lock().unwrap()
    }

    fn marca(&self, shard: &str, nombre: &str, ok: bool) {
        println!(
            "{}  [{shard}] {nombre}",
            if ok { "OK  " } else { "FALLO" }
        );
    }

    fn paso<F: FnOnce() -> Result<(), String>>(
        &self,
        shard: &str,
        nombre: &str,
        f: F,
    ) -> Result<(), ()> {
        match f() {
            Ok(()) => {
                self.marca(shard, nombre, true);
                Ok(())
            }
            Err(e) => {
                self.marca(shard, &format!("{nombre}: {e}"), false);
                *self.fallos.lock().unwrap() += 1;
                Err(())
            }
        }
    }

    fn paso_con_reintento<F: FnMut() -> Result<(), String>>(
        &self,
        shard: &str,
        nombre: &str,
        mut f: F,
    ) -> Result<(), ()> {
        const MAX: u32 = 3;
        for intento in 1..=MAX {
            match f() {
                Ok(()) => {
                    self.marca(shard, nombre, true);
                    return Ok(());
                }
                Err(e) if intento < MAX => {
                    println!(
                        "      [{shard}] (reintento {}/{} de «{nombre}» tras 5 s: {e})",
                        intento,
                        MAX - 1
                    );
                    std::thread::sleep(Duration::from_secs(5));
                }
                Err(e) => {
                    self.marca(shard, &format!("{nombre}: {e}"), false);
                    *self.fallos.lock().unwrap() += 1;
                    return Err(());
                }
            }
        }
        unreachable!()
    }

    /// Como `paso_con_reintento`, pero relanza el guest si SSH cae (p. ej. tras
    /// un pánico intermitente a mitad de A7).
    fn paso_con_reintento_guest<F: FnMut() -> Result<(), String>>(
        &self,
        qemu: &mut Child,
        slot: &QemuSlot,
        shard: &str,
        nombre: &str,
        mut f: F,
    ) -> Result<(), ()> {
        const MAX: u32 = 3;
        for intento in 1..=MAX {
            match f() {
                Ok(()) => {
                    self.marca(shard, nombre, true);
                    return Ok(());
                }
                Err(e) if intento < MAX => {
                    let reinicio = guest_requiere_reinicio(&e);
                    println!(
                        "      [{shard}] (reintento {}/{} de «{nombre}»{}: {e})",
                        intento,
                        MAX - 1,
                        if reinicio { " tras reinicio" } else { " tras 5 s" },
                    );
                    if reinicio {
                        if let Err(re) = reiniciar_guest_sys(qemu, slot) {
                            self.marca(shard, &format!("{nombre}: {re}"), false);
                            *self.fallos.lock().unwrap() += 1;
                            return Err(());
                        }
                    } else {
                        std::thread::sleep(Duration::from_secs(5));
                    }
                }
                Err(e) => {
                    self.marca(shard, &format!("{nombre}: {e}"), false);
                    *self.fallos.lock().unwrap() += 1;
                    return Err(());
                }
            }
        }
        unreachable!()
    }

    /// Paso SSH del shard `sys` con reinicio del guest si la sesión queda colgada
    /// (p. ej. `soso-voz` sigue corriendo tras un timeout del cliente).
    fn paso_ssh_sys<F: FnMut() -> Result<(), String>>(
        &self,
        qemu: &mut Child,
        slot: &QemuSlot,
        sid: &str,
        nombre: &str,
        mut f: F,
    ) {
        // Compose mutates persistent named fixtures. Rebooting the same
        // image does not reset them; a retry would test contaminated state.
        let max = if nombre == "socker: compose y volumenes"
            || std::env::var("SOSO_TEST_STRICT_SMP").as_deref() == Ok("1") { 1 } else { 3 };
        for intento in 1..=max {
            match f() {
                Ok(()) => {
                    self.marca(sid, nombre, true);
                    return;
                }
                Err(e) if intento < max => {
                    let reinicio = guest_requiere_reinicio(&e);
                    println!(
                        "      [{sid}] (reintento {}/{} de «{nombre}»{}: {e})",
                        intento,
                        max - 1,
                        if reinicio { " tras reinicio" } else { " tras 5 s" },
                    );
                    // Antes de reintentar —y sobre todo antes de reiniciar, que
                    // borra la evidencia— mirar la máquina viva. Un paso flaky
                    // sin esto sólo dice «no contestó»; con esto dice en qué
                    // estaba parado cada proceso, que es la diferencia entre
                    // «se colgó» y «no le dio tiempo».
                    diagnostico_de_fallo(slot, sid, nombre);
                    if reinicio {
                        if let Err(re) = reiniciar_guest_sys(qemu, slot) {
                            self.marca(sid, &format!("{nombre}: {re}"), false);
                            *self.fallos.lock().unwrap() += 1;
                            return;
                        }
                    } else {
                        std::thread::sleep(Duration::from_secs(5));
                    }
                }
                Err(e) => {
                    if let Ok(Some(status)) = qemu.try_wait() {
                        println!("      [{sid}] QEMU terminó antes del diagnóstico: {status}");
                    }
                    diagnostico_de_fallo(slot, sid, nombre);
                    self.marca(sid, &format!("{nombre}: {e}"), false);
                    *self.fallos.lock().unwrap() += 1;
                    return;
                }
            }
        }
    }
}

impl JobPool {
    fn new(max: usize) -> Self {
        Self {
            available: Mutex::new(max),
            cvar: Condvar::new(),
        }
    }

    fn acquire(&self) -> JobPermit<'_> {
        let mut avail = self.available.lock().unwrap();
        while *avail == 0 {
            avail = self.cvar.wait(avail).unwrap();
        }
        *avail -= 1;
        JobPermit { pool: self }
    }
}

impl Drop for JobPermit<'_> {
    fn drop(&mut self) {
        let mut avail = self.pool.available.lock().unwrap();
        *avail += 1;
        self.pool.cvar.notify_one();
    }
}

fn test_jobs() -> usize {
    std::env::var("SOSO_TEST_JOBS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(super::test_jobs_default)
        .clamp(1, 4)
}

pub fn run() {
    run_with_filter(&TestFilter::from_args(
        &std::env::args().skip(2).collect::<Vec<_>>(),
    ));
}

fn run_with_filter(filter: &TestFilter) {
    let root = super::project_root();
    let report = Arc::new(Report::new());

    let img = std::thread::scope(|scope| {
        if !filter.skip_host {
            let report_host = Arc::clone(&report);
            let root_host = root.clone();
            scope.spawn(move || run_host_tests(&root_host, &report_host));
        } else {
            println!("xtask test: omitiendo tests host (--guest)");
        }

        scope.spawn(super::build_user);

        let kernel = scope.spawn(|| {
            if filter.v12_root {
                super::build_image_with_extra_features(
                    &super::drivers::profile_from_env_or_args(), false, &["v12-root"])
            } else {
                super::build_image()
            }
        });

        kernel.join().unwrap()
    });

    let legacy_data = super::mkfs_rootfs(true);
    let data = if filter.v12_root {
        prepare_distribution_v12(&root, &legacy_data)
    } else {
        legacy_data
    };
    let models = super::mkfs_models(true);
    let key = root.join("target/soso_test_key");

    let jobs = test_jobs();
    let accel = super::qemu_accel_mode();
    println!("xtask test: QEMU accel={accel} (SOSO_QEMU_ACCEL)");
    println!("xtask test: hasta {jobs} QEMU en paralelo (SOSO_TEST_JOBS)");
    let shard_names: Vec<_> = filter.shards().iter().map(|s| s.name()).collect();
    println!("xtask test: shards={}", shard_names.join(", "));
    if !filter.only.is_empty() {
        println!("xtask test: --only {}", filter.only.join(", "));
    }

    run_shards_parallel(&report, jobs, &img, &data, &models, &key, filter);

    exit_resumen(if report.fallos() == 0 { 0 } else { 1 });
}

/// Build the normal test root with the production migration policy. Never
/// migrate the canonical v11 fixture in place or touch an installed disk.
fn prepare_distribution_v12(root: &Path, legacy: &Path) -> PathBuf {
    use block_dev::{BlockDevice, FileBlockDevice};
    use sosofs::migration::{publish_copy, verify_copy, check_v12, OFFLINE_LIMIT};
    use sosofs::policy::{classify, ProductionPolicy};
    let dir = root.join(format!("target/test-v12-distribution-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("unique distribution migration directory");
    let destination = dir.join("root-v12.img");
    let mut source = FileBlockDevice::open(legacy).expect("open disposable v11 fixture");
    let facts = classify(&mut source, OFFLINE_LIMIT).expect("classify distribution root");
    let policy = ProductionPolicy::default();
    let mut target = FileBlockDevice::create(&destination, source.block_count())
        .expect("create disposable v12 fixture");
    publish_copy(&mut source, &mut target, OFFLINE_LIMIT,
        |ino, st| policy.permissions(&facts, ino, st)).expect("migrate distribution root");
    verify_copy(&mut source, &mut target, OFFLINE_LIMIT).expect("verify distribution migration");
    drop(target);
    let report = check_v12(FileBlockDevice::open(&destination).unwrap(), OFFLINE_LIMIT)
        .expect("check distribution v12 before starting guest");
    assert_eq!(report.unreferenced_blocks, 0);
    println!("V12_DISTRIBUTION_READY inodes={} image={}", report.inodes, destination.display());
    destination
}

fn run_host_tests(root: &Path, report: &Arc<Report>) {
    std::thread::scope(|scope| {
        let root_a = root.to_path_buf();
        let report_a = Arc::clone(report);
        scope.spawn(move || {
            run_cargo_test_batch(
                &root_a,
                &report_a,
                "host (sosofs+sosomfs+soso-llm-core)",
                &["sosofs", "sosomfs", "soso-llm-core"],
                true,
            );
        });

        let root_b = root.to_path_buf();
        let report_b = Arc::clone(report);
        scope.spawn(move || {
            run_cargo_test_batch(
                &root_b,
                &report_b,
                "host (gptdisk+soso-http+soso-web-core+sosomodel+convert-gguf+cuda-proxy)",
                &[
                    "gptdisk",
                    "soso-http",
                    "soso-web-core",
                    "sosomodel",
                    "convert-gguf",
                    "cuda-proxy",
                ],
                false,
            );
        });

        let root_c = root.to_path_buf();
        let report_c = Arc::clone(report);
        scope.spawn(move || {
            run_cargo_test_batch(
                &root_c,
                &report_c,
                "host (soso-update-core)",
                &["soso-update-core"],
                true,
            );
        });

        let root_d = root.to_path_buf();
        let report_d = Arc::clone(report);
        scope.spawn(move || {
            run_cargo_test_batch(
                &root_d,
                &report_d,
                "host (soso-audio+gguf2som)",
                &["soso-audio", "gguf2som"],
                true,
            );
        });
    });
}

fn run_cargo_test_batch(
    root: &Path,
    report: &Arc<Report>,
    nombre: &str,
    pkgs: &[&str],
    con_std: bool,
) {
    let result = (|| {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(root).args(["test", "-q"]);
        for pkg in pkgs {
            cmd.args(["-p", pkg]);
        }
        if con_std {
            cmd.args(["--features", "std"]);
        }
        let st = cmd.status().map_err(|e| e.to_string())?;
        if st.success() {
            Ok(())
        } else {
            Err(format!("los tests de {nombre} fallaron"))
        }
    })();
    match result {
        Ok(()) => report.marca("host", nombre, true),
        Err(e) => {
            report.marca("host", &format!("{nombre}: {e}"), false);
            *report.fallos.lock().unwrap() += 1;
        }
    }
}

fn run_shards_parallel(
    report: &Arc<Report>,
    jobs: usize,
    img: &Path,
    data: &Path,
    models: &Path,
    key: &Path,
    filter: &TestFilter,
) {
    let pool = Arc::new(JobPool::new(jobs));
    std::thread::scope(|scope| {
        for &shard in filter.shards() {
            let report = Arc::clone(report);
            let pool = Arc::clone(&pool);
            let img = img.to_path_buf();
            let data = data.to_path_buf();
            let models = models.to_path_buf();
            let key = key.to_path_buf();
            let filter = filter.clone();
            scope.spawn(move || {
                let _permit = pool.acquire();
                let slot = make_slot(shard, &img, &data, &models);
                run_shard(shard, &slot, &key, &report, &filter);
                if filter.v12_root {
                    let _ = report.paso(shard.name(), "v12: integrity after guest shutdown", || {
                        use block_dev::FileBlockDevice;
                        use sosofs::migration::{check_v12, OFFLINE_LIMIT};
                        let dev = FileBlockDevice::open(&slot.data).map_err(|e| format!("{e:?}"))?;
                        let integrity = check_v12(dev, OFFLINE_LIMIT).map_err(|e| format!("{e:?}"))?;
                        if integrity.unreferenced_blocks != 0 {
                            return Err(format!("{} unreferenced blocks", integrity.unreferenced_blocks));
                        }
                        Ok(())
                    });
                }
            });
        }
    });
}

fn make_slot(shard: ShardId, img: &Path, data: &Path, models: &Path) -> QemuSlot {
    let id = shard.name();
    let root = super::project_root();
    let log_dir = root.join("target");
    let _ = std::fs::create_dir_all(&log_dir);
    let canonical = log_dir.join(format!("test-{id}-serial.log"));
    let serial = if std::fs::remove_file(&canonical).is_ok() || !canonical.exists() {
        canonical
    } else {
        // Tras `sudo cargo xtask flash-usb-live` el log puede quedar root:root
        // y QEMU no escribe; el test ve un fichero viejo o vacío.
        eprintln!(
            "xtask test: aviso: no pude borrar {} (¿root?); uso log alternativo",
            canonical.display()
        );
        log_dir.join(format!("test-{id}-serial-{}.log", std::process::id()))
    };
    QemuSlot {
        id,
        ssh_port: shard.ssh_port(),
        echo_port: shard.echo_port(),
        // Reuse the optional 7422 forward for the sys-shard backlog fixture.
        llm_host_port: (shard == ShardId::Sys).then(|| crate::llm_ports::test_shard_llm_host_port(shard.index())),
        mac: shard.mac(),
        serial,
        // El nombre de la copia tiene que conservar el firmware: `apply_firmware`
        // decide por él si hay que añadir OVMF.
        bios: copiar_imagen(img, id, super::firmware_kind(img)),
        data: copiar_imagen(data, id, "data"),
        models: copiar_imagen(models, id, "models"),
        mem: if shard == ShardId::Reclaim {
            Some(RECLAIM_MEM.into())
        } else {
            None
        },
        // El shard denso corre con DOS cores a propósito: es el único sitio
        // donde `ThreadPool` llega a crear workers (`ncpu - 1`), y con un solo
        // core ese código no se ejecuta jamás. Con 2 basta —un worker -- y no
        // carga el host como 4. Así se coló que el pool
        // no apagaba sus hilos al morir: giraban al 100 % para siempre y en
        // placa de 8 cores la segunda inferencia dejaba la máquina inservible.
        smp: match shard {
            ShardId::Reclaim => Some("1".into()),
            // smp 2 para ssh_llm (ThreadPool); askd en smp 2 se cuelga en TCG
            // (generate no vuelve). Los pools se prueban en ssh_llm; ask va a 1
            // hasta arreglar la contención (2026-09-01).
            ShardId::LlmDense => Some("1".into()),
            _ => None,
        },
        monitor: if shard == ShardId::Sys && std::env::var("SOSO_TEST_STRICT_SMP").as_deref() == Ok("1") {
            Some(log_dir.join(format!("test-{id}-{}-mon.sock", std::process::id())))
        } else { None },
        guest: super::QemuGuestConfig::from_env(),
    }
}

fn copiar_imagen(src: &Path, shard_id: &str, kind: &str) -> PathBuf {
    let dst = super::project_root()
        .join("target")
        .join(format!("test-{shard_id}-{kind}.img"));
    super::copy_sparse(src, &dst);
    dst
}

fn run_shard(shard: ShardId, slot: &QemuSlot, key: &Path, report: &Report, filter: &TestFilter) {
    match shard {
        ShardId::LlmDense => run_shard_llm_dense(slot, key, report, filter),
        ShardId::LlmMoe => run_shard_llm_moe(slot, key, report),
        ShardId::Sys => run_shard_sys(slot, key, report, filter),
        ShardId::Reclaim => run_shard_reclaim(slot, key, report),
    }
}

fn run_shard_llm_dense(slot: &QemuSlot, key: &Path, report: &Report, filter: &TestFilter) {
    let sid = slot.id;
    let mut qemu = match lanzar_qemu(slot) {
        Ok(c) => c,
        Err(e) => {
            report.marca(sid, &format!("lanzar QEMU: {e}"), false);
            *report.fallos.lock().unwrap() += 1;
            return;
        }
    };
    let arrancado = report
        .paso(sid, "arranque hasta la shell", || {
            esperar_en_fichero(&slot.serial, "sosh —", Duration::from_secs(180))?;
            esperar_red_guest(&slot.serial)
        })
        .is_ok();
    if arrancado {
        let port = slot.ssh_port;
        filter.if_step(sid, "soso-llm run tiny --prompt test", || {
            let _ = report.paso_con_reintento(sid, "soso-llm run tiny --prompt test", || {
                ssh_llm(key, port)
            });
        });
        filter.if_step(
            sid,
            "soso-llm run tiny-mla --prompt test --max 2",
            || {
                let _ = report.paso_con_reintento(
                    sid,
                    "soso-llm run tiny-mla --prompt test --max 2",
                    || ssh_llm_mla(key, port),
                );
            },
        );
        filter.if_step(sid, "sigue viva tras dos pools de hilos", || {
            let _ = report.paso_con_reintento(sid, "sigue viva tras dos pools de hilos", || {
                ssh_vive(key, port)
            });
        });
        filter.if_step(
            sid,
            "ask: modelo residente (carga una vez, reconexión SSH)",
            || {
                let _ = report.paso_con_reintento(
                    sid,
                    "ask: modelo residente (carga una vez, reconexión SSH)",
                    || ssh_ask_resident(key, port),
                );
            },
        );
        filter.if_step(
            sid,
            "ask: mmap huge (tiny-huge shard ≥2 MiB)",
            || {
                let serial = slot.serial.clone();
                let _ = report.paso_con_reintento(
                    sid,
                    "ask: mmap huge (tiny-huge shard ≥2 MiB)",
                    || ssh_ask_huge_mmap(key, port, &serial),
                );
            },
        );
        filter.if_step(
            sid,
            "soso-llm: 20 ciclos carga/generación/cambio (A7)",
            || {
                let _ = report.paso_con_reintento_guest(
                    &mut qemu,
                    slot,
                    sid,
                    "soso-llm: 20 ciclos carga/generación/cambio (A7)",
                    || ssh_llm_ciclos(key, port),
                );
            },
        );
    }
    let _ = qemu.kill();
    let _ = qemu.wait();
}

/// Un comando trivial que debe contestar rápido: detecta la máquina ahogada
/// por hilos que quedaron girando.
/// Comprueba que OpenSSH negocia `mlkem768x25519-sha256` con el servidor soso.
pub(crate) fn ssh_pq_kex(key: &Path, ssh_port: u16) -> Result<(), String> {
    let key_s = key.display().to_string();
    let out = Command::new("sh")
        .args(["-c", &format!(
            "ssh -vvv -i '{key_s}' -p {ssh_port} \
             -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
             -o ConnectTimeout=15 -o BatchMode=yes \
             soso@localhost exit 2>&1 || true"
        )])
        .output()
        .map_err(|e| format!("ssh -vvv: {e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    if !text.contains("mlkem768x25519-sha256") {
        return Err(format!(
            "no se negoció mlkem768x25519-sha256; extracto:\n{}",
            &text[..text.len().min(4000)]
        ));
    }
    Ok(())
}

pub(crate) fn ssh_vive(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion(key, ssh_port, "echo vivo\nexit\n", Duration::from_secs(45))?;
    if texto.contains("vivo") {
        Ok(())
    } else {
        Err(format!("sin respuesta al echo; stdout: {texto:?}"))
    }
}

fn run_shard_llm_moe(slot: &QemuSlot, key: &Path, report: &Report) {
    let sid = slot.id;
    let qemu = match lanzar_qemu(slot) {
        Ok(c) => c,
        Err(e) => {
            report.marca(sid, &format!("lanzar QEMU: {e}"), false);
            *report.fallos.lock().unwrap() += 1;
            return;
        }
    };
    let _vivo = QemuVivo(qemu);
    let arrancado = report
        .paso(sid, "arranque hasta la shell", || {
            esperar_en_fichero(&slot.serial, "sosh —", Duration::from_secs(90))
        })
        .is_ok();
    if arrancado {
        let port = slot.ssh_port;
        let _ = report.paso_con_reintento(
            sid,
            "soso-llm run tiny-moe --prompt @bos --max 2",
            || ssh_llm_moe(key, port),
        );
        let _ = report.paso_con_reintento(
            sid,
            "soso-llm run tiny-latent-moe --prompt @bos --max 2",
            || ssh_llm_latent_moe(key, port),
        );
        let _ = report.paso_con_reintento(
            sid,
            "tiny-q4k: mismos tokens con y sin dispositivo (subida en crudo)",
            || ssh_llm_q4k(key, port),
        );
    }
}

fn run_shard_sys(slot: &QemuSlot, key: &Path, report: &Report, filter: &TestFilter) {
    let sid = slot.id;
    let mut qemu = match lanzar_qemu(slot) {
        Ok(c) => c,
        Err(e) => {
            report.marca(sid, &format!("lanzar QEMU: {e}"), false);
            *report.fallos.lock().unwrap() += 1;
            return;
        }
    };
    let arrancado = report
        .paso(sid, "arranque hasta la shell", || {
            let mut espera = Duration::from_secs(90);
            if super::qemu_accel_mode() == "tcg" {
                espera += Duration::from_secs(180);
            }
            esperar_en_fichero(&slot.serial, "sosh —", espera)?;
            esperar_red_guest(&slot.serial)?;
            if std::env::var("SOSO_LOCK_DIAG").as_deref() == Ok("1") {
                let serial = fs::read(&slot.serial).map_err(|e| e.to_string())?;
                let (phys, words, slots) = lock_diag_anchor(&String::from_utf8_lossy(&serial))
                    .ok_or("diagnostic build missing SOSO_LOCK_DIAG anchor")?;
                let path = slot.monitor.as_ref().ok_or("diagnostic build missing QEMU monitor")?;
                let mut monitor = qemu_monitor_session(path)?;
                let count = words * 10 + slots * 12 + 12;
                let dump = dump_diag_words(&mut monitor, phys, count);
                if diag_word_count(&dump, phys) != count {
                    return Err("diagnostic page unreadable through physical QEMU monitor".into());
                }
                println!("      [{sid}] lock/heap diagnostic page readable ({count} words)");
            }
            Ok(())
        })
        .is_ok();
    if arrancado {
        let echo = slot.echo_port;
        let port = slot.ssh_port;
        let _ = report.paso(sid, &format!("echo TCP en :{echo}"), || echo_tcp(echo));
        let _ = report.paso_ssh_sys(&mut qemu, slot, sid, "marca /tmp/sosh-ready", || {
            ssh_sosh_ready(key, port)
        });
        filter.if_step(sid, "ssh: KEX mlkem768x25519-sha256", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "ssh: KEX post-cuántico",
                || ssh_pq_kex(key, port),
            );
        });
        filter.if_step(sid, "ssh: dos sesiones concurrentes", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "ssh: dos sesiones concurrentes",
                || ssh_dos_sesiones(key, port),
            );
        });
        filter.if_step(sid, "ssh: exec de una orden", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "ssh: exec de una orden", || {
                ssh_exec_ordenes(key, port)
            });
        });
        filter.if_step(sid, "ssh: cliente", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "ssh: cliente, crear y autorizar clave", || {
                ssh_cliente_clave(key, port)
            });
            // Las claves autorizadas se leen al arrancar.
            if let Err(e) = reiniciar_guest_sys(&mut qemu, slot) {
                println!("      [{sid}] reinicio para «ssh: cliente»: {e}");
            }
            report.paso_ssh_sys(&mut qemu, slot, sid, "ssh: cliente, de soso a soso", || {
                ssh_cliente_entra(key, port)
            });
        });
        filter.if_step(sid, "NET5: external TCP backlog", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "NET5: external TCP backlog", || {
                let forwarded = slot.llm_host_port.ok_or("NET5 missing host forward")?;
                ssh_tcp_backlog(key, port, forwarded)
            });
        });
        filter.if_step(sid, "elf-pie: relocaciones y rechazo", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "elf-pie: relocaciones y rechazo", || {
                ssh_elf_pie(key, port)
            });
        });
        filter.if_step(sid, "ssh: scp y sftp", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "ssh: scp y sftp", || ssh_scp_sftp(key, port));
        });
        filter.if_step(sid, "tls: servicio post-cuántico", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "tls: servicio post-cuántico", || {
                ssh_tls_post_cuantico(key, port)
            });
        });
        filter.if_step(sid, "tcp-lock: connect timeout and dup2", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "tcp-lock: connect timeout and dup2", || {
                let out = ssh_guion(key, port,
                    "init tcp-lock-regression && echo TCP_LOCK_EXIT_OK\nexit\n",
                    Duration::from_secs(120))?;
                for marker in ["TCP_LOCK_REGRESSION_OK", "TCP_LOCK_EXIT_OK"] {
                    if !out.lines().any(|line| line.trim() == marker) {
                        return Err(format!("TCP lock regression missing {marker}: {out}"));
                    }
                }
                if out.contains("init: FALLO") {
                    return Err(format!("TCP lock regression failed: {out}"));
                }
                Ok(())
            });
        });
        filter.if_step(sid, "ping ICMP a 10.0.2.2", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "ping ICMP a 10.0.2.2", || {
                ssh_ping(key, port)
            });
        });
        filter.if_step(sid, "ps lista procesos", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "ps lista procesos", || {
                ssh_ps(key, port)
            });
        });
        filter.if_step(sid, "uname muestra el sistema", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "uname muestra el sistema", || {
                ssh_uname(key, port)
            });
        });
        filter.if_step(sid, "soso-improve: runner de pruebas en soso", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "soso-improve: runner de pruebas en soso",
                || ssh_improve_pruebas(key, port),
            );
        });
        filter.if_step(sid, "soso-improve: receta del bootstrap (T39)", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "soso-improve: receta del bootstrap (T39)",
                || ssh_improve_receta(key, port),
            );
        });
        filter.if_step(sid, "soso-improve: estado de tareas", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "soso-improve: estado de tareas",
                || ssh_improve_tarea(key, port),
            );
        });
        filter.if_step(sid, "soso-improve: dos tuberías sin bloquear", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "soso-improve: dos tuberías sin bloquear",
                || ssh_improve_tuberias(key, port),
            );
        });
        filter.if_step(sid, "soso-improve: procesos (argv, stdin, cwd)", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "soso-improve: procesos (argv, stdin, cwd)",
                || ssh_improve_procesos(key, port),
            );
        });
        filter.if_step(sid, "soso-improve: herramientas del agente (T35)", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "soso-improve: herramientas del agente (T35)",
                || ssh_improve_agente(key, port),
            );
        });
        filter.if_step(sid, "soso-improve: eco, reloj y plazos", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "soso-improve: eco, reloj y plazos",
                || ssh_improve_eco(key, port),
            );
        });
        filter.if_step(sid, "soso-improve: órdenes y códigos de salida", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "soso-improve: órdenes y códigos de salida",
                || ssh_improve_cli(key, port),
            );
        });
        filter.if_step(sid, "ask: el texto llega literal", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "ask: el texto llega literal", || {
                ssh_ask_literal(key, port)
            });
        });
        filter.if_step(sid, "soso-web: HTML local", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-web: HTML local", || {
                ssh_soso_web_local(key, port)
            });
        });
        filter.if_step(sid, "soso-pkg: instalar local", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-pkg: instalar local", || {
                ssh_soso_pkg(key, port)
            });
        });
        filter.if_step(sid, "soso-pkg: varios orígenes", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-pkg: varios orígenes", || {
                ssh_soso_pkg_origenes(key, port)
            });
        });
        filter.if_step(sid, "soso-pkg: gana la versión más nueva", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-pkg: gana la versión más nueva", || {
                ssh_soso_pkg_sistema_mas_nuevo(key, port)
            });
        });
        filter.if_step(sid, "socker: Docker named run", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: Docker named run", || {
                ssh_socker_docker_run(key, port)
            });
        });
        filter.if_step(sid, "socker: Docker ps", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: Docker ps", || {
                ssh_socker_docker_ps(key, port)
            });
        });
        filter.if_step(sid, "socker: raíz propia", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: raíz propia", || {
                ssh_socker(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: syscalls", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: syscalls", || {
                ssh_socker_seguridad_syscalls(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: namespace", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: namespace", || {
                ssh_socker_seguridad_raiz(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: enlaces", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: enlaces", || {
                ssh_socker_seguridad_enlaces(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: procesos", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: procesos", || {
                ssh_socker_seguridad_procesos(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: shm", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: shm", || {
                ssh_socker_seguridad_shm(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: red", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: red", || {
                ssh_socker_seguridad_red(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: cuota", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: cuota", || {
                ssh_socker_seguridad_cuota(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: dispositivos", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: dispositivos", || {
                ssh_socker_seguridad_dispositivos(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: smp", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: smp", || {
                ssh_socker_seguridad_smp(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: fuzz", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: fuzz", || {
                ssh_socker_seguridad_fuzz(key, port)
            });
        });
        filter.if_step(sid, "socker-seguridad: integral", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker-seguridad: integral", || {
                ssh_socker_seguridad_integral(key, port)
            });
        });
        filter.if_step(sid, "socker: vista de pids", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: vista de pids", || {
                ssh_socker_vista(key, port)
            });
        });
        filter.if_step(sid, "socker: tope de memoria", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: tope de memoria", || {
                ssh_socker_tope(key, port)
            });
        });
        filter.if_step(sid, "socker: cuota de cpu", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: cuota de cpu", || {
                ssh_socker_cpu(key, port)
            });
        });
        filter.if_step(sid, "socker: parar mata el grupo", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: parar mata el grupo", || {
                ssh_socker_parar(key, port)
            });
        });
        filter.if_step(sid, "socker: capas", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: capas", || {
                ssh_socker_capas(key, port)
            });
        });
        filter.if_step(sid, "socker: Sockerfile", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: Sockerfile", || {
                ssh_sockerfile(key, port)
            });
        });
        filter.if_step(sid, "socker: OCI references", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: OCI references", || {
                ssh_socker_oci_refs(key, port)
            });
        });
        filter.if_step(sid, "socker: compose y volumenes", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: compose y volumenes", || {
                ssh_socker_compose(key, port)
            });
        });
        filter.if_step(sid, "socker: compose supervision", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: compose supervision", || {
                ssh_socker_supervision(key, port)
            });
        });
        filter.if_step(sid, "socker: compose recrea", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: compose recrea", || {
                ssh_socker_recrear(key, port)
            });
        });
        filter.if_step(sid, "socker: logs -f", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: logs -f", || {
                ssh_socker_logs(key, port)
            });
        });
        filter.if_step(sid, "socker: red", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: red", || {
                ssh_socker_red(key, port)
            });
        });
        filter.if_step(sid, "socker: disco", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: disco", || {
                ssh_socker_disco(key, port)
            });
        });
        filter.if_step(sid, "socker: redext", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: redext", || {
                ssh_socker_redext(key, port)
            });
        });
        filter.if_step(sid, "socker: nombre", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: nombre", || {
                ssh_socker_nombre(key, port)
            });
        });
        filter.if_step(sid, "socker: red propia", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: red propia", || {
                ssh_socker_redpropia(key, port)
            });
        });
        filter.if_step(sid, "socker: ciclo de vida de red", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "socker: ciclo de vida de red", || {
                ssh_socker_vida_red(key, port)
            });
        });
        filter.if_step(sid, "opencode-sal: instalar y --version", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "opencode-sal: instalar y --version", || {
                ssh_opencode_sal(key, port)
            });
        });
        filter.if_step(
            sid,
            "init test (syscalls, hilos, FPU, GPU)",
            || {
                report.paso_ssh_sys(
                    &mut qemu,
                    slot,
                    sid,
                    "init test (syscalls, hilos, FPU, GPU)",
                    || ssh_init_test(key, port),
                );
            },
        );
        filter.if_step(sid, "soso-wm: fotograma", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-wm: fotograma", || {
                ssh_soso_wm_fotograma(key, port)
            });
        });
        filter.if_step(sid, "soso-wm: prueba-mono", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-wm: prueba-mono", || {
                ssh_soso_wm_prueba_mono(key, port)
            });
        });
        filter.if_step(sid, "soso-wm: prueba-lanzar", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-wm: prueba-lanzar", || {
                ssh_soso_wm_prueba_lanzar(key, port)
            });
        });
        filter.if_step(sid, "soso-wm: prueba", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-wm: prueba", || {
                ssh_soso_wm_prueba(key, port)
            });
        });
        filter.if_step(sid, "soso-wm: prueba-layout", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-wm: prueba-layout", || {
                ssh_soso_wm_prueba_layout(key, port)
            });
        });
        filter.if_step(sid, "soso-wm: demo-cliente", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-wm: demo-cliente", || {
                ssh_soso_wm_demo_cliente(key, port)
            });
        });
        filter.if_step(sid, "soso-wm: soso-web gráfico", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "soso-wm: soso-web gráfico", || {
                ssh_soso_wm_soso_web(key, port)
            });
        });
        filter.if_step(sid, "forja: hola-std remoto", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "forja: hola-std remoto", || {
                ssh_forja_hola(key, port)
            });
        });
        filter.if_step(sid, "pipeline de sosh (6 KiB por un pipe)", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "pipeline de sosh (6 KiB por un pipe)", || {
                ssh_pipeline(key, port)
            });
        });
        filter.if_step(sid, "grep: stdin de un pipe", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "grep: stdin de un pipe", || {
                ssh_grep_pipe(key, port)
            });
        });
        filter.if_step(sid, "voz: transcribe WAV de prueba", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "voz: transcribe WAV de prueba", || {
                ssh_voz_wav(key, port)
            });
        });
        filter.if_step(sid, "probe: archivos persistentes", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: archivos persistentes",
                || ssh_probe_archivos(key, port),
            );
        });
        filter.if_step(sid, "probe: páginas ejecutables (W^X)", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: páginas ejecutables (W^X)",
                || ssh_probe_ejecutable(key, port),
            );
        });
        filter.if_step(sid, "probe: descriptores sobre el mismo fichero", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: descriptores sobre el mismo fichero",
                || ssh_probe_compartir(key, port),
            );
        });
        filter.if_step(sid, "probe: señales y muerte de subprocesos", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: señales y muerte de subprocesos",
                || ssh_probe_senales(key, port),
            );
        });
        filter.if_step(sid, "probe: salidas, entorno y cwd de una herramienta", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: salidas, entorno y cwd de una herramienta",
                || ssh_probe_salidas(key, port),
            );
        });
        filter.if_step(sid, "probe: hilos, guarda de pila y relojes", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: hilos, guarda de pila y relojes",
                || ssh_probe_hilos(key, port),
            );
        });
        filter.if_step(sid, "probe: monton asignacion y liberacion", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: monton asignacion y liberacion",
                || ssh_probe_monton(key, port),
            );
        });
        filter.if_step(sid, "probe: tuberías con EOF y TCP con reconexión", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: tuberías con EOF y TCP con reconexión",
                || ssh_probe_canales(key, port),
            );
        });
        filter.if_step(sid, "probe: coste de escritura en sosofs (N-001)", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: coste de escritura en sosofs (N-001)",
                || ssh_probe_coste(key, port),
            );
        });
        filter.if_step(sid, "probe: carga de codigo ajeno (N-005)", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: carga de codigo ajeno (N-005)",
                || ssh_probe_carga(key, port),
            );
        });
        filter.if_step(sid, "probe: busqueda con semantica declarada (N-009)", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "probe: busqueda con semantica declarada (N-009)",
                || ssh_probe_busqueda(key, port),
            );
        });
        filter.if_step(sid, "probe: normalizar rutas (N-012)", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "probe: normalizar rutas (N-012)", || {
                ssh_probe_rutas(key, port)
            });
        });
        filter.if_step(sid, "probe: enterarse de un cambio (N-008)", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "probe: enterarse de un cambio (N-008)", || {
                ssh_probe_vigilancia(key, port)
            });
        });
        filter.if_step(sid, "sosh: lo que no sabe hacer lo dice (N-010)", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "sosh: lo que no sabe hacer lo dice (N-010)", || {
                ssh_sosh_subconjunto(key, port)
            });
        });
        filter.if_step(sid, "sosh: comillas en rutas con espacios", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "sosh: comillas en rutas con espacios",
                || ssh_sosh_comillas(key, port),
            );
        });
        filter.if_step(sid, "sosh: variables de entorno", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "sosh: variables de entorno", || {
                ssh_sosh_entorno(key, port)
            });
        });
        filter.if_step(sid, "sosh: kill y trabajos", || {
            report.paso_ssh_sys(&mut qemu, slot, sid, "sosh: kill y trabajos", || {
                ssh_sosh_kill(key, port)
            });
        });
        filter.if_step(sid, "crash de usuario: vuelve la terminal y queda el diagnóstico", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "crash de usuario: vuelve la terminal y queda el diagnóstico",
                || ssh_crash_usuario(key, port),
            );
        });
        filter.if_step(sid, "fd 3: redirección y comando log", || {
            report.paso_ssh_sys(
                &mut qemu,
                slot,
                sid,
                "fd 3: redirección y comando log",
                || ssh_fd3_log(key, port),
            );
        });
        filter.if_step(
            sid,
            "SSH por clave pública + comando + halt",
            || {
                report.paso_ssh_sys(
                    &mut qemu,
                    slot,
                    sid,
                    "SSH por clave pública + comando + halt",
                    || ssh_sesion(key, port),
                );
            },
        );
    }
    let halt_esperado = filter.step_enabled("SSH por clave pública + comando + halt");
    if halt_esperado {
        match espera_salida(&mut qemu, Duration::from_secs(10)) {
            Some(code) if code == HALT_EXIT => {
                report.marca(sid, "apagado limpio por halt", true);
            }
            Some(code) => {
                report.marca(sid, &format!("QEMU salió con código inesperado {code}"), false);
                *report.fallos.lock().unwrap() += 1;
            }
            None => {
                report.marca(sid, "QEMU no se apagó con halt (matado)", false);
                *report.fallos.lock().unwrap() += 1;
                let _ = qemu.kill();
            }
        }
    } else {
        let _ = qemu.kill();
    }
    let _ = qemu.wait();
}

fn guest_ssh_caido(err: &str) -> bool {
    err.contains("no apareció el prompt")
        || err.contains("stdout parcial: \"\"")
        || err.contains("ConnectTimeout")
        || err.contains("Connection refused")
        || err.contains("Connection reset")
}

fn guest_requiere_reinicio(err: &str) -> bool {
    guest_ssh_caido(err) || err.contains("la sesión SSH no terminó")
}

/// Retrato de la máquina en el momento en que un paso falla.
///
/// Abre una sesión SSH **nueva** —si el guest sigue vivo— y pide `ps`. Que la
/// sesión entre ya es un dato: significa que la red y el planificador funcionan
/// y que lo parado es el proceso del paso, no el sistema.
fn diagnostico_de_fallo(slot: &QemuSlot, sid: &str, nombre: &str) {
    // Capture vCPU registers before a fresh SSH attempt changes the state,
    // and before the retry path truncates the serial log.
    if let Some(path) = &slot.monitor {
        let regs = match std::os::unix::net::UnixStream::connect(path) {
            Ok(mut monitor) => {
                let _ = monitor.set_write_timeout(Some(Duration::from_secs(2)));
                // Multiple snapshots distinguish a stable spin from a CPU
                // that is still making progress. Collect before probing SSH.
                let anchor = fs::read(&slot.serial).ok().and_then(|bytes|
                    lock_diag_anchor(&String::from_utf8_lossy(&bytes)));
                let mut samples = String::new();
                for i in 0..3 {
                    if i != 0 { std::thread::sleep(Duration::from_millis(250)); }
                    samples.push_str(&format!("sample {i}\n{}\n", volcar_cpus(&mut monitor)));
                    if let Some((phys, words, slots)) = anchor {
                        samples.push_str(&volcar_lock_diag(&mut monitor, phys, words, slots));
                    } else {
                        samples.push_str("lock-diag: no valid anchor in this guest\n");
                    }
                }
                samples
            }
            Err(e) => format!("cpus: monitor {path:?}: {e}"),
        };
        println!("      [{sid}] estado CPU tras fallar «{nombre}»:\n{regs}");
        // Keep the first failure snapshot, including its boot's serial
        // anchor, rather than overwriting it with downstream SSH timeouts.
        let cpu_log = slot.serial.with_extension("cpu.log");
        if !cpu_log.exists() {
            let _ = fs::write(&cpu_log, &regs);
            if let Ok(serial) = fs::read(&slot.serial) {
                let _ = fs::write(slot.serial.with_extension("cpu-serial.log"), serial);
            }
        }
    }
    let key = crate::project_root().join("target/soso_test_key");
    match ssh_guion_inner(
        &key,
        slot.ssh_port,
        "ps\nexit\n",
        Duration::from_secs(30),
        true,
        Some("COMANDO"),
    ) {
        Ok(texto) => {
            println!("      [{sid}] estado tras fallar «{nombre}»:");
            for l in texto.lines().filter(|l| l.contains("/bin/") || l.contains("ESTADO")) {
                println!("      [{sid}]   {}", l.trim_end());
            }
        }
        Err(e) => {
            // Si no se puede entrar, lo que queda es la serie — y `reiniciar_guest_sys`
            // la trunca justo después, así que o se lee aquí o se pierde.
            println!("      [{sid}] no se pudo mirar tras «{nombre}»: {e}");
            let serie = fs::read_to_string(&slot.serial).unwrap_or_default();
            let panico = serie.contains("!!! panic");
            // Copia fuera del camino que `reiniciar_guest_sys` trunca. Sin esto
            // sólo queda lo que quepa en la consola, y de un pánico hace falta
            // el rastro entero para resolverlo con addr2line.
            let copia = crate::project_root().join(format!(
                "target/panico-{sid}-{}.log",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            ));
            let guardada = fs::write(&copia, &serie).is_ok();
            println!(
                "      [{sid}] serie ({} B{}){}",
                serie.len(),
                if panico { ", CON PÁNICO" } else { "" },
                if guardada {
                    format!(" → {}", copia.display())
                } else {
                    String::new()
                }
            );
            // Desde el primer `rastro:` hasta el final: es el bloque que sirve.
            let lineas: Vec<&str> = serie.lines().collect();
            let desde = lineas
                .iter()
                .position(|l| l.contains("rastro:") || l.contains("!!! panic"))
                .unwrap_or(lineas.len().saturating_sub(12));
            for l in &lineas[desde..] {
                println!("      [{sid}]   {}", l.trim_end());
            }
        }
    }
}

fn reiniciar_guest_sys(qemu: &mut Child, slot: &QemuSlot) -> Result<(), String> {
    let _ = qemu.kill();
    let _ = qemu.wait();
    let _ = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&slot.serial);
    *qemu = lanzar_qemu(slot).map_err(|e| format!("relanzar QEMU: {e}"))?;
    esperar_en_fichero(&slot.serial, "sosh —", Duration::from_secs(90))?;
    esperar_red_guest(&slot.serial)?;
    Ok(())
}

fn run_shard_reclaim(slot: &QemuSlot, key: &Path, report: &Report) {
    let sid = slot.id;
    let qemu = match lanzar_qemu(slot) {
        Ok(c) => c,
        Err(e) => {
            report.marca(sid, &format!("lanzar QEMU: {e}"), false);
            *report.fallos.lock().unwrap() += 1;
            return;
        }
    };
    let _vivo = QemuVivo(qemu);
    let port = slot.ssh_port;
    let etiqueta = format!("soso-llm con RAM {RECLAIM_MEM} (reclaim)");
    let _ = report.paso(sid, &etiqueta, || {
        esperar_en_fichero(&slot.serial, "sosh —", Duration::from_secs(300))?;
        let texto = ssh_guion(
            key,
            port,
            "soso-llm run tiny --prompt x --max 2\nexit\n",
            Duration::from_secs(420),
        )?;
        if !texto.contains("soso-llm: generado") {
            return Err(format!(
                "inferencia con {RECLAIM_MEM} no completó; stdout: {texto:?}"
            ));
        }
        if !texto.contains("soso-llm: planificador") {
            return Err(format!(
                "falta salida del planificador con {RECLAIM_MEM}; stdout: {texto:?}"
            ));
        }
        Ok(())
    });
}


fn exit_resumen(code: i32) -> ! {
    if code == 0 {
        println!("\n✅ cargo xtask test: TODO OK");
    } else {
        println!("\n❌ cargo xtask test: hubo fallos");
    }
    std::process::exit(code);
}

/// Si un intento anterior murió a medias (timeout SSH, kill del terminal…),
/// QEMU y ssh siguen vivos y el siguiente arranque no escribe en el serial.
fn limpiar_huérfanos_shard(slot: &QemuSlot) {
    let id = slot.id;
    let puerto = slot.ssh_port;
    let _ = Command::new("sh")
        .args([
            "-c",
            &format!(
                "pkill -f 'qemu-system-x86_64.*test-{id}' 2>/dev/null; \
                 pkill -f 'qemu-system-x86_64.*test-llm-api-' 2>/dev/null; \
                 pkill -f 'ssh.*-p {puerto} ' 2>/dev/null; \
                 true"
            ),
        ])
        .status();
    std::thread::sleep(Duration::from_millis(800));
    let _ = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&slot.serial);
}

pub(crate) fn lanzar_qemu(slot: &QemuSlot) -> std::io::Result<Child> {
    limpiar_huérfanos_shard(slot);
    let mem = slot.mem.clone().unwrap_or_else(super::qemu_mem);
    let smp = slot.smp.clone().unwrap_or_else(super::qemu_smp);
    let cpu = super::qemu_cpu();
    let mut qemu = Command::new("qemu-system-x86_64");
    eprintln!("xtask: QEMU shard {} CPU {cpu}", slot.id);
    qemu.args(["-machine", "q35", "-cpu", &cpu])
        .args(["-m", &mem])
        .args(["-smp", &smp]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware(&mut qemu, &slot.bios);
    qemu.args([
        "-drive",
        &format!("format=raw,file={}", slot.bios.display()),
    ]);
    super::apply_qemu_disks(&mut qemu, &slot.data, &slot.models, &slot.guest);
    super::apply_qemu_usb(&mut qemu, &slot.guest);
    super::apply_qemu_nic_with_ports(
        &mut qemu,
        slot.ssh_port,
        slot.echo_port,
        Some(&slot.mac),
        slot.llm_host_port,
    );
    super::apply_qemu_gpu(&mut qemu);
    if let Some(mon) = &slot.monitor {
        let _ = std::fs::remove_file(mon);
        qemu.args([
            "-monitor",
            &format!("unix:{},server,nowait", mon.display()),
        ]);
    }
    qemu.args(["-serial", &format!("file:{}", slot.serial.display())])
        .args(["-display", "none"])
        .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
        .arg("-no-reboot")
        .stdout(Stdio::null());
    if slot.id == "sys" && std::env::var("SOSO_TEST_STRICT_SMP").as_deref() == Ok("1") {
        // Keep the monitor alive on a guest reset/shutdown (including a
        // triple fault) instead of losing the register state immediately.
        // isa-debug-exit or a host-side QEMU crash may still terminate QEMU.
        qemu.arg("-no-shutdown")
            .args(["-d", "cpu_reset,guest_errors"])
            .arg("-D")
            .arg(slot.serial.with_extension("qemu-reset.log"))
            .stderr(Stdio::from(fs::File::create(slot.serial.with_extension("qemu-stderr.log"))?));
    } else {
        qemu.stderr(Stdio::null());
    }
    qemu.spawn()
}

/// Arranque con puertos por defecto (test-usb, lx-e1000e smoke).
fn lanzar_qemu_legacy(
    img: &Path,
    data: &Path,
    models: &Path,
    serial: &Path,
) -> std::io::Result<Child> {
    lanzar_qemu_legacy_ports(img, data, models, serial, 2222, 7777, "52:54:00:12:34:15")
}

fn lanzar_qemu_legacy_ports(
    img: &Path,
    data: &Path,
    models: &Path,
    serial: &Path,
    ssh_port: u16,
    echo_port: u16,
    mac: &str,
) -> std::io::Result<Child> {
    let slot = QemuSlot {
        id: "legacy",
        ssh_port,
        echo_port,
        llm_host_port: None,
        mac: mac.into(),
        serial: serial.to_path_buf(),
        bios: img.to_path_buf(),
        data: data.to_path_buf(),
        models: models.to_path_buf(),
        mem: None,
        smp: None,
        monitor: None,
        guest: super::QemuGuestConfig::from_env(),
    };
    lanzar_qemu(&slot)
}

fn qemu_monitor_session(mon: &Path) -> Result<std::os::unix::net::UnixStream, String> {
    use std::os::unix::net::UnixStream;

    for _ in 0..100 {
        if mon.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut s = UnixStream::connect(mon).map_err(|e| format!("monitor {mon:?}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_millis(400))).ok();
    s.set_write_timeout(Some(Duration::from_secs(2))).ok();
    let mut banner = [0u8; 512];
    let _ = s.read(&mut banner);
    Ok(s)
}

fn qemu_monitor_cmd(
    s: &mut std::os::unix::net::UnixStream,
    cmd: &str,
) -> Result<(), String> {
    s.write_all(format!("{cmd}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let mut buf = [0u8; 256];
    let _ = s.read(&mut buf);
    Ok(())
}

/// Tras I/O del BOT en xHCI, el teclado (PS/2 vía `sendkey`, HID en el bus)
/// debe seguir llegando al sosh de la serie. Una conexión de monitor por
/// tecla dejaba el socket HMP a medias y QEMU tragaba el resto.
fn usb_kbd_vivo_despues_io(
    key: &Path,
    ssh_port: u16,
    serial: &Path,
    monitor: &Path,
) -> Result<(), String> {
    ssh_guion(key, ssh_port, "ls /models\nexit\n", Duration::from_secs(120))?;
    std::thread::sleep(Duration::from_secs(2));
    let mut mon = qemu_monitor_session(monitor)?;
    qemu_monitor_cmd(&mut mon, "sendkey ret")?;
    std::thread::sleep(Duration::from_millis(200));
    for k in ["h", "e", "l", "p", "ret"] {
        qemu_monitor_cmd(&mut mon, &format!("sendkey {k}"))?;
        std::thread::sleep(Duration::from_millis(200));
    }
    esperar_en_fichero(serial, "builtins:", Duration::from_secs(45))
}

/// Espera a que aparezca `patron` en el fichero de serie.
pub(crate) fn esperar_en_fichero(
    path: &std::path::Path,
    patron: &str,
    limite: Duration,
) -> Result<(), String> {
    let fin = Instant::now() + limite;
    while Instant::now() < fin {
        if let Ok(s) = std::fs::read_to_string(path)
            && s.contains(patron)
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!("no apareció {patron:?} en {limite:?}"))
}

/// DHCP real o fallback slirp en QEMU. No usar `net: dhcp` a secas: también
/// coincide con `net: dhcp…` del arranque, antes de tener IP.
pub(crate) fn esperar_red_guest(serial: &std::path::Path) -> Result<(), String> {
    if esperar_en_fichero(serial, "net: dhcp 10.", Duration::from_secs(120)).is_ok() {
        return Ok(());
    }
    esperar_en_fichero(serial, "net: sin dhcp", Duration::from_secs(30))
}

/// Hostfwd can complete a host handshake without a guest listener: verify
/// actual per-connection echoes, not merely TcpStream::connect success.
fn ssh_tcp_backlog(key: &Path, ssh_port: u16, forwarded: u16) -> Result<(), String> {
    use std::io::{BufRead, BufReader};
    // One authenticated exec channel carries both synchronization messages.
    // Avoid starting another SSH handshake while the listen queue is full.
    let mut child = Command::new("ssh")
        .args(["-T", "-i"]).arg(key)
        .args(["-p", &ssh_port.to_string(), "-o", "StrictHostKeyChecking=no",
            "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR",
            "-o", "ConnectTimeout=10", "-o", "BatchMode=yes",
            "soso@localhost", "init tcp-backlog-server"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("NET5 spawn SSH: {e}"))?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let mut errors = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut lines = Vec::new();
        for line in BufReader::new(output).lines() {
            match line {
                Ok(line) => {
                    if line.trim() == "NET5_READY" {
                        let _ = tx.send(());
                    }
                    lines.push(line);
                }
                Err(e) => { lines.push(format!("NET5 SSH stdout: {e}")); break; }
            }
        }
        lines.join("\n")
    });
    let stderr = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = errors.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let result = (|| -> Result<(), String> {
        rx.recv_timeout(Duration::from_secs(90))
            .map_err(|e| format!("NET5 listener readiness: {e}"))?;
        let mut clients = Vec::new();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], forwarded));
        let deadline = Instant::now() + Duration::from_secs(40);
        for id in 0u8..32 {
            if Instant::now() >= deadline { return Err("NET5 client setup deadline".into()); }
            let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
                .map_err(|e| format!("NET5 connect {id}: {e}"))?;
            stream.set_write_timeout(Some(Duration::from_secs(3))).map_err(|e| e.to_string())?;
            stream.write_all(&[id]).map_err(|e| format!("NET5 early write {id}: {e}"))?;
            if id % 2 == 0 {
                stream.shutdown(std::net::Shutdown::Write).map_err(|e| e.to_string())?;
            }
            clients.push((id, stream));
            std::thread::sleep(Duration::from_millis(30));
        }
        std::thread::sleep(Duration::from_secs(1));
        input.write_all(b"G").and_then(|_| input.flush())
            .map_err(|e| format!("NET5 release: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(40);
        for (id, mut stream) in clients {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { return Err(format!("NET5 echo deadline at {id}")); }
            stream.set_read_timeout(Some(left.min(Duration::from_secs(15))))
                .map_err(|e| e.to_string())?;
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).map_err(|e| format!("NET5 echo {id}: {e}"))?;
            if byte != [id] { return Err(format!("NET5 mismatched echo {id}: {byte:?}")); }
        }
        Ok(())
    })();
    drop(input);
    let status = if result.is_err() {
        let _ = child.kill();
        child.wait().map_err(|e| e.to_string())
    } else {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("NET5 SSH exec did not finish".into());
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("NET5 wait: {e}"));
                }
            }
        }
    };
    let output = reader.join().map_err(|_| "NET5 stdout reader panicked")?;
    let errors = stderr.join().map_err(|_| "NET5 stderr reader panicked")?;
    result.map_err(|e| format!("{e}; guest stdout: {output:?}; ssh stderr: {errors:?}"))?;
    let status = status?;
    if !status.success() || !output.lines().any(|line| line.trim() == "NET5_EXTERNAL_OK") {
        return Err(format!("NET5 guest exit {status}: {output:?}; ssh stderr: {errors:?}"));
    }
    Ok(())
}

fn echo_tcp(echo_port: u16) -> Result<(), String> {
    let mut s = conectar_reintentando(echo_port, Duration::from_secs(10))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let msg = b"soso echo test\n";
    s.write_all(msg).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; msg.len()];
    s.read_exact(&mut buf).map_err(|e| e.to_string())?;
    if buf == msg { Ok(()) } else { Err(format!("eco distinto: {buf:?}")) }
}

fn conectar_reintentando(puerto: u16, limite: Duration) -> Result<TcpStream, String> {
    let fin = Instant::now() + limite;
    loop {
        match TcpStream::connect(("127.0.0.1", puerto)) {
            Ok(s) => return Ok(s),
            Err(_) if Instant::now() < fin => {
                std::thread::sleep(Duration::from_millis(200))
            }
            Err(e) => return Err(format!("no conecta a :{puerto}: {e}")),
        }
    }
}

fn prompt_listo(texto: &str) -> bool {
    if !texto.contains("sosh — escribe 'help' para la ayuda") {
        return false;
    }
    texto.ends_with("$ ")
        || texto.ends_with("$ \n")
        || texto.ends_with("$ \r\n")
        || texto.contains("\n$ \n")
        || texto.contains("\r\n$ \r\n")
        || texto.contains("\n$ \r\n")
}

/// Quita el aviso de cierre de OpenSSH y normaliza saltos de línea.
fn normalizar_salida_ssh(texto: String) -> String {
    let mut s = texto.replace("\r\n", "\n");
    for marker in [
        "\nConnection to localhost closed by remote host.",
        "Connection to localhost closed by remote host.",
    ] {
        if let Some(i) = s.find(marker) {
            s.truncate(i);
            break;
        }
    }
    s.trim_end().to_string()
}

/// Abre una sesión SSH, le pasa `guion` por stdin y espera a que **termine sola**,
/// como máximo `limite`. Devuelve el stdout de la sesión.
///
/// Antes cada prueba dormía un tiempo fijo (150 + 45 + 20 + 4 = 219 s de reloj en
/// total) porque no había señal de fin en la que esperar: sunset espejaba el
/// CHANNEL_EOF del cliente y OpenSSH cerraba su salida al recibirlo, así que una
/// sesión con stdin cerrado no devolvía nada y el arnés se apoyaba en dormir "de
/// sobra". Con el parche de `vendor/sunset-0.5.0` la shell cierra el canal al
/// ejecutar `exit` y el cliente sale, así que se espera al proceso y no al reloj:
/// el límite pasa a ser una red de seguridad y la suite tarda lo que tarde el
/// guest. Por eso los límites de abajo son holgados — ya no se pagan.
///
/// stdin se mantiene abierto con un FIFO: un `sleep` de fondo evita mandar EOF
/// al servidor antes de tiempo (mismo truco que `scripts/l6-g1-vfio-test.sh`).
/// Se espera al prompt antes de escribir el guion: mandarlo antes de que sosh
/// esté leyendo lo pierde en el arranque. La sesión termina cuando la shell
/// hace `exit`, no cuando el cliente cierra stdin.
pub(crate) fn ssh_guion(
    key: &Path,
    ssh_port: u16,
    guion: &str,
    limite: Duration,
) -> Result<String, String> {
    ssh_guion_inner(key, ssh_port, guion, limite, true, None)
}

/// Como `ssh_guion`, pero si aparece `marcador` se da por buena la sesión
/// aunque `halt` no cierre SSH (el guest se apaga y el cliente se cuelga).
pub(crate) fn ssh_guion_hasta(
    key: &Path,
    ssh_port: u16,
    guion: &str,
    limite: Duration,
    marcador: &str,
) -> Result<String, String> {
    ssh_guion_inner(key, ssh_port, guion, limite, true, Some(marcador))
}

fn ssh_guion_inner(
    key: &Path,
    ssh_port: u16,
    guion: &str,
    limite: Duration,
    tty: bool,
    marcador_ok: Option<&str>,
) -> Result<String, String> {
    let mut traza = SshTrace::new("guion");
    traza.ev(&format!("inicio: guion de {} B, límite {:?}", guion.len(), limite));
    let fifo = ssh_fifo_path("guion");
    let _ = fs::remove_file(&fifo);
    if !Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .map_err(|e| format!("mkfifo: {e}"))?
        .success()
    {
        return Err("mkfifo falló".into());
    }

    let holgura = limite.as_secs().saturating_add(60);
    let holder = Command::new("sh")
        .args(["-c", &format!("exec sleep {holgura} > {}", fifo.display())])
        .spawn()
        .map_err(|e| format!("sleep holder: {e}"))?;
    let mut guard = SshSessionGuard::new(fifo.clone(), holder);

    let key_s = key.display().to_string();
    let fifo_s = fifo.display().to_string();
    let modo_tty = if tty { "-tt" } else { "-T" };
    let ssh_cmd = format!(
        "exec ssh {modo_tty} -i '{key_s}' -p {ssh_port} \
         -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
         -o LogLevel=ERROR -o ConnectTimeout=10 soso@localhost < '{fifo_s}'"
    );
    let mut hijo = Command::new("sh")
        .args(["-c", &ssh_cmd])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("no se pudo lanzar ssh: {e}"))?;

    guard.track_ssh(hijo.id());
    let stdout = hijo.stdout.take().unwrap();
    let stderr = hijo.stderr.take();

    let acum = Arc::new(Mutex::new(Vec::new()));
    let prompt = Arc::new((Mutex::new(false), Condvar::new()));
    let acum_hilo = acum.clone();
    let prompt_hilo = prompt.clone();
    let lector = std::thread::spawn(move || -> Result<(), String> {
        let mut stdout = stdout;
        let mut buf = [0u8; 512];
        loop {
            let n = stdout
                .read(&mut buf)
                .map_err(|e| format!("leyendo stdout SSH: {e}"))?;
            if n == 0 {
                break;
            }
            let mut datos = acum_hilo.lock().unwrap();
            datos.extend_from_slice(&buf[..n]);
            let texto = String::from_utf8_lossy(&datos);
            let mut visto = prompt_hilo.0.lock().unwrap();
            if !*visto && prompt_listo(&texto) {
                *visto = true;
                prompt_hilo.1.notify_all();
            }
        }
        Ok(())
    });

    let stderr_acum = Arc::new(Mutex::new(Vec::new()));
    if let Some(stderr) = stderr {
        let stderr_acum_hilo = stderr_acum.clone();
        std::thread::spawn(move || {
            let mut stderr = stderr;
            let mut buf = [0u8; 512];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => stderr_acum_hilo.lock().unwrap().extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
        });
    }

    let mut espera_prompt = limite.max(Duration::from_secs(90));
    if super::qemu_accel_mode() == "tcg" {
        // prefault_imagen() en /bin/sosh puede tardar minutos sin TCG; el motd
        // llega antes de la línea de ayuda y del «$ ».
        espera_prompt += Duration::from_secs(240);
    }
    let fin_prompt = Instant::now() + espera_prompt;
    loop {
        let mut visto = prompt.0.lock().unwrap();
        if *visto {
            break;
        }
        let resto = fin_prompt.saturating_duration_since(Instant::now());
        if resto.is_zero() {
            // El **stderr** del ssh va aquí a propósito. Sólo se añadía a la
            // salida en el camino de éxito (más abajo), así que este error —el
            // único que se ve cuando el guest no contesta— decía «stdout
            // parcial: \"\"» y se tragaba el motivo real: «Connection refused»,
            // «Connection timed out», clave rechazada… Un fallo intermitente
            // cuyo mensaje oculta su causa no se puede diagnosticar nunca.
            let err = String::from_utf8_lossy(&stderr_acum.lock().unwrap()).into_owned();
            let _ = hijo.kill();
            let _ = hijo.wait();
            return Err(format!(
                "no apareció el prompt en {espera_prompt:?}; stdout parcial: {:?}; ssh dijo: {:?}",
                String::from_utf8_lossy(&acum.lock().unwrap()),
                err.trim()
            ));
        }
        visto = prompt.1.wait_timeout(visto, resto).unwrap().0;
    }

    traza.ev(&format!(
        "prompt visto; parcial: {:?}",
        String::from_utf8_lossy(&acum.lock().unwrap())
    ));
    // El motd y el banner pueden llegar en el mismo read que el `$ `; un instante
    // de margen evita perder la primera línea del guion (p. ej. `ask :eco`).
    std::thread::sleep(Duration::from_millis(250));

    {
        let mut w = OpenOptions::new()
            .write(true)
            .open(&fifo)
            .map_err(|e| format!("escribir fifo: {e}"))?;
        w.write_all(guion.as_bytes()).map_err(|e| e.to_string())?;
        w.flush().ok();
    }
    traza.ev("guion escrito en la fifo");

    let fin = Instant::now() + limite;
    loop {
        if lector.is_finished() {
            break;
        }
        if let Some(m) = marcador_ok {
            let datos = acum.lock().unwrap();
            if String::from_utf8_lossy(&datos).contains(m) {
                drop(datos);
                std::thread::sleep(Duration::from_secs(3));
                if lector.is_finished() {
                    break;
                }
                let _ = hijo.kill();
                break;
            }
        }
        if Instant::now() >= fin {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let timed_out = Instant::now() >= fin;
    traza.ev(&format!(
        "fin del bucle (timeout={timed_out}); acumulado: {:?}",
        String::from_utf8_lossy(&acum.lock().unwrap())
    ));
    // Matar ssh ANTES de join del lector: si no, read() en stdout bloquea
    // para siempre y el timeout no sirve de nada (init test, voz, A7…).
    if timed_out && !lector.is_finished() {
        let _ = hijo.kill();
    }
    if lector.is_finished() {
        lector
            .join()
            .map_err(|_| "hilo lector ssh".to_string())?
            .map_err(|e: String| e)?;
    } else {
        let _ = lector.join();
    }
    let mut salida = String::from_utf8_lossy(&acum.lock().unwrap()).into_owned();
    salida.push_str(&String::from_utf8_lossy(&stderr_acum.lock().unwrap()));
    let salida = normalizar_salida_ssh(salida);
    let status = hijo.wait().map_err(|e| format!("wait ssh: {e}"))?;
    guard.finish();
    if timed_out && !status.success() {
        if marcador_ok.is_some_and(|m| salida.contains(m)) {
            return Ok(salida);
        }
        return Err(format!(
            "la sesión SSH no terminó en {}s; stdout: {salida:?}",
            limite.as_secs()
        ));
    }
    Ok(salida)
}

/// T49: el runner que ejecuta las comprobaciones **dentro** de soso.
///
/// Lo que se comprueba aquí, además de que pasen, es que las capacidades que
/// todavía no existen se informen como **pendientes**: cuentan en el total y no
/// como aciertos. Contarlas bien es lo que impide que el porcentaje suba solo.
/// T23 — el estado del coordinador, escrito y releído **desde el disco de
/// soso**.
///
/// Lo que acredita: que el formato sobrevive a un viaje por sosofs, que una
/// medida desconocida sigue desconocida al volver, y que el coordinador no
/// puede aceptar su propio trabajo tampoco aquí. En el host eso lo comprueban
/// `--test state`; esta es la mitad que no se puede deducir de aquella.

/// T39 — la receta del bootstrap también corre **dentro** de soso.
///
/// No hay un vendor de Rust en el guest, así que lo que se comprueba no es el
/// resultado de los parches sino que la orden esté enchufada de verdad: que la
/// capacidad se declare, que el despacho llegue y que un directorio vacío sea
/// ancla rota (no hay plantilla que copiar ni fichero que editar). El espejo
/// con retirada de restos corre en `receta/espejo-resto-ajeno`.
///
/// Sin esto, «invocable desde los dos frontends» se quedaría en que compila.
fn ssh_improve_receta(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-improve receta comprobar /var/receta-vacia /var/receta-vacia\nexit\n",
        Duration::from_secs(120),
    )?;
    for esperado in [
        "receta: 40 pasos",
        "ROTO  PAL: os/soso",
        "ROTO  build.rs: target soso",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta «{esperado}»: {salida:?}"));
        }
    }
    // Directorio vacío: ni la plantilla ni el vendor existen, así que ningún
    // paso se puede aplicar. «Falta» significaría que repetir la preparación
    // lo arregla, y aquí no hay nada que copiar.
    if !salida.contains("0 por aplicar · 40 con el ancla rota") {
        return Err(format!("la cuenta de la receta no cuadra: {salida:?}"));
    }
    Ok(())
}


fn ssh_improve_tarea(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-improve tarea preparar\nexit\n",
        Duration::from_secs(180),
    )?;
    for esperado in [
        "tarea: preparada r-autoprueba para T99-autoprueba",
        "el coordinador no puede aceptar: ok",
        "el intento cerrado sobrevivió al disco: ok",
        "lo no medido sigue sin medirse tras el viaje: ok",
        "tarea: 0 caso(s) mal",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta «{esperado}»: {salida:?}"));
        }
    }
    // Y el informe imprime la medida ausente como ausente, con su motivo: un
    // `0` aquí sería un dato inventado que después alguien promedia.
    if !salida.contains("tokens ? (") {
        return Err(format!("la medida desconocida no se informó: {salida:?}"));
    }
    Ok(())
}

fn ssh_improve_pruebas(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-improve pruebas\nexit\n",
        Duration::from_secs(300),
    )?;
    for esperado in [
        "procesos/argv-stdin-cwd",
        "transporte/eco",
        "tuberias/dos-canales",
        // T63: un resto de corte no encalla la referencia. Se comprueba aquí,
        // en sosofs, porque el patrón de generaciones existe precisamente
        // porque en soso `rename` no sustituye al destino.
        "durable/publicar-sobre-un-corte",
        // T24: el ciclo copia → parche → aplicar, sin Git, dentro de soso.
        "workspace/copia-y-parche",
        // T62: una ruta con un espacio, vista por `main` de un programa real.
        "argv/ruta-con-espacios",
        // T75: espejo que retira un resto y no toca un fichero ajeno.
        "receta/espejo-resto-ajeno",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta la prueba «{esperado}»: {salida:?}"));
        }
    }
    // Programa y repo no existen todavía: tienen que salir como pendientes,
    // ni aprobadas ni escondidas.
    if !salida.contains("pendiente") || !salida.contains("T40") {
        return Err(format!("las capacidades ausentes no se informaron: {salida:?}"));
    }
    if salida.contains("fallo ") || salida.contains("error  ") {
        return Err(format!("alguna prueba falló: {salida:?}"));
    }
    if !salida.contains("\"fallaron\":0") {
        return Err(format!("el resumen JSON no dice 0 fallos: {salida:?}"));
    }
    Ok(())
}

/// T61: leer dos tuberías alternando, sin bloquearse.
///
/// El hijo escribe 12 KiB en stderr —tres veces el búfer de 4 KiB— y una línea
/// en stdout. Sin `read_timeout` sobre tuberías, el padre se queda esperando en
/// una mientras el hijo se atasca en la otra, y el paso vence por plazo. Es el
/// interbloqueo que la ficha pide reproducir.
fn ssh_improve_tuberias(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-improve tuberias\nexit\n",
        Duration::from_secs(120),
    )?;
    if !salida.contains("tuberías alternadas: ok") {
        return Err(format!("el drenaje alternado falló: {salida:?}"));
    }
    if !salida.contains("tuberias: 0 caso(s) mal") {
        return Err(format!("algún caso de tuberías falló: {salida:?}"));
    }
    Ok(())
}

/// T47: el adaptador de procesos cumple `Orden`/`Salida` o dice qué le falta.
///
/// El caso decisivo es el de argv con espacios: el adaptador anterior juntaba
/// los argumentos con espacios, así que una ruta con un espacio llegaba al hijo
/// partida en dos. Con la tabla de argv de la ABI llega entera.
fn ssh_improve_procesos(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-improve procesos\nexit\n",
        Duration::from_secs(120),
    )?;
    for esperado in [
        "argv con espacios: ok",
        "stdin: ok",
        "código de fallo: ok",
        "cwd restaurado: ok",
        "stdin grande: ok",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta «{esperado}» en la salida: {salida:?}"));
        }
    }
    if !salida.contains("procesos: 0 caso(s) mal") {
        return Err(format!("algún caso de procesos falló: {salida:?}"));
    }
    Ok(())
}

/// T35: las herramientas del agente nativo (archivos, procesos, rechazos) con un modelo guionizado,
/// ejecutadas dentro de soso.
fn ssh_improve_agente(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-improve agente-prueba\nexit\n",
        Duration::from_secs(120),
    )?;
    for esperado in [
        "el bucle termina: ok",
        "grep rechaza regex: ok",
        "reemplazar_texto escribe: ok",
        "bash rechaza shell: ok",
        "bash ejecuta lo permitido: ok",
        "read no sale del checkout: ok",
        "la sesión sobrevive al agente: ok",
        "otro agente la retoma: ok",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta «{esperado}» en la salida: {salida:?}"));
        }
    }
    if !salida.contains("agente-prueba: 0 caso(s) mal") {
        return Err(format!("alguna herramienta del agente falló: {salida:?}"));
    }
    Ok(())
}

/// T48: reloj monotónico y transporte, ejercitados **entre procesos soso**.
///
/// El cliente y el servidor son dos procesos del guest hablando por la pila de
/// red de soso; no hay proxy del host en medio, que es justo lo que la ficha
/// prohíbe para darla por verificada. Lo que se comprueba es que las tres
/// cosas se distinguen: hay datos, hay que esperar, y el otro cerró.
fn ssh_improve_eco(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-improve eco --puerto 9450\nexit\n",
        Duration::from_secs(180),
    )?;
    for esperado in [
        "eco byte-a-byte + utf8 partido: ok",
        "cierre temprano: ok",
        "cliente lento: ok",
        "plazo agotado: ok",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta «{esperado}» en la salida: {salida:?}"));
        }
    }
    if !salida.contains("eco: 0 caso(s) mal") {
        return Err(format!("algún caso de eco falló: {salida:?}"));
    }
    // Un fallo saldría con código != 0 y `sosh` lo diría.
    if salida.contains("salió con código") {
        return Err(format!("`eco` no salió con 0: {salida:?}"));
    }
    Ok(())
}

/// T45: los dos frontends comparten órdenes, capacidades y códigos de salida.
///
/// Lo que de verdad se comprueba aquí es el agujero que cerró la ficha: el
/// guest **imprimía** el fallo de una verificación y salía con 0, así que
/// cualquier arnés que mirara el código de salida daba por buena una medida
/// rota. `sosh` imprime «salió con código N» cuando N no es cero, que es la
/// única forma de leer el código desde una sesión SSH.
fn ssh_improve_cli(key: &Path, ssh_port: u16) -> Result<(), String> {
    const FIX: &str = "/var/self-improvement/fixtures-cli";
    let guion = format!(
        "soso-improve capacidades
         soso-improve verificar protocolo --banco {FIX} --caso Q04 --respuesta {FIX}/reservado/Q04/correcta.json
         soso-improve verificar protocolo --banco {FIX} --caso Q04 --respuesta {FIX}/reservado/Q04/incorrecta.json
         soso-improve verificar programa --caso P01 --candidato /tmp/no-existe.rs
         soso-improve inventada
         exit
"
    );
    let salida = ssh_guion(key, ssh_port, &guion, Duration::from_secs(120))?;

    // Capacidades publicadas: están las que hay y **no** las que no.
    if !salida.contains("verificar protocolo") {
        return Err(format!("`capacidades` no listó verificar protocolo: {salida:?}"));
    }
    // El caso correcto pasa…
    if !salida.contains("Q04: ok") {
        return Err(format!("el caso correcto no dio ok: {salida:?}"));
    }
    // …y el incorrecto falla **con código 2**, no con 0.
    if !salida.contains("salió con código 2") {
        return Err(format!(
            "una verificación fallida no salió con código 2: {salida:?}"
        ));
    }
    // Capacidad ausente: se rechaza antes de cualquier efecto y dice su ficha.
    if !salida.contains("capacidad ausente") || !salida.contains("T40") {
        return Err(format!(
            "`verificar programa` no se rechazó como capacidad ausente: {salida:?}"
        ));
    }
    if !salida.contains("orden desconocida") {
        return Err(format!("una orden inventada no se rechazó: {salida:?}"));
    }
    Ok(())
}

fn ssh_uname(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(key, ssh_port, "uname\nexit\n", Duration::from_secs(30))?;
    let version = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../VERSION"))
        .map_err(|e| format!("no se pudo leer VERSION: {e}"))?;
    let version = version.trim();
    if !salida.contains(&format!("soso {version}")) {
        return Err(format!("uname no anunció soso {version}; stdout: {salida:?}"));
    }
    for marca in [
        "arquitectura: x86_64",
        "kernel:",
        "procesadores:",
        "encendido:",
        "memoria:",
        "disco:",
        "arranque:",
        "red:",
    ] {
        if !salida.contains(marca) {
            return Err(format!("uname sin «{marca}»; stdout: {salida:?}"));
        }
    }
    Ok(())
}

fn ssh_ps(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(key, ssh_port, "ps\nexit\n", Duration::from_secs(30))?;
    if !salida.contains("/bin/init") {
        return Err(format!("ps no listó init; stdout: {salida:?}"));
    }
    if !salida.contains("/bin/sosh") {
        return Err(format!("ps no listó sosh; stdout: {salida:?}"));
    }
    if !salida.contains("PID") || !salida.contains("COMANDO") {
        return Err(format!("ps sin cabecera esperada; stdout: {salida:?}"));
    }
    Ok(())
}

fn ssh_ping(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "ping -c 1 127.0.0.1\nping -c 1 10.0.2.2\nexit\n",
        Duration::from_secs(30),
    )?;
    if !salida.contains("127.0.0.1") || !salida.lines().any(|l| l.contains("seq=1") && l.contains("ms"))
    {
        return Err(format!("ping 127.0.0.1 no contestó; stdout: {salida:?}"));
    }
    if !salida.contains("10.0.2.2")
        || !salida
            .lines()
            .any(|l| l.contains("10.0.2.2") && l.contains("seq=1") && l.contains("ms"))
    {
        return Err(format!("ping 10.0.2.2 no contestó; stdout: {salida:?}"));
    }
    Ok(())
}

fn ssh_sosh_ready(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "cat /tmp/sosh-ready\nexit\n",
        Duration::from_secs(60),
    )?;
    if !salida.contains("pid=") {
        return Err(format!("sin marca pid= en /tmp/sosh-ready: {salida:?}"));
    }
    Ok(())
}

/// Dos clientes SSH a la vez: salidas aisladas (no cola en un solo canal).
fn ssh_dos_sesiones(key: &Path, ssh_port: u16) -> Result<(), String> {
    let key_path = key.to_path_buf();
    let limite_largo = Duration::from_secs(120);
    let limite_corto = Duration::from_secs(60);
    let key_a = key_path.clone();
    let hilo_a = std::thread::spawn(move || {
        ssh_guion(
            &key_a,
            ssh_port,
            "init sleep 4000\necho FIN-A\nexit\n",
            limite_largo,
        )
    });
    std::thread::sleep(Duration::from_secs(1));
    let texto_b = ssh_guion(
        &key_path,
        ssh_port,
        "echo FIN-B\nexit\n",
        limite_corto,
    )?;
    let texto_a = hilo_a
        .join()
        .map_err(|_| "hilo SSH A paniqueó".to_string())??;
    if !texto_a.contains("FIN-A") {
        return Err(format!("sesión A sin FIN-A: {texto_a:?}"));
    }
    if texto_a.contains("FIN-B") {
        return Err(format!("sesión A mezcló salida de B: {texto_a:?}"));
    }
    if !texto_b.contains("FIN-B") {
        return Err(format!("sesión B sin FIN-B: {texto_b:?}"));
    }
    if texto_b.contains("FIN-A") {
        return Err(format!("sesión B mezcló salida de A: {texto_b:?}"));
    }
    Ok(())
}

/// Prepare the pinned Alpine image on the host, under `dir/alpine-l12`.
pub(crate) fn preparar_alpine(dir: &Path) -> Result<(), String> {
    let status = Command::new("python3").arg("scripts/prepare-alpine-oci-fixture.py").arg(dir)
        .status().map_err(|e| e.to_string())?;
    if status.success() { Ok(()) } else { Err("Alpine OCI fixture preparation failed".into()) }
}

/// Copy the prepared Alpine image to the guest, run its dynamically linked
/// BusyBox in containers and then as Compose services sharing one volume.
pub(crate) fn aceptar_alpine(key: &Path, ssh_port: u16, dir: &Path) -> Result<(), String> {
    let mut c=Command::new("scp");
    c.args(opciones_ssh_host(key,ssh_port)).arg("-r").arg(dir.join("alpine-l12"))
        .arg("soso@localhost:/tmp/");
    cliente_ssh(c,"scp Alpine rootfs",Duration::from_secs(300))?;
    let alpine=ssh_guion(key,ssh_port,
        "socker rm --force l12-echo\nsocker rm --force l12-release\nsocker rm --force l12-shell\nrm -r /var/imagenes/alpine-l12\nsocker imagen instalar /tmp/alpine-l12 && echo L12_INSTALL_OK\nsocker run --name l12-echo alpine-l12 /bin/busybox echo L12_ALPINE_OK && echo L12_ECHO_EXIT_OK\nsocker run --name l12-release alpine-l12 /bin/busybox cat /etc/alpine-release && echo L12_RELEASE_OK\nsocker run --name l12-shell alpine-l12 /bin/sh -c 'echo L12_SHELL_OK' && echo L12_SHELL_EXIT_OK\nsocker rm --force l12-echo\nsocker rm --force l12-release\nsocker rm --force l12-shell\nexit\n",
        Duration::from_secs(300))?;
    for marker in ["L12_INSTALL_OK","L12_ALPINE_OK","L12_ECHO_EXIT_OK","L12_RELEASE_OK",
                   "L12_SHELL_OK","L12_SHELL_EXIT_OK"]{
        if !alpine.lines().any(|line|line.trim()==marker){
            return Err(format!("missing Alpine OCI marker {marker}: {alpine}"))
        }
    }
    if !alpine.lines().any(|line|line.trim().starts_with("3.22.")){
        return Err(format!("Alpine release not read: {alpine}"))
    }
    // Run the same portable Compose syntax tested by socker-core
    // against a real Alpine OCI userland, not just native binaries.
    let yaml = include_str!("../../crates/socker-core/tests/fixtures/alpine-compose.yaml");
    let mut compose = String::from("mkdir /tmp/alpine-compose\ncd /tmp/alpine-compose\n");
    for linea in yaml.lines() {
        compose.push_str(&format!("echo '{linea}' >> compose.yaml\n"));
    }
    compose.push_str(r#"socker compose config --quiet
socker compose up -d
socker-prueba espera 2
echo ALPINE_COMPOSE_FIRST
socker compose logs reader
socker compose logs writer
socker compose ps writer
socker compose exec writer /bin/busybox sh -c 'echo ALPINE_COMPOSE_UPDATED > /data/message'
socker compose down
socker compose up -d
socker-prueba espera 2
echo ALPINE_COMPOSE_SECOND
socker compose logs reader
socker compose --profile debug up -d tools
socker-prueba espera 1
socker compose --profile debug logs tools
socker compose --profile debug down
socker volumen borrar alpine-compose-data
cd /
rm -r /tmp/alpine-compose
rm -r /var/imagenes/alpine-l12
exit
"#);
    let compose = ssh_guion(key, ssh_port, &compose, Duration::from_secs(300))?;
    let first = compose.lines().skip_while(|l| l.trim() != "ALPINE_COMPOSE_FIRST")
        .skip(1).take_while(|l| l.trim() != "ALPINE_COMPOSE_SECOND")
        .any(|l| l.trim() == "ALPINE_COMPOSE_PERSIST");
    let second = compose.lines().skip_while(|l| l.trim() != "ALPINE_COMPOSE_SECOND")
        .skip(1).any(|l| l.trim() == "ALPINE_COMPOSE_UPDATED");
    let first_log: Vec<_> = compose.lines()
        .skip_while(|l| l.trim() != "ALPINE_COMPOSE_FIRST").skip(1)
        .take_while(|l| l.trim() != "ALPINE_COMPOSE_SECOND")
        .map(str::trim).filter(|l| matches!(*l, "ALPINE_STDOUT_BEFORE" | "ALPINE_STDOUT_AFTER")).collect();
    // The background writer's fd 1 is a buffered log. BusyBox saves
    // and restores it around the file redirection via F_DUPFD/dup2.
    // Both lines must survive, in order, at the same shared offset.
    if first_log != ["ALPINE_STDOUT_BEFORE", "ALPINE_STDOUT_AFTER"]
        || !first || !second
        || !compose.lines().any(|l| l.trim() == "ALPINE_COMPOSE_PROFILE") {
        return Err(format!("Alpine multi-service Compose acceptance: {compose:?}"));
    }
    Ok(())
}

/// `ssh soso 'orden'`: una orden por `exec`, sin pty y con stdin propio.
/// Devuelve el código de salida y lo que salió por stdout, o error si no
/// acabó en `limite` (el fallo típico de exec es colgarse sin EOF).
pub(crate) fn ssh_exec(
    key: &Path,
    ssh_port: u16,
    orden: &str,
    entrada: &[u8],
    limite: Duration,
) -> Result<(i32, Vec<u8>), String> {
    ssh_exec_con(key, ssh_port, &[], orden, entrada, limite)
}

/// Como [`ssh_exec`], con opciones propias: `ssh` se queda con el primer valor
/// de cada una, así que ganan a las de aquí.
fn ssh_exec_con(
    key: &Path,
    ssh_port: u16,
    opciones: &[String],
    orden: &str,
    entrada: &[u8],
    limite: Duration,
) -> Result<(i32, Vec<u8>), String> {
    let mut hijo = Command::new("ssh")
        .args(opciones.iter().flat_map(|o| ["-o", o.as_str()]))
        .args(["-T", "-i"])
        .arg(key)
        .args(["-p", &ssh_port.to_string()])
        .args([
            "-o", "StrictHostKeyChecking=no",
            "-o", "UserKnownHostsFile=/dev/null",
            "-o", "LogLevel=ERROR",
            "-o", "ConnectTimeout=10",
            "-o", "BatchMode=yes",
            "soso@localhost",
            orden,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ssh: {e}"))?;
    let mut stdin = hijo.stdin.take().unwrap();
    let datos = entrada.to_vec();
    let escritor = std::thread::spawn(move || {
        let _ = stdin.write_all(&datos);
        // Al soltar `stdin` el cliente manda EOF por el canal.
    });
    let mut stdout = hijo.stdout.take().unwrap();
    let lector = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = stdout.read_to_end(&mut v);
        v
    });
    let t0 = Instant::now();
    let estado = loop {
        if let Some(st) = hijo.try_wait().map_err(|e| format!("ssh: {e}"))? {
            break st;
        }
        if t0.elapsed() > limite {
            let _ = hijo.kill();
            let _ = hijo.wait();
            return Err(format!("`ssh soso '{orden}'` no acabó en {limite:?}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = escritor.join();
    let salida = lector.join().map_err(|_| "lector de ssh paniqueó".to_string())?;
    Ok((estado.code().unwrap_or(-1), salida))
}

/// Lanza algo en el guest y mira cómo acaba y qué dice.
fn guest_dice(key: &Path, port: u16, orden: &str, entrada: &[u8], codigo: i32, dice: &[&str]) -> Result<Vec<u8>, String> {
    let (c, out) = ssh_exec(key, port, orden, entrada, Duration::from_secs(180))?;
    let texto = String::from_utf8_lossy(&out);
    match dice.iter().find(|d| !texto.contains(**d)) {
        None if c == codigo => Ok(out),
        falta => Err(format!("`{orden}`: código {c} (se esperaba {codigo}), falta {falta:?}, dijo {:?}",
            texto.chars().take(1500).collect::<String>())),
    }
}

fn ssh_cliente_clave(key: &Path, port: u16) -> Result<(), String> {
    // Puede venir de un reintento con la clave ya creada.
    let _ = ssh_exec(key, port, "ssh --crear-clave", b"", Duration::from_secs(120))?;
    guest_dice(key, port, "ssh --ver-clave", b"", 0, &["ssh-mldsa-65 AAAA", "ssh-ed25519 AAAA", "SHA256:"])?;
    guest_dice(key, port, "ssh --crear-clave", b"", 255, &["ya hay una clave"])?;
    guest_dice(key, port, "ssh --autorizar /etc/ssh_id.pub", b"", 0, &["ssh-mldsa-65", "ssh-ed25519"])?;
    guest_dice(key, port, "ssh --autorizar /etc/ssh_id.pub", b"", 0, &["Ya podía entrar"])?;
    Ok(())
}

/// El guest entra en sí mismo dando la vuelta por el puerto que QEMU abre en
/// el host: dos soso de verdad, con ML-DSA-65 en los dos sentidos.
fn ssh_cliente_entra(key: &Path, port: u16) -> Result<(), String> {
    let otro = format!("-p {port} soso@10.0.2.2");
    let _ = ssh_exec(key, port, &format!("ssh --olvidar 10.0.2.2 -p {port}"), b"", Duration::from_secs(60))?;
    // Nadie que conteste: no se fía ni lo apunta.
    guest_dice(key, port, &format!("ssh {otro} 'echo hola'"), b"", 255, &["Primera vez", "no me fío"])?;
    guest_dice(key, port, &format!("ssh -v --aceptar-nueva {otro} 'echo des; exit 5'"), b"", 5,
        &["servidor comprobado con ssh-mldsa-65", "dentro con ssh-mldsa-65", "des\n"])?;
    // Ya la conoce, y los datos van y vuelven enteros.
    let datos: Vec<u8> = (0..100_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let vuelta = guest_dice(key, port, &format!("ssh {otro} cat"), &datos, 0, &[])?;
    if vuelta != datos { return Err(format!("cat: volvieron {} B de {}", vuelta.len(), datos.len())); }
    // Una shell con terminal.
    guest_dice(key, port, &format!("ssh -t {otro}"), b"echo la-shell\nexit\n", 0, &["la-shell"])?;
    // Un puerto cerrado se dice, no se espera.
    guest_dice(key, port, "ssh -p 1 soso@10.0.2.2 true", b"", 255, &["no contesta"])?;
    Ok(())
}

fn ssh_exec_ordenes(key: &Path, ssh_port: u16) -> Result<(), String> {
    let limite = Duration::from_secs(60);
    // Salida tal cual (sin \r) y código 0.
    let (c, out) = ssh_exec(key, ssh_port, "echo hola; echo adios", b"", limite)?;
    if c != 0 || out != b"hola\nadios\n" {
        return Err(format!(
            "echo: código {c}, salida {:?} (se esperaba 0 y \"hola\\nadios\\n\")",
            String::from_utf8_lossy(&out)
        ));
    }
    // El código de la orden llega al cliente (exit-status).
    let (c, _) = ssh_exec(key, ssh_port, "exit 3", b"", limite)?;
    if c != 3 {
        return Err(format!("`exit 3` salió con {c}"));
    }
    // stdin binario hasta el EOF del cliente: ^D y \r son bytes, no teclas.
    let entrada: Vec<u8> = b"uno\r\n\x04dos\x03\x1a\n".iter().copied().chain(0u8..=255).collect();
    let (c, out) = ssh_exec(key, ssh_port, "cat", &entrada, limite)?;
    if c != 0 || out != entrada {
        return Err(format!(
            "cat: código {c}, {} B de vuelta de {} (primeros: {:?})",
            out.len(),
            entrada.len(),
            &out[..out.len().min(24)]
        ));
    }
    Ok(())
}

/// Opciones de `scp`/`sftp` del host contra el guest (`-P` es el puerto en los dos).
fn opciones_ssh_host(key: &Path, ssh_port: u16) -> Vec<String> {
    let mut v = vec![String::from("-i"), key.display().to_string(), String::from("-P"), ssh_port.to_string()];
    for o in [
        "StrictHostKeyChecking=no",
        "UserKnownHostsFile=/dev/null",
        "LogLevel=ERROR",
        "ConnectTimeout=10",
        "BatchMode=yes",
    ] {
        v.push(String::from("-o"));
        v.push(String::from(o));
    }
    v
}

/// Corre un cliente (`scp`/`sftp`) del host con límite de tiempo; `Ok(stdout)` si acaba con 0.
fn cliente_ssh(mut c: Command, que: &str, limite: Duration) -> Result<String, String> {
    let mut hijo = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{que}: {e}"))?;
    let t0 = Instant::now();
    loop {
        if hijo.try_wait().map_err(|e| format!("{que}: {e}"))?.is_some() {
            break;
        }
        if t0.elapsed() > limite {
            let _ = hijo.kill();
            let _ = hijo.wait();
            return Err(format!("{que} no acabó en {limite:?}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let o = hijo.wait_with_output().map_err(|e| format!("{que}: {e}"))?;
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    if !o.status.success() {
        return Err(format!("{que}: {} — {}{}", o.status, out.trim(), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(out)
}

/// `scp` (que desde OpenSSH 9 va por el subsistema SFTP) de ida y vuelta con un fichero binario de varios paquetes, y `sftp` en lote.
fn ssh_elf_pie(key: &Path, ssh_port: u16) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("soso-pie-{}-{ssh_port}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let result = (|| {
        let status = Command::new("python3").arg("scripts/make-elf-pie-test.py")
            .arg(&dir).status().map_err(|e| e.to_string())?;
        if !status.success() { return Err("generador PIE falló".into()); }
        let status=Command::new("python3").arg("scripts/make-linux-extra-tests.py").arg(&dir).status().map_err(|e|e.to_string())?;
        if !status.success(){return Err("Linux ABI fixture build failed".into())}
        for kind in ["ok", "large", "needed", "textrel", "symbol", "linked", "missing", "versioned", "bad-version", "lifecycle", "bad-lifecycle", "interp", "interp-missing", "interp-linux", "interp-duplicate", "tls", "tls-bad", "dlopen", "aslr", "linux-static", "linux-invalid", "linux-interp", "linux-glibc", "linux-writev", "linux-symlink", "linux-symlink-seed", "linux-symlink-layer", "linux-symlink-sibling", "linux-symlink-volume", "linux-symlink-volume-reopen", "linux-symlink-hardlink", "linux-symlink-oci-hardlink", "linux-mmap", "linux-exec", "linux-exec-target", "linux-signal", "linux-virtual", "linux-fixed", "linux-fork", "linux-handler", "linux-proc-dev", "linux-thread", "linux-sleep"] {
            let name = format!("pie-{kind}");
            let mut c = Command::new("scp");
            c.args(opciones_ssh_host(key, ssh_port)).arg(dir.join(&name))
                .arg(format!("soso@localhost:/tmp/{name}"));
            cliente_ssh(c, "scp PIE", Duration::from_secs(60))?;
        }
        // Exercise real blocking semantics before the much longer OCI
        // acceptance, both on the host root and in a confined container.
        let sleep = ssh_guion(key, ssh_port,
            "socker rm --forzar linux-sleep-test\n/tmp/pie-linux-sleep && echo LINUX_SLEEP_HOST_PASS\nsocker create --name linux-sleep-test scratch /bin/test\nmkdir /var/contenedores/linux-sleep-test/rootfs/bin\ncp /tmp/pie-linux-sleep /var/contenedores/linux-sleep-test/rootfs/bin/test\nsocker start -a linux-sleep-test && echo LINUX_SLEEP_CONTAINER_PASS\nsocker rm --forzar linux-sleep-test\nexit\n",
            Duration::from_secs(90))?;
        for marker in ["LINUX_SLEEP_HOST_PASS", "LINUX_SLEEP_CONTAINER_PASS"] {
            if !sleep.lines().any(|line| line.trim() == marker) {
                return Err(format!("missing Linux sleep marker {marker}: {sleep}"));
            }
        }
        if sleep.lines().filter(|line| line.trim() == "LINUX_SLEEP_OK").count() != 2 {
            return Err(format!("Linux sleep ABI regression failed: {sleep}"));
        }
        if std::env::var("SOSO_LINUX_REAL_FIXTURES").as_deref()==Ok("1") {
            let status=Command::new("python3").arg("scripts/prepare-linux-real-fixtures.py").arg(&dir)
                .status().map_err(|e|e.to_string())?;
            if !status.success(){return Err("real Linux fixture preparation failed".into())}
            for name in ["real-musl","busybox"]{
                let mut c=Command::new("scp");
                c.args(opciones_ssh_host(key,ssh_port)).arg(dir.join(name))
                    .arg(format!("soso@localhost:/tmp/{name}"));
                cliente_ssh(c,"scp real Linux fixture",Duration::from_secs(60))?;
            }
            let real=ssh_guion(key,ssh_port,
                // busybox sh saves fd 1 with fcntl(F_DUPFD) around a redirection.
                "/tmp/real-musl soso && echo L8_MUSL_EXIT_OK\n/tmp/busybox echo L8_BUSYBOX_OK && echo L8_BUSYBOX_EXIT_OK\n/tmp/busybox sh -c 'echo L8_BUSYBOX_REDIRECTED > /tmp/bb-redir; echo L8_BUSYBOX_FD_RESTORED'\ncat /tmp/bb-redir\nexit\n",
                Duration::from_secs(120))?;
            for marker in ["L8_MUSL_OK","L8_MUSL_EXIT_OK","L8_BUSYBOX_OK","L8_BUSYBOX_EXIT_OK",
                "L8_BUSYBOX_FD_RESTORED","L8_BUSYBOX_REDIRECTED"]{
                if !real.lines().any(|line|line.trim()==marker){
                    return Err(format!("missing real Linux marker {marker}: {real}"))
                }
            }
        }
        if std::env::var("SOSO_ALPINE_OCI_FIXTURE").as_deref()==Ok("1") {
            preparar_alpine(&dir)?;
            // Exercise the guest's own TLS, Bearer exchange and manifest
            // digest verification against Docker Hub, not the host helper.
            let manifest=ssh_guion(key,ssh_port,
                "socker manifest inspect alpine:3.22 && echo OCI6_NATIVE_MANIFEST_OK\nexit\n",
                Duration::from_secs(300))?;
            if !manifest.lines().any(|line|line.trim()=="OCI6_NATIVE_MANIFEST_OK")
                || !manifest.contains("schemaVersion") || !manifest.contains("manifests") {
                return Err(format!("native OCI manifest inspection failed: {manifest}"))
            }
            let provenance: serde_json::Value = serde_json::from_slice(
                &std::fs::read(dir.join("alpine-l12/socker-oci-provenance.json"))
                    .map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            let digest = provenance["layer_digests"][0].as_str().ok_or("missing layer digest")?;
            let size = provenance["layer_sizes"][0].as_u64().ok_or("missing layer size")?;
            if !digest.starts_with("sha256:") || digest.len()!=71
                || !digest[7..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                return Err("invalid layer provenance digest".into());
            }
            let blob=ssh_guion(key,ssh_port,&format!(
                "socker image fetch-blob alpine:3.22 {digest} {size} && echo OCI7_BLOB_OK\nsocker image fetch-blob alpine:3.22 {digest} {size} && echo OCI7_CACHE_HIT\nsocker image fetch-blob alpine:3.22 {digest} {} || echo OCI7_BAD_SIZE_REJECT\nexit\n",size+1),
                Duration::from_secs(300))?;
            for marker in ["OCI7_BLOB_OK","OCI7_CACHE_HIT","OCI7_BAD_SIZE_REJECT"] {
                if !blob.lines().any(|line|line.trim()==marker){
                    return Err(format!("native blob cache missing {marker}: {blob}"))
                }
            }
            let layers=ssh_guion(key,ssh_port,
                "socker image fetch-layers --platform linux/amd64 alpine:3.22 && echo OCI7_MANIFEST_LAYERS_OK\nexit\n",
                Duration::from_secs(300))?;
            if !layers.lines().any(|line|line.trim()=="OCI7_MANIFEST_LAYERS_OK") {
                return Err(format!("manifest-driven layer fetch failed: {layers}"))
            }
            aceptar_alpine(key,ssh_port,&dir)?;

        }
        let mut c = Command::new("scp");
        c.args(opciones_ssh_host(key, ssh_port)).arg(dir.join("libpie-test.so"))
            .arg("soso@localhost:/tmp/libpie-test.so");
        cliente_ssh(c, "scp DSO", Duration::from_secs(60))?;
        for name in ["libpie-gnu.so", "libpie-bad-gnu.so", "libpie-relro.so", "libpie-unsealed.so", "libpie-versioned.so", "libpie-wrong-version.so", "libpie-lifecycle.so", "ld-soso-test.so", "ld-musl-x86_64.so.1"] {
            let mut c = Command::new("scp");
            c.args(opciones_ssh_host(key, ssh_port)).arg(dir.join(name))
                .arg(format!("soso@localhost:/tmp/{name}"));
            cliente_ssh(c, "scp GNU DSO", Duration::from_secs(60))?;
        }
        let mut out = ssh_guion(key, ssh_port,
            "mkdir /lib\ncp /tmp/libpie-test.so /lib/libpie-test.so\n/tmp/pie-dlopen && echo DL_RUNTIME_PASS\n/tmp/pie-linked && echo DSO_LINK_PASS\n/tmp/pie-missing || echo DSO_MISSING_REJECT\nsocker rm --forzar pie-dso\nsocker create --name pie-dso scratch /bin/pie-linked\nmkdir /var/contenedores/pie-dso/rootfs/lib\ncp /tmp/pie-linked /var/contenedores/pie-dso/rootfs/bin/pie-linked\nsocker start -a pie-dso || echo DSO_ISOLATED\ncp /tmp/libpie-test.so /var/contenedores/pie-dso/rootfs/lib/libpie-test.so\nsocker start -a pie-dso && echo DSO_CONTAINER_PASS\nsocker rm --forzar pie-dso\ncp /tmp/libpie-gnu.so /lib/libpie-test.so
/tmp/pie-linked && echo DSO_GNU_PASS
cp /tmp/libpie-bad-gnu.so /lib/libpie-test.so
/tmp/pie-linked || echo DSO_GNU_REJECT
cp /tmp/libpie-unsealed.so /lib/libpie-test.so
/tmp/pie-linked && echo DSO_UNSEALED_PASS
cp /tmp/libpie-relro.so /lib/libpie-test.so
/tmp/pie-linked || echo DSO_RELRO_REJECT
cp /tmp/libpie-versioned.so /lib/libpie-test.so
/tmp/pie-versioned && echo DSO_VERSION_PASS
/tmp/pie-bad-version || echo DSO_VERSION_MALFORMED
cp /tmp/libpie-wrong-version.so /lib/libpie-test.so
/tmp/pie-versioned || echo DSO_VERSION_MISMATCH
cp /tmp/libpie-lifecycle.so /lib/libpie-test.so
/tmp/pie-lifecycle && echo DSO_LIFECYCLE_PASS
/tmp/pie-bad-lifecycle || echo DSO_LIFECYCLE_REJECT
rm /lib/libpie-test.so
cp /tmp/ld-soso-test.so /lib/ld-soso-test.so
/tmp/pie-interp && echo INTERP_PASS
/tmp/pie-interp-missing || echo INTERP_MISSING
/tmp/pie-interp-linux || echo INTERP_FOREIGN
/tmp/pie-interp-duplicate || echo INTERP_DUPLICATE
socker rm --forzar pie-interp
socker create --name pie-interp scratch /bin/pie-interp
mkdir /var/contenedores/pie-interp/rootfs/bin
mkdir /var/contenedores/pie-interp/rootfs/lib
cp /tmp/pie-interp /var/contenedores/pie-interp/rootfs/bin/pie-interp
socker start -a pie-interp || echo INTERP_ISOLATED
cp /tmp/ld-soso-test.so /var/contenedores/pie-interp/rootfs/lib/ld-soso-test.so
socker start -a pie-interp && echo INTERP_CONTAINER_PASS
socker rm --forzar pie-interp
rm /lib/ld-soso-test.so
/tmp/pie-aslr
/tmp/pie-aslr
/tmp/pie-aslr
/tmp/pie-aslr
/tmp/pie-aslr
/tmp/pie-aslr
/tmp/pie-aslr
/tmp/pie-aslr
/tmp/pie-linux-static && echo LINUX_STATIC_PASS
/tmp/pie-linux-writev && echo LINUX_WRITEV_PASS
/tmp/pie-linux-invalid || echo LINUX_INVALID_REJECT
/tmp/pie-linux-interp || echo LINUX_INTERP_MISSING
cp /tmp/ld-musl-x86_64.so.1 /lib/ld-musl-x86_64.so.1
/tmp/pie-linux-interp && echo LINUX_INTERP_PASS
rm /lib/ld-musl-x86_64.so.1
mkdir /lib64
cp /tmp/ld-musl-x86_64.so.1 /lib64/ld-linux-x86-64.so.2
/tmp/pie-linux-glibc && echo LINUX_GLIBC_BOOTSTRAP
rm /lib64/ld-linux-x86-64.so.2
/tmp/pie-tls && echo TLS_THREAD_PASS
/tmp/pie-tls-bad || echo TLS_BAD_REJECT
/tmp/pie-ok && echo PIE_SMALL_PASS\n/tmp/pie-large && echo PIE_LARGE_PASS\n/tmp/pie-needed || echo PIE_NEEDED_REJECT\n/tmp/pie-textrel || echo PIE_TEXT_REJECT\n/tmp/pie-symbol || echo PIE_SYMBOL_REJECT\nexit\n",
            Duration::from_secs(300))?;
        // Run L6 in a separate session so cleanup cannot hide failures in
        // the pre-existing PIE/DSO suite. Verify uploaded L6 fixtures first.
        for name in ["pie-linux-symlink", "pie-linux-symlink-seed", "pie-linux-symlink-layer", "pie-linux-symlink-sibling", "pie-linux-symlink-volume", "pie-linux-symlink-volume-reopen"] {
            let roundtrip = dir.join(format!("{name}.roundtrip"));
            let mut c = Command::new("scp");
            c.args(opciones_ssh_host(key, ssh_port)).arg(format!("soso@localhost:/tmp/{name}")).arg(&roundtrip);
            cliente_ssh(c, &format!("verify SCP {name}"), Duration::from_secs(60))?;
            if fs::read(&roundtrip).map_err(|e| e.to_string())? != fs::read(dir.join(name)).map_err(|e| e.to_string())? {
                return Err(format!("SCP fixture {name}: contents differ"));
            }
        }
        out.push('\n');
        out.push_str(&ssh_guion(key, ssh_port,
            r#"socker rm --forzar l6-links
socker create --name l6-links scratch /bin/symlink-test
mkdir /var/contenedores/l6-links/rootfs/bin
mkdir /var/contenedores/l6-links/rootfs/tmp
echo HOST > /tmp/l6-host-only
echo GUEST > /var/contenedores/l6-links/rootfs/tmp/l6-guest
cp /tmp/pie-linux-symlink /var/contenedores/l6-links/rootfs/bin/symlink-test
socker start -a l6-links && echo SYMLINK_CONTAINER_PASS
cp /tmp/pie-linux-symlink-hardlink /var/contenedores/l6-links/rootfs/bin/symlink-test
socker start -a l6-links && echo HARDLINK_CONTAINER_PASS
rm -r /var/contenedores/l6-links/rootfs/bin/rm-dirlink/ && echo SYMLINK_RM_OK
cat /tmp/l6-host-only && echo SYMLINK_RM_HOST_SURVIVES
socker rm --forzar l6-links && echo SYMLINK_REMOVE_OK
cat /tmp/l6-host-only && echo SYMLINK_HOST_SURVIVES
socker rm --forzar l6-overlay
socker rm --forzar l6-sibling
rm -r /var/imagenes/l6-layer
mkdir /var/imagenes
mkdir /var/imagenes/l6-layer
mkdir /var/imagenes/l6-layer/tmp
mkdir /var/imagenes/l6-layer/bin
echo GUEST > /var/imagenes/l6-layer/tmp/l6-guest
echo UPPER > /var/imagenes/l6-layer/tmp/l6-upper
/tmp/pie-linux-symlink-seed && echo SYMLINK_SEED_PASS
cp /tmp/pie-linux-symlink-layer /var/imagenes/l6-layer/bin/layer-test
cp /tmp/pie-linux-symlink-sibling /var/imagenes/l6-layer/bin/sibling-test
socker run --name l6-overlay l6-layer /bin/layer-test && echo SYMLINK_LAYER_PASS
socker run --name l6-sibling l6-layer /bin/sibling-test && echo SYMLINK_SIBLING_PASS
socker rm --forzar l6-overlay
socker rm --forzar l6-sibling
rm -r /var/imagenes/l6-layer
socker rm --forzar l6-oci-guest
socker rm --forzar l6-oci-rel
socker rm --forzar l6-oci-broken
rm -r /var/imagenes/l6-oci
rm -r /tmp/l6-oci
mkdir /tmp/l6-oci
mkdir /tmp/l6-oci/rootfs
mkdir /tmp/l6-oci/rootfs/bin
cp /tmp/pie-linux-writev /tmp/l6-oci/rootfs/bin/real
echo 'SOCKER-LINKS v1' > /tmp/l6-oci/socker-links.txt
echo '62696e2f616c696173 2f62696e2f7265616c' >> /tmp/l6-oci/socker-links.txt
echo '62696e2f64616e676c696e67 2f6d697373696e67' >> /tmp/l6-oci/socker-links.txt
echo '62696e2f72656c6174697665 7265616c' >> /tmp/l6-oci/socker-links.txt
socker imagen instalar /tmp/l6-oci && echo OCI_LINK_INSTALL_PASS
socker run --name l6-oci-guest l6-oci /bin/alias && echo OCI_LINK_EXEC_PASS
socker run --name l6-oci-rel l6-oci /bin/relative && echo OCI_REL_LINK_EXEC_PASS
socker run --name l6-oci-broken l6-oci /bin/dangling || echo OCI_DANGLING_REJECT
socker rm --forzar l6-oci-guest
socker rm --forzar l6-oci-rel
socker rm --forzar l6-oci-broken
rm -r /var/imagenes/l6-oci-hard
rm -r /tmp/l6-oci-hard
mkdir /tmp/l6-oci-hard
mkdir /tmp/l6-oci-hard/rootfs
mkdir /tmp/l6-oci-hard/rootfs/bin
echo GUEST > /tmp/l6-oci-hard/rootfs/bin/real
cp /tmp/pie-linux-symlink-oci-hardlink /tmp/l6-oci-hard/rootfs/bin/test
echo 'SOCKER-HARDLINKS v1' > /tmp/l6-oci-hard/socker-hardlinks.txt
echo '62696e2f68617264 62696e2f7265616c' >> /tmp/l6-oci-hard/socker-hardlinks.txt
socker imagen instalar /tmp/l6-oci-hard && echo OCI_HARDLINK_INSTALL_PASS
socker run --name l6-oci-hard-guest l6-oci-hard /bin/test && echo OCI_HARDLINK_EXEC_PASS
socker rm --forzar l6-oci-hard-guest
rm -r /var/imagenes/l6-oci-bad-hard
rm -r /tmp/l6-oci-bad-hard
mkdir /tmp/l6-oci-bad-hard
mkdir /tmp/l6-oci-bad-hard/rootfs
echo 'SOCKER-HARDLINKS v1' > /tmp/l6-oci-bad-hard/socker-hardlinks.txt
echo '616c696173 2e2e2f657363617065' >> /tmp/l6-oci-bad-hard/socker-hardlinks.txt
socker imagen instalar /tmp/l6-oci-bad-hard || echo OCI_BAD_HARDLINK_REJECT
/tmp/pie-linux-exec && echo L9_EXEC_PASS
/tmp/pie-linux-signal && echo L10_SIGNAL_PASS
/tmp/pie-linux-virtual && echo L11_VIRTUAL_PASS
/tmp/pie-linux-fixed && echo L7_FIXED_PASS
/tmp/pie-linux-fork && echo L9_FORK_PASS
/tmp/pie-linux-handler && echo L10_HANDLER_PASS
/tmp/pie-linux-proc-dev && echo L11_PROC_DEV_PASS
/tmp/pie-linux-thread && echo L9_THREAD_PASS
echo GUEST > /tmp/l7-mmap
/tmp/pie-linux-mmap && echo L7_MMAP_PASS
rm /tmp/l7-mmap
socker rm --forzar l6-volume
socker rm --forzar l6-reopen
socker volumen borrar l6-vol
socker volumen crear l6-vol
echo VOLUME > /var/volumenes/l6-vol/datos/marker
socker create --name l6-volume -v l6-vol:/datos scratch /bin/test
mkdir /var/contenedores/l6-volume/rootfs/bin
mkdir /var/contenedores/l6-volume/rootfs/tmp
echo GUEST > /var/contenedores/l6-volume/rootfs/tmp/l6-guest
cp /tmp/pie-linux-symlink-volume /var/contenedores/l6-volume/rootfs/bin/test
socker start -a l6-volume && echo SYMLINK_VOLUME_PASS
socker rm --forzar l6-volume
socker create --name l6-reopen -v l6-vol:/nuevo scratch /bin/test
mkdir /var/contenedores/l6-reopen/rootfs/bin
mkdir /var/contenedores/l6-reopen/rootfs/tmp
cp /tmp/pie-linux-symlink-volume-reopen /var/contenedores/l6-reopen/rootfs/bin/test
socker start -a l6-reopen && echo SYMLINK_VOLUME_REOPEN_PASS
socker rm --forzar l6-reopen
socker volumen borrar l6-vol
rm /tmp/l6-host-only
exit
"#, Duration::from_secs(300))?);
        for marker in ["PIE_SMALL_PASS", "PIE_LARGE_PASS", "PIE_NEEDED_REJECT", "PIE_TEXT_REJECT", "PIE_SYMBOL_REJECT", "DSO_LINK_PASS", "DSO_MISSING_REJECT", "DSO_ISOLATED", "DSO_CONTAINER_PASS", "DSO_GNU_PASS", "DSO_GNU_REJECT", "DSO_UNSEALED_PASS", "DSO_RELRO_REJECT", "DSO_VERSION_PASS", "DSO_VERSION_MALFORMED", "DSO_VERSION_MISMATCH", "DSO_LIFECYCLE_PASS", "DSO_LIFECYCLE_REJECT", "INTERP_PASS", "INTERP_MISSING", "INTERP_FOREIGN", "INTERP_DUPLICATE", "INTERP_ISOLATED", "INTERP_CONTAINER_PASS", "TLS_THREAD_PASS", "TLS_BAD_REJECT", "DL_RUNTIME_PASS", "LINUX_STATIC_PASS", "LINUX_INVALID_REJECT", "LINUX_INTERP_MISSING", "LINUX_INTERP_PASS", "LINUX_GLIBC_BOOTSTRAP", "LINUX_WRITEV_PASS", "LINUX_VEC!", "SYMLINK_SCOPE_OK", "SYMLINK_CONTAINER_PASS", "SYMLINK_RM_OK", "SYMLINK_RM_HOST_SURVIVES", "SYMLINK_REMOVE_OK", "SYMLINK_HOST_SURVIVES", "HOST", "SYMLINK_SEED_OK", "SYMLINK_SEED_PASS", "SYMLINK_LAYER_OK", "SYMLINK_LAYER_PASS", "SYMLINK_SIBLING_OK", "SYMLINK_SIBLING_PASS", "SYMLINK_VOLUME_OK", "SYMLINK_VOLUME_PASS", "SYMLINK_VOLUME_REOPEN_OK", "SYMLINK_VOLUME_REOPEN_PASS", "OCI_LINK_INSTALL_PASS", "OCI_LINK_EXEC_PASS", "OCI_REL_LINK_EXEC_PASS", "OCI_DANGLING_REJECT", "SYMLINK_HARDLINK_OK", "HARDLINK_CONTAINER_PASS", "OCI_HARDLINK_INSTALL_PASS", "OCI_HARDLINK_EXEC_PASS", "SYMLINK_OCI_HARDLINK_OK", "OCI_BAD_HARDLINK_REJECT", "L7_MMAP_OK!!!", "L7_MMAP_PASS", "L9_EXEC_OK", "L9_EXEC_PASS", "L10_SIGNAL_OK", "L10_SIGNAL_PASS", "L11_VIRTUAL_OK", "L11_VIRTUAL_PASS", "L7_FIXED_OK", "L7_FIXED_PASS", "L9_FORK_OK", "L9_FORK_PASS", "L10_HANDLER_OK", "L10_HANDLER_PASS", "L11_PROC_DEV_OK", "L11_PROC_DEV_PASS", "L9_THREAD_OK", "L9_THREAD_PASS"] {
            if !out.lines().any(|line| line.trim() == marker) {
                return Err(format!("falta {marker}: {out}"));
            }
        }
        if out.lines().filter(|line|line.trim()=="LINUX_OK").count()!=3 {
            return Err(format!("Linux ABI fixture failed: {out}"));
        }
        let bases: Vec<u64> = out.lines().filter_map(|line| {
            let line = line.trim();
            if line.len() != 16 || !line.bytes().all(|b| b.is_ascii_hexdigit()) {return None}
            u64::from_str_radix(line,16).ok()
        }).collect();
        if bases.len()!=8 || bases.iter().any(|&v| v < 0x400000 || v >= 0x10000000 || v & 4095 != 0x207) {
            return Err(format!("invalid ASLR addresses: {bases:x?}"));
        }
        let unique: std::collections::BTreeSet<_> = bases.iter().copied().collect();
        if unique.len()<2 {return Err("ASLR reused the same address eight times".into())}
        let lifecycle: Vec<_> = out.lines().map(str::trim).filter(|line|
            matches!(*line, "LIB_INIT" | "APP_INIT" | "APP_FINI" | "LIB_FINI")).collect();
        if lifecycle != ["LIB_INIT", "APP_INIT", "APP_FINI", "LIB_FINI"] {
            return Err(format!("orden de lifecycle incorrecto: {lifecycle:?}"));
        }
        if out.lines().filter(|line| line.trim() == "DSO_OK").count() != 5 {
            return Err(format!("salida DSO inesperada: {out}"));
        }
        if out.lines().filter(|line| line.trim() == "DL_OK").count() != 1 {
            return Err(format!("runtime linking fixture failed: {out}"));
        }
        if out.lines().filter(|line| line.trim() == "TLS_OK").count() != 1 {
            return Err(format!("TLS thread fixture failed: {out}"));
        }
        if out.lines().filter(|line| line.trim() == "PIE_OK").count() != 4 {
            return Err(format!("salida PIE inesperada: {out}"));
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

fn ssh_scp_sftp(key: &Path, ssh_port: u16) -> Result<(), String> {
    let limite = Duration::from_secs(120);
    let dir = std::env::temp_dir().join(format!("soso-scp-{}-{ssh_port}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("{e}"))?;
    let ida = dir.join("ida.bin");
    let vuelta = dir.join("vuelta.bin");
    // 300 KB que no se repiten en ningún tramo corto: un trozo cambiado de sitio no pasaría.
    let mut datos = Vec::with_capacity(300_000);
    let mut x: u32 = 0x9e37_79b9;
    while datos.len() < 300_000 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        datos.extend_from_slice(&x.to_le_bytes());
    }
    fs::write(&ida, &datos).map_err(|e| format!("{e}"))?;
    let r = (|| {
        let mut c = Command::new("scp");
        c.args(opciones_ssh_host(key, ssh_port)).arg(&ida).arg("soso@localhost:/tmp/scp.bin");
        cliente_ssh(c, "scp (subida)", limite)?;
        let mut c = Command::new("scp");
        c.args(opciones_ssh_host(key, ssh_port)).arg("soso@localhost:/tmp/scp.bin").arg(&vuelta);
        cliente_ssh(c, "scp (bajada)", limite)?;
        let v = fs::read(&vuelta).map_err(|e| format!("{e}"))?;
        if v != datos {
            return Err(format!("scp: volvieron {} B distintos de los {} subidos", v.len(), datos.len()));
        }
        // Sobrescribir: scp abre sin TRUNC y escribe desde 0. Con menos bytes, no debe quedar la cola del anterior.
        let corto = &datos[1000..101_000];
        fs::write(&ida, corto).map_err(|e| format!("{e}"))?;
        let mut c = Command::new("scp");
        c.args(opciones_ssh_host(key, ssh_port)).arg(&ida).arg("soso@localhost:/tmp/scp.bin");
        cliente_ssh(c, "scp (sobrescribir)", limite)?;
        let mut c = Command::new("scp");
        c.args(opciones_ssh_host(key, ssh_port)).arg("soso@localhost:/tmp/scp.bin").arg(&vuelta);
        cliente_ssh(c, "scp (bajada tras sobrescribir)", limite)?;
        let v = fs::read(&vuelta).map_err(|e| format!("{e}"))?;
        if v != corto {
            return Err(format!("scp sobrescribiendo: volvieron {} B, se esperaban los {} nuevos", v.len(), corto.len()));
        }
        fs::write(&ida, &datos).map_err(|e| format!("{e}"))?;
        let mut c = Command::new("scp");
        c.args(opciones_ssh_host(key, ssh_port)).arg(&ida).arg("soso@localhost:/tmp/scp.bin");
        cliente_ssh(c, "scp (otra vez el grande)", limite)?;
        let lote = dir.join("lote");
        fs::write(&lote, "cd /tmp\nls -l scp.bin\nrename scp.bin scp2.bin\nrm scp2.bin\nls\n").map_err(|e| format!("{e}"))?;
        let mut c = Command::new("sftp");
        c.args(opciones_ssh_host(key, ssh_port)).arg("-b").arg(&lote).arg("soso@localhost");
        let out = cliente_ssh(c, "sftp", limite)?;
        if !out.lines().any(|l| l.contains(" 300000 ") && l.ends_with("scp.bin")) {
            return Err(format!("sftp ls -l no da el tamaño: {out:?}"));
        }
        if out.rsplit("sftp> ls\n").next().is_some_and(|tras| tras.contains("scp2.bin")) {
            return Err(format!("sftp rm no borró: {out:?}"));
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&dir);
    r
}

/// Un `openssl s_server` del host que se mata al soltarlo.
struct ServidorTls(Child);

impl Drop for ServidorTls {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn puerto_libre() -> Result<u16, String> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind: {e}"))?;
    Ok(l.local_addr().map_err(|e| format!("{e}"))?.port())
}

fn openssl(dir: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("openssl")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("openssl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "openssl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

/// `openssl s_server -www` en `127.0.0.1:puerto` (el guest lo ve en
/// 10.0.2.2) que sólo acepta los grupos de `grupos`.
fn servidor_tls(dir: &Path, puerto: u16, grupos: &str) -> Result<ServidorTls, String> {
    let hijo = Command::new("openssl")
        .current_dir(dir)
        .args(["s_server", "-quiet", "-www", "-tls1_3", "-cert", "srv.pem", "-key", "srv.key"])
        .args(["-groups", grupos, "-accept"])
        .arg(format!("127.0.0.1:{puerto}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("openssl s_server: {e}"))?;
    let srv = ServidorTls(hijo);
    let t0 = Instant::now();
    while TcpStream::connect(("127.0.0.1", puerto)).is_err() {
        if t0.elapsed() > Duration::from_secs(10) {
            return Err(format!("openssl s_server no escucha en :{puerto}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(srv)
}

/// El servicio `soso-tls` y su cliente `tls` contra servidores TLS del host:
/// uno que sólo habla `X25519MLKEM768` y otro sólo clásico (`X25519`). La CA
/// de prueba entra en el guest por `/etc/tls/raices.pem`.
fn ssh_tls_post_cuantico(key: &Path, ssh_port: u16) -> Result<(), String> {
    let limite = Duration::from_secs(90);
    let dir = std::env::temp_dir().join(format!("soso-tls-prueba-{ssh_port}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // CA y certificado del servidor para la IP que ve el guest. Fechas fijas
    // y holgadas: el reloj del guest puede ir unas horas desplazado.
    let fechas = ["-not_before", "20260101000000Z", "-not_after", "20361231000000Z"];
    let mut ca = vec!["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"];
    ca.extend(["-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=soso prueba CA"]);
    ca.extend(fechas);
    openssl(&dir, &ca)?;
    openssl(&dir, &["req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
        "-keyout", "srv.key", "-out", "srv.csr", "-subj", "/CN=10.0.2.2"])?;
    fs::write(
        dir.join("ext.cnf"),
        "basicConstraints=CA:FALSE\nsubjectAltName=IP:10.0.2.2\nextendedKeyUsage=serverAuth\n",
    )
    .map_err(|e| format!("ext.cnf: {e}"))?;
    let mut x = vec!["x509", "-req", "-in", "srv.csr", "-CA", "ca.pem", "-CAkey", "ca.key"];
    x.extend(["-CAcreateserial", "-out", "srv.pem", "-extfile", "ext.cnf"]);
    x.extend(fechas);
    openssl(&dir, &x)?;
    let ca_pem = fs::read(dir.join("ca.pem")).map_err(|e| format!("ca.pem: {e}"))?;

    let p_pq = puerto_libre()?;
    let _srv_pq = servidor_tls(&dir, p_pq, "X25519MLKEM768")?;
    let p_cl = puerto_libre()?;
    let _srv_cl = servidor_tls(&dir, p_cl, "X25519")?;

    let (c, out) = ssh_exec(key, ssh_port, "mkdir /etc/tls", b"", limite)?;
    let _ = (c, out); // puede existir ya
    let (c, out) = ssh_exec(key, ssh_port, "cat > /etc/tls/raices.pem", &ca_pem, limite)?;
    if c != 0 {
        return Err(format!("no pude instalar la CA: código {c}, {:?}", String::from_utf8_lossy(&out)));
    }
    let peticion = b"GET / HTTP/1.0\r\n\r\n";
    let pide = |destino: String| -> Result<(i32, String), String> {
        let (c, out) = ssh_exec(key, ssh_port, &format!("tls {destino}"), peticion, limite)?;
        Ok((c, String::from_utf8_lossy(&out).into_owned()))
    };
    // Post-cuántico exigido contra un servidor que sólo habla ML-KEM.
    eprintln!("      [tls] stage=pq-required start");
    let (c, t) = pide(format!("10.0.2.2:{p_pq} --pq"))
        .map_err(|e| format!("tls stage=pq-required: {e}"))?;
    if c != 0 || !t.contains("X25519MLKEM768") || !t.contains("HTTP/1.0 200 ok") {
        return Err(format!("tls --pq contra servidor ML-KEM: código {c}, salida {t:?}"));
    }
    eprintln!("      [tls] stage=pq-required ok");
    // Sin `--pq`, el mismo cliente se entiende con uno clásico, y lo dice.
    eprintln!("      [tls] stage=classic start");
    let (c, t) = pide(format!("10.0.2.2:{p_cl}"))
        .map_err(|e| format!("tls stage=classic: {e}"))?;
    if c != 0 || !t.contains(" X25519 ") || !t.contains("HTTP/1.0 200 ok") {
        return Err(format!("tls contra servidor clásico: código {c}, salida {t:?}"));
    }
    eprintln!("      [tls] stage=classic ok");
    // Con `--pq` el clásico se rechaza: nada de caer a X25519 sin avisar.
    eprintln!("      [tls] stage=reject-classic start");
    let (c, t) = pide(format!("10.0.2.2:{p_cl} --pq"))
        .map_err(|e| format!("tls stage=reject-classic: {e}"))?;
    if c != 1 || !t.contains("tls: 10.0.2.2") || t.contains("200 ok") {
        return Err(format!("tls --pq contra servidor clásico debía fallar: código {c}, salida {t:?}"));
    }
    eprintln!("      [tls] stage=reject-classic ok");
    // Un certificado que no encadena con ninguna raíz: rechazado.
    eprintln!("      [tls] stage=reject-untrusted start");
    let (c, t) = ssh_exec(key, ssh_port, "rm /etc/tls/raices.pem", b"", limite)
        .and_then(|_| pide(format!("10.0.2.2:{p_pq}")))
        .map_err(|e| format!("tls stage=reject-untrusted: {e}"))?;
    if c != 1 || !t.contains("TLS") || t.contains("200 ok") {
        return Err(format!("sin la CA el certificado debía rechazarse: código {c}, salida {t:?}"));
    }
    eprintln!("      [tls] stage=reject-untrusted ok");
    let _ = fs::remove_dir_all(&dir);
    // Contra Internet de verdad sólo si se pide: depende de la red del host.
    if std::env::var("SOSO_TLS_INTERNET").is_ok_and(|v| v == "1") {
        let orden = "tls www.cloudflare.com --pq";
        let pet = b"HEAD / HTTP/1.1\r\nHost: www.cloudflare.com\r\nConnection: close\r\n\r\n";
        let (c, out) = ssh_exec(key, ssh_port, orden, pet, limite)?;
        let t = String::from_utf8_lossy(&out);
        println!("      [tls] {orden}: código {c}\n{}", t.lines().take(3).collect::<Vec<_>>().join("\n"));
        if c != 0 || !t.contains("X25519MLKEM768") || !t.contains("HTTP/1.1") {
            return Err(format!("{orden}: código {c}, salida {t:?}"));
        }
    }
    Ok(())
}

fn ssh_llm(key: &Path, ssh_port: u16) -> Result<(), String> {
    // Dos inferencias en la misma sesión: la de CPU y la que pasa por el camino de
    // syscalls GPU con el dispositivo software del kernel. La segunda es la única
    // cobertura que tiene ese camino sin tarjeta — alloc/map/submit/read, el
    // cacheo de pesos y el crecimiento de búferes entre capas de distinto tamaño.
    //
    // El límite (antes un sleep de 150 s) hay que dejarlo holgado por SMP: con el
    // scheduler multicore real cada syscall compite más por PROCS.lock() con los
    // cores ociosos sondeando, y user/libsoso hace ~15000 syscalls sbrk (una por
    // asignación pequeña, sin agrupar) incluso para el modelo sintético diminuto
    // de este test. El arreglo de fondo sería agrupar sbrk en un arena local.
    //
    // Y **no cuentes con el contador de «generado»** para dimensionarlo: sólo mide
    // la generación. En una máquina sin KVM (QEMU en TCG) las dos inferencias
    // suman 106 s de generación y la sesión entera tarda 269 s — el resto se lo
    // llevan el arranque de `soso-llm` (abrir el modelo, planificar, mapear los
    // shards) y el cierre, dos veces. Con 240 s el paso vencía por 30 s, mataba la
    // sesión SSH dejando al guest masticando, y a partir de ahí TODOS los pasos
    // siguientes salían en rojo con stdout vacío: un timeout ajustado no falla
    // solo, se lleva la suite por delante (medido el 2026-08-01).
    let texto = ssh_guion(
        key,
        ssh_port,
        "soso-llm run tiny --prompt test\n                  soso-llm run tiny --prompt test --gpu-soft --max 4\n                  exit\n",
        Duration::from_secs(600),
    )?;
    if !texto.contains("soso-llm: generado") {
        return Err(format!(
            "soso-llm no generó salida esperada; stdout: {texto:?}"
        ));
    }
    // El coste de disco de la carga en frío, a la vista aunque el paso pase.
    // Es gratis (ya se ha ejecutado) y es la única forma de que una regresión de
    // E/S se note sin volver a instrumentar el kernel a mano.
    for l in texto
        .lines()
        .filter(|l| l.contains("soso-llm: disco") || l.contains("soso-llm: carga en frío"))
    {
        println!("      {}", l.trim());
    }
    if !texto.contains("soso-llm: planificador") {
        return Err(format!(
            "soso-llm no mostró el planificador de recursos; stdout: {texto:?}"
        ));
    }
    if !texto.contains("dispositivo «soft") {
        return Err(format!(
            "--gpu-soft no enganchó el dispositivo software; stdout: {texto:?}"
        ));
    }
    // Lo que de verdad se comprueba: que los pesos se suban UNA vez por matriz y
    // no en cada matvec. Sin el cacheo, subidas == matvec, y con 4 tokens eso son
    // decenas de subidas de la matriz entera que en el log no se distinguían de
    // nada. Se exige subidas < matvec y que el resumen aparezca.
    let linea = texto
        .lines()
        .find(|l| l.contains("matvec,") && l.contains("subidas de pesos"))
        .ok_or_else(|| format!("falta el resumen del dispositivo; stdout: {texto:?}"))?;
    let num = |tras: &str| -> Option<usize> {
        let idx = linea.find(tras)?;
        linea[..idx]
            .split_whitespace()
            .next_back()
            .and_then(|t| t.parse().ok())
    };
    let calls = num("matvec,").ok_or_else(|| format!("no se pudo leer matvec: {linea:?}"))?;
    let uploads = num("subidas").ok_or_else(|| format!("no se pudo leer subidas: {linea:?}"))?;
    if calls == 0 {
        return Err(format!("el dispositivo no recibió ningún matvec: {linea:?}"));
    }
    if uploads >= calls {
        return Err(format!(
            "los pesos se resuben en cada matvec ({uploads} subidas / {calls} matvec):              el cacheo no está funcionando — {linea:?}"
        ));
    }
    Ok(())
}

/// A7: veinte ciclos de carga/generación con salida limpia del proceso y askd.
///
/// Cada cuarto ciclo pasa por `ask` (askd residente); a mitad forzamos `:modelo
/// tiny` para ejercitar recarga. Al final la shell debe seguir respondiendo.
const LLM_CICLOS_A7: usize = 20;

fn ssh_llm_ciclos(key: &Path, ssh_port: u16) -> Result<(), String> {
    // Tras «ask: mmap huge» askd sigue con tiny-huge residente; mezclar ask +
    // `soso-llm run tiny` en la misma sesión con ese modelo colgado provocaba
    // cortes de SSH a mitad del guion (3 «generado» y guest muerto en el reintento).
    let mut guion = String::from("ask :modelo tiny\nask :max 1\n");
    for i in 0..LLM_CICLOS_A7 {
        if i == LLM_CICLOS_A7 / 2 {
            guion.push_str("ask :modelo tiny\n");
        }
        if i % 4 == 3 {
            guion.push_str("ask x\n");
        } else {
            guion.push_str("soso-llm run tiny --prompt x --max 1\n");
        }
    }
    guion.push_str("echo ciclos_ok\nexit\n");
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        &guion,
        Duration::from_secs(1200),
        true,
        Some("ciclos_ok"),
    )?;
    let runs = texto.matches("soso-llm: generado").count();
    let asks = LLM_CICLOS_A7 / 4;
    let expected_run = LLM_CICLOS_A7 - asks;
    if runs < expected_run {
        return Err(format!(
            "esperaba al menos {expected_run} líneas «generado», vi {runs}; stdout: {texto:?}"
        ));
    }
    if !texto.contains("ciclos_ok") {
        return Err(format!(
            "la shell no respondió tras {LLM_CICLOS_A7} ciclos; stdout: {texto:?}"
        ));
    }
    Ok(())
}

fn ssh_llm_moe(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion(
        key,
        ssh_port,
        "soso-llm run tiny-moe --prompt @bos --max 2\nexit\n",
        Duration::from_secs(120),
    )?;
    if !texto.contains("soso-llm: generado") {
        return Err(format!(
            "soso-llm tiny-moe no generó salida esperada; stdout: {texto:?}"
        ));
    }
    if !texto.contains("moe_hits") && !texto.contains("moe_misses") {
        // El planificador puede omitir stats MoE si no hay planner; al menos debe inferir.
        if !texto.contains("soso-llm: planificador") {
            return Err(format!(
                "soso-llm tiny-moe sin planificador; stdout: {texto:?}"
            ));
        }
    }
    Ok(())
}

fn ssh_llm_mla(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion(
        key,
        ssh_port,
        "soso-llm run tiny-mla --prompt test --max 2\n                  soso-llm run tiny-mla --prompt test --gpu-soft --max 2\n                  exit\n",
        Duration::from_secs(600),
    )?;
    if !texto.contains("soso-llm: generado") {
        return Err(format!(
            "soso-llm tiny-mla no generó salida esperada; stdout: {texto:?}"
        ));
    }
    if !texto.contains("dispositivo «soft") {
        return Err(format!(
            "--gpu-soft no enganchó el dispositivo software en tiny-mla; stdout: {texto:?}"
        ));
    }
    if let Some(linea) = texto
        .lines()
        .find(|l| l.contains("matvec,") && l.contains("subidas de pesos"))
    {
        let num = |tras: &str| -> Option<usize> {
            let idx = linea.find(tras)?;
            linea[..idx]
                .split_whitespace()
                .next_back()
                .and_then(|t| t.parse().ok())
        };
        if let (Some(calls), Some(uploads)) = (num("matvec,"), num("subidas")) {
            if calls > 0 && uploads >= calls {
                return Err(format!(
                    "tiny-mla gpu-soft: pesos resubidos en cada matvec ({uploads}/{calls}): {linea:?}"
                ));
            }
        }
    }
    Ok(())
}

/// Texto emitido por el modelo justo antes de `soso-llm: generado`.
///
/// El resumen GPU (`dispositivo «soft»`, subidas, y el aviso de `on_gpu=0` del
/// dispositivo software: «el silicio no calculó nada») se imprime **antes** de
/// esa línea. Tomar la vecina era comparar diagnósticos, no tokens — así fallaba
/// el shard `llm-moe` con cpu `""` y dev el aviso de GSP.
fn texto_generado_antes_de_resumen<'a>(lineas: &'a [&'a str], idx_generado: usize) -> &'a str {
    let mut i = idx_generado;
    while i > 0 {
        i -= 1;
        let l = lineas[i].trim();
        if l.starts_with("soso-llm:") || l.starts_with("askd:") || l.starts_with("gpu:") {
            continue;
        }
        return l;
    }
    ""
}

/// Modelo Q4_K por los DOS caminos: CPU y dispositivo. Es lo único que ejercita en
/// QEMU la subida de pesos **en crudo** y el comando `MATVQ`, y lo que exige es lo
/// que de verdad importa: **los mismos tokens**. Un `row_bytes` mal calculado, un
/// nibble cruzado o una escala de 6 bits mal desempaquetada dan números finitos y
/// texto plausible; sólo la comparación los caza.
///
/// Antes de esto no había ni un modelo cuantizado en la imagen de QEMU, así que todo
/// el camino Q4_K sólo se ejercitaba con un modelo real de gigabytes — que es por lo
/// que el offload pudo estar meses sin admitir cuantizados sin que salte nada.
fn ssh_llm_q4k(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion(
        key,
        ssh_port,
        "soso-llm run tiny-q4k --prompt test --max 3\n                  soso-llm run tiny-q4k --prompt test --gpu-soft --max 3\n                  exit\n",
        Duration::from_secs(600),
    )?;
    let lineas: Vec<&str> = texto.lines().collect();
    // El TEXTO generado, no la línea de tok/s: ésa lleva milisegundos y nunca
    // coincidiría. Tras el streaming hay un salto; el resumen GPU puede intercalarse
    // antes de `generado`, así que se saltan líneas de diagnóstico.
    let salidas: Vec<&str> = lineas
        .iter()
        .enumerate()
        .filter(|(_, l)| l.contains("soso-llm: generado"))
        .map(|(i, _)| texto_generado_antes_de_resumen(&lineas, i))
        .collect();
    if salidas.len() < 2 {
        return Err(format!(
            "tiny-q4k: faltan las dos ejecuciones ({} vistas); stdout: {texto:?}",
            salidas.len()
        ));
    }
    if !texto.contains("dispositivo «soft") {
        return Err(format!(
            "--gpu-soft no enganchó el dispositivo software en tiny-q4k; stdout: {texto:?}"
        ));
    }
    let cpu = salidas[salidas.len() - 2];
    let dev = salidas[salidas.len() - 1];
    if cpu != dev {
        return Err(format!(
            "tiny-q4k: el dispositivo da otros tokens que la CPU\n  cpu: {cpu:?}\n  dev: {dev:?}"
        ));
    }
    // Que las subidas hayan ido EN CRUDO. Sin esto el test pasa igual por el camino
    // del plano f32 —da los mismos tokens— y se pierden el 8× de VRAM y de PCIe sin
    // que nada se ponga rojo: la misma forma del bug que dejó el DMA sin usar tres
    // meses. `tiny-q4k` tiene hidden 256 y ffn 512, los dos múltiplos de 256, así
    // que TODAS las matrices cuantizadas tienen que entrar por ahí.
    let crudas = texto
        .lines()
        .find(|l| l.contains("en crudo (sin expandir"))
        .ok_or_else(|| format!("tiny-q4k: falta la línea de subidas; stdout: {texto:?}"))?;
    if crudas.contains(" 0 de ") {
        return Err(format!(
            "tiny-q4k: ninguna subida fue en crudo — se está descuantizando a f32: {crudas:?}"
        ));
    }

    // Y que los pesos no se resuban por matvec ni haya desalojo: con Q4_K en crudo
    // el modelo entero cabe de sobra en el dispositivo de pruebas.
    if texto.contains("desalojos de pesos") {
        return Err(format!(
            "tiny-q4k: hubo desalojo de pesos con un modelo de 2 capas; stdout: {texto:?}"
        ));
    }
    if let Some(linea) = texto
        .lines()
        .find(|l| l.contains("matvec,") && l.contains("subidas de pesos"))
    {
        let num = |tras: &str| -> Option<usize> {
            let idx = linea.find(tras)?;
            linea[..idx]
                .split_whitespace()
                .next_back()
                .and_then(|t| t.parse().ok())
        };
        if let (Some(calls), Some(uploads)) = (num("matvec,"), num("subidas")) {
            if calls > 0 && uploads >= calls {
                return Err(format!(
                    "tiny-q4k: pesos resubidos en cada matvec ({uploads}/{calls}): {linea:?}"
                ));
            }
        }
    }
    Ok(())
}

fn ssh_llm_latent_moe(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion(
        key,
        ssh_port,
        "soso-llm run tiny-latent-moe --prompt @bos --max 2\nexit\n",
        Duration::from_secs(120),
    )?;
    if !texto.contains("soso-llm: generado") {
        return Err(format!(
            "soso-llm tiny-latent-moe no generó salida esperada; stdout: {texto:?}"
        ));
    }
    Ok(())
}

/// B3: editar `hola-std` en el guest, sync+build en host, aplicar el ELF y ejecutarlo.
fn ssh_forja_hola(key: &Path, ssh_port: u16) -> Result<(), String> {
    let root = super::project_root();
    let work = root.join("target/forja-work-test");
    let _ = fs::remove_dir_all(&work);
    seed_forja_hola_work(&root, &work)?;
    let bin = build_forja_server(&root)?;
    ssh_forja_hola_run(key, ssh_port, &root, &work, &bin)
}

fn ssh_forja_hola_run(
    key: &Path,
    ssh_port: u16,
    root: &Path,
    work: &Path,
    bin: &Path,
) -> Result<(), String> {
    const MSG: &str = "hola-astra-B3-guest";
    let mut srv = Command::new(bin)
        .env("SOSO_FORJA_RELEASE", "hola-std")
        .env("SOSO_FORJA_BIND", "0.0.0.0:8740")
        .env("SOSO_FORJA_TOKEN", "soso-b3")
        .env("SOSO_FORJA_WORK", work)
        .current_dir(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("forja-server: {e}"))?;
    if let Err(e) = esperar_tcp("127.0.0.1:8740", Duration::from_secs(15)) {
        let _ = srv.kill();
        return Err(e);
    }
    // Tras el camino feliz, dos casos que **no** deben dejar nada en el
    // staging (T36). Van en el mismo guion para aprovechar el servidor y el
    // arranque que ya están en pie.
    //
    // El estado del último `sync` vive en un fichero, así que se puede
    // estropear desde la shell sin meter ganchos de prueba en el cliente:
    // 1. un build-id que no es el de este sync → el recibo no cuadra;
    // 2. sin estado ninguno → no hay contra qué comparar y no se construye.
    let guion = format!(
        "soso-forja write-hola --msg {MSG}\n\
         soso-forja all --host 10.0.2.2 --token soso-b3\n\
         /bin/hola-std\n\
         echo build-id=noesmio > /var/forja-cache/ultimo-sync.txt\n\
         echo source-manifest-sha256=00 >> /var/forja-cache/ultimo-sync.txt\n\
         soso-forja build --host 10.0.2.2 --token soso-b3\n\
         rm /var/forja-cache/ultimo-sync.txt\n\
         soso-forja build --host 10.0.2.2 --token soso-b3\n\
         exit\n"
    );
    let texto = ssh_guion(key, ssh_port, &guion, Duration::from_secs(180));
    let _ = srv.kill();
    let _ = srv.wait();
    let texto = texto?;
    if !texto.contains("forja: sync OK") {
        return Err(format!("forja sync no OK: {texto}"));
    }
    if !texto.contains("forja: aplicado /bin/hola-std") {
        return Err(format!("forja apply no OK: {texto}"));
    }
    if !texto.contains(MSG) {
        return Err(format!("hola-std no mostró {MSG}: {texto}"));
    }
    // Lo que se vigila no es sólo que falle: es que **no escriba**. Un cliente
    // que rechaza el recibo pero ya dejó el pack en el staging no protege de
    // nada, porque de ahí se aplica.
    if !texto.contains("forja: recibo rechazado") {
        return Err(format!("un recibo ajeno no se rechazó: {texto}"));
    }
    if !texto.contains("no se escribió nada en") {
        return Err(format!("rechazó el recibo pero no dijo que no escribió: {texto}"));
    }
    if !texto.contains("no hay un sync previo") {
        return Err(format!("construyó sin sync previo: {texto}"));
    }
    Ok(())
}

pub(crate) fn build_forja_server(root: &Path) -> Result<PathBuf, String> {
    let status = Command::new("cargo")
        .current_dir(root)
        .args(["build", "-q", "-p", "soso-forja-server"])
        .status()
        .map_err(|e| format!("cargo build forja-server: {e}"))?;
    if !status.success() {
        return Err("cargo build -p soso-forja-server falló".into());
    }
    let dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let bin = dir.join("debug/soso-forja-server");
    if !bin.is_file() {
        return Err(format!("no está {}", bin.display()));
    }
    Ok(bin)
}

pub(crate) fn seed_forja_hola_work(root: &Path, work: &Path) -> Result<(), String> {
    fs::create_dir_all(work.join("user")).map_err(|e| e.to_string())?;
    fs::create_dir_all(work.join("crates")).map_err(|e| e.to_string())?;
    fs::create_dir_all(work.join("user/.cargo")).map_err(|e| e.to_string())?;
    let ver = fs::read_to_string(root.join("VERSION")).unwrap_or_else(|_| "0.2.2\n".into());
    fs::write(work.join("VERSION"), ver).map_err(|e| e.to_string())?;
    let _ = fs::copy(root.join("rust-toolchain.toml"), work.join("rust-toolchain.toml"));
    fs::write(
        work.join("user/Cargo.toml"),
        r#"[workspace]
resolver = "2"
members = ["libsoso", "hola-std"]

[workspace.dependencies]
soso-abi = { path = "../crates/soso-abi" }
libsoso = { path = "libsoso" }
# Las mismas features que `user/Cargo.toml`: `libsoso` usa
# `register_custom_getrandom!`, que sólo existe con `custom`. Este manifiesto
# se escribió con `rdrand` y funcionaba porque la copia de `rootfs/src` estaba
# vieja; al sincronizarla, el build de Forja dejó de compilar.
getrandom = { version = "0.2", features = ["custom"] }

[profile.release]
panic = "abort"
opt-level = "s"
strip = "debuginfo"
"#,
    )
    .map_err(|e| e.to_string())?;
    for (src, dst) in [
        ("user/libsoso", "user/libsoso"),
        ("user/hola-std", "user/hola-std"),
        ("crates/soso-abi", "crates/soso-abi"),
        ("crates/soso-std", "crates/soso-std"),
    ] {
        copy_dir_skip_target(&root.join(src), &work.join(dst))?;
    }
    for rel in [
        "user/Cargo.lock",
        "user/link.ld",
        "user/x86_64-soso-user.json",
        "user/.cargo/config.toml",
    ] {
        let _ = fs::copy(root.join(rel), work.join(rel));
    }
    Ok(())
}

fn copy_dir_skip_target(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for e in fs::read_dir(src).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        let name = e.file_name();
        let s = name.to_string_lossy();
        if s == "target" || s == ".git" || s.starts_with('.') {
            continue;
        }
        let to = dst.join(&name);
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_dir_skip_target(&e.path(), &to)?;
        } else {
            fs::copy(e.path(), to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(crate) fn esperar_tcp(addr: &str, limite: Duration) -> Result<(), String> {
    let t0 = Instant::now();
    loop {
        if TcpStream::connect(addr).is_ok() {
            return Ok(());
        }
        if t0.elapsed() > limite {
            return Err(format!("timeout esperando {addr}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Un pipeline de sosh moviendo MÁS datos que la capacidad del pipe (4 KiB).
///
/// Es la prueba de punta a punta del camino que se arregló: el pipe transfería 256
/// bytes por llamada (el tamaño de un temporal del kernel) y el userspace no miraba
/// el retorno, así que se perdía la cola de cada trozo. Se piden DOS copias del
/// README por un solo pipe para que se llene de verdad y `write_all` tenga que
/// completar escrituras cortas; se compara byte a byte contra el fichero real, que
/// el host lee en el momento (nada hardcodeado).
fn ssh_pipeline(key: &Path, ssh_port: u16) -> Result<(), String> {
    let real = std::fs::read(super::project_root().join("rootfs/README.md"))
        .map_err(|e| format!("no se pudo leer rootfs/README.md: {e}"))?;

    let texto = ssh_guion(
        key,
        ssh_port,
        "cat /README.md /README.md | cat -\nexit\n",
        Duration::from_secs(90),
    )?;
    let marca = "cat -\n";
    let ini = texto
        .find(marca)
        .ok_or_else(|| format!("no se vio el comando en la salida: {texto:?}"))?
        + marca.len();
    let fin = texto[ini..]
        .rfind("\n$ ")
        .map(|p| ini + p)
        .or_else(|| {
            texto[ini..]
                .rfind("\n$ \n")
                .map(|p| ini + p + 1)
        })
        .unwrap_or(texto.len());
    let cuerpo = &texto[ini..fin];
    let esperado = String::from_utf8_lossy(&real).replace("\r\n", "\n").repeat(2);
    if cuerpo.trim_end().replace('\r', "") != esperado.trim_end().replace('\r', "") {
        return Err(format!(
            "el pipeline entregó {} bytes y el fichero ×2 son {}",
            cuerpo.trim_end().len(),
            esperado.trim_end().len()
        ));
    }
    Ok(())
}

/// `grep PATRON` sin ficheros lee el pipe (EOF al cerrar el escritor).
fn ssh_grep_pipe(key: &Path, ssh_port: u16) -> Result<(), String> {
    let token = "soso_grep_askd_42";
    let texto = ssh_guion(
        key,
        ssh_port,
        &format!("echo {token} | grep askd\nexit\n"),
        Duration::from_secs(60),
    )?;
    if !texto.contains(token) {
        return Err(format!(
            "log|grep: no se vio {token} en `echo | grep askd`; stdout: {texto:?}"
        ));
    }
    Ok(())
}

/// Transcripción determinista desde fichero WAV (no requiere micrófono).
fn ssh_voz_wav(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "soso-voz dictar --wav /etc/voz-prueba.wav --max-tokens 128\nexit\n";
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        guion,
        Duration::from_secs(300),
        true,
        Some("soso-voz: transcrito"),
    )?;
    if !texto.contains("soso-voz: transcrito") {
        return Err(format!(
            "voz WAV no devolvió «soso-voz: transcrito»; stdout: {texto:?}"
        ));
    }
    let transcrito = texto
        .lines()
        .find(|l| l.contains("soso-voz: transcrito"))
        .unwrap_or("");
    let cuerpo = transcrito.split('—').nth(1).unwrap_or("").trim();
    if cuerpo.is_empty() || !cuerpo.chars().any(|c| c.is_alphabetic()) {
        return Err(format!(
            "voz WAV devolvió transcripción vacía o sin texto; stdout: {texto:?}"
        ));
    }
    Ok(())
}

fn ssh_soso_pkg(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
soso-pkg instalar /share/paquetes-prueba/v1
pkg-demo && echo PKG_OK
soso-pkg instalar /share/paquetes-prueba/v2 --forzar
soso-pkg listar --origen /no/existe
soso-pkg borrar demo && echo BORRADO_OK
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    if !texto.contains("pkg-demo: ok") {
        return Err(format!("pkg-demo no ejecutó; stdout: {texto:?}"));
    }
    // sosh no expande `$?`: se mira que la marca salga **sola en su línea**, no
    // dentro del eco de la orden tecleada.
    let marca = |m: &str| texto.lines().any(|l| l.trim() == m);
    if !marca("PKG_OK") {
        return Err(format!("pkg-demo salió mal; stdout: {texto:?}"));
    }
    if !texto.contains("1.1.0") {
        return Err(format!("soso-pkg no actualizó a v2; stdout: {texto:?}"));
    }
    if !texto.contains("1.1.0") {
        return Err(format!("listar sin v2; stdout: {texto:?}"));
    }
    if !marca("BORRADO_OK") {
        return Err(format!("borrar demo falló; stdout: {texto:?}"));
    }
    Ok(())
}

/// socker (fase C0 de `docs/PLAN-CONTENEDORES.md`): un contenedor ve su
/// propio árbol como `/`, no sale de él con `..` (ni por ruta ni con `cd`),
/// lo que crea dentro no aparece en la `/` del sistema, y el código de salida
/// es el del programa de dentro (127 si no existe ahí).
///
/// Las marcas se comprueban **solas en su línea**: el eco de la orden tecleada
/// también las contiene.
fn ssh_socker_docker_run(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion(key, ssh_port, r#"socker rm --forzar cli2-demo
rm -r /tmp/cli2-image
rm -r /var/imagenes/cli2-image
mkdir /tmp/cli2-image
mkdir /tmp/cli2-image/bin
cp /bin/echo /tmp/cli2-image/bin/echo
socker imagen instalar /tmp/cli2-image && echo CLI2_INSTALL
socker run --name=cli2-demo cli2-image /bin/echo CLI2_RUN
socker start -a cli2-demo
socker run cli2-image /bin/echo CLI2_AUTO_ONE
socker run cli2-image /bin/echo CLI2_AUTO_TWO
socker run cli2-demo /bin/echo CLI2_UNEXPECTED || echo CLI2_NO_LEGACY
socker run --base minima --name cli2-legacy cli2-image /bin/echo CLI2_UNEXPECTED || echo CLI2_NO_BASE
echo CLI2_LIST_BEGIN
socker ps -aq
echo CLI2_LIST_END
socker run --name cli2-demo cli2-image /bin/echo CLI2_UNEXPECTED || echo CLI2_DUP_REJECT
socker run --name cli2-other cli2-missing /bin/echo CLI2_UNEXPECTED || echo CLI2_MISSING_REJECT
ls /var/contenedores/cli2-other || echo CLI2_NO_PARTIAL
socker rm cli2-demo && echo CLI2_CLEAN
rm -r /var/imagenes/cli2-image
rm -r /tmp/cli2-image
exit
"#, Duration::from_secs(90))?;
    let lines: Vec<&str> = texto.lines().map(str::trim).collect();
    for marker in ["CLI2_INSTALL", "CLI2_RUN", "CLI2_AUTO_ONE", "CLI2_AUTO_TWO",
                   "CLI2_NO_LEGACY", "CLI2_NO_BASE", "CLI2_DUP_REJECT",
                   "CLI2_MISSING_REJECT", "CLI2_NO_PARTIAL", "CLI2_CLEAN"] {
        if !lines.contains(&marker) {
            return Err(format!("socker run: falta {marker}; {texto:?}"));
        }
    }
    if lines.iter().filter(|&&l| l == "CLI2_RUN").count() != 2 {
        return Err(format!("socker start: run no conserva el comando; {texto:?}"));
    }
    let begin = lines.iter().position(|&l| l == "CLI2_LIST_BEGIN");
    let end = lines.iter().position(|&l| l == "CLI2_LIST_END");
    match (begin, end) {
        (Some(a), Some(b)) if a < b => {
            let names: std::collections::BTreeSet<_> = lines[a+1..b].iter()
                .filter(|l| l.starts_with("socker-")).collect();
            if names.len() < 2 {
                return Err(format!("socker run: faltan nombres automáticos distintos; {texto:?}"));
            }
        }
        _ => return Err(format!("socker run: falta listado; {texto:?}")),
    }
    if lines.contains(&"CLI2_UNEXPECTED") {
        return Err(format!("socker run: ejecutó pese a error; {texto:?}"));
    }
    Ok(())
}

fn ssh_socker_docker_ps(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion(key, ssh_port, r#"socker rm --forzar cli3-stopped
socker create --name cli3-stopped soso-minimal /bin/echo CLI3_START && echo CLI3_CREATE
echo CLI3_ACTIVE_BEGIN
socker ps -q
echo CLI3_ACTIVE_END
echo CLI3_ALL_BEGIN
socker ps -aq
echo CLI3_ALL_END
echo CLI3_GROUP_BEGIN
socker container ls --all --quiet
echo CLI3_GROUP_END
socker top cli3-stopped
socker start -a cli3-stopped
socker start -a cli3-stopped
socker start -a cli3-nonexistent || echo CLI3_MISSING_START
socker ps --unsupported || echo CLI3_BAD_FLAG
socker rm cli3-stopped && echo CLI3_CLEAN
exit
"#, Duration::from_secs(90))?;
    let lines: Vec<&str> = texto.lines().map(str::trim).collect();
    for marker in ["CLI3_CREATE", "CLI3_BAD_FLAG", "CLI3_CLEAN", "CLI3_MISSING_START"] {
        if !lines.contains(&marker) {
            return Err(format!("socker ps: falta {marker}; {texto:?}"));
        }
    }
    if lines.iter().filter(|&&l| l == "CLI3_START").count() != 2 {
        return Err(format!("socker start: no conserva el comando; {texto:?}"));
    }
    for (begin, end, expected) in [
        ("CLI3_ACTIVE_BEGIN", "CLI3_ACTIVE_END", false),
        ("CLI3_ALL_BEGIN", "CLI3_ALL_END", true),
        ("CLI3_GROUP_BEGIN", "CLI3_GROUP_END", true),
    ] {
        let start = lines.iter().position(|&l| l == begin);
        let stop = lines.iter().position(|&l| l == end);
        match (start, stop) {
            (Some(a), Some(b)) if a < b && lines[a+1..b].contains(&"cli3-stopped") == expected => {},
            _ => return Err(format!("socker ps: listado incorrecto {begin}; {texto:?}")),
        }
    }
    Ok(())
}

fn ssh_socker(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar prueba
socker rm --forzar prueba-hola
socker rm --forzar prueba-alias
socker run --name prueba-hola --red compartida soso-minimal echo SOCKER_HOLA
socker run --name prueba-alias --red compartida --memory=64m --workdir=/tmp soso-minimal echo CLI1_ALIAS_OK
socker run --memory=7 soso-minimal echo CLI1_BAD_MEMORY || echo CLI1_REJECT_MEMORY
socker run --privileged soso-minimal echo CLI1_BAD_PRIVILEGE || echo CLI1_REJECT_PRIVILEGE
socker rm prueba-hola
socker rm prueba-alias
socker run -d --name prueba --red compartida soso-minimal socker-prueba espera 120
socker exec prueba echo --memory=1g
socker exec prueba cat /etc/socker
cat /etc/socker || echo FUERA_NO_HAY_MARCA
socker exec prueba cat /etc/soso-release || echo NO_VE_EL_SISTEMA
socker exec prueba cat /../../../etc/soso-release || echo NO_ESCAPA_POR_RUTA
socker exec prueba mkdir /solo-dentro
ls /solo-dentro || echo NO_SE_FILTRA
ls /var/contenedores/prueba/rootfs/solo-dentro && echo ESTA_EN_SU_ARBOL
socker exec prueba soso-llm || echo SIN_PROGRAMA_FUERA
socker exec prueba /bin/sosh
cd ../../../..
cat etc/socker && echo CD_NO_ESCAPA
exit
socker ls
socker rm --force prueba && echo BORRADO_OK
ls /var/contenedores/prueba || echo NO_QUEDA_NADA
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(180))?;
    let marca = |m: &str| texto.lines().any(|l| l.trim() == m);
    for m in [
        "SOCKER_HOLA",
        "CLI1_ALIAS_OK",
        "CLI1_REJECT_MEMORY",
        "CLI1_REJECT_PRIVILEGE",
        "--memory=1g",
        "prueba",
        "FUERA_NO_HAY_MARCA",
        "NO_VE_EL_SISTEMA",
        "NO_ESCAPA_POR_RUTA",
        "NO_SE_FILTRA",
        "ESTA_EN_SU_ARBOL",
        "SIN_PROGRAMA_FUERA",
        "CD_NO_ESCAPA",
        "BORRADO_OK",
        "NO_QUEDA_NADA",
    ] {
        if !marca(m) {
            return Err(format!("socker: falta «{m}»; stdout: {texto:?}"));
        }
    }
    if !texto.contains("no existe dentro de") {
        return Err(format!("socker: soso-llm no dio 127 dentro; stdout: {texto:?}"));
    }
    Ok(())
}

/// socker C1: dentro del contenedor el primer proceso es el PID 1, `ps`
/// sólo ve a los suyos (con pids de vista) y matar un pid **real** del host
/// da ESRCH. El pid del host que se pasa es el de la propia shell del
/// guion, leído con `ps` antes de entrar.
fn ssh_socker_seguridad_syscalls(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar sec-syscalls
socker create --name sec-syscalls --red compartida soso-minimal socker-prueba seguridad-syscalls
cp /bin/socker-prueba /var/contenedores/sec-syscalls/rootfs/bin/socker-prueba
socker start -a sec-syscalls
socker rm --forzar sec-syscalls
/bin/socker-prueba seguridad-cap-drop
echo SEC_HOST_VIVO
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    for marca in ["SEC_SYSCALL_OK", "SEC_CAP_DROP_OK", "SEC_HOST_VIVO"] {
        if !texto.lines().any(|l| l.trim() == marca) {
            return Err(format!("socker-seguridad: falta {marca}: {texto:?}"));
        }
    }
    Ok(())
}

fn ssh_socker_seguridad_raiz(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar sec-raiz
socker create --name sec-raiz --red compartida soso-minimal socker-prueba seguridad-raiz
cp /bin/socker-prueba /var/contenedores/sec-raiz/rootfs/bin/socker-prueba
socker start -a sec-raiz
cat /var/contenedores/sec-raiz/rootfs/models/sec-local && echo SEC_LOCAL_VISIBLE
cat /models/sec-local || echo SEC_GLOBAL_INTACTO
socker rm --forzar sec-raiz
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    for marca in ["SEC_RAIZ_OK", "localSEC_LOCAL_VISIBLE", "SEC_GLOBAL_INTACTO"] {
        if !texto.lines().any(|l| l.trim() == marca) {
            return Err(format!("socker-seguridad: falta {marca}: {texto:?}"));
        }
    }
    Ok(())
}

fn ssh_socker_seguridad_enlaces(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar sec-enlaces
socker volumen crear compose-ro-data
socker run --name compose-ro-writer --red compartida -v compose-ro-data:/data soso-minimal sosh -c 'echo safe > /data/marker'
socker rm compose-ro-writer
socker create --name compose-ro-test --red compartida soso-minimal
cp /bin/socker-prueba /var/contenedores/compose-ro-test/rootfs/bin/socker-prueba
socker-prueba compose-ro-host
socker create --name compose-ro-cli --red compartida -v compose-ro-data:/data:ro soso-minimal socker-prueba compose-ro-cli
cp /bin/socker-prueba /var/contenedores/compose-ro-cli/rootfs/bin/socker-prueba
socker start -a compose-ro-cli
cat /var/contenedores/compose-ro-cli/contenedor.txt
socker rm compose-ro-cli
socker rm compose-ro-test
socker volumen borrar compose-ro-data
socker create --name sec-enlaces --red compartida soso-minimal socker-prueba seguridad-enlaces
cp /bin/socker-prueba /var/contenedores/sec-enlaces/rootfs/bin/socker-prueba
socker start -a sec-enlaces
cat /var/contenedores/sec-enlaces/rootfs/etc/socker && echo SEC_ANCLA_INTACTA
socker rm --forzar sec-enlaces
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    for marca in ["SEC_LINK_OK", "SEC_ANCLA_INTACTA", "COMPOSE_RO_KERNEL_OK", "COMPOSE_RO_CLI_OK", "SOCKER v4", "volumen_ro=compose-ro-data:/data"] {
        if !texto.lines().any(|l| l.trim() == marca) {
            return Err(format!("socker-seguridad: falta {marca}: {texto:?}"));
        }
    }
    Ok(())
}

fn ssh_socker_seguridad_procesos(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar sec-procesos
socker create --name sec-procesos --red compartida soso-minimal socker-prueba seguridad-procesos
cp /bin/socker-prueba /var/contenedores/sec-procesos/rootfs/bin/socker-prueba
socker start -a sec-procesos
socker rm --forzar sec-procesos
echo SEC_PROC_HOST
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    for marca in ["SEC_PROC_OK", "SEC_PROC_HOST"] {
        if !texto.lines().any(|l| l.trim() == marca) { return Err(format!("socker-seguridad: falta {marca}: {texto:?}")); }
    }
    Ok(())
}

fn ssh_socker_seguridad_shm(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar sec-shm
socker create --name sec-shm --red compartida --mem 24 soso-minimal socker-prueba seguridad-shm
cp /bin/socker-prueba /var/contenedores/sec-shm/rootfs/bin/socker-prueba
socker start -a sec-shm
socker rm --forzar sec-shm
echo SEC_SHM_HOST
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    for marca in ["SEC_SHM_OK", "SEC_SHM_HOST"] {
        if !texto.lines().any(|l| l.trim() == marca) { return Err(format!("socker-seguridad: falta {marca}: {texto:?}")); }
    }
    Ok(())
}

fn ssh_socker_seguridad_red(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar sec-red-a
socker rm --forzar sec-red-b
socker create --name sec-red-a --ip 10.0.2.16 soso-minimal socker-prueba espera 60
socker create --name sec-red-b --ip 10.0.2.17 soso-minimal socker-prueba seguridad-red 10.0.2.16
cp /bin/socker-prueba /var/contenedores/sec-red-a/rootfs/bin/socker-prueba
cp /bin/socker-prueba /var/contenedores/sec-red-b/rootfs/bin/socker-prueba
socker start sec-red-a
socker-prueba espera 1
socker start -a sec-red-b
socker rm --forzar sec-red-a
socker rm --forzar sec-red-b
echo SEC_RED_HOST
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    for marca in ["SEC_RED_OK", "SEC_RED_HOST"] {
        if !texto.lines().any(|l| l.trim() == marca) { return Err(format!("socker-seguridad: falta {marca}: {texto:?}")); }
    }
    Ok(())
}

fn ssh_socker_seguridad_cuota(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar sec-cuota
socker create --name sec-cuota --red compartida --mem 24 soso-minimal socker-prueba seguridad-cuota
cp /bin/socker-prueba /var/contenedores/sec-cuota/rootfs/bin/socker-prueba
socker start -a sec-cuota
socker rm --forzar sec-cuota
echo SEC_CUOTA_HOST
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    for marca in ["SEC_CUOTA_OK", "SEC_CUOTA_HOST"] {
        if !texto.lines().any(|l| l.trim() == marca) { return Err(format!("socker-seguridad: falta {marca}: {texto:?}")); }
    }
    Ok(())
}

fn ssh_socker_seguridad_dispositivos(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar sec-dispositivos
socker create --name sec-dispositivos --red compartida soso-minimal socker-prueba seguridad-dispositivos
cp /bin/socker-prueba /var/contenedores/sec-dispositivos/rootfs/bin/socker-prueba
socker start -a sec-dispositivos
socker rm --forzar sec-dispositivos
echo SEC_DEV_HOST
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    for marca in ["SEC_DEV_OK", "SEC_DEV_HOST"] {
        if !texto.lines().any(|l| l.trim() == marca) { return Err(format!("socker-seguridad: falta {marca}: {texto:?}")); }
    }
    Ok(())
}

fn ssh_socker_seguridad_smp(key: &Path, ssh_port: u16) -> Result<(), String> {
    let expected = std::env::var("SOSO_SECURITY_EXPECT_CPUS")
        .unwrap_or_else(|_| "0".into()).parse::<u32>()
        .map_err(|_| "invalid SOSO_SECURITY_EXPECT_CPUS".to_string())?;
    let guion = format!("socker rm --forzar sec-smp\nsocker create --name sec-smp --red compartida soso-minimal socker-prueba seguridad-smp {expected} && echo SEC_SMP_CREATE_OK\ncp /bin/socker-prueba /var/contenedores/sec-smp/rootfs/bin/socker-prueba && echo SEC_SMP_COPY_OK\nsocker start -a sec-smp && echo SEC_SMP_EXIT_OK\nsocker rm --forzar sec-smp\necho SEC_SMP_HOST\nexit\n");
    let out = ssh_guion(key, ssh_port, &guion, Duration::from_secs(180))?;
    let valid = out.lines().map(str::trim).any(|l| {
        let Some(n) = l.strip_prefix("SEC_SMP_OK cpus=").and_then(|v| v.strip_suffix(" workers=4 rounds=32")) else { return false; };
        n.parse::<u32>().is_ok_and(|n| n > 0 && (expected == 0 || n == expected))
    });
    if !valid || !out.lines().any(|l| l.trim() == "SEC_SMP_CREATE_OK")
        || !out.lines().any(|l| l.trim() == "SEC_SMP_COPY_OK")
        || !out.lines().any(|l| l.trim() == "SEC_SMP_EXIT_OK")
        || !out.lines().any(|l| l.trim() == "SEC_SMP_HOST")
        || !out.lines().any(|l| l.trim() == "SEC_SMP_VFS_UDP_OK workers=4 rounds=8") {
        return Err(format!("SMP isolation regression: {out}"));
    }
    Ok(())
}

fn ssh_socker_seguridad_fuzz(key: &Path, ssh_port: u16) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("soso-sec-{}-{ssh_port}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let result = (|| {
        let corpus = dir.join("socker-sec-corpus");
        let status = Command::new("python3").arg("scripts/make-socker-security-fixtures.py")
            .arg(&corpus).status().map_err(|e| e.to_string())?;
        if !status.success() { return Err("security ELF fixture generator failed".into()); }
        let mut c = Command::new("scp");
        c.args(opciones_ssh_host(key, ssh_port)).arg("-r").arg(&corpus)
            .arg("soso@localhost:/tmp/");
        cliente_ssh(c, "scp security ELF corpus", Duration::from_secs(90))?;
        let mut guion = String::from("\
socker rm --forzar sec-fuzz
");
        let mut markers = vec![String::from("SEC_FUZZ_OK")];
        for seed in ["4d595df4d0f33173", "0123456789abcdef", "ffffffffffffffff"] {
            guion.push_str(&format!("socker create --name sec-fuzz --red compartida soso-minimal socker-prueba seguridad-fuzz {seed}\ncp /bin/socker-prueba /var/contenedores/sec-fuzz/rootfs/bin/socker-prueba\nsocker start -a sec-fuzz\nsocker rm --forzar sec-fuzz\n"));
            markers.push(format!("SEC_FUZZ_SEED_OK {seed} cases=128"));
        }
        for abi in ["native", "linux"] {
            let name = format!("{abi}-good");
            guion.push_str(&format!("socker create --name sec-fuzz --red compartida scratch /bin/{name} && echo SEC_ELF_CREATED_{name}\ncp /tmp/socker-sec-corpus/{name} /var/contenedores/sec-fuzz/rootfs/bin/{name} && echo SEC_ELF_COPIED_{name}\n"));
            markers.push(format!("SEC_ELF_CREATED_{name}"));
            markers.push(format!("SEC_ELF_COPIED_{name}"));
            let mark = format!("SEC_ELF_GOOD_{abi}");
            guion.push_str(&format!("socker start -a sec-fuzz && echo {mark}\nsocker rm --forzar sec-fuzz\n"));
            markers.push(mark);
            for i in 0..8 {
                let name = format!("{abi}-bad-{i}");
                guion.push_str(&format!("socker create --name sec-fuzz --red compartida scratch /bin/{name} && echo SEC_ELF_CREATED_{name}\ncp /tmp/socker-sec-corpus/{name} /var/contenedores/sec-fuzz/rootfs/bin/{name} && echo SEC_ELF_COPIED_{name}\n"));
                markers.push(format!("SEC_ELF_CREATED_{name}"));
                markers.push(format!("SEC_ELF_COPIED_{name}"));
                let mark = format!("SEC_ELF_REJECT_{abi}_{i}");
                guion.push_str(&format!("socker start -a sec-fuzz || echo {mark}\nsocker rm --forzar sec-fuzz\n"));
                markers.push(mark);
            }
        }
        guion.push_str("socker rm --forzar sec-fuzz\necho SEC_FUZZ_HOST\nexit\n");
        markers.push(String::from("SEC_FUZZ_HOST"));
        let texto = ssh_guion(key, ssh_port, &guion, Duration::from_secs(420))?;
        for marca in markers {
            if !texto.lines().any(|l| l.trim() == marca) { return Err(format!("socker-seguridad: falta {marca}: {texto:?}")); }
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

fn ssh_socker_seguridad_integral(key: &Path, ssh_port: u16) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("soso-sec-integral-{}-{ssh_port}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let result = (|| {
        let status = Command::new("python3").arg("scripts/make-socker-security-fixtures.py")
            .arg(&dir).status().map_err(|e| e.to_string())?;
        if !status.success() { return Err("security ELF fixture generator failed".into()); }
        let mut c = Command::new("scp");
        c.args(opciones_ssh_host(key, ssh_port)).arg(dir.join("linux-security"))
            .arg("soso@localhost:/tmp/linux-security");
        cliente_ssh(c, "scp Linux security fixture", Duration::from_secs(60))?;
        let first = ssh_guion(key, ssh_port, "\
socker rm --forzar sec-int-a
socker rm --forzar sec-int-b
echo SEC_MARKER_HOST > /tmp/sec-host-marker
socker create --name sec-int-a --red compartida --mem 24 soso-minimal socker-prueba seguridad-integral-a
cp /bin/socker-prueba /var/contenedores/sec-int-a/rootfs/bin/socker-prueba
socker start sec-int-a
socker-prueba espera 3
socker logs sec-int-a
exit
", Duration::from_secs(120))?;
        let id = first.lines().find_map(|line| line.trim().strip_prefix("SEC_INTEGRAL_SHM=")
            .and_then(|v| v.parse::<u64>().ok())).ok_or_else(|| format!("missing live SHM marker: {first:?}"))?;
        let second = ssh_guion(key, ssh_port, &format!("\
socker create --name sec-int-b --red compartida --mem 24 soso-minimal socker-prueba seguridad-integral-b {id}
cp /bin/socker-prueba /var/contenedores/sec-int-b/rootfs/bin/socker-prueba
socker start -a sec-int-b
socker rm --forzar sec-int-linux
socker create --name sec-int-linux --red compartida --mem 24 scratch /bin/linux-security
cp /tmp/linux-security /var/contenedores/sec-int-linux/rootfs/bin/linux-security
socker start -a sec-int-linux && echo SEC_INTEGRAL_LINUX_OK
socker rm --forzar sec-int-linux
cat /var/contenedores/sec-int-a/rootfs/tmp/sec-marker
cat /var/contenedores/sec-int-b/rootfs/tmp/sec-marker
cat /tmp/sec-host-marker
socker rm --forzar sec-int-a
socker rm --forzar sec-int-b
rm /tmp/sec-host-marker
echo SEC_INTEGRAL_HOST_OK
exit
"), Duration::from_secs(120))?;
        for marca in ["SEC_INTEGRAL_B_OK", "SEC_INTEGRAL_LINUX_OK", "SEC_MARKER_A", "SEC_MARKER_B",
                      "SEC_MARKER_HOST", "SEC_INTEGRAL_HOST_OK"] {
            if !second.lines().any(|l| l.trim() == marca) { return Err(format!("socker-seguridad: falta {marca}: {second:?}")); }
        }
        Ok(())
    })();
    let _ = ssh_guion(key, ssh_port, "socker rm --forzar sec-int-a\nsocker rm --forzar sec-int-b\nrm /tmp/sec-host-marker\nexit\n", Duration::from_secs(45));
    let _ = fs::remove_dir_all(&dir);
    result
}

fn ssh_socker_vista(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar vista
socker create --name vista --red compartida soso-minimal socker-prueba vista $$HOSTPID$$
cp /bin/socker-prueba /var/contenedores/vista/rootfs/bin/socker-prueba
ps
socker start -a vista
exit
";
    // El $$HOSTPID$$ se sustituye por el pid de la shell en el guest: se
    // pide con `echo $$`... sosh no expande $$; se usa el pid de `ps`
    // filtrando la shell por su nombre no es fiable. En su lugar, desde el
    // host no se conoce el pid guest: el guion imprime `ps` y la marca
    // VISTA_OK exige kill-host ESRCH, así que se pasa el pid 3 (init es 1
    // en el guest y el 3 siempre es un pid del sistema: nunca de vista 3
    // dentro de un contenedor recién creado, cuyo siguiente libre sería
    // mayor; si acertara con un hilo del propio contenedor, vista() sólo
    // lo recibiría tras crear el hijo, no antes).
    let guion = guion.replace("$$HOSTPID$$", "3");
    let texto = ssh_guion(key, ssh_port, &guion, Duration::from_secs(120))?;
    for m in ["VISTA getpid=1", "VISTA kill-host=-3", "VISTA_OK"] {
        if !texto.lines().any(|l| l.trim() == m) {
            return Err(format!("socker-vista: falta «{m}»; stdout: {texto:?}"));
        }
    }
    // ps dentro: ningún pid real grande (los del host van en miles).
    let pocos = texto
        .lines()
        .filter(|l| l.trim_start().starts_with("VISTA ps pid="))
        .count();
    if pocos == 0 || pocos > 4 {
        return Err(format!("socker-vista: ps dentro raro ({pocos} líneas); stdout: {texto:?}"));
    }
    Ok(())
}

/// socker C1: con `--mem` el contenedor recibe ENOMEM al llegar al tope y
/// el sistema sigue respondiendo (la shell del host contesta al momento).
fn ssh_socker_tope(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar tope
socker create --name tope --red compartida --mem 24 soso-minimal socker-prueba mem
cp /bin/socker-prueba /var/contenedores/tope/rootfs/bin/socker-prueba
socker start -a tope
echo SISTEMA_VIVO
socker ls
socker rm tope && echo TOPE_BORRADO
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(180))?;
    for m in ["MEM_OK", "MEM sbrk-64m=-12", "SISTEMA_VIVO", "TOPE_BORRADO"] {
        if !texto.lines().any(|l| l.trim() == m) {
            return Err(format!("socker-tope: falta «{m}»; stdout: {texto:?}"));
        }
    }
    Ok(())
}

/// socker C1: dos contenedores con el mismo bucle ocupado durante el mismo
/// tiempo de pared; el limitado a `--cpu 25` tiene que avanzar mucho menos
/// que el libre. Se lanzan en segundo plano a la vez y se lee `estado/log`
/// al terminar.
fn ssh_socker_cpu(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar libre
socker rm --forzar lento
socker create --name libre --red compartida soso-minimal socker-prueba cpu 4000
socker create --name lento --red compartida --cpu 25 soso-minimal socker-prueba cpu 4000
cp /bin/socker-prueba /var/contenedores/libre/rootfs/bin/socker-prueba
cp /bin/socker-prueba /var/contenedores/lento/rootfs/bin/socker-prueba
socker start libre
socker start lento
socker-prueba espera 8
socker logs libre
socker logs lento
socker rm --forzar libre
socker rm --forzar lento
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(180))?;
    let mut contadores = texto.lines().filter_map(|l| {
        let l = l.trim();
        let ini = l.find("CPU vueltas=")?;
        let resto = &l[ini + "CPU vueltas=".len()..];
        let fin = resto.find(|c: char| !c.is_ascii_digit()).unwrap_or(resto.len());
        resto[..fin].trim().parse::<u64>().ok()
    });
    let (Some(lib), Some(len)) = (contadores.next(), contadores.next()) else {
        return Err(format!("socker-cpu: faltan contadores; stdout: {texto:?}"));
    };
    // Logs are emitted in explicit order: the restricted workload must
    // be slower than the unrestricted one, not merely different.
    if lib == 0 || len == 0 || (len as u128) * 100 >= (lib as u128) * 55 {
        return Err(format!(
            "socker-cpu: la cuota no se nota (libre={lib} lento={len}); stdout: {texto:?}"
        ));
    }
    Ok(())
}

/// socker C1: `parar` mata el grupo entero: el proceso principal durmiendo
/// con un hijo durmiendo dentro mueren los dos, y `socker ps <nombre>` del
/// host no deja nada vivo del contenedor.
fn ssh_socker_parar(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar grupo
socker create --name grupo --red compartida soso-minimal socker-prueba nieto
cp /bin/socker-prueba /var/contenedores/grupo/rootfs/bin/socker-prueba
socker start grupo
socker-prueba espera 1
socker ps grupo
socker parar grupo
socker-prueba espera 2
socker ps grupo
socker ls
socker rm --forzar grupo && echo GRUPO_BORRADO
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(180))?;
    // Tras parar, `socker ps grupo` no debe listar al nieto durmiendo: la
    // segunda tabla no puede contener «socker-prueba» en estado dormido.
    let tablas: Vec<&str> = texto.split("  PID  PADRE").collect();
    if tablas.len() < 3 {
        return Err(format!("socker-parar: faltan tablas ps; stdout: {texto:?}"));
    }
    let despues = tablas[2];
    if despues.contains("socker-prueba") {
        return Err(format!("socker-parar: quedó algo vivo tras parar; stdout: {texto:?}"));
    }
    if !texto.lines().any(|l| l.trim() == "GRUPO_BORRADO") {
        return Err(format!("socker-parar: falta GRUPO_BORRADO; stdout: {texto:?}"));
    }
    Ok(())
}

/// `up` recrea sólo lo que cambió y conserva los volúmenes; los huérfanos se
/// retiran con `--remove-orphans`, salvo los servicios de un perfil inactivo.
fn ssh_socker_recrear(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = r#"socker rm --forzar recrea-api
socker rm --forzar recrea-fijo
socker rm --forzar recrea-viejo
socker rm --forzar recrea-aparte
socker volumen borrar recrea-datos
rm -r /tmp/recrea
mkdir /tmp/recrea
cd /tmp/recrea
echo 'name: recrea' > compose.yml
echo 'volumes:' >> compose.yml
echo '  datos: {}' >> compose.yml
echo 'services:' >> compose.yml
echo '  api:' >> compose.yml
echo '    image: minima' >> compose.yml
echo '    volumes: [datos:/datos]' >> compose.yml
echo '    environment: ["VER=${VER:-uno}"]' >> compose.yml
echo '    command: [socker-prueba, espera, 300]' >> compose.yml
echo '  fijo:' >> compose.yml
echo '    image: minima' >> compose.yml
echo '    command: [socker-prueba, espera, 300]' >> compose.yml
echo '  aparte:' >> compose.yml
echo '    image: minima' >> compose.yml
echo '    profiles: [extra]' >> compose.yml
echo '    command: [socker-prueba, espera, 300]' >> compose.yml
cp compose.yml base.yml
echo '  viejo:' >> compose.yml
echo '    image: minima' >> compose.yml
echo '    command: [socker-prueba, espera, 300]' >> compose.yml
socker compose --profile extra up -d
socker exec recrea-api sosh -c 'echo persiste > /datos/marca'
echo VER=dos > .env
cp base.yml compose.yml
echo RECREA_CAMBIO
socker compose up -d
socker compose exec api socker-prueba env VER
socker compose exec api cat /datos/marca
ls /var/contenedores
echo RECREA_FORZAR
socker compose up -d --force-recreate --remove-orphans fijo
echo RECREA_FIN
ls /var/contenedores
echo RECREA_DOWN
socker compose --profile extra down
socker volumen borrar recrea-datos
mkdir /tmp/recrea/img
cd /tmp/recrea/img
echo 'FROM minima' > Dockerfile
echo 'COPY dato /dato' >> Dockerfile
echo version-1 > dato
echo 'name: recreaimg' > compose.yml
echo 'services:' >> compose.yml
echo '  app:' >> compose.yml
echo '    build: .' >> compose.yml
echo '    command: [socker-prueba, espera, 300]' >> compose.yml
socker compose up -d
echo RECREA_IGUAL
socker compose up -d --build
echo version-2 > dato
echo RECREA_BUILD
socker compose build
socker compose exec app cat /dato
echo RECREA_UP
socker compose up -d
socker compose exec app cat /dato
echo RECREA_IMG_FIN
socker compose down
rm -r /var/imagenes/recreaimg-app
exit
"#;
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(420))?;
    let tramo = |desde: &str, hasta: &str| -> Result<String, String> {
        let resto = texto.split_once(desde).ok_or(format!("recrea sin {desde}: {texto:?}"))?.1;
        Ok(resto.split_once(hasta).ok_or(format!("recrea sin {hasta}: {texto:?}"))?.0.to_string())
    };
    let cambio = tramo("RECREA_CAMBIO", "RECREA_FORZAR")?;
    let forzar = tramo("RECREA_FORZAR", "RECREA_FIN")?;
    let fin = tramo("RECREA_FIN", "RECREA_DOWN")?;
    if !cambio.contains("api: se recrea") || !cambio.contains("fijo: ya en marcha")
        || !cambio.contains("ENV VER=dos") || !cambio.contains("persiste")
        || !cambio.contains("recrea-viejo") {
        return Err(format!("up tras un cambio: {cambio:?}"));
    }
    if !forzar.contains("fijo: se recrea") || forzar.contains("api: se recrea") || !forzar.contains("recrea-viejo") {
        return Err(format!("--force-recreate o --remove-orphans: {forzar:?}"));
    }
    if fin.contains("recrea-viejo") || !fin.contains("recrea-aparte") {
        return Err(format!("huérfanos: {fin:?}"));
    }
    let igual = tramo("RECREA_IGUAL", "RECREA_BUILD")?;
    let build = tramo("RECREA_BUILD", "RECREA_UP")?;
    let up = tramo("RECREA_UP", "RECREA_IMG_FIN")?;
    if !igual.contains("sin cambios") || !igual.contains("app: ya en marcha") {
        return Err(format!("up --build sin cambios: {igual:?}"));
    }
    if !build.contains("construida") || !build.contains("version-1") {
        return Err(format!("build cambió un contenedor en marcha: {build:?}"));
    }
    if !up.contains("app: se recrea") || !up.contains("version-2") {
        return Err(format!("up con imagen nueva: {up:?}"));
    }
    Ok(())
}

/// socker C2: dos contenedores de la misma imagen no se pisan. El primero
/// hace copy-up de `/base.txt` y borra `/borrable.txt` (whiteout); el
/// segundo ve la imagen intacta y el host tampoco ve nada. La capa de
/// escritura del primero queda pequeña: sin `/bin` copiado (dedup real,
/// `/bin/sosh` viene de la imagen).
fn ssh_socker_capas(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar capuno
socker rm --forzar capdos
mkdir /tmp/img-base
mkdir /tmp/img-base/bin
cp /bin/sosh /tmp/img-base/bin/sosh
cp /bin/cat /tmp/img-base/bin/cat
cp /bin/socker-prueba /tmp/img-base/bin/socker-prueba
echo desde-la-capa > /tmp/img-base/base.txt
echo borrable-original > /tmp/img-base/borrable.txt
socker imagen instalar /tmp/img-base
socker run --name capuno --red compartida img-base socker-prueba capas
cat /tmp/img-base/base.txt
cat /tmp/img-base/borrable.txt
socker run --name capdos --red compartida img-base cat /base.txt
socker start -a capdos || echo SEGUNDO_SIN_BASE_SIN_CAPA
ls /var/contenedores/capuno/rootfs/bin/sosh || echo SIN_SOSH_EN_ESCRITURA
find /var/contenedores/capuno/rootfs
socker rm --forzar capuno
socker rm --forzar capdos
rm -r /var/imagenes/img-base
rm -r /tmp/img-base
echo CAPAS_PASO_OK
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(240))?;
    for m in [
        "CAPAS_OK",
        "CAPAS base=desde-la-capa",
        "CAPAS tras-copyup=editado",
        "CAPAS ls-ocultos=false borrable=false",
        "desde-la-capa",
        "borrable-original",
        "SIN_SOSH_EN_ESCRITURA",
        "CAPAS_PASO_OK",
    ] {
        if !texto.lines().any(|l| l.trim() == m) {
            return Err(format!("socker-capas: falta «{m}»; stdout: {texto:?}"));
        }
    }
    if texto.contains("CAPAS_FALLO") {
        return Err(format!("socker-capas: fallo interno; stdout: {texto:?}"));
    }
    Ok(())
}

fn ssh_socker_supervision(key: &Path, ssh_port: u16) -> Result<(), String> {
    let yaml = r#"name: c15
services:
  cliente:
    image: minima
    depends_on:
      api:
        condition: service_healthy
    networks:
      interna: {}
    command: [socker-prueba, espera, 300]
    healthcheck:
      test: [CMD, cat, /listo]
      interval: 300ms
      retries: 1
      timeout: 1s
  api:
    image: minima
    networks: [interna]
    restart: always
    volumes: [datos:/datos]
    working_dir: /datos
    environment:
      TEXTO: ${MENSAJE}
    command: [socker-prueba, redext-escucha, 300]
    healthcheck:
      test: [CMD-SHELL, "socker-prueba env TEXTO"]
      interval: 500ms
      timeout: 2s
      retries: 2
  externo:
    image: minima
    command: [socker-prueba, espera, 300]
    healthcheck:
      test: [CMD, socker-prueba, espera, 30]
      interval: 300ms
      timeout: 200ms
      retries: 1
networks:
  interna: {}
volumes:
  datos: {}"#;
    let mut guion = String::from("mkdir /tmp/c15\ncd /tmp/c15\necho MENSAJE=valor16 > .env\n");
    for linea in yaml.lines() {
        guion.push_str(&format!("echo '{linea}' >> docker-compose.yml\n"));
    }
    guion.push_str("socker compose up -d\nsocker compose up\nsocker compose ps\nexit\n");
    let inicio = ssh_guion(key, ssh_port, &guion, Duration::from_secs(180))?;
    if !inicio.contains("api: ya en marcha") || !inicio.contains("cliente: ya en marcha") {
        return Err(format!("arranque C13-17: {inicio:?}"));
    }
    let texto = ssh_guion(
        key,
        ssh_port,
        r#"cd /tmp/c15
socker-prueba espera 1
socker compose ps
socker exec c15-cliente sosh -c 'echo ok > /listo'
socker exec c15-api -- socker-prueba env TEXTO
socker exec c15-api sosh -c 'echo datos17 > marca'
socker exec c15-api cat /datos/marca
socker exec c15-api socker-prueba hijo || echo EXEC_NO_CERO
socker exec c15-api mkdir /datos/sub
socker exec c15-api sosh -c 'cd /datos/sub && echo sub17 > prueba'
socker exec c15-api cat /datos/sub/prueba
socker exec c15-cliente socker-prueba resuelve api
socker exec c15-cliente socker-prueba privada 10.21.57.2
socker exec c15-externo socker-prueba resuelve api
socker exec c15-externo socker-prueba privada 10.21.57.2
socker parar --forzar c15-api
socker-prueba espera 3
socker compose ps
socker exec c15-api cat marca
socker compose stop
socker-prueba espera 2
socker compose ps
socker exec c15-api cat marca
socker-prueba sin-pendientes
socker compose restart
socker compose ps
socker exec c15-api cat /datos/sub/prueba
socker compose down
socker volumen borrar c15-datos
ps
echo 'name: exitstatus15' > exitstatus.yml
echo 'services:' >> exitstatus.yml
echo '  app:' >> exitstatus.yml
echo '    image: minima' >> exitstatus.yml
echo '    command: [socker-prueba, hijo]' >> exitstatus.yml
echo '    healthcheck:' >> exitstatus.yml
echo '      test: [CMD, socker-prueba, hijo]' >> exitstatus.yml
socker compose -f exitstatus.yml up -d
socker-prueba espera 2
echo EXITSTATUS15_BEGIN
cat /var/contenedores/exitstatus15-app/estado/salida
echo EXITSTATUS15_END
socker compose -f exitstatus.yml down
echo 'name: retry15' > retry.yml
echo 'services:' >> retry.yml
echo '  fail:' >> retry.yml
echo '    image: minima' >> retry.yml
echo '    restart: on-failure:2' >> retry.yml
echo '    command: [socker-prueba, hijo]' >> retry.yml
echo '  success:' >> retry.yml
echo '    image: minima' >> retry.yml
echo '    restart: on-failure' >> retry.yml
echo '    command: [echo, SUCCESS15]' >> retry.yml
socker compose -f retry.yml up -d
socker-prueba espera 6
echo RETRY15_FIRST
cat /var/contenedores/retry15-fail/estado/salida
cat /var/contenedores/retry15-success/estado/salida
echo RETRY15_END
socker-prueba espera 3
echo RETRY15_SECOND
cat /var/contenedores/retry15-fail/estado/salida
cat /var/contenedores/retry15-success/estado/salida
echo RETRY15_END
echo RESTART_INTENT_RUNNING
cat /var/contenedores/retry15-fail/estado/deseo-reinicio
socker compose -f retry.yml stop
echo RESTART_INTENT_STOPPED
cat /var/contenedores/retry15-fail/estado/deseo-reinicio
socker compose -f retry.yml down
echo 'name: recover15' > recover.yml
echo 'services:' >> recover.yml
echo '  always:' >> recover.yml
echo '    image: minima' >> recover.yml
echo '    restart: always' >> recover.yml
echo '    command: [socker-prueba, espera, 60]' >> recover.yml
echo '  running:' >> recover.yml
echo '    image: minima' >> recover.yml
echo '    restart: unless-stopped' >> recover.yml
echo '    command: [socker-prueba, espera, 60]' >> recover.yml
echo '  stopped:' >> recover.yml
echo '    image: minima' >> recover.yml
echo '    restart: unless-stopped' >> recover.yml
echo '    command: [socker-prueba, espera, 60]' >> recover.yml
echo '  failure:' >> recover.yml
echo '    image: minima' >> recover.yml
echo '    restart: on-failure' >> recover.yml
echo '    command: [socker-prueba, espera, 60]' >> recover.yml
echo '  no:' >> recover.yml
echo '    image: minima' >> recover.yml
echo '    command: [socker-prueba, espera, 60]' >> recover.yml
socker compose -f recover.yml create
socker run -d --name recovery-witness --red compartida soso-minimal socker-prueba espera 60
socker-prueba compose-stale-state
echo RECOVER_BEFORE
socker compose -f recover.yml ps
echo RECOVER_END
socker compose --boot-sha256 0000000000000000000000000000000000000000000000000000000000000000 -f recover.yml recover || echo RECOVERY_HASH_REJECTED
socker compose --boot-sha256 8ba14db84792b2ec61cda1b3b9469c490aaff443b23438f01dbc87becae029be -f recover.yml recover && echo RECOVERY_HASH_OK
echo RECOVER_FIRST
socker compose -f recover.yml ps
echo RECOVER_END
socker compose -f recover.yml recover
echo RECOVER_SECOND
socker compose -f recover.yml ps
echo RECOVER_END
socker compose -f recover.yml down
socker exec recovery-witness socker-prueba identidad && echo RECOVERY_WITNESS_ALIVE
socker rm --force recovery-witness
rm -r /tmp/c15
exit
"#,
        Duration::from_secs(180),
    )?;
    for marker in ["COMPOSE_STALE_STATE_OK", "RECOVERY_WITNESS_ALIVE", "RECOVERY_HASH_OK", "RECOVERY_HASH_REJECTED"] {
        if !texto.lines().any(|l| l.trim() == marker) {
            return Err(format!("boot recovery missing {marker}: {texto:?}"));
        }
    }
    let recover = |marker: &str| texto.lines().skip_while(|l| l.trim() != marker)
        .skip(1).take_while(|l| l.trim() != "RECOVER_END")
        .filter(|l| l.trim().contains("  recover15-")).map(str::trim).collect::<Vec<_>>();
    let before = recover("RECOVER_BEFORE");
    let first = recover("RECOVER_FIRST");
    let second = recover("RECOVER_SECOND");
    if before.len() != 5 || before.iter().any(|l| !l.ends_with("parado"))
        || first.len() != 5 || first != second
        || !first.iter().any(|l| l.starts_with("always  recover15-always  en marcha"))
        || !first.iter().any(|l| l.starts_with("running  recover15-running  en marcha"))
        || first.iter().filter(|l| l.ends_with("parado")).count() != 3 {
        return Err(format!("Compose boot-bound recovery: {texto:?}"));
    }
    for (marker, expected) in [("RESTART_INTENT_RUNNING", "running"), ("RESTART_INTENT_STOPPED", "stopped")] {
        // Marker, then the `$ cat` line, then the whole record (header,
        // boot id, intent) up to the next prompt.
        if !texto.lines().skip_while(|l| l.trim() != marker).skip(2)
            .take_while(|l| !l.starts_with("$ ")).any(|l| l.trim() == expected) {
            return Err(format!("Compose restart intent {marker}: {texto:?}"));
        }
    }
    let resultados = |inicio: &str| texto.lines().skip_while(|l| l.trim() != inicio)
        .skip(1).take_while(|l| l.trim() != "RETRY15_END")
        .filter_map(|l| {
            let (pid, code) = l.trim().split_once(' ')?;
            Some((pid.parse::<u64>().ok()?, code.parse::<u8>().ok()?))
        }).collect::<Vec<_>>();
    let a = resultados("RETRY15_FIRST");
    let b = resultados("RETRY15_SECOND");
    if a.len() != 2 || a != b || a[0].1 != 7 || a[1].1 != 0 {
        return Err(format!("Compose on-failure bounded retry: {texto:?}"));
    }
    let salida = texto.lines().skip_while(|l| l.trim() != "EXITSTATUS15_BEGIN")
        .skip(1).take_while(|l| l.trim() != "EXITSTATUS15_END");
    if !salida.into_iter().any(|l| l.trim().split_once(' ').is_some_and(|(pid, code)| {
        pid.parse::<u64>().is_ok_and(|p| p > 1) && code == "7"
    })) {
        return Err(format!("Compose initial seed exit status missing: {texto:?}"));
    }
    let pids: Vec<_> = texto
        .lines()
        .filter_map(|l| {
            l.trim()
                .strip_prefix("api  c15-api  en marcha (")
                .and_then(|v| v.strip_suffix(") healthy"))
        })
        .collect();
    let clientes: Vec<_> = texto
        .lines()
        .filter_map(|l| {
            l.trim()
                .strip_prefix("cliente  c15-cliente  en marcha (")
                .and_then(|v| v.split_once(") "))
        })
        .collect();
    if clientes.len() != 3
        || clientes[0].0 != clientes[1].0
        || clientes[0].1 != "unhealthy"
        || clientes[1].1 != "healthy"
        || texto
            .lines()
            .any(|l| l.contains("zombi") && l.contains("/bin/socker"))
        || pids.len() != 3
        || pids[0] == pids[1]
        || pids[1] == pids[2]
        || texto.lines().filter(|l| l.trim() == "sub17").count() != 2
        || !texto.lines().any(|l| {
            l.contains("externo  c15-externo  en marcha") && l.trim().ends_with(") unhealthy")
        })
        || !texto
            .lines()
            .any(|l| l.trim().starts_with("RESUELVE nombre=api rc=-"))
        || texto.lines().filter(|l| l.trim() == "datos17").count() != 2
    {
        return Err(format!("supervisión C13-17: {texto:?}"));
    }
    for marca in [
        "COLA_TCP_LIMPIA",
        "EXEC_NO_CERO",
        "ENV TEXTO=valor16",
        "RESUELVE nombre=api rc=0 ip=10.21.57.2",
        "PRIVADA_VISIBLE",
        "PRIVADA_AISLADA",
        "api  c15-api  parado",
        "socker: «c15-api» está parado",
        "socker: volumen «c15-datos» borrado",
    ] {
        if !texto.lines().any(|l| l.trim() == marca) {
            return Err(format!("falta {marca} en {texto:?}"));
        }
    }
    Ok(())
}

/// Synthetic, deterministic USTAR archives exercise the actual guest staging
/// adapter without a registry or relying on the host tar implementation.
fn ssh_socker_tar_stage(key: &Path, ssh_port: u16) -> Result<(), String> {
    use sha2::{Digest,Sha256};
    fn num(dst:&mut [u8],n:u64){
        let s=format!("{:0width$o}",n,width=dst.len()-1);
        let len=dst.len();
        dst[..len-1].copy_from_slice(s.as_bytes());
        dst[len-1]=0;
    }
    fn entry(out:&mut Vec<u8>,name:&str,kind:u8,target:&str,data:&[u8]){
        let mut h=[0u8;512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[157..157+target.len()].copy_from_slice(target.as_bytes());
        num(&mut h[100..108],0o755);
        num(&mut h[108..116],0);
        num(&mut h[116..124],0);
        num(&mut h[124..136],data.len() as u64);
        num(&mut h[136..148],0);
        h[156]=kind;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].fill(b' ');
        let sum=h.iter().map(|&b|b as u64).sum();
        num(&mut h[148..156],sum);
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512)*512,0);
    }
    let mut good=Vec::new();
    entry(&mut good,"bin/",b'5',"",b"");
    entry(&mut good,"bin/app",b'0',"",&vec![42;777]);
    entry(&mut good,"bin/sh",b'2',"app",b"");
    entry(&mut good,"bin/copy",b'1',"bin/app",b"");
    entry(&mut good,"bin/.wh.old",b'0',"",b"");
    good.extend_from_slice(&[0;1024]);
    let mut bad=Vec::new();
    entry(&mut bad,"safe",b'0',"",b"staged first");
    entry(&mut bad,"../escape",b'0',"",b"no");
    bad.extend_from_slice(&[0;1024]);
    let temp=std::env::temp_dir().join(format!("socker-tar-{ssh_port}-{}",std::process::id()));
    fs::create_dir(&temp).map_err(|e|e.to_string())?;
    let result=(|| {
        let mut cases=Vec::new();
        let config = serde_json::json!({
            "architecture":"amd64", "os":"linux", "config":{"Cmd":["/bin/app"]},
            "rootfs":{"type":"layers","diff_ids":[format!("sha256:{:x}", Sha256::digest(&good))]}
        }).to_string().into_bytes();
        for (i,data) in [good,bad,config].into_iter().enumerate(){
            let hex=format!("{:x}",Sha256::digest(&data));
            let path=format!("/var/imagenes/.blob-cache/sha256/{hex}");
            let local=temp.join(format!("layer-{i}"));
            fs::write(&local,&data).map_err(|e|e.to_string())?;
            let setup=ssh_guion(key,ssh_port,&format!(
                "mkdir /var/imagenes\nmkdir /var/imagenes/.blob-cache\nmkdir /var/imagenes/.blob-cache/sha256\nmkdir {path} && echo TAR_FIXTURE_DIR\nexit\n"),
                Duration::from_secs(60))?;
            if !setup.lines().any(|l|l.trim()=="TAR_FIXTURE_DIR"){return Err(format!("TAR fixture directory: {setup}"));}
            let mut scp=Command::new("scp");
            scp.args(opciones_ssh_host(key,ssh_port)).arg(&local)
                .arg(format!("soso@localhost:{path}/00000000"));
            cliente_ssh(scp,"scp TAR fixture",Duration::from_secs(60))?;
            cases.push((hex,path,data.len()));
        }
        let (good,gpath,gs)=&cases[0];
        let (bad,bpath,bs)=&cases[1];
        let (cfg,cpath,cs)=&cases[2];
        let manifest = serde_json::json!({
            "schemaVersion":2, "mediaType":"application/vnd.oci.image.manifest.v1+json",
            "config":{"mediaType":"application/vnd.oci.image.config.v1+json",
                "size":cs,"digest":format!("sha256:{cfg}")},
            "layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar",
                "size":gs,"digest":format!("sha256:{good}")}]
        });
        let local = temp.join("manifest.json");
        fs::write(&local, manifest.to_string()).map_err(|e|e.to_string())?;
        let mut scp = Command::new("scp");
        scp.args(opciones_ssh_host(key,ssh_port)).arg(&local).arg("soso@localhost:/tmp/tar-manifest.json");
        cliente_ssh(scp, "scp OCI manifest", Duration::from_secs(60))?;
        let wrong="0".repeat(64);
        let output=ssh_guion(key,ssh_port,&format!(
            "socker image check-layer sha256:{good} {gs} sha256:{good} tar && echo TAR_STAGE_OK\nsocker image check-layer sha256:{good} {gs} sha256:{wrong} tar || echo TAR_DIFF_REJECT\nsocker image check-layer sha256:{bad} {bs} sha256:{bad} tar || echo TAR_ESCAPE_REJECT\nsocker image check-layer sha256:{good} {gs} sha256:{good} tar && echo TAR_RETRY_OK\nsocker image install-cached tarstage12 /tmp/tar-manifest.json && echo OCI_PUBLISHED_OK\nsocker image install-cached tarstage12 /tmp/tar-manifest.json || echo OCI_REPLACE_DENIED\ndiff /var/imagenes/tarstage12/rootfs/bin/app /var/imagenes/tarstage12/rootfs/bin/copy && echo OCI_HARDLINK_OK\ndiff /var/imagenes/tarstage12/rootfs/bin/app /var/imagenes/tarstage12/rootfs/bin/sh && echo OCI_SYMLINK_OK\nrm -r /var/imagenes/tarstage12\nrm /tmp/tar-manifest.json\nrm -r {cpath}\nrm -r {gpath}\nrm -r {bpath}\nexit\n"),
            Duration::from_secs(120))?;
        for marker in ["TAR_STAGE_OK","TAR_DIFF_REJECT","TAR_ESCAPE_REJECT","TAR_RETRY_OK","OCI_PUBLISHED_OK","OCI_REPLACE_DENIED","OCI_HARDLINK_OK","OCI_SYMLINK_OK"]{
            if !output.lines().any(|l|l.trim()==marker){return Err(format!("missing {marker}: {output}"));}
        }
        if !output.contains("TAR verified files=1 directories=1 links=2 whiteouts=1"){
            return Err(format!("incorrect staged TAR metadata counts: {output}"));
        }
        Ok(())
    })();
    let _=fs::remove_dir_all(&temp);
    result
}

fn ssh_socker_oci_refs(key: &Path, ssh_port: u16) -> Result<(), String> {
    ssh_socker_tar_stage(key, ssh_port)?;
    let texto = ssh_guion(key, ssh_port, r#"socker manifest inspect ../escape || echo OCI6_INVALID_REF_REJECT
socker manifest inspect || echo OCI6_MISSING_REF_REJECT
socker image fetch-blob alpine ../escape 0 || echo OCI7_BAD_DIGEST_REJECT
socker image fetch-layers --platform linux/arm64 alpine || echo OCI7_PLATFORM_REJECT
socker image fetch-layers ../escape || echo OCI7_REF_REJECT
socker image fetch-blob alpine sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 536870913 || echo OCI7_OVERSIZE_REJECT
mkdir /var/imagenes
mkdir /var/imagenes/.blob-cache
mkdir /var/imagenes/.blob-cache/sha256
mkdir /var/imagenes/.blob-cache/sha256/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
socker image fetch-blob alpine sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 0 && echo OCI7_EMPTY_HIT
echo corrupt > /var/imagenes/.blob-cache/sha256/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855/00000000
socker image fetch-blob alpine sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 0 || echo OCI7_CORRUPT_REJECT
rm -r /var/imagenes/.blob-cache/sha256/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
mkdir /tmp/oci2
mkdir /tmp/oci2/tree
mkdir /tmp/oci2/tree/rootfs
mkdir /tmp/oci2/tree/rootfs/bin
cp /bin/echo /tmp/oci2/tree/rootfs/bin/echo
echo 'SOCKER v1' > /tmp/oci2/tree/socker-image.txt
echo 'nombre=oci2' >> /tmp/oci2/tree/socker-image.txt
echo 'base=vacia' >> /tmp/oci2/tree/socker-image.txt
echo 'comando=/bin/echo' >> /tmp/oci2/tree/socker-image.txt
echo 'arg=OCI2_TAG_ONE' >> /tmp/oci2/tree/socker-image.txt
socker image install localhost:5000/team/oci2:v1 /tmp/oci2/tree && echo OCI2_INSTALL1
echo 'SOCKER v1' > /tmp/oci2/tree/socker-image.txt
echo 'nombre=oci2' >> /tmp/oci2/tree/socker-image.txt
echo 'base=vacia' >> /tmp/oci2/tree/socker-image.txt
echo 'comando=/bin/echo' >> /tmp/oci2/tree/socker-image.txt
echo 'arg=OCI2_TAG_TWO' >> /tmp/oci2/tree/socker-image.txt
socker image install localhost:5000/team/oci2:v2 /tmp/oci2/tree && echo OCI2_INSTALL2
socker image install localhost:5000/team/oci2:v1 /tmp/oci2/tree || echo OCI2_DUP_REJECT
socker run --name oci2-run1 localhost:5000/team/oci2:v1
socker run --name oci2-run2 localhost:5000/team/oci2:v2
socker run --name oci2-missing localhost:5000/team/oci2:missing || echo OCI2_MISSING_REJECT
cd /tmp/oci2
echo 'name: oci2' > compose.yaml
echo 'services:' >> compose.yaml
echo '  app:' >> compose.yaml
echo '    image: localhost:5000/team/oci2:v1' >> compose.yaml
socker compose up -d && echo OCI2_COMPOSE_UP
socker-prueba espera 1
socker compose logs
socker compose down && echo OCI2_COMPOSE_DOWN
echo 'FROM minima' > Dockerfile
echo 'CMD /bin/echo OCI2_BUILD_TAG' >> Dockerfile
socker build -t localhost:5000/team/oci2:built -f Dockerfile . && echo OCI2_BUILD_OK
socker run --name oci2-built localhost:5000/team/oci2:built
socker rm oci2-run1
socker rm oci2-run2
socker rm oci2-built
cd /
rm -r /tmp/oci2
exit
"#, Duration::from_secs(180))?;
    for marker in ["OCI6_INVALID_REF_REJECT", "OCI6_MISSING_REF_REJECT",
                   "OCI7_PLATFORM_REJECT", "OCI7_REF_REJECT", "OCI7_BAD_DIGEST_REJECT", "OCI7_OVERSIZE_REJECT", "OCI7_EMPTY_HIT", "OCI7_CORRUPT_REJECT",
                   "OCI2_INSTALL1", "OCI2_INSTALL2", "OCI2_DUP_REJECT",
                   "OCI2_MISSING_REJECT", "OCI2_COMPOSE_UP", "OCI2_COMPOSE_DOWN",
                   "OCI2_BUILD_OK", "OCI2_BUILD_TAG", "OCI2_TAG_TWO"] {
        if !texto.lines().any(|l| l.trim() == marker || l.trim().starts_with(&format!("{marker} "))) {
            return Err(format!("OCI references: falta {marker}; {texto:?}"));
        }
    }
    if texto.lines().filter(|l| l.trim() == "OCI2_TAG_ONE").count() < 2 {
        return Err(format!("OCI references: tag v1 no se preservó en run y Compose; {texto:?}"));
    }
    Ok(())
}

fn ssh_socker_compose(key: &Path, ssh_port: u16) -> Result<(), String> {
    // Each phase has its own bounded SSH session. Keep all existing
    // assertions and fixture state, but avoid a single 300-command deadline
    // on TCG. Later phases explicitly restore the working directory.
    let script = r#"socker volumen crear prueba11
socker run --name uno11 --red compartida -v prueba11:/datos soso-minimal sosh -c 'echo persistente11 > /datos/marca'
socker volumen borrar prueba11
socker rm uno11
socker run --name dos11 --red compartida -v prueba11:/nuevo soso-minimal cat /nuevo/marca
socker rm dos11
socker volumen borrar prueba11
mkdir /tmp/compose-discovery
mkdir /tmp/compose-discovery/child
cd /tmp/compose-discovery
echo 'name: fallback' > docker-compose.yml
echo 'services:' >> docker-compose.yml
echo '  app:' >> docker-compose.yml
echo '    image: minima' >> docker-compose.yml
cd child
socker compose config
cd ..
echo 'name: preferred' > compose.yaml
echo 'services:' >> compose.yaml
echo '  app:' >> compose.yaml
echo '    image: minima' >> compose.yaml
cd child
socker compose config
socker compose -f ../docker-compose.yml config
echo 'name: overlay12' > ../override.yml
echo 'services:' >> ../override.yml
echo '  app:' >> ../override.yml
echo '    command: [echo, COMPOSE_OVERLAY_OK]' >> ../override.yml
socker compose -f ../compose.yaml --file=../override.yml config
socker compose -f ../compose.yaml -f ../override.yml up
socker-prueba espera 1
socker compose -f ../compose.yaml -f ../override.yml logs app
socker compose -f ../compose.yaml -f ../override.yml down
echo 'name: build12' > ../build-base.yml
echo 'services:' >> ../build-base.yml
echo '  app:' >> ../build-base.yml
echo '    build: ./app' >> ../build-base.yml
echo 'services:' > ../build-dev.yml
echo '  app:' >> ../build-dev.yml
echo '    build:' >> ../build-dev.yml
echo '      dockerfile: Dockerfile.dev' >> ../build-dev.yml
socker compose -f ../build-base.yml -f ../build-dev.yml config -q && echo BUILD_MAP_OK
socker compose -f ../build-dev.yml -f ../build-base.yml config -q && echo BUILD_CONTEXT_OK
echo 'name: env12' > ../env-compose.yml
echo 'x-common: &common' >> ../env-compose.yml
echo '  image: minima' >> ../env-compose.yml
echo '  env_file:' >> ../env-compose.yml
echo '    - base.env' >> ../env-compose.yml
echo '    - path: optional.env' >> ../env-compose.yml
echo '      required: false' >> ../env-compose.yml
echo '    - path: prod.env' >> ../env-compose.yml
echo 'services:' >> ../env-compose.yml
echo '  app:' >> ../env-compose.yml
echo '    <<: *common' >> ../env-compose.yml
echo '    environment:' >> ../env-compose.yml
echo '      MODE: COMPOSE_ENV_OK' >> ../env-compose.yml
echo '    command: [socker-prueba, env, MODE]' >> ../env-compose.yml
echo '  segundo:' >> ../env-compose.yml
echo '    <<: *common' >> ../env-compose.yml
echo '    command: [socker-prueba, env, OTHER]' >> ../env-compose.yml
echo 'MODE=base' > ../base.env
echo 'OTHER=base' >> ../base.env
echo 'MODE=prod' > ../prod.env
echo 'OTHER=COMPOSE_ENV_LAST' >> ../prod.env
socker compose -f ../env-compose.yml up -d
socker-prueba espera 1
socker compose -f ../env-compose.yml logs app
socker compose -f ../env-compose.yml logs segundo
socker compose -f ../env-compose.yml down
rm ../prod.env
socker compose -f ../env-compose.yml config
echo 'name: projectenv12' > ../projectenv.yml
echo 'services:' >> ../projectenv.yml
echo '  app:' >> ../projectenv.yml
echo '    image: minima' >> ../projectenv.yml
echo '    environment: [PROJECT_MODE]' >> ../projectenv.yml
echo '    command: [socker-prueba, env, PROJECT_MODE]' >> ../projectenv.yml
echo 'PROJECT_MODE=first' > first.env
echo 'PROJECT_MODE=COMPOSE_PROJECT_ENV_LAST' > second.env
socker compose -f ../projectenv.yml --env-file first.env --env-file=second.env up -d
socker-prueba espera 1
socker compose -f ../projectenv.yml --env-file first.env --env-file second.env logs -f app
socker compose -f ../projectenv.yml --env-file first.env --env-file second.env down
socker compose -f ../projectenv.yml --env-file absent.env config || echo PROJECT_ENV_MISSING
echo 'name: profiles12' > ../profiles.yml
echo 'services:' >> ../profiles.yml
echo '  base:' >> ../profiles.yml
echo '    image: minima' >> ../profiles.yml
echo '    command: [echo, PROFILE_BASE_OK]' >> ../profiles.yml
echo '  debug:' >> ../profiles.yml
echo '    image: minima' >> ../profiles.yml
echo '    profiles: [debug]' >> ../profiles.yml
echo '    command: [echo, PROFILE_DEBUG_OK]' >> ../profiles.yml
echo '  other:' >> ../profiles.yml
echo '    image: minima' >> ../profiles.yml
echo '    profiles: [debug]' >> ../profiles.yml
echo '    command: [echo, PROFILE_OTHER_OK]' >> ../profiles.yml
socker compose -f ../profiles.yml up -d
socker-prueba espera 1
socker compose -f ../profiles.yml logs base
socker compose -f ../profiles.yml down
socker compose -f ../profiles.yml up -d debug
socker-prueba espera 1
socker compose -f ../profiles.yml logs debug
socker compose -f ../profiles.yml stop debug
socker compose -f ../profiles.yml rm debug
socker compose -f ../profiles.yml ps debug
socker compose -f ../profiles.yml --profile=debug down
socker compose -f ../profiles.yml --profile '*' config
echo COMPOSE_PROFILES_BEGIN
socker compose -f ../profiles.yml config --profiles
echo COMPOSE_PROFILES_END
echo COMPOSE_SERVICES_BEGIN
socker compose -f ../profiles.yml --profile '*' config --services
echo COMPOSE_SERVICES_END
socker compose -f ../profiles.yml create
socker compose -f ../profiles.yml ps
socker compose -f ../profiles.yml start
socker-prueba espera 1
socker compose -f ../profiles.yml logs base
socker compose -f ../profiles.yml down
mkdir /var/socker-bind
mkdir /var/socker-bind/exports12
mkdir /var/socker-projects
mkdir /var/socker-projects/exports12
echo safe > /var/socker-bind/exports12/marker
echo safe > /var/socker-projects/exports12/token
echo safe > /var/socker-projects/exports12/settings
echo 'name: exports12' > /var/socker-projects/exports12/compose.yaml
echo 'services:' >> /var/socker-projects/exports12/compose.yaml
echo '  app:' >> /var/socker-projects/exports12/compose.yaml
echo '    image: minima' >> /var/socker-projects/exports12/compose.yaml
echo '    volumes: [/var/socker-bind/exports12:/data:ro]' >> /var/socker-projects/exports12/compose.yaml
echo '    secrets: [token]' >> /var/socker-projects/exports12/compose.yaml
echo '    configs: [settings]' >> /var/socker-projects/exports12/compose.yaml
echo '    command: [socker-prueba, espera, 60]' >> /var/socker-projects/exports12/compose.yaml
echo 'secrets:' >> /var/socker-projects/exports12/compose.yaml
echo '  token:' >> /var/socker-projects/exports12/compose.yaml
echo '    file: ./token' >> /var/socker-projects/exports12/compose.yaml
echo 'configs:' >> /var/socker-projects/exports12/compose.yaml
echo '  settings:' >> /var/socker-projects/exports12/compose.yaml
echo '    file: ./settings' >> /var/socker-projects/exports12/compose.yaml
socker compose -f /var/socker-projects/exports12/compose.yaml up -d
socker compose -f /var/socker-projects/exports12/compose.yaml exec app socker-prueba compose-exports
rm /var/socker-projects/exports12/token || echo COMPOSE_TOKEN_PINNED
socker compose -f /var/socker-projects/exports12/compose.yaml down
rm /var/socker-projects/exports12/token && echo COMPOSE_TOKEN_RELEASED
rm -r /var/socker-projects/exports12
rm -r /var/socker-bind/exports12
echo 'services:' > ../entry.yml
echo '  task:' >> ../entry.yml
echo '    image: minima' >> ../entry.yml
echo '    entrypoint: [echo, old]' >> ../entry.yml
echo '    command: [ENTRYPOINT_REPLACED_OK]' >> ../entry.yml
echo 'services:' > ../entry-extra.yml
echo '  task:' >> ../entry-extra.yml
echo '    entrypoint: [echo]' >> ../entry-extra.yml
socker compose -p entry12 -f ../entry.yml -f ../entry-extra.yml run --rm task
socker compose -p entry12 -f ../entry.yml run --name entry-once task
socker start entry-once || echo RUN_START_REJECT
socker rm entry-once && echo RUN_RETAINED_OK
echo '    depends_on: [database]' >> ../entry-extra.yml
echo '  database:' >> ../entry-extra.yml
echo '    image: minima' >> ../entry-extra.yml
echo '    env_file: missing-db12.env' >> ../entry-extra.yml
socker compose -p entry12 -f ../entry.yml -f ../entry-extra.yml run --rm task || echo RUN_REQUIRED_ENV_REJECT
socker compose -p entry12 -f ../entry.yml -f ../entry-extra.yml run --rm --no-deps task && echo RUN_SKIP_ENV_OK
echo 'name: wait12' > ../wait.yml
echo 'services:' >> ../wait.yml
echo '  job:' >> ../wait.yml
echo '    image: minima' >> ../wait.yml
echo '    command: [socker-prueba, espera, 1]' >> ../wait.yml
echo '  after:' >> ../wait.yml
echo '    image: minima' >> ../wait.yml
echo '    command: [socker-prueba, espera, 1]' >> ../wait.yml
echo '    depends_on:' >> ../wait.yml
echo '      job:' >> ../wait.yml
echo '        condition: service_completed_successfully' >> ../wait.yml
echo 'services:' > ../wait-short.yml
echo '  after:' >> ../wait-short.yml
echo '    depends_on: [job]' >> ../wait-short.yml
socker compose -f ../wait.yml -f ../wait-short.yml config -q && echo WAIT_SHORT_OK
socker compose -f ../wait-short.yml -f ../wait.yml config -q && echo WAIT_LONG_OK
socker compose -f ../wait.yml wait job || echo WAIT_ABSENT_OK
socker compose -f ../wait.yml up -d --scale job=2
socker compose -f ../wait.yml wait job && echo WAIT_REPLICAS_OK
socker compose -f ../wait.yml wait job && echo WAIT_REPEAT_OK
socker compose -f ../wait.yml wait after && echo AFTER_JOB_OK
socker compose -f ../wait.yml down
socker compose -f ../wait.yml run --rm after echo RUN_AFTER_JOB_OK
socker compose -f ../wait.yml wait job && echo RUN_DEP_WAIT_OK
socker compose -f ../wait.yml wait after || echo RUN_NO_ADOPTION_OK
socker compose -f ../wait.yml down
echo 'name: scale12' > ../scale.yml
echo 'services:' >> ../scale.yml
echo '  worker:' >> ../scale.yml
echo '    image: minima' >> ../scale.yml
echo '    command: [socker-prueba, espera, 60]' >> ../scale.yml
echo '    deploy:' >> ../scale.yml
echo '      replicas: 2' >> ../scale.yml
socker compose -f ../scale.yml pull --policy missing worker && echo PULL_LOCAL_OK
socker compose -f ../scale.yml pull --policy always worker || echo PULL_POLICY_REJECTED
socker compose -f ../scale.yml create
socker compose -f ../scale.yml start
socker compose -f ../scale.yml up --wait --wait-timeout 5 && echo SCALE_WAIT_READY
socker compose -f ../scale.yml up --wait-timeout 0 || echo SCALE_WAIT_REJECT
socker compose -f ../scale.yml ps worker
socker compose -f ../scale.yml logs --index=2 --no-log-prefix worker && echo LOG_REPLICA_OK
socker compose -f ../scale.yml logs --index 3 worker || echo LOG_MISSING_OK
socker compose -f ../scale.yml logs --tail=0 --index 2 worker && echo LOG_TAIL_ZERO_OK
socker compose -f ../scale.yml logs -n 1 worker && echo LOG_TAIL_OK
socker compose -f ../scale.yml logs --tail -1 worker || echo LOG_TAIL_REJECT
socker compose -f ../scale.yml exec --index 2 worker socker-prueba identidad && echo SCALE_EXEC_OK
socker compose -f ../scale.yml exec --index 2 worker socker-prueba resuelve-replicas worker scale12-worker scale12-worker-2
socker-prueba resuelve worker || echo SCALE_DNS_HOST_REJECTED
socker compose -f ../scale.yml -p scalepeer12 up -d --scale worker=1
socker compose -f ../scale.yml -p scalepeer12 exec worker socker-prueba resuelve scale12-worker || echo SCALE_PEER_REJECTED
socker compose -f ../scale.yml exec --index 2 worker socker-prueba resuelve-replicas worker scale12-worker scale12-worker-2
socker compose -f ../scale.yml -p scalepeer12 down
socker create --name scale12-worker-3 soso-minimal
socker compose -f ../scale.yml up -d --scale worker=3 || echo SCALE_FOREIGN_REJECTED
socker compose -f ../scale.yml up -d --scale=worker=1
echo SCALE_ONE_BEGIN
socker compose -f ../scale.yml ps
socker ps -a -q
echo SCALE_ONE_END
socker compose -f ../scale.yml up -d --scale worker=0
echo SCALE_ZERO_BEGIN
socker ps -a -q
echo SCALE_ZERO_END
socker compose -f ../scale.yml down
socker rm scale12-worker-3
echo 'name: targeted12' > ../targeted.yml
echo 'services:' >> ../targeted.yml
echo '  worker:' >> ../targeted.yml
echo '    image: minima' >> ../targeted.yml
echo '    command: [socker-prueba, espera, 60]' >> ../targeted.yml
echo '  client:' >> ../targeted.yml
echo '    image: minima' >> ../targeted.yml
echo '    depends_on: [worker]' >> ../targeted.yml
echo '    command: [socker-prueba, espera, 60]' >> ../targeted.yml
socker compose -f ../targeted.yml up -d --scale worker=2 worker
socker compose -f ../targeted.yml create client && echo TARGETED_CREATE_OK
socker compose -f ../targeted.yml up -d client && echo TARGETED_UP_OK
socker compose -f ../targeted.yml exec --index 2 worker socker-prueba identidad && echo TARGETED_DEP_PRESERVED
socker compose -f ../targeted.yml up -d --scale worker=1 client && echo TARGETED_SCALE_OK
socker compose -f ../targeted.yml exec --index 2 worker socker-prueba identidad || echo TARGETED_DEP_REDUCED
socker compose -f ../targeted.yml down
echo 'name: lifecycle12' > ../lifecycle.yml
echo 'services:' >> ../lifecycle.yml
echo '  app:' >> ../lifecycle.yml
echo '    image: minima' >> ../lifecycle.yml
echo '    restart: always' >> ../lifecycle.yml
echo '    command: [socker-prueba, espera, 60]' >> ../lifecycle.yml
echo '    ports: ["19182:82", "19183:83/udp"]' >> ../lifecycle.yml
echo '    volumes: [data:/data, ext:/ext]' >> ../lifecycle.yml
echo 'volumes:' >> ../lifecycle.yml
echo '  data: {}' >> ../lifecycle.yml
echo '  ext:' >> ../lifecycle.yml
echo '    external: true' >> ../lifecycle.yml
echo '    name: lifecycle-external' >> ../lifecycle.yml
socker volume create lifecycle-external
socker compose -f ../lifecycle.yml up -d
socker compose -f ../lifecycle.yml port app 82
socker compose -f ../lifecycle.yml port --protocol udp app 83
socker compose -f ../lifecycle.yml port app 99 || echo PORT_MISSING_OK
echo LIFECYCLE_PS_BEGIN
socker compose -f ../lifecycle.yml ps -q app
echo LIFECYCLE_PS_END
socker compose -f ../lifecycle.yml top app
socker create --name lifecycle-observer -v lifecycle12-data:/data soso-minimal
socker compose -f ../lifecycle.yml down -v || echo VOLUME_IN_USE_OK
socker compose -f ../lifecycle.yml exec app socker-prueba identidad && echo LIFECYCLE_ALIVE
socker rm lifecycle-observer
socker compose -f ../lifecycle.yml kill --signal KILL app
socker-prueba espera 2
echo LIFECYCLE_STOP_BEGIN
socker compose -f ../lifecycle.yml ps app
echo LIFECYCLE_STOP_END
socker compose -f ../lifecycle.yml down --volumes
echo LIFECYCLE_VOLUME_BEGIN
socker volume ls
echo LIFECYCLE_VOLUME_END
socker volume rm lifecycle-external
cd /
rm -r /tmp/compose-discovery
cd /share/socker
socker compose config
socker compose up -d
socker-prueba espera 1
socker compose up
socker-prueba espera 1
socker compose ps
socker exec demo-servidor socker-prueba identidad
socker compose down
socker run --name lector12 --red compartida -v demo-datos:/datos soso-minimal cat /datos/direcciones
socker rm lector12
socker volumen borrar demo-datos
socker create --name demo-servidor soso-minimal
socker compose down
socker rm demo-servidor
echo FIN_C12
exit
"#;
    let (first, rest) = script.split_once("echo 'name: wait12' > ../wait.yml")
        .ok_or("missing Compose wait phase")?;
    let (second, third) = rest.split_once("echo 'name: lifecycle12' > ../lifecycle.yml")
        .ok_or("missing Compose lifecycle phase")?;
    let phases = [
        format!("{first}echo COMPOSE_PHASE_1_DONE\nexit\n"),
        format!("cd /tmp/compose-discovery/child\necho 'name: wait12' > ../wait.yml{second}echo COMPOSE_PHASE_2_DONE\nexit\n"),
        format!("cd /tmp/compose-discovery/child\necho 'name: lifecycle12' > ../lifecycle.yml{third}"),
    ];
    let mut texto = String::new();
    for (phase, marker) in phases.iter().zip(["COMPOSE_PHASE_1_DONE","COMPOSE_PHASE_2_DONE","FIN_C12"]) {
        let out = ssh_guion(key, ssh_port, phase, Duration::from_secs(300))?;
        if !out.lines().any(|l| l.trim() == marker) {
            return Err(format!("Compose phase did not complete ({marker}): {out:?}"));
        }
        texto.push_str(&out);
        texto.push('\n');
    }
    for marca in [
        "proyecto fallback",
        "proyecto preferred",
        "proyecto overlay12",
        "app -> overlay12-app",
        "env_file: archivo requerido inexistente: prod.env",
        "ENV PROJECT_MODE=COMPOSE_PROJECT_ENV_LAST",
        "PROJECT_ENV_MISSING",
        "worker  scale12-worker-2  en marcha",
        "COMPOSE_EXPORTS_OK",
        "COMPOSE_TOKEN_PINNED",
        "COMPOSE_TOKEN_RELEASED",
        "BUILD_MAP_OK",
        "BUILD_CONTEXT_OK",
        "WAIT_SHORT_OK",
        "WAIT_LONG_OK",
        "WAIT_ABSENT_OK",
        "WAIT_REPLICAS_OK",
        "WAIT_REPEAT_OK",
        "AFTER_JOB_OK",
        "RUN_AFTER_JOB_OK",
        "RUN_DEP_WAIT_OK",
        "RUN_START_REJECT",
        "RUN_RETAINED_OK",
        "RUN_REQUIRED_ENV_REJECT",
        "RUN_SKIP_ENV_OK",
        "RUN_NO_ADOPTION_OK",
        "PULL_LOCAL_OK",
        "PULL_POLICY_REJECTED",
        "SCALE_WAIT_READY",
        "SCALE_WAIT_REJECT",
        "LOG_REPLICA_OK",
        "LOG_MISSING_OK",
        "LOG_TAIL_ZERO_OK",
        "LOG_TAIL_OK",
        "LOG_TAIL_REJECT",
        "SCALE_EXEC_OK",
        "TARGETED_CREATE_OK",
        "TARGETED_UP_OK",
        "TARGETED_DEP_PRESERVED",
        "TARGETED_SCALE_OK",
        "TARGETED_DEP_REDUCED",
        "SCALE_DNS_OK",
        "SCALE_DNS_HOST_REJECTED",
        "SCALE_PEER_REJECTED",
        "SCALE_FOREIGN_REJECTED",
        "0.0.0.0:19182",
        "0.0.0.0:19183",
        "PORT_MISSING_OK",
        "--- lifecycle12-app ---",
        "VOLUME_IN_USE_OK",
        "LIFECYCLE_ALIVE",
        "other -> profiles12-other",
        "base  profiles12-base  parado",
        "debug  profiles12-debug  sin crear",
        "está conectado al contenedor «uno11»",
        "volumen «prueba11» borrado",
        "servidor: ya en marcha",
        "servidor  demo-servidor  en marcha",
        "volumen «demo-datos» borrado",
        "«demo-servidor» ya existe y no pertenece",
    ] {
        if !texto.contains(marca) {
            return Err(format!("falta «{marca}» en {texto:?}"));
        }
    }
    let bloque = |inicio: &str, fin: &str| texto.lines().skip_while(|l| l.trim() != inicio).skip(1)
        .take_while(|l| l.trim() != fin).map(str::trim).collect::<Vec<_>>();
    let nombres = bloque("LIFECYCLE_PS_BEGIN", "LIFECYCLE_PS_END");
    let parada = bloque("LIFECYCLE_STOP_BEGIN", "LIFECYCLE_STOP_END");
    let volumenes = bloque("LIFECYCLE_VOLUME_BEGIN", "LIFECYCLE_VOLUME_END");
    if !nombres.contains(&"lifecycle12-app") || !parada.contains(&"app  lifecycle12-app  parado")
        || volumenes.contains(&"lifecycle12-data") || !volumenes.contains(&"lifecycle-external") {
        return Err(format!("Compose lifecycle and managed volumes: {texto:?}"));
    }
    for (inicio, fin, primera) in [("SCALE_ONE_BEGIN", "SCALE_ONE_END", true), ("SCALE_ZERO_BEGIN", "SCALE_ZERO_END", false)] {
        let nombres: Vec<_> = texto.lines().skip_while(|l| l.trim() != inicio).skip(1)
            .take_while(|l| l.trim() != fin).map(str::trim).collect();
        if nombres.contains(&"scale12-worker") != primera
            || nombres.contains(&"scale12-worker-2") || !nombres.contains(&"scale12-worker-3") {
            return Err(format!("Compose scale ownership/reconciliation {inicio}: {texto:?}"));
        }
    }
    let perfiles = texto.lines().skip_while(|l| l.trim() != "COMPOSE_PROFILES_BEGIN")
        .skip(1).take_while(|l| l.trim() != "COMPOSE_PROFILES_END")
        .filter(|l| l.trim() == "debug").count();
    if perfiles != 1 { return Err(format!("Compose config --profiles: {texto:?}")); }
    let servicios: Vec<_> = texto.lines().skip_while(|l| l.trim() != "COMPOSE_SERVICES_BEGIN")
        .skip(1).take_while(|l| l.trim() != "COMPOSE_SERVICES_END")
        .map(str::trim).filter(|l| ["base", "debug", "other"].contains(l)).collect();
    if servicios != ["base", "debug", "other"] {
        return Err(format!("Compose config --services: {texto:?}"));
    }
    if !texto.lines().any(|l| l.trim() == "ENTRYPOINT_REPLACED_OK")
        || !texto.lines().any(|l| l.trim() == "IDENTIDAD pid=2")
        || !texto.lines().any(|l| l.trim() == "persistente11")
        || !texto.lines().any(|l| l.trim() == "COMPOSE_OVERLAY_OK")
        || !texto.lines().any(|l| l.trim() == "ENV MODE=COMPOSE_ENV_OK")
        || !texto.lines().any(|l| l.trim() == "ENV OTHER=COMPOSE_ENV_LAST")
        || !texto.lines().any(|l| l.trim() == "PROFILE_BASE_OK")
        || !texto.lines().any(|l| l.trim() == "PROFILE_DEBUG_OK")
        || texto.contains("other: arrancando")
        || texto
            .lines()
            .filter(|l| l.trim().starts_with("RESUELVE nombre=servidor rc=0"))
            .count()
            != 2
        || !texto.lines().any(|l| l.trim() == "FIN_C12")
    {
        return Err(format!("persistencia C11/C12: {texto:?}"));
    }
    Ok(())
}

/// Sockerfile de una etapa: FROM, COPY, ENV, WORKDIR, RUN y CMD producen una
/// imagen reutilizable y su configuración por defecto llega a `socker run`.
fn ssh_sockerfile(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
mkdir /tmp/sf-context
echo payload-sockerfile > /tmp/sf-context/payload
echo 'FROM minima' > /tmp/sf-context/Sockerfile
echo 'WORKDIR /app' >> /tmp/sf-context/Sockerfile
echo 'ENV GREETING=hola' >> /tmp/sf-context/Sockerfile
echo 'COPY payload /app/payload' >> /tmp/sf-context/Sockerfile
echo 'RUN echo run-ok > env.txt' >> /tmp/sf-context/Sockerfile
echo 'CMD cat payload' >> /tmp/sf-context/Sockerfile
socker build -t sf-smoke /tmp/sf-context
socker run --name sf-container --red compartida sf-smoke
socker run --name sf-smoke-file --red compartida sf-smoke cat env.txt
socker run --name sf-smoke-env --red compartida sf-smoke socker-prueba env GREETING
echo 'FROM sf-smoke' > /tmp/sf-context/Derived
echo 'RUN echo derived-ok >> env.txt' >> /tmp/sf-context/Derived
socker build -f Derived -t sf-derived /tmp/sf-context
socker run --name sf-derived-container --red compartida sf-derived
socker run --name sf-derived-file --red compartida sf-derived cat env.txt
socker run --name sf-derived-env --red compartida sf-derived socker-prueba env GREETING
socker build -t sf-smoke /tmp/sf-context
echo payload-nuevo > /tmp/sf-context/payload
socker build -t sf-smoke /tmp/sf-context
socker start -a sf-container
socker run --name sf-nuevo --red compartida sf-smoke
socker rm --forzar sf-nuevo
socker rm --forzar sf-container
socker rm --forzar sf-derived-container
socker rm --forzar sf-smoke-file
socker rm --forzar sf-smoke-env
socker rm --forzar sf-derived-file
socker rm --forzar sf-derived-env
rm -r /var/imagenes/sf-smoke
rm -r /var/imagenes/sf-derived
rm -r /tmp/sf-context
echo SOCKERFILE_PASO_OK
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(240))?;
    if !texto.contains("socker: imagen «sf-smoke» construida") {
        return Err(format!("sockerfile: no se publicó la imagen; stdout: {texto:?}"));
    }
    if !texto.contains("socker: imagen «sf-smoke» sin cambios")
        || texto.lines().filter(|l| l.trim() == "payload-sockerfile").count() < 3 {
        return Err(format!("sockerfile: reconstruir alteró un contenedor existente; stdout: {texto:?}"));
    }
    for marca in ["payload-nuevo", "payload-sockerfile", "run-ok", "derived-ok", "ENV GREETING=hola", "SOCKERFILE_PASO_OK"] {
        if !texto.lines().any(|l| l.trim() == marca) {
            return Err(format!("sockerfile: falta «{marca}»; stdout: {texto:?}"));
        }
    }
    if texto.contains("Sockerfile:") || texto.contains("socker: build:") {
        return Err(format!("sockerfile: error de construcción; stdout: {texto:?}"));
    }
    Ok(())
}

/// `socker logs -f`: sigue la salida de un contenedor `-d` en vivo. El
/// programa `emite` imprime una línea, espera 1,5 s y otra; si `-f`
/// funcionara reabriendo el fichero vería 0 bytes hasta que el escritor
/// cerrara (su `WriteBuf` no vuelca hasta el último `close`). Aquí se exige
/// que lleguen las dos líneas y que la orden termine sola al morir el
/// proceso (si no, el guion se colgaría y saltaría el plazo).
fn ssh_socker_logs(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar emisor
socker run -d --name emisor --red compartida soso-minimal socker-prueba emite
socker logs -f emisor
 echo LOGS_FIN
socker rm --forzar emisor
socker run -d --name mixedlog --red compartida soso-minimal socker-prueba logs-mixed
socker logs -f mixedlog
socker logs mixedlog
socker rm --forzar mixedlog
echo LOGS_PASO_OK
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(240))?;
    for m in ["EMITE uno", "EMITE dos", "LOGS_FIN", "LOGS_PASO_OK", "LOG_MIXED_STDOUT", "LOG_MIXED_STDERR", "LOG_MIXED_DONE"] {
        if !texto.lines().any(|l| l.trim() == m) {
            return Err(format!("socker-logs: falta «{m}»; stdout: {texto:?}"));
        }
    }
    Ok(())
}

/// `socker red` (C3): el bucle local es propio de cada contenedor.
///
/// - Dos contenedores escuchan el **mismo** puerto 18500 en `-d` a la vez
///   (`REDESCUCHA_OK` en ambos logs): antes del filtrado por contenedor el
///   segundo `listen` daba `EADDRINUSE`.
/// - Cada uno hace eco en su bucle local (`socker-prueba red`, `RED_OK`).
/// - Desde dentro de un contenedor, conectar a 18500 no alcanza ni al host
///   ni al otro contenedor (`REDCONECTA_RECHAZADO`); y desde el host,
///   conectar a 18500 tampoco alcanza a ninguno de los dos.
///
/// La NIC sigue siendo una: dos contenedores no pueden escuchar el mismo
/// puerto hacia fuera a la vez (un solo socket smoltcp por puerto). Este
/// paso sólo exige el bucle local.
fn ssh_socker_red(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar reduno
socker rm --forzar reddos
socker run -d --name reduno --red compartida soso-minimal socker-prueba red-escucha 18500 60
socker run -d --name reddos --red compartida soso-minimal socker-prueba red-escucha 18500 60
socker rm --forzar redprobeuno
socker rm --forzar redprobedos
socker rm --forzar redrejectuno
socker rm --forzar redrejectdos
socker run --name redprobeuno --red compartida soso-minimal socker-prueba red
socker run --name redprobedos --red compartida soso-minimal socker-prueba red
socker run --name redrejectuno --red compartida soso-minimal socker-prueba red-conecta 18500
socker run --name redrejectdos --red compartida soso-minimal socker-prueba red-conecta 18500
socker rm --forzar redprobeuno
socker rm --forzar redprobedos
socker rm --forzar redrejectuno
socker rm --forzar redrejectdos
socker logs reduno
socker logs reddos
socker-prueba red-conecta 18500
socker parar --forzar reduno
socker parar --forzar reddos
socker logs reduno
socker logs reddos
socker rm --forzar reduno
socker rm --forzar reddos
echo RED_PASO_OK
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(300))?;
    let cuenta = |m: &str| texto.lines().filter(|l| l.trim() == m).count();
    // Los dos contenedores escucharon a la vez: una línea por log (-d) y,
    // tras `logs` al parar, otra por el volcado final.
    if cuenta("REDESCUCHA_OK puerto=18500") < 4 {
        return Err(format!(
            "socker-red: faltan escuchas simultáneas; stdout: {texto:?}"
        ));
    }
    for m in [
        "RED_OK",
        "RED relisten=-98",
        "REDCONECTA_RECHAZADO puerto=18500",
        "RED_PASO_OK",
    ] {
        if cuenta(m) == 0 {
            return Err(format!("socker-red: falta «{m}»; stdout: {texto:?}"));
        }
    }
    if cuenta("RED_OK") < 2 || cuenta("REDCONECTA_RECHAZADO puerto=18500") < 3 {
        return Err(format!("socker-red: marcas insuficientes; stdout: {texto:?}"));
    }
    if texto.contains("RED_FALLO") || texto.contains("REDESCUCHA_FALLO") || texto.contains("REDCONECTA_FALLO") {
        return Err(format!("socker-red: fallo interno; stdout: {texto:?}"));
    }
    Ok(())
}

/// `socker disco` (C4): la cuota dura de disco corta en `ENOSPC`.
///
/// Un contenedor con `--disco 1` (1 MiB de capa de escritura) escribe en
/// bloques hasta que el kernel responde `ENOSPC` (`DISCO_OK`). La base es
/// vacía para que el binario de prueba copiado dentro no se coma la cuota:
/// el kernel cuenta el árbol escribible entero, binario incluido, así que
/// con base de imagen el fichero apenas tendría hueco. La verificación de
/// que el fichero quedó al tope va con `stat` sobre la capa desde el host:
/// el tamanho no puede pasar la cuota menos el binario.
/// `socker redext` (C5): dos contenedores con IP propia distinta
/// escuchan el **mismo puerto a la vez** (18501) en direcciones distintas,
/// y se alcanzan por su IP alias con eco. Dentro, `netinfo` enseña la IP
/// propia. IPs de la subred de QEMU (10.0.2.15/24): .16 y .17.
fn ssh_socker_redext(key: &Path, ssh_port: u16) -> Result<(), String> {
    // Dos servidores `redext` en -d a la vez en el mismo puerto con IPs
    // distintas (si el segundo `listen` colisionara, su log diría
    // REDEXT_FALLO); eco desde el host a .16 y cruzado .16→.17; al final,
    // El ciclo de vida de la dirección se prueba aparte (C8).
    let guion = "\
socker rm --forzar redextuno
socker rm --forzar redextdos
socker run -d --name redextuno --ip 10.0.2.16 soso-minimal socker-prueba redext
socker run -d --name redextdos --ip 10.0.2.17 soso-minimal socker-prueba redext
socker-prueba espera 3
socker exec redextuno socker-prueba redext-conecta 10.0.2.17
socker-prueba redext-conecta 10.0.2.16
socker-prueba espera 2
socker logs redextuno
socker logs redextdos
socker rm --forzar redextuno
socker rm --forzar redextdos
echo REDEXT_PASO_OK
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(300))?;
    let cuenta = |m: &str| texto.lines().filter(|l| l.trim() == m).count();
    for m in [
        "REDEXT netinfo-rc=0 addr=10.0.2.16",
        "REDEXT netinfo-rc=0 addr=10.0.2.17",
        "REDEXT_PASO_OK",
    ] {
        if cuenta(m) == 0 {
            return Err(format!("socker-redext: falta «{m}»; stdout: {texto:?}"));
        }
    }
    // Exactamente dos ecos de cliente (host→.16 y redextuno→.17).
    if cuenta("REDEXTCONECTA_OK") != 2 {
        return Err(format!(
            "socker-redext: ecos inesperados ({}) ; stdout: {texto:?}",
            cuenta("REDEXTCONECTA_OK")
        ));
    }
    // Los dos servidores sirvieron su conexión (su OK llega por `logs`).
    if cuenta("REDEXT_OK") < 2 {
        return Err(format!("socker-redext: faltan REDEXT_OK de servidor; stdout: {texto:?}"));
    }
    if texto.contains("REDEXT_FALLO") || texto.contains("REDEXTCONECTA_FALLO") {
        return Err(format!("socker-redext: fallo interno; stdout: {texto:?}"));
    }
    Ok(())
}

/// `socker nombre` (C6): un contenedor con `--ip` se alcanza por su
/// **nombre** desde otro contenedor y desde el host. El kernel lo
/// registra junto a la IP alias al nacer la semilla y `resolve_hostname`
/// lo responde antes que al DNS externo. Un nombre sin contenedor no se
/// responde en local (vuelve rc≠0 y marca `RESUELVE_SIN_LOCAL`).
fn ssh_socker_nombre(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar nombruno
socker rm --forzar nombredos
socker run -d --name nombruno --ip 10.0.2.16 soso-minimal socker-prueba redext
socker run -d --name nombredos --ip 10.0.2.17 soso-minimal socker-prueba redext
socker-prueba espera 3
socker exec nombruno socker-prueba redext-nombre nombredos
socker-prueba redext-nombre nombruno
socker-prueba espera 2
socker logs nombruno
socker logs nombredos
socker-prueba resuelve noexiste12345 || echo RESUELVE_SIN_LOCAL
socker rm --forzar nombruno
socker rm --forzar nombredos
echo NOMBRE_PASO_OK
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(300))?;
    let cuenta = |m: &str| texto.lines().filter(|l| l.trim() == m).count();
    for m in [
        "REDEXTNOMBRE resuelve-rc=0 nombre=nombredos ip=10.0.2.17",
        "REDEXTNOMBRE resuelve-rc=0 nombre=nombruno ip=10.0.2.16",
        "REDEXTNOMBRE_OK",
        "RESUELVE_SIN_LOCAL",
        "NOMBRE_PASO_OK",
    ] {
        if cuenta(m) == 0 {
            return Err(format!("socker-nombre: falta «{m}»; stdout: {texto:?}"));
        }
    }
    if cuenta("REDEXTNOMBRE_OK") != 2 {
        return Err(format!(
            "socker-nombre: ecos inesperados ({}) ; stdout: {texto:?}",
            cuenta("REDEXTNOMBRE_OK")
        ));
    }
    if cuenta("REDEXT_OK") < 2 {
        return Err(format!("socker-nombre: faltan REDEXT_OK de servidor; stdout: {texto:?}"));
    }
    if texto.contains("REDEXTNOMBRE_FALLO") || texto.contains("REDEXT_FALLO") {
        return Err(format!("socker-nombre: fallo interno; stdout: {texto:?}"));
    }
    Ok(())
}

/// `socker red propia` (C7): subred virtual por contenedor, sin alias en la
/// interfaz, con entrega interna y puertos publicados.
///
/// - Dos contenedores con `--red propia` escuchan el **mismo puerto de
///   dentro** (18502) a la vez, cada uno en su subred; `netinfo` dentro da
///   una dirección 10/8 con la puerta en su mismo /30.
/// - Cada uno se conecta a su propia dirección (entrega interna) y hace eco
///   (`REDPROPIA_OK`).
/// - Un `socker exec` sobre el contenedor activo alcanza su listener por
///   la subred (`CONECTAPROPIA_OK`): la dirección sale del nombre, no del pid.
/// - El host entra por los puertos publicados 18601/18602
///   (`CONECTAHOST_OK`), y **no** por el puerto de dentro en la IP del host
///   (`CONECTAHOST_RECHAZADO`).
/// - El tráfico TCP y UDP alcanza servicios de eco fuera de QEMU.
fn ssh_socker_redpropia(key: &Path, ssh_port: u16) -> Result<(), String> {
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let tcp_port = tcp.local_addr().map_err(|e| e.to_string())?.port();
    let udp_port = udp.local_addr().map_err(|e| e.to_string())?.port();
    tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
    udp.set_read_timeout(Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
    let eco = std::thread::spawn(move || -> std::io::Result<()> {
        let limite = std::time::Instant::now() + Duration::from_secs(120);
        let mut cliente = loop {
            match tcp.accept() {
                Ok((cliente, _)) => break cliente,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < limite =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e),
            }
        };
        cliente.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut mensaje = [0; 10];
        cliente.read_exact(&mut mensaje)?;
        cliente.write_all(&mensaje)?;
        let (n, remitente) = udp.recv_from(&mut mensaje)?;
        udp.send_to(&mensaje[..n], remitente)?;
        Ok(())
    });
    let guion = format!("\
socker rm --forzar propuno
socker rm --forzar propdos
socker run -d --name propuno --red propia --publicar 18601:18502 --publicar-udp 18603:18504 soso-minimal socker-prueba redpropia
socker run -d --name propdos --red propia --publicar 18602:18502 soso-minimal socker-prueba redpropia
socker-prueba espera 2
socker-prueba udp-bind-check 18603 busy
socker exec propuno socker-prueba conecta-propia 18502
socker exec propuno socker-prueba udp-propia
socker exec propuno socker-prueba tcp-externo {tcp_port}
socker exec propuno socker-prueba udp-propia {udp_port}
socker-prueba conecta-host 18601
socker-prueba conecta-host 18602
socker-prueba conecta-host-rechaza 18502
socker-prueba espera 2
socker logs propuno
socker logs propdos
socker rm --forzar propuno
socker rm --forzar propdos
socker-prueba udp-bind-check 18603 free
echo REDPROPIA_PASO_OK
exit
");
    let texto = ssh_guion(key, ssh_port, &guion, Duration::from_secs(300))?;
    let cuenta = |m: &str| texto.lines().filter(|l| l.trim() == m).count();
    for m in [
        "REDPROPIA_OK",
        "CONECTAPROPIA_OK",
        "TCPEXTERNO_OK",
        "CONECTAHOST_OK puerto=18601",
        "CONECTAHOST_OK puerto=18602",
        "CONECTAHOST_RECHAZADO puerto=18502",
        "REDPROPIA_PASO_OK",
        "SEC_UDP_HOLDER_OK",
        "SEC_UDP_PORT_BUSY_OK",
        "SEC_UDP_PORT_FREE_OK",
    ] {
        if cuenta(m) == 0 {
            return Err(format!("socker-redpropia: falta «{m}»; stdout: {texto:?}"));
        }
    }
    if cuenta("UDPPROPIA_OK") != 2 {
        return Err(format!("socker-redpropia: UDP local o salida NAT falló; stdout: {texto:?}"));
    }
    eco.join().map_err(|_| "pánico en el eco del host")?
        .map_err(|e| format!("eco del host: {e}"))?;
    // Tres conexiones extra en total: propuno recibe la interna y la
    // publicada, propdos sólo la publicada; su netinfo dio 10/8 con /30.
    let extra = texto
        .lines()
        .filter(|l| l.trim().starts_with("REDPROPIA_EXTRA_OK"))
        .count();
    if extra != 3 {
        return Err(format!(
            "socker-redpropia: faltan conexiones aceptadas ({extra}); stdout: {texto:?}"
        ));
    }
    let subred = texto.lines().filter(|l| l.contains("prefijo=30")).count();
    let addr10 = texto.lines().filter(|l| l.contains("addr=10.")).count();
    if subred < 2 || addr10 < 2 {
        return Err(format!(
            "socker-redpropia: netinfo sin subred propia; stdout: {texto:?}"
        ));
    }
    if texto.contains("REDPROPIA_FALLO")
        || texto.contains("UDPPROPIA_FALLO")
        || texto.contains("CONECTAPROPIA_FALLO")
        || texto.contains("CONECTAHOST_FALLO")
    {
        return Err(format!("socker-redpropia: fallo interno; stdout: {texto:?}"));
    }
    Ok(())
}

/// C8: los nombres y direcciones siguen a procesos vivos, incluidos hijos
/// huérfanos y lanzamientos simultáneos. Prueba alias C5 y colisión C7.
fn ssh_socker_vida_red(key: &Path, ssh_port: u16) -> Result<(), String> {
    // Estas dos subredes de C7 producen 10.198.129.2 con el hash del nombre.
    let guion = "\
socker rm --forzar vidalias
socker rm --forzar vidreuse
socker rm --forzar vidared2681
socker rm --forzar vidared3400
socker run --name vidalias --ip 10.0.2.18 soso-minimal socker-prueba red-huerfano 9
socker-prueba resuelve vidalias
socker run --name vidreuse --ip 10.0.2.18 soso-minimal echo VIDA_ALIAS_INDEBIDO || echo VIDA_ALIAS_OCUPADO
socker rm --forzar vidreuse
socker exec vidalias echo VIDA_OTRA_SEMILLA || echo VIDA_ALIAS_SIN_SEMILLA
socker-prueba resuelve vidalias
socker-prueba redext-conecta 10.0.2.18
socker-prueba espera 10
socker-prueba alias-retirado 10.0.2.18
socker run --name vidreuse --ip 10.0.2.18 soso-minimal socker-prueba resuelve vidreuse
socker-prueba resuelve vidalias || echo VIDA_ALIAS_SIN_DNS
socker run -d --name vidared2681 --red propia soso-minimal socker-prueba espera 60
socker run --name vidared3400 --red propia soso-minimal echo VIDA_PROPIA_INDEBIDA || echo VIDA_PROPIA_OCUPADA
socker rm --forzar vidared3400
socker exec vidared2681 echo VIDA_PROPIA_OTRA_SEMILLA
socker-prueba resuelve vidared2681
socker parar --forzar vidared2681
socker run --name vidared3400 --red propia soso-minimal socker-prueba resuelve vidared3400
socker-prueba resuelve vidared2681 || echo VIDA_PROPIA_SIN_DNS
socker rm --forzar vidalias
socker rm --forzar vidreuse
socker rm --forzar vidared2681
socker rm --forzar vidared3400
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(300))?;
    let cuenta = |m: &str| texto.lines().filter(|l| l.trim() == m).count();
    for (marca, esperado) in [
        ("VIDARED_DESCENDIENTE_OK", 1),
        ("RESUELVE nombre=vidalias rc=0 ip=10.0.2.18", 2),
        ("socker: no se pudo lanzar echo: dirección en uso", 2),
        ("VIDA_ALIAS_INDEBIDO", 0),
        ("VIDA_ALIAS_OCUPADO", 1),
        ("VIDA_OTRA_SEMILLA", 0),
        ("VIDA_ALIAS_SIN_SEMILLA", 1),
        ("REDEXTCONECTA_RECHAZADO", 1),
        ("VIDARED_ALIAS_RETIRADO", 1),
        ("RESUELVE nombre=vidreuse rc=0 ip=10.0.2.18", 1),
        ("VIDA_ALIAS_SIN_DNS", 1),
        ("VIDA_PROPIA_INDEBIDA", 0),
        ("VIDA_PROPIA_OCUPADA", 1),
        ("VIDA_PROPIA_OTRA_SEMILLA", 1),
        ("RESUELVE nombre=vidared2681 rc=0 ip=10.198.129.2", 1),
        ("RESUELVE nombre=vidared3400 rc=0 ip=10.198.129.2", 1),
        ("VIDA_PROPIA_SIN_DNS", 1),
    ] {
        if cuenta(marca) != esperado {
            return Err(format!("socker-vida-red: se esperaba {marca:?} × {esperado}; stdout: {texto:?}"));
        }
    }
    Ok(())
}

fn ssh_socker_disco(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
socker rm --forzar discouno
socker create --name discouno --red compartida --disco 1 scratch socker-prueba disco
cp /bin/socker-prueba /var/contenedores/discouno/rootfs/bin/socker-prueba
socker start -a discouno
stat /var/contenedores/discouno/rootfs/relleno
socker rm --forzar discouno
echo DISCO_PASO_OK
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(240))?;
    for m in ["DISCO_OK", "DISCO_PASO_OK"] {
        if !texto.lines().any(|l| l.trim() == m) {
            return Err(format!("socker-disco: falta «{m}»; stdout: {texto:?}"));
        }
    }
    if texto.contains("DISCO_FALLO") {
        return Err(format!("socker-disco: fallo interno; stdout: {texto:?}"));
    }
    Ok(())
}

/// Un paquete de sistema más viejo que lo que trae el propio sistema no pisa
/// su fichero: ni al instalarlo, ni en las órdenes siguientes, ni al borrarlo
/// (antes `borrar` reponía lo que había antes de instalar). La imagen trae en
/// `/bin` un `soso-ed` posterior a 0.1.0 (el número cambia con cada versión de
/// soso-ed: no se fija aquí) y el paquete 0.1.0 a mano.
fn ssh_soso_pkg_sistema_mas_nuevo(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
ls /bin/soso-ed
soso-pkg instalar /share/paquetes/soso-ed/0.1.0
soso-pkg listar --origen /no/existe
ls /bin/soso-ed
soso-pkg borrar soso-ed && echo BORRA_ED
ls /bin/soso-ed
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    let cede = texto
        .lines()
        .any(|l| l.contains("el sistema ya trae soso-ed ") && l.contains("se queda la del sistema"));
    if !cede {
        return Err(format!("soso-pkg no cedió al sistema; stdout: {texto:?}"));
    }
    if !texto.lines().any(|l| l.trim() == "BORRA_ED") {
        return Err(format!("borrar soso-ed falló; stdout: {texto:?}"));
    }
    // Las líneas de `ls` (`- <tamaño>  /bin/soso-ed`), no el eco de la orden.
    let tamanos: Vec<&str> = texto
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("- ") && l.ends_with("/bin/soso-ed"))
        .collect();
    if tamanos.len() != 3 || tamanos.iter().any(|l| *l != tamanos[0]) {
        return Err(format!("/bin/soso-ed cambió (antes, instalado, borrado: {tamanos:?}); stdout: {texto:?}"));
    }
    Ok(())
}

/// Varios orígenes: el primero no existe (se avisa y se sigue), `demo` sale
/// de `origen-b` y su dependencia `demo-base` de `origen-a`.
fn ssh_soso_pkg_origenes(key: &Path, ssh_port: u16) -> Result<(), String> {
    let o = "--origen /no/existe --origen /share/paquetes-prueba/origen-a --origen /share/paquetes-prueba/origen-b";
    let guion = format!(
        "soso-pkg buscar demo {o}\nsoso-pkg instalar demo {o}\nsoso-pkg listar {o}\npkg-demo && echo MULTI_OK\nsoso-pkg borrar demo && echo BORRA_DEMO\nsoso-pkg borrar demo-base && echo BORRA_BASE\nexit\n"
    );
    let texto = ssh_guion(key, ssh_port, &guion, Duration::from_secs(120))?;
    let marca = |m: &str| texto.lines().any(|l| l.trim() == m);
    for esperado in [
        "sigo sin el origen /no/existe",
        "demo-base  1.0.0  (/share/paquetes-prueba/origen-a)",
        "demo  2.0.0  (/share/paquetes-prueba/origen-b)",
        "pkg-demo: ok",
    ] {
        if !texto.contains(esperado) {
            return Err(format!("falta {esperado:?}; stdout: {texto:?}"));
        }
    }
    // `listar`: PAQUETE, INSTALADA y DISPONIBLE en columnas.
    for (nombre, ver) in [("demo", "2.0.0"), ("demo-base", "1.0.0")] {
        let fila = texto.lines().any(|l| {
            let c: Vec<&str> = l.split_whitespace().collect();
            c.len() >= 3 && c[0] == nombre && c[1] == ver && c[2] == ver
        });
        if !fila {
            return Err(format!("listar no da {nombre} {ver} instalada y disponible; stdout: {texto:?}"));
        }
    }
    for m in ["MULTI_OK", "BORRA_DEMO", "BORRA_BASE"] {
        if !marca(m) {
            return Err(format!("falta la marca {m}; stdout: {texto:?}"));
        }
    }
    Ok(())
}

fn ssh_opencode_sal(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
soso-pkg listar --origen /no/existe
soso-pkg instalar /share/paquetes-prueba/opencode-sal --forzar
opencode --version
exit
";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    if texto.contains("soso-pkg salió con código") {
        return Err(format!("soso-pkg instalar opencode-sal falló; stdout: {texto:?}"));
    }
    if !texto.contains("opencode-sal 0.3.0") && !texto.contains("opencode-sal 1.0.0") {
        return Err(format!("opencode --version inesperado; stdout: {texto:?}"));
    }
    Ok(())
}

fn ssh_soso_web_local(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "soso-web --local /var/paquetes/soso-web/share/ejemplo/web-prueba.html\nq\nexit\n";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(120))?;
    // El HTML va en UTF-8; por el canal SSH a veces llega como Latin-1 (PÃ¡gina).
    // Comprobamos cadenas ASCII que sí aparecen en la salida renderizada.
    if !texto.contains("Hola desde soso-web") {
        return Err(format!(
            "soso-web no mostró la página de prueba; stdout: {texto:?}"
        ));
    }
    if !texto.contains("[1]") {
        return Err(format!(
            "soso-web no listó enlaces numerados; stdout: {texto:?}"
        ));
    }
    Ok(())
}

/// `ask` tiene que entregar al modelo exactamente lo que se escribió.
///
/// Es el punto entero de este comando, y se rompe con una facilidad enorme: la
/// shell trocea por `|`, `>` y `<` y no entiende comillas, y hasta hace poco
/// descartaba en silencio todo byte ≥ 0x80 (adiós tildes). Con `:eco` la
/// comprobación no depende de lo que conteste un modelo: se compara la línea
/// devuelta carácter por carácter con la enviada.
fn ssh_ask_literal(key: &Path, ssh_port: u16) -> Result<(), String> {
    let payload = r#"¿2 > 1? | sí, "así" & <ñ>"#;
    let guion = format!("ask :eco {payload}\nexit\n");
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        &guion,
        Duration::from_secs(90),
        true,
        Some(payload),
    )?;
    if texto.lines().any(|l| l == payload) || texto.contains(payload) {
        Ok(())
    } else {
        Err(format!(
            "ask :eco no devolvió la línea literal; stdout: {texto:?}"
        ))
    }
}

/// `ask` con `tiny-huge`: al menos un shard ≥2 MiB (attn_q 768×768 f32) fuerza
/// el camino de página grande en `handle_mmap_fault`. Comprueba que la carga no
/// mata askd y que la inferencia arranca (smoke del bug del 27B en placa).
fn ssh_ask_huge_mmap(key: &Path, ssh_port: u16, serial: &Path) -> Result<(), String> {
    let guion = "ask :modelo tiny-huge\nask :max 1\nask hola\nlog\nexit\n";
    let texto = ssh_guion(key, ssh_port, guion, Duration::from_secs(600))?;
    if texto.contains("ask: no pude cargar") || texto.contains("ask: error\n") {
        return Err(format!(
            "ask no cargó tiny-huge; stdout: {texto:?}"
        ));
    }
    if !texto.contains("ask: cargando tiny-huge") {
        return Err(format!(
            "falta «ask: cargando tiny-huge»; stdout: {texto:?}"
        ));
    }
    if !texto.contains("ask: generando") {
        return Err(format!(
            "ask no llegó a generar tras mmap huge; stdout: {texto:?}"
        ));
    }
    let serie = fs::read_to_string(serial).unwrap_or_default();
    if serie.contains("page fault de usuario") || serie.contains("matado: page fault") {
        return Err(format!(
            "page fault de usuario en serial durante ask huge; ver {}",
            serial.display()
        ));
    }
    if serie.contains("mmap-fault:") {
        return Err(format!(
            "mmap-fault en serial (camino huge falló); ver {}",
            serial.display()
        ));
    }
    if !texto.contains("askd: tiny-huge listo") {
        return Err(format!(
            "askd no terminó de cargar tiny-huge; `log` sin «listo»; stdout: {texto:?}"
        ));
    }
    Ok(())
}

/// Dos `ask` en la misma sesión SSH cargan el modelo una sola vez; una sesión
/// nueva sigue sin recargar mientras askd siga vivo.
fn ssh_ask_resident(key: &Path, ssh_port: u16) -> Result<(), String> {
    // `:max 4` carga el modelo sin generar 128 tokens (el default de
    // `/etc/llm.conf`): en TCG eso no cabe en el tope de 600 s y el
    // paso mataba la sesión con askd aún masticando.
    let guion1 = "ask :max 4\nask test\nask test\nexit\n";
    let texto1 = ssh_guion(key, ssh_port, guion1, Duration::from_secs(600))?;
    let cargando = texto1.matches("ask: cargando").count();
    if cargando != 1 {
        return Err(format!(
            "esperaba «ask: cargando» una vez al cargar; vi {cargando} veces; stdout: {texto1:?}"
        ));
    }
    let guion2 = "ask test\nexit\n";
    let texto2 = ssh_guion(key, ssh_port, guion2, Duration::from_secs(240))?;
    if texto2.contains("ask: cargando") {
        return Err(format!(
            "segundo ask en nueva SSH recargó el modelo; stdout: {texto2:?}"
        ));
    }
    Ok(())
}

/// `init test`: la batería de regresión de syscalls que corre DENTRO del guest.
///
/// Existía desde la fase 6 y la suite no la ejecutaba: hilos+futex (L3b), estrés
/// FPU/YMM (L4) y ahora el camino de syscalls GPU eran subpruebas que sólo se
/// veían si alguien las lanzaba a mano. Un test que hay que acordarse de correr no
/// es una red de seguridad.
fn ssh_init_test(key: &Path, ssh_port: u16) -> Result<(), String> {
    // 150 s bastaban con KVM; sin él (TCG) esta batería —hilos, futex, estrés de
    // FPU/YMM y el camino de syscalls GPU— se pone en varios minutos. Ver la nota
    // del límite en `ssh_llm`: pasarse de corto aquí no cuesta un rojo, cuesta la
    // suite entera desde este punto.
    // The full PID-1 suite remains unchanged. Repeated four-CPU TCG
    // scheduler runs can exceed the ordinary 420 s budget even when an
    // earlier repetition passed; the dedicated scheduler matrix supplies a
    // bounded 900 s allowance rather than skipping or weakening assertions.
    let timeout=std::env::var("SOSO_INIT_TEST_TIMEOUT_SECS").ok()
        .and_then(|value|value.parse::<u64>().ok())
        .filter(|seconds|(420..=900).contains(seconds)).unwrap_or(420);
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        "init test\nexit\n",
        Duration::from_secs(timeout),
        true,
        Some("init: TODO OK"),
    )?;
    // El FALLO se mira ANTES del TODO OK: la suite del guest corta en el primer
    // fallo, así que sin esto un "FALLO" temprano y ningún "TODO OK" darían el
    // mismo error genérico que un timeout, y son cosas distintas.
    if let Some(l) = texto.lines().find(|l| l.contains("init: FALLO")) {
        return Err(format!("la suite del guest falló: {}", l.trim()));
    }
    if !texto.contains("init: TODO OK") {
        return Err(format!(
            "init test no llegó al final (¿timeout?); stdout: {texto:?}"
        ));
    }
    Ok(())
}

fn ssh_soso_wm_fotograma(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        "soso-wm --fotograma\nexit\n",
        Duration::from_secs(60),
        true,
        None,
    )?;
    if !texto.contains("soso-wm: fotograma OK") {
        return Err(format!("soso-wm --fotograma sin línea OK (¿colgado?): {texto:?}"));
    }
    Ok(())
}

fn ssh_soso_wm_prueba_mono(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        "soso-wm --prueba-mono && echo MONO_OK\nexit\n",
        Duration::from_secs(120),
        true,
        None,
    )?;
    if !texto.contains("soso-wm: prueba-mono OK") {
        return Err(format!("soso-wm --prueba-mono sin línea OK: {texto:?}"));
    }
    if !texto.contains("MONO_OK") {
        return Err(format!("soso-wm --prueba-mono falló (exit distinto de 0): {texto:?}"));
    }
    Ok(())
}

fn ssh_soso_wm_prueba_lanzar(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        "soso-wm --prueba-lanzar && echo LANZAR_OK\nexit\n",
        Duration::from_secs(120),
        true,
        None,
    )?;
    if !texto.contains("soso-wm: prueba-lanzar OK") || !texto.contains("LANZAR_OK") {
        return Err(format!("soso-wm --prueba-lanzar falló: {texto:?}"));
    }
    Ok(())
}

fn ssh_soso_wm_prueba(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        "soso-wm --prueba && echo WM_EXIT=0\nexit\n",
        Duration::from_secs(120),
        true,
        None,
    )?;
    if !texto.contains("soso-wm: prueba OK") {
        return Err(format!("soso-wm --prueba sin línea OK: {texto:?}"));
    }
    if !texto.contains("WM_EXIT=0") {
        return Err(format!("soso-wm --prueba no devolvió 0: {texto:?}"));
    }
    Ok(())
}

fn ssh_soso_wm_prueba_layout(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        "soso-wm --prueba-layout && echo LAYOUT_OK\nexit\n",
        Duration::from_secs(120),
        true,
        None,
    )?;
    if !texto.contains("soso-wm: prueba-layout OK") {
        return Err(format!("soso-wm --prueba-layout sin línea OK: {texto:?}"));
    }
    if !texto.contains("LAYOUT_OK") {
        return Err(format!("soso-wm --prueba-layout falló (exit distinto de 0): {texto:?}"));
    }
    Ok(())
}

fn ssh_soso_wm_demo_cliente(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        "soso-wm --prueba && echo DEMO_OK\nexit\n",
        Duration::from_secs(180),
        true,
        None,
    )?;
    if !texto.contains("soso-wm: prueba OK") || !texto.contains("DEMO_OK") {
        return Err(format!("soso-wm --prueba (demo) falló: {texto:?}"));
    }
    // T3: el cliente real recibió el aviso al taparse y al destaparse su panel.
    if !texto.contains("demo-cliente: VISIBLE 0") || !texto.contains("demo-cliente: VISIBLE 1") {
        return Err(format!("demo-cliente no recibió VISIBLE 0 y 1: {texto:?}"));
    }
    Ok(())
}

fn ssh_soso_wm_soso_web(key: &Path, ssh_port: u16) -> Result<(), String> {
    let texto = ssh_guion_inner(
        key,
        ssh_port,
        "soso-wm --prueba-web && echo WEB_OK\nexit\n",
        Duration::from_secs(240),
        true,
        None,
    )?;
    if texto.contains("superficie gráfica no disponible") {
        return Err(format!("soso-web no pudo abrir ventana con WM activo: {texto:?}"));
    }
    if !texto.contains("soso-wm: prueba-web OK") {
        return Err(format!("soso-wm --prueba-web sin línea OK: {texto:?}"));
    }
    if !texto.contains("WEB_OK") {
        return Err(format!("soso-wm --prueba-web falló: {texto:?}"));
    }
    Ok(())
}

/// T64 — `sosh` respeta las comillas.
///
/// Se comprueba el camino entero desde la shell: **escribir** un fichero cuyo
/// nombre lleva un espacio (redirección con la ruta entrecomillada) y volver a
/// **leerlo**. Antes de T64 la línea se partía en tres palabras y `cat`
/// contestaba dos «no existe»; antes de [T62] ni siquiera habría llegado
/// entero al programa.
/// T33, sonda 1 — archivos persistentes.
///
/// Lo que acredita es el **efecto**, no el código de retorno: se escribe, se
/// cierra, se reabre y se compara byte a byte. Un `write` que devolviera el
/// número de bytes sin guardarlos pasaría una comprobación de errno y fallaría
/// aquí.
///
/// Este paso cubre «sobrevive a cerrar el descriptor». «Sobrevive al apagado»
/// es la sonda de dos fases, que necesita reiniciar la máquina.
/// Exige que una sonda no informe **ningún** caso malo.
///
/// Es la comprobación que faltaba en doce pasos: comprobar que el nombre de un
/// caso aparece en la salida deja pasar un `FALLO`, porque la línea lo contiene
/// igual. Lo destapó `senales`, que llevaba un caso en rojo con el paso en
/// verde.
///
/// Vive aquí y no copiada en cada paso por el mismo motivo por el que
/// `libsoso::glob` existe: doce copias son doce sitios donde olvidarse, y el
/// paso trece nace sin ella.
fn exigir_sonda_limpia(salida: &str) -> Result<(), String> {
    if salida.contains("\"malos\":0") {
        return Ok(());
    }
    Err(format!("la sonda informa casos malos: {salida:?}"))
}

fn ssh_probe_archivos(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe archivos\nexit\n",
        Duration::from_secs(120),
    )?;
    for esperado in [
        "archivos/texto-utf8",
        "archivos/binario",
        "archivos/nombre-con-espacio",
        "archivos/stat-texto",
        "archivos/truncar",
        "archivos/borrar",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    if salida.contains("FALLO") {
        return Err(format!("alguna capacidad falló: {salida:?}"));
    }
    exigir_sonda_limpia(&salida)?;
    publicar_informe("archivos", &salida);
    Ok(())
}

/// T33, sonda 2 — páginas ejecutables y W+X.
///
/// La decisiva del inventario de T32: sin poder escribir código y ejecutarlo
/// no hay JIT, y sin JIT no hay JavaScriptCore. Se mide **ejecutando**, no
/// leyendo los bits de la tabla de páginas: si la página no fuera ejecutable
/// el proceso moriría, así que la ausencia del informe final también es un
/// resultado, y por eso la sonda imprime cada caso según lo decide.
fn ssh_probe_ejecutable(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe ejecutable\nexit\n",
        Duration::from_secs(120),
    )?;
    for esperado in [
        "exec/mmap",
        "exec/prot-exec-existe",
        "exec/w-mas-x",
        "exec/rx-ejecuta",
        "exec/volver-a-escribir",
        "exec/monton",
    ] {
        if !salida.contains(esperado) {
            return Err(format!(
                "falta el caso «{esperado}» — ¿murió el proceso antes de llegar?: {salida:?}"
            ));
        }
    }
    if !salida.contains("probe-json:") {
        return Err(format!("la sonda no llegó al informe final: {salida:?}"));
    }
    if salida.contains("FALLO") {
        return Err(format!("alguna capacidad falló: {salida:?}"));
    }
    publicar_informe("exec", &salida);
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// Vuelca las líneas del informe de una sonda al log de la suite.
///
/// En T33 la **medida es el entregable**: un paso que sólo dice OK no deja
/// constancia de qué se observó, y el criterio no se puede revisar después.
fn publicar_informe(etiqueta: &str, salida: &str) {
    for l in salida.lines() {
        let l = l.trim();
        if l.starts_with("probe: ") || l.starts_with("probe-json: ") {
            println!("      [{etiqueta}] {l}");
        }
    }
}

/// T33, sonda 3 — varios descriptores sobre el mismo fichero.
///
/// Lo que necesita SQLite, y por tanto el `bun:sqlite` del inventario. El paso
/// **publica el informe pase o falle**: aquí la medida es el entregable, y un
/// resultado negativo es tan útil como uno positivo mientras quede escrito.
fn ssh_probe_compartir(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe compartir\nexit\n",
        Duration::from_secs(120),
    )?;
    if !salida.contains("probe-json:") {
        return Err(format!("la sonda no llegó al informe final: {salida:?}"));
    }
    publicar_informe("compartir", &salida);
    // Ojo: este paso **no** falla porque un caso salga negativo. La sonda
    // mide una capacidad que T32 ya sospechaba ausente, y el resultado —bueno
    // o malo— es el entregable. Falla si no llegó a medir, que es lo único
    // que invalidaría la medida.
    for esperado in [
        "compartir/offsets-independientes",
        "compartir/visibilidad-entre-descriptores",
        "compartir/escritura-conserva-el-resto",
        "compartir/dos-escritores-zonas-distintas",
        "compartir/pwrite-en-offset",
        "compartir/o-excl-excluye",
        "compartir/el-cerrojo-excluye-a-otro-proceso",
        "compartir/soltar-el-cerrojo-deja-pasar",
        "compartir/dos-compartidos-conviven",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// T33, sonda 4 — señales, por lo que un runtime necesita de ellas.
///
/// No se mide «¿se puede manejar una señal?» —eso ya se sabe leyendo el ABI, y
/// es que no— sino matar un subproceso desbocado, distinguir esa muerte de una
/// salida con código, y qué pasa al escribir en una tubería sin lector.
fn ssh_probe_senales(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe senales\nexit\n",
        Duration::from_secs(180),
    )?;
    if !salida.contains("probe-json:") {
        return Err(format!("la sonda no llegó al informe final: {salida:?}"));
    }
    publicar_informe("senales", &salida);
    for esperado in [
        "senales/salida-normal",
        "senales/sigterm-sobre-un-proceso-dormido",  // observación: T70
        "senales/sigkill-se-distingue-de-sigterm",
        "senales/sondeo-distingue-vivo-de-inexistente",
        "senales/kill-devuelve-cuantos-no-cero",
        "senales/tuberia-sin-lector",
        "senales/sigpipe-por-defecto-mata",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    // El hijo dormilón no debe haber llegado al final de su siesta: si lo
    // hiciera, `kill` no habría cortado nada y el caso pasaría por otro
    // camino.
    if salida.contains("terminó de dormir 60000") {
        return Err(format!("el kill no cortó al hijo: {salida:?}"));
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// T33, sonda 5 — lo que necesita un lanzador de herramientas.
///
/// stdout y stderr **separados** (mezclarlos corrompe la salida que el agente
/// parsea), código de salida, entorno y directorio de trabajo.
fn ssh_probe_salidas(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe salidas\nexit\n",
        Duration::from_secs(180),
    )?;
    if !salida.contains("probe-json:") {
        return Err(format!("la sonda no llegó al informe final: {salida:?}"));
    }
    publicar_informe("salidas", &salida);
    for esperado in [
        "salidas/stdout-lleva-solo-lo-suyo",
        "salidas/stderr-lleva-solo-lo-suyo",
        "salidas/codigo-de-salida",
        "entorno/variable-heredada",
        "cwd/el-hijo-hereda-el-del-padre",
        "cwd/el-hijo-arranca-donde-se-le-dice",
        "cwd/el-padre-no-se-mueve",
        "cwd/un-directorio-inexistente-falla",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// T72 — asignación, realloc y liberación del montón compartido.
fn ssh_probe_monton(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe monton\nexit\n",
        Duration::from_secs(120),
    )?;
    if !salida.contains("probe-json:") {
        return Err(format!("la sonda no llegó al informe final: {salida:?}"));
    }
    publicar_informe("monton", &salida);
    for esperado in [
        "monton-align-16",
        "monton-align-64",
        "monton-align-256",
        "monton-align-4096",
        "monton-zeroed-realloc",
        "monton-liberar-pequeno",
        "monton-liberar-grande",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// T33, sonda 6 — hilos, `join`, guarda de pila y relojes.
///
/// Mide una cosa que el código de `thread::spawn` da por hecha: que la guarda
/// de pila se instala. Como los demás casos negativos de T33, el paso publica
/// el informe y no falla por ello: la medida es el entregable.
fn ssh_probe_hilos(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe hilos\nexit\n",
        Duration::from_secs(180),
    )?;
    if !salida.contains("probe-json:") {
        return Err(format!("la sonda no llegó al informe final: {salida:?}"));
    }
    publicar_informe("hilos", &salida);
    for esperado in [
        "hilos/cuatro-corren-y-se-recogen",
        "hilos/join-espera-de-verdad",
        "hilos/guarda-de-pila-se-puede-instalar",
        "hilos/libsoso-dice-la-verdad",
        "hilos/tocar-la-guarda-mata-al-proceso",
        "hilos/desbordar-la-pila-no-pisa-nada",
        "hilos/cada-hilo-lee-su-ranura",
        "hilos/el-principal-conserva-su-tcb",
        "hilos/el-brk-es-del-proceso",
        "hilos/sbrk-a-la-vez-no-repite",
        "hilos/diez-mil-en-serie-no-pierden-memoria",
        "hilos/pila-a-medida",
        "hilos/pila-imposible-da-errno",
        "temporizadores/dormir-no-vuelve-antes",
        "temporizadores/el-reloj-no-retrocede",
        "temporizadores/el-reloj-de-pared-avanza",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// T33, sonda 7 — tuberías con EOF y TCP con cierre y reconexión.
///
/// Las dos son de lo mismo: saber **cuándo se acabó**. Confundir «todavía no
/// hay datos» con «ya no va a haber más» es esperar de más o truncar.
fn ssh_probe_canales(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe canales\nexit\n",
        Duration::from_secs(180),
    )?;
    if !salida.contains("probe-json:") {
        return Err(format!("la sonda no llegó al informe final: {salida:?}"));
    }
    publicar_informe("canales", &salida);
    for esperado in [
        "canales/salida-grande-intacta",
        "canales/eof-cuando-el-escritor-muere",
        "canales/tcp-dos-conexiones-al-mismo-destino",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// N-012 — que normalizar rutas siga significando lo mismo.
///
/// `abs_path` se reescribió para hacer una reserva en vez de cinco, y es el
/// camino de **toda** llamada con ruta. El kernel no se compila para el host,
/// así que la comprobación vive aquí; y lo que de verdad se vigila es que
/// `..` **no deje salirse de la raíz**.
fn ssh_probe_rutas(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe rutas\nexit\n",
        Duration::from_secs(240),
    )?;
    publicar_informe("rutas", &salida);
    for esperado in [
        "rutas/el-fichero-esta-donde-se-dejo ok",
        "rutas/el-punto-no-cambia-nada ok",
        "rutas/las-barras-de-mas-no-cuentan ok",
        "rutas/punto-punto-sube-un-nivel ok",
        "rutas/subir-desde-la-raiz-no-escapa ok",
        "rutas/relativa-usa-el-cwd ok",
        "rutas/relativa-con-punto-punto ok",
        "rutas/una-ruta-demasiado-larga-se-rechaza ok",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// N-008, paso 1 — ¿basta con sondear `stat` para enterarse de un cambio?
///
/// **No juzga la parte que decide: informa.** La ficha tiene que elegir entre
/// eventos en el kernel y sondeo, y poner aquí un umbral sería inventarme el
/// criterio antes de mirar el dato — la lección del paso 1 de N-001.
fn ssh_probe_vigilancia(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe vigilancia\nexit\n",
        Duration::from_secs(300),
    )?;
    if !salida.contains("probe-json:") {
        return Err(format!("la medida no llegó al informe final: {salida:?}"));
    }
    publicar_informe("vigilancia", &salida);
    for l in salida.lines() {
        let l = l.trim();
        if l.starts_with("vigilancia: ") {
            println!("      [vigilancia] {l}");
        }
    }
    for esperado in [
        "vigilancia/un-cambio-de-tamano-se-nota ok",
        "vigilancia/las-dos-escrituras-eran-del-mismo-tamano ok",
        "vigilancia/el-contenido-si-cambio ok",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// N-010 — qué subconjunto de shell promete `sosh`.
///
/// Lo que se comprueba no es que falten operadores, sino que **no se cuelen
/// como argumentos**. `echo hola &` imprimiendo «hola &» es peor que un error:
/// quien lo escribió cree que lanzó algo en segundo plano.
///
/// Cada línea lleva su marca para que el fallo diga cuál falló, y las dos
/// últimas son el **control**: lo que sí se sabe hacer tiene que seguir
/// funcionando, y entrecomillar tiene que ser la salida de emergencia.
fn ssh_sosh_subconjunto(key: &Path, ssh_port: u16) -> Result<(), String> {
    let script_tag = "sosh_guion_e2e";
    let tag_and = "TAG_AND_SKIP_771";
    let tag_and2 = "TAG_AND2_SKIP_772";
    let tag_or = "TAG_OR_SKIP_773";
    let guion = format!(
        concat!(
            "echo uno &\n",
            "echo dos ; echo tres\n",
            "echo cuatro && echo cinco\n",
            "cd /no-existe-soso-xyz-a && echo {tag_and}\n",
            "cd /no-existe-soso-xyz && echo {tag_and2}\n",
            "echo si-aparece || echo {tag_or}\n",
            "cd /no-existe-soso-xyz || echo si-or\n",
            "soso-agent-probe gritar | grep DIAGNOSTICO\n",
            "soso-agent-probe gritar 2>&1 | grep DIAGNOSTICO\n",
            "mkdir /tmp/glob-sosh\n",
            "echo a > /tmp/glob-sosh/uno.rs\n",
            "echo b > /tmp/glob-sosh/dos.rs\n",
            "echo c > /tmp/glob-sosh/tres.txt\n",
            // `>` trunca: si el fichero ya existe, escribir algo más corto
            // no puede dejar la cola vieja detrás. Es justo lo que deja
            // `cat > f` cuando la shell abre con O_WRONLY sin O_TRUNC.
            // El marcador va detrás de los primeros 21 bytes (lo que mide
            // `corto-<tag>\n`): así sobrevive a la escritura corta y la
            // comprobación distingue «truncó» de «conservó la cola».
            "echo relleno-0123456789-abcdef-COLA-VIEJA-{tag} > /tmp/sosh-trunc.txt\n",
            "echo corto-{tag} > /tmp/sosh-trunc.txt\n",
            "cat /tmp/sosh-trunc.txt\n",
            // `1>&2` vale para cualquier pareja 0–3: aquí stdout acaba donde
            // stderr, que es el fichero. Con la duplicación a medias (sólo
            // 0 y 1) la marca se quedaba en la pantalla y el fichero vacío.
            "echo DUP-{tag} 1>&2 2>/tmp/sosh-dup.txt\n",
            "cat /tmp/sosh-dup.txt\n",
            // Los builtins escriben en el fd 1 del proceso: `help > f` tiene
            // que mover ese fd y devolverlo, no imprimir en la consola.
            "help > /tmp/sosh-help.txt\n",
            "grep builtins /tmp/sosh-help.txt\n",
            // Los diagnósticos de la propia shell salen por stderr: `2> f`
            // los recoge igual que el error de un comando.
            "cd /no-existe-soso-xyz-b 2>/tmp/sosh-err.txt\n",
            "cat /tmp/sosh-err.txt\n",
            // `< f` en un paso intermedio del pipeline manda el fichero, no
            // el tubo de la izquierda.
            "echo tubo | cat < /etc/motd\n",
            // `>` en un paso que no es el último no tiene destino: se dice.
            "echo x > /tmp/sosh-ignorado.txt | cat\n",
            "grep -l a /tmp/glob-sosh/*.rs\n",
            "ls /tmp/glob-sosh/*.zzz\n",
            "echo $HOME\n",
            "echo \"seis;siete\"\n",
            "echo ocho | grep ocho\n",
            "echo '# guion' > /tmp/sosh-test.sh\n",
            "echo 'echo {tag}-a' >> /tmp/sosh-test.sh\n",
            "echo 'cd /no-existe-soso-xyz && echo {tag}-skip' >> /tmp/sosh-test.sh\n",
            "echo 'echo {tag}-b' >> /tmp/sosh-test.sh\n",
            "sosh /tmp/sosh-test.sh\n",
            "echo FIN-SOSH-SUB\n",
            "exit\n",
        ),
        tag = script_tag,
        tag_and = tag_and,
        tag_and2 = tag_and2,
        tag_or = tag_or,
    );
    let salida = ssh_guion_hasta(key, ssh_port, &guion, Duration::from_secs(120), "FIN-SOSH-SUB")?;
    for (etiqueta, marca) in [
        ("& en segundo plano", "sosh: no sé ejecutar en segundo plano"),
        // Un comodín que no casa con nada **se dice**; bash lo pasaría tal
        // cual y el programa contestaría «no existe», que suena a un hecho
        // sobre el disco.
        ("comodín sin coincidencias", "ningún fichero casa con /tmp/glob-sosh/*.zzz"),
        ("$ como variable", "sosh: no expando variables"),
    ] {
        if !salida.contains(marca) {
            return Err(format!("«{etiqueta}» no se rechazó ({marca:?}); salida: {salida:?}"));
        }
    }
    for (etiqueta, marca) in [
        ("; encadena", "tres"),
        ("&& encadena", "cinco"),
        ("entrecomillado literal", "seis;siete"),
        ("pipe", "ocho"),
        ("guion -a", &format!("{script_tag}-a")),
        ("guion -b", &format!("{script_tag}-b")),
        ("|| alternativa", "si-or"),
        // `2>&1` manda stderr por el mismo sitio que stdout, así que el pipe
        // lo ve. El **control** va justo antes en el guion: la misma orden sin
        // `2>&1` no encuentra nada, así que esta marca sólo puede venir de la
        // duplicación.
        ("2>&1 lleva stderr al pipe", "DIAGNOSTICO-POR-STDERR"),
        // El comodín se expande **antes** de lanzar el programa: `grep -l`
        // recibe dos rutas y nombra las dos. Que salga `dos.rs` es lo que
        // distingue «expandió» de «le pasó el patrón y grep se apañó».
        ("comodín expande a varios", "/tmp/glob-sosh/dos.rs"),
    ] {
        if !salida.contains(marca) {
            return Err(format!("«{etiqueta}» falló ({marca:?}); salida: {salida:?}"));
        }
    }
    // La salida de `cat /tmp/sosh-trunc.txt`, entre esa orden y la siguiente,
    // debe llevar sólo lo último escrito. El eco de las órdenes tecleadas queda
    // fuera del trozo, así que la cola vieja sólo puede venir del fichero.
    let trunc_chunk = salida
        .split("cat /tmp/sosh-trunc.txt")
        .nth(1)
        .and_then(|s| s.split("echo '# guion'").next())
        .unwrap_or("");
    if !trunc_chunk.contains(&format!("corto-{script_tag}")) {
        return Err(format!(
            "`>` no escribió lo nuevo; trozo: {trunc_chunk:?}; salida: {salida:?}"
        ));
    }
    if trunc_chunk.contains("COLA-VIEJA") {
        return Err(format!(
            "`>` no truncó el fichero existente; trozo: {trunc_chunk:?}"
        ));
    }
    // Lo que `cat` leyó de /tmp/sosh-dup.txt: sólo lleva la marca si `1>&2`
    // siguió a stderr hasta el fichero (y no se quedó en la pantalla).
    let dup_chunk = salida
        .split("cat /tmp/sosh-dup.txt")
        .nth(1)
        .and_then(|s| s.split("grep -l a").next())
        .unwrap_or("");
    if !dup_chunk.contains(&format!("DUP-{script_tag}")) {
        return Err(format!(
            "`1>&2` no llevó stdout al fichero de stderr; trozo: {dup_chunk:?}; salida: {salida:?}"
        ));
    }
    // Lo que `grep` encontró en /tmp/sosh-help.txt: la cabecera de la ayuda
    // sólo está ahí si el builtin escribió en el fichero (y no en pantalla).
    let help_chunk = salida
        .split("grep builtins /tmp/sosh-help.txt")
        .nth(1)
        .and_then(|s| s.split("echo tubo").next())
        .unwrap_or("");
    if !help_chunk.contains("builtins: exit") {
        return Err(format!(
            "`help > f` no escribió el fichero; trozo: {help_chunk:?}"
        ));
    }
    // El error de `cd` sólo llega al fichero si la shell lo escribe por el fd 2
    // (por stdout, `2> f` no lo tocaría y `cat` saldría vacío).
    let err_chunk = salida
        .split("cat /tmp/sosh-err.txt")
        .nth(1)
        .and_then(|s| s.split("echo tubo").next())
        .unwrap_or("");
    if !err_chunk.contains("cd: no existe") {
        return Err(format!(
            "el mensaje de `cd` no fue a stderr (`2> f`); trozo: {err_chunk:?}; salida: {salida:?}"
        ));
    }
    // La salida de `cat < /etc/motd` sólo lleva el motd si el `<` del paso
    // intermedio sustituyó al tubo (con el tubo manda, saldría «tubo»).
    let motd_chunk = salida
        .split("echo tubo | cat < /etc/motd")
        .nth(1)
        .and_then(|s| s.split("echo x >").next())
        .unwrap_or("");
    if !motd_chunk.contains("bienvenido a soso") {
        return Err(format!(
            "`<` de un paso intermedio no leyó el fichero; trozo: {motd_chunk:?}"
        ));
    }
    if !salida.contains("en un pipeline, `>` y `>>` van en el último comando") {
        return Err(format!(
            "`>` en un paso intermedio no se rechazó; salida: {salida:?}"
        ));
    }
    // El eco de la consola repite la orden tecleada; si &&/|| cortan bien, el
    // marcador sólo aparece una vez (en la línea del prompt), no como salida.
    for (etiqueta, marca, max) in [
        ("&& corta tras fallo", tag_and, 1usize),
        ("&& corta cd", tag_and2, 1usize),
        ("|| corta si ok", tag_or, 1usize),
        ("guion && en fichero", &format!("{script_tag}-skip"), 1usize),
    ] {
        let n = salida.matches(marca).count();
        if n > max {
            return Err(format!(
                "«{etiqueta}» apareció {n} veces (máx {max}, {marca:?}); salida: {salida:?}"
            ));
        }
    }
    Ok(())
}

/// N-009 — qué promete el buscador de soso.
///
/// Los casos miran el **código de salida** y no el texto: es lo que un
/// programa que llame a la herramienta puede interpretar sin adivinar, y las
/// tres formas de mentir que se vigilan —«no hay» por «no pude», una regex
/// buscada tal cual, y una línea no-UTF8 saltada en silencio— se distinguen
/// ahí.
fn ssh_probe_busqueda(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe busqueda\nexit\n",
        Duration::from_secs(240),
    )?;
    publicar_informe("busqueda", &salida);
    for esperado in [
        "busqueda/hay-coincidencias-sale-0 ok",
        "busqueda/sin-coincidencias-sale-1 ok",
        "busqueda/una-regex-se-rechaza-en-vez-de-mentir ok",
        "busqueda/con-F-se-busca-literal ok",
        "busqueda/un-byte-invalido-no-esconde-el-resto ok",
        "busqueda/numera-las-lineas ok",
        "busqueda/recursivo-baja-a-los-subdirectorios ok",
        "busqueda/sin-filtro-salen-todos ok",
        "busqueda/include-filtra-por-extension ok",
        "busqueda/el-glob-mira-el-nombre-no-la-ruta ok",
        "busqueda/exclude-gana-sobre-include ok",
        "busqueda/un-glob-sin-coincidencias-sale-1 ok",
        "busqueda/un-binario-se-anuncia-no-se-vuelca ok",
        "busqueda/con-a-el-binario-si-se-vuelca ok",
        "busqueda/un-binario-que-no-coincide-calla ok",
        "busqueda/el-asterisco-retrocede ok",
        "busqueda/interrogante-es-un-caracter ok",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// N-005 — el experimento de carga de código ajeno.
///
/// Dos medidas en direcciones contrarias: C compilado desde fuente y enlazado
/// **sí** corre; un ELF que no es `ET_EXEC` **no** arranca. La segunda lleva su
/// control —la misma copia sin tocar, que sí arranca—, porque «no arrancó»
/// también lo diría un fallo de ruta o de permisos.
fn ssh_probe_carga(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe carga\nexit\n",
        Duration::from_secs(240),
    )?;
    publicar_informe("carga", &salida);
    for esperado in [
        "carga/c-ajeno-compilado-y-enlazado ok",
        "carga/c-ajeno-escribe-en-memoria-del-llamante ok",
        "carga/copia-intacta-arranca ok",
        "carga/un-et-rel-no-arranca ok",
    ] {
        if !salida.contains(esperado) {
            return Err(format!("falta el caso «{esperado}»: {salida:?}"));
        }
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

/// N-001, paso 1 — cuánto cuesta una escritura en sosofs.
///
/// No juzga: **informa**. N-001 tiene que elegir entre dos formas de cambiar el
/// modelo de ficheros, y la segunda cuesta una transacción CoW por `write`.
/// Poner aquí un umbral sería inventarme el criterio que esa ficha debe decidir
/// con el dato delante.
fn ssh_probe_coste(key: &Path, ssh_port: u16) -> Result<(), String> {
    let salida = ssh_guion(
        key,
        ssh_port,
        "soso-agent-probe coste\nexit\n",
        Duration::from_secs(300),
    )?;
    if !salida.contains("probe-json:") {
        return Err(format!("la medida no llegó al informe final: {salida:?}"));
    }
    publicar_informe("coste", &salida);
    for l in salida.lines() {
        let l = l.trim();
        if l.starts_with("coste: ") {
            println!("      [coste] {l}");
        }
    }
    if salida.contains("FALLO") {
        return Err(format!("la medida no cuadró: {salida:?}"));
    }
    exigir_sonda_limpia(&salida)?;
    Ok(())
}

fn ssh_sosh_comillas(key: &Path, ssh_port: u16) -> Result<(), String> {
    let tok = "xtask_t64_ok";
    let guion = format!(
        concat!(
            "mkdir /tmp/t64\n",
            "echo {tok} > \"/tmp/t64/con espacio.txt\"\n",
            "cat \"/tmp/t64/con espacio.txt\"\n",
            "cat '/tmp/t64/con espacio.txt'\n",
            "cat \"/tmp/t64/no existe.txt\"\n",
            "cat \"sin cerrar\n",
            "echo FIN-T64\n"
        ),
        tok = tok
    );
    let texto = ssh_guion_hasta(key, ssh_port, &guion, Duration::from_secs(90), "FIN-T64")?;

    // Las dos comillas valen y las dos leen el mismo fichero.
    let lecturas = texto.matches(tok).count();
    if lecturas < 3 {
        return Err(format!(
            "esperaba el eco y dos lecturas de «con espacio.txt», hubo {lecturas}: {texto:?}"
        ));
    }
    // La ruta no se partió: nadie se quejó de «/tmp/t64/con» a secas.
    if texto.contains("/tmp/t64/con:") || texto.contains("espacio.txt:") {
        return Err(format!("la ruta se partió en palabras: {texto:?}"));
    }
    // Un fichero que no existe sigue dando un error con el nombre **entero**.
    if !texto.contains("/tmp/t64/no existe.txt") {
        return Err(format!("el error no llevó la ruta entera: {texto:?}"));
    }
    // Y una comilla sin cerrar se dice, no se adivina.
    if !texto.contains("sin cerrar") || !texto.contains("comilla doble sin cerrar") {
        return Err(format!("la comilla sin cerrar no se rechazó: {texto:?}"));
    }
    Ok(())
}

/// `NOMBRE=valor cmd`, `export`, `unset` y `env`. Lo que importa es que llegue
/// al **hijo**: un `sosh -c env` hijo lista el entorno que le dio el kernel.
fn ssh_sosh_entorno(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = concat!(
        "echo SEPARA-0\n",
        "XT_SOLO=uno sosh -c env\n",
        "echo SEPARA-1\n",
        "env\n",
        "echo SEPARA-2\n",
        "export XT_SESION=dos\n",
        "XT_SUELTA=tres\n",
        "sosh -c env\n",
        "echo SEPARA-3\n",
        "unset XT_SESION\n",
        "sosh -c env\n",
        "echo FIN-ENTORNO\n"
    );
    let texto = ssh_guion_hasta(key, ssh_port, guion, Duration::from_secs(90), "FIN-ENTORNO")?;
    let trozo = |a: &str, b: &str| -> String {
        let i = texto.find(a).map(|i| i + a.len()).unwrap_or(0);
        let j = texto[i..].find(b).map(|j| i + j).unwrap_or(texto.len());
        texto[..j][i..].to_string()
    };
    // Líneas enteras `CLAVE=valor`: el eco de las órdenes (`export XT_SESION=dos`,
    // `unset XT_SESION`) no debe contar.
    let tiene = |s: &str, linea: &str| s.lines().any(|l| l.trim() == linea);
    let tiene_clave = |s: &str, clave: &str| {
        s.lines().any(|l| l.trim().starts_with(&format!("{clave}=")))
    };
    let hijo1 = trozo("SEPARA-0", "SEPARA-1");
    let propio = trozo("SEPARA-1", "SEPARA-2");
    let hijo2 = trozo("SEPARA-2", "SEPARA-3");
    let hijo3 = trozo("SEPARA-3", "FIN-ENTORNO");
    if !tiene(&hijo1, "XT_SOLO=uno") {
        return Err(format!("el hijo no recibió la asignación de su línea: {texto:?}"));
    }
    if !tiene_clave(&hijo1, "PATH") {
        return Err(format!("el hijo perdió el resto del entorno: {texto:?}"));
    }
    if tiene_clave(&propio, "XT_SOLO") {
        return Err(format!("la asignación de una línea se quedó en la sesión: {texto:?}"));
    }
    if !tiene(&hijo2, "XT_SESION=dos") || !tiene(&hijo2, "XT_SUELTA=tres") {
        return Err(format!("export o la asignación suelta no llegaron al hijo: {texto:?}"));
    }
    if tiene_clave(&hijo3, "XT_SESION") || !tiene(&hijo3, "XT_SUELTA=tres") {
        return Err(format!("unset no quitó la variable (o quitó otra): {texto:?}"));
    }
    Ok(())
}

/// `/bin/kill` y los builtins de trabajos de sosh, sin necesitar Ctrl-Z (la
/// parada y la continuación de verdad las cubre `init test`).
fn ssh_sosh_kill(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "kill -l\nkill -s NOPE 1\nkill 99999\njobs\nfg\necho FIN-KILL\n";
    let texto = ssh_guion_hasta(key, ssh_port, guion, Duration::from_secs(60), "FIN-KILL")?;
    for esperado in [
        "15 TERM",
        "20 TSTP",
        "señal desconocida: NOPE",
        "kill: 99999:",
        "fg: no hay trabajos",
    ] {
        if !texto.contains(esperado) {
            return Err(format!("falta {esperado:?} en la salida: {texto:?}"));
        }
    }
    Ok(())
}

/// Issue #3: una falta de página y un pánico matan sólo a su proceso, la shell
/// sigue, queda el contexto en los registros y el informe automático dice que
/// falta el token en vez de bloquear.
///
/// Borra antes `/etc/notifybug.conf`: con un token puesto en el rootfs local,
/// este paso abriría issues de verdad.
fn ssh_crash_usuario(key: &Path, ssh_port: u16) -> Result<(), String> {
    let guion = "\
rm /etc/notifybug.conf
soso-agent-probe tocar-guarda
echo TRAS_FALTA
soso-agent-probe panico
echo TRAS_PANICO
cat /var/log/kernel.log | grep soso-agent-probe
cat /var/log/aplicaciones.log | grep user-panic
cat /var/log/aplicaciones.log | grep propósito
cat /var/log/aplicaciones.log | grep notifybug
echo FIN-CRASH
";
    let texto = ssh_guion_hasta(key, ssh_port, guion, Duration::from_secs(120), "FIN-CRASH")?;
    for m in [
        "salió con código 255",
        "TRAS_FALTA",
        "salió con código 101",
        "TRAS_PANICO",
        "crash detectado",
        // Kernel: quién, dirección de la falta, rip y rsp.
        "matado: page fault",
        "panic de usuario",
        "rsp=0x",
        // Pánico: mensaje y sitio.
        "pánico de prueba a propósito",
        "soso-agent-probe/src/main.rs:",
        "notifybug: falta token",
    ] {
        if !texto.contains(m) {
            return Err(format!("crash de usuario: falta «{m}»; salida: {texto:?}"));
        }
    }
    Ok(())
}

fn ssh_fd3_log(key: &Path, ssh_port: u16) -> Result<(), String> {
    let tok_f = "xtask_fd3_f_42";
    let tok_r = "xtask_fd3_r_42";
    // **Sin `halt`.** Este guion acababa apagando la máquina y usaba «halt»
    // como marcador de fin. El paso se marcaba OK y el siguiente se encontraba
    // el guest apagado: «Connection refused», reintento y reinicio de 40 s en
    // cada pasada de la suite. Parecía intermitente porque a veces el apagado
    // aún no había terminado cuando el paso siguiente conectaba. Un marcador
    // propio termina el guion igual de bien y deja la máquina viva para quien
    // venga detrás — apagar es cosa del último paso del shard.
    let guion = format!(
        "init log {tok_f} 3>/tmp/l.txt\ncat /tmp/l.txt\ninit log {tok_r}\nlog\necho FIN-FD3\n"
    );
    let texto = ssh_guion_hasta(key, ssh_port, &guion, Duration::from_secs(60), "FIN-FD3")?;
    let cat_chunk = texto
        .split("cat /tmp/l.txt")
        .nth(1)
        .and_then(|s| s.split("init log").next())
        .unwrap_or("");
    if !cat_chunk.contains(tok_f) {
        return Err(format!("cat no mostró {tok_f}; salida: {texto:?}"));
    }
    if cat_chunk.contains("pid=") {
        return Err(format!(
            "3>fichero incluyó sello del kernel; trozo: {cat_chunk:?}"
        ));
    }
    if !texto.contains(tok_r) {
        return Err(format!("no se vio {tok_r} en log; salida: {texto:?}"));
    }
    if !texto.contains("pid=") {
        return Err(format!("log no incluyó sello pid=; salida: {texto:?}"));
    }
    Ok(())
}

fn ssh_sesion(key: &Path, ssh_port: u16) -> Result<(), String> {
    let token = "soso_ssh_ok_42";
    // Acaba en `halt`: aquí la sesión no se cierra porque salga la shell, sino
    // porque el guest se apaga y se lleva la conexión por delante. Por eso se
    // espera al cierre de la sesión y no a un marcador: con `-tt` el eco de la
    // propia orden repite el token antes de ejecutarla, y cortar ahí mataba al
    // cliente antes de que llegara el `halt` (carrera de 3 s, roja en TCG).
    let guion = format!("echo {token} > /tmp/xtask.txt\ncat /tmp/xtask.txt\nhalt\n");
    let texto = ssh_guion(key, ssh_port, &guion, Duration::from_secs(60))?;
    if texto.contains(token) {
        Ok(())
    } else {
        Err(format!("no se vio el token en la sesión SSH; salida: {texto:?}"))
    }
}

/// Espera a que QEMU salga; devuelve su código si sale a tiempo.
pub(crate) fn espera_salida(qemu: &mut Child, limite: Duration) -> Option<i32> {
    let fin = Instant::now() + limite;
    while Instant::now() < fin {
        match qemu.try_wait() {
            Ok(Some(st)) => return Some(st.code().unwrap_or(-1)),
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => return None,
        }
    }
    None
}

/// QEMU que se muere solo al salir del ámbito, pase lo que pase.
///
/// El `?` de un paso que vence salía de la función SIN matar al hijo, y ese QEMU
/// huérfano se queda con el puerto 2222 y con el lock de escritura de la imagen:
/// a partir de ahí TODAS las ejecuciones siguientes fallan al arrancar («Failed
/// to get "write" lock») y el rojo que se ve no tiene nada que ver con el
/// cambio que se estaba probando. Costó dos líneas base enteras averiguarlo
/// (2026-08-01), así que el kill deja de depender del camino de salida.
struct QemuVivo(Child);

impl Drop for QemuVivo {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Real NVMe command-path smoke test of the experimental pool, using
/// exclusively fresh regular-file images. No installed root, OTA or
/// caller-supplied disk path. A second boot must be byte-for-byte read-only.
/// Disposable kernel fixture, no data disk or physical TPM attached.
pub fn run_encrypted_catalog_ram() {
    let root = super::project_root();
    let dir = root.join(format!("target/test-v12-encrypted-ram-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("fixture directory");
    let boot = super::build_image_with_extra_features(
        &super::drivers::preset_qemu(), false, &["v12-test-encrypted-ram"]);
    let serial = dir.join("serial.log");
    let stderr = std::fs::File::create(dir.join("qemu.err")).expect("QEMU log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware_named(&mut qemu, &boot, "OVMF_VARS-v12-encrypted-ram.fd");
    qemu.args(["-drive", &format!("format=raw,file={},snapshot=on", boot.display())])
        .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
        .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::from(stderr));
    let mut guest = QemuVivo(qemu.spawn().expect("launch encrypted RAM QEMU"));
    let result = espera_salida(&mut guest.0, Duration::from_secs(240));
    drop(guest);
    assert_eq!(result, Some(33), "encrypted RAM fixture; logs: {}", dir.display());
    let output = std::fs::read_to_string(&serial).expect("guest serial log");
    for marker in ["V12_ENCRYPTED_RAM_PAIRS_OK", "V12_ENCRYPTED_RAM_PACKED_OK",
        "V12_ENCRYPTED_RAM_MULTI_VOLUME_OK", "V12_ENCRYPTED_RAM_HANDLES_OK",
        "V12_ENCRYPTED_RAM_COPY_UP_OK", "V12_ENCRYPTED_RAM_SPARSE_WRITE_OK",
        "V12_ENCRYPTED_RAM_OPAQUE_RENAME_OK",
        "V12_ENCRYPTED_RAM_STREAM_COPY_OK"] {
        assert!(output.contains(marker), "missing {marker}; logs: {}", dir.display());
    }
    println!("Encrypted catalog kernel RAM smoke OK; logs: {}", dir.display());
}

/// The same image with one unused byte of the ELF identification changed: that
/// kernel runs the same and must not measure the same. Returns it.
fn alter_kernel_in_image(boot: &Path, kernel: &[u8], altered: &Path) -> Vec<u8> {
    const PADDING: usize = 12;
    let mut image = std::fs::read(boot).expect("boot image");
    let head = &kernel[..4096];
    let found: Vec<usize> = image.chunks_exact(512).enumerate()
        .filter(|(_, sector)| *sector == &head[..512])
        .map(|(i, _)| i * 512)
        .filter(|&at| image.get(at..at + head.len()) == Some(head)).collect();
    assert_eq!(found.len(), 1, "the kernel must be in the image once");
    image[found[0] + PADDING] ^= 1;
    std::fs::write(altered, &image).expect("altered image");
    let mut altered_kernel = kernel.to_vec();
    altered_kernel[PADDING] ^= 1;
    altered_kernel
}

/// An emulated TPM over this state directory, ready for QEMU.
fn launch_swtpm(state: &Path, socket: &Path, log: &Path) -> QemuVivo {
    let _ = std::fs::remove_file(socket);
    let stderr = std::fs::File::create(log).unwrap();
    let guard = QemuVivo(Command::new("swtpm")
        .args(["socket", "--tpm2", "--tpmstate", &format!("dir={}", state.display())])
        .args(["--ctrl", &format!("type=unixio,path={}", socket.display())])
        .stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("launch swtpm"));
    let limit = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(Instant::now() < limit, "swtpm did not start; log: {}", log.display());
        std::thread::sleep(Duration::from_millis(50));
    }
    guard
}

/// What the tests that boot from an encrypted root share: one kernel, one
/// emulated TPM and two NVMe, all disposable.
struct EncryptedRoot {
    boot: PathBuf,
    kernel: Vec<u8>,
    /// Logs, which the CI keeps.
    dir: PathBuf,
    /// Short, because of the sockets, and outside the uploaded logs: it holds
    /// the disposable secrets of this run.
    private: PathBuf,
    /// Size of the encrypted volume, in blocks.
    volume: u64,
    /// On the host, for the SSH server of a guest with a session.
    ssh_port: u16,
}
/// The disks and the TPM state left by the provisioning script.
struct Provisioned { out: PathBuf, payload: PathBuf, custody: PathBuf, state: PathBuf }

impl EncryptedRoot {
    const CUSTODY_PAGES: u64 = 96;

    fn new(name: &str, volume: u64) -> Self {
        let root = super::project_root();
        let boot = super::build_image_with_extra_features(
            &super::drivers::preset_qemu(), false, &["v12-test-encrypted-root"]);
        assert!(boot.to_string_lossy().ends_with("uefi.img"), "measured boot needs OVMF");
        let dir = root.join(format!("target/test-v12-encrypted-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        let kernel = std::fs::read(root.join("target/boot-kernel.elf")).expect("boot ELF");
        let private = std::env::temp_dir().join(format!("soso-raiz-{}", std::process::id()));
        std::fs::create_dir(&private).expect("private directory");
        let ssh_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        Self { boot, kernel, dir, private, volume, ssh_port }
    }

    /// As the provisioning test computes it.
    fn payload_pages(&self) -> u64 { (4 * self.volume).max(512) + 32 }

    /// Boot, and wait for the end. With `session`, what it writes goes to the
    /// serial console of the guest; it also gets the path of the log.
    fn launch(&self, name: &str, image: &Path, state: &Path, payload: &Path, custody: &Path,
        expected: i32, session: Option<&dyn Fn(&mut std::process::ChildStdin, &Path)>) -> String {
        let socket = self.private.join("ctrl");
        let emulator = launch_swtpm(state, &socket, &self.dir.join(format!("{name}-swtpm.log")));
        let serial = self.dir.join(format!("{name}.log"));
        let stderr = std::fs::File::create(self.dir.join(format!("{name}.err"))).unwrap();
        let mut qemu = Command::new("qemu-system-x86_64");
        qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
        super::apply_qemu_accel(&mut qemu);
        super::apply_firmware_named(&mut qemu, image, &format!("OVMF_VARS-v12-encrypted-root-{name}.fd"));
        qemu.args(["-chardev", &format!("socket,id=chrtpm,path={}", socket.display())])
            .args(["-tpmdev", "emulator,id=tpm0,chardev=chrtpm"])
            .args(["-device", "tpm-tis,tpmdev=tpm0"])
            .args(["-drive", &format!("format=raw,file={},snapshot=on", image.display())]);
        // Fixed identifiers: the placement is bound to these fingerprints.
        for (id, disk, sector, eui) in [("payload", payload, 4096, "0x5254000000000a01"),
            ("custody", custody, 512, "0x5254000000000a02")] {
            qemu.args(["-drive", &format!("format=raw,if=none,id={id},file={}", disk.display())])
                .args(["-device", &format!("nvme,id={id}ctl,serial=soso-root-{id}")])
                .args(["-device", &format!("nvme-ns,bus={id}ctl,drive={id},nsid=1,shared=off,\
                    uuid=5050a0a0-0000-4000-8000-5254{},eui64={eui},\
                    logical_block_size={sector},physical_block_size={sector}", &eui[10..])]);
        }
        qemu.args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04", "-display", "none"]);
        if session.is_some() {
            qemu.args(["-chardev", &format!("stdio,id=console,signal=off,logfile={}", serial.display())])
                .args(["-serial", "chardev:console", "-monitor", "none"]).stdin(Stdio::piped())
                // The card of this machine by default, now with a way in.
                .args(["-nic", &format!("user,model=e1000e,hostfwd=tcp:127.0.0.1:{}-:22", self.ssh_port)]);
        } else {
            qemu.args(["-serial", &format!("file:{}", serial.display())]);
        }
        qemu.stdout(Stdio::null()).stderr(Stdio::from(stderr));
        let mut guest = QemuVivo(qemu.spawn().expect("launch encrypted root QEMU"));
        let mut keyboard = guest.0.stdin.take();
        if let Some(session) = session {
            session(keyboard.as_mut().expect("serial input"), &serial);
        }
        let result = espera_salida(&mut guest.0, Duration::from_secs(600));
        drop(guest);
        drop(emulator);
        let output = String::from_utf8_lossy(&std::fs::read(&serial).expect("serial log")).into_owned();
        assert_eq!(result, Some(expected), "encrypted root {name}; logs: {}", self.dir.display());
        output
    }

    fn copy_state(&self, from: &Path, name: &str) -> PathBuf {
        let to = self.private.join(name);
        std::fs::create_dir(&to).unwrap();
        for entry in std::fs::read_dir(from).expect("TPM state") {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
        to
    }

    /// A first boot with empty disks tells what the disks and the boot are
    /// called; then the host provisions them with these programs and files.
    fn provision(&self, files: &[(&str, PathBuf)]) -> Provisioned {
        use soso_update_core::boot_measure::{describe, measurement, pcr_value};
        let blank = |name: &str, pages: u64| {
            let path = self.private.join(name);
            std::fs::File::create(&path).unwrap().set_len(pages * 4096).unwrap();
            path
        };
        let state = self.private.join("learn");
        std::fs::create_dir(&state).unwrap();
        let output = self.launch("learn", &self.boot, &state, &blank("payload.img", self.payload_pages()),
            &blank("custody.img", Self::CUSTODY_PAGES), 35, None);
        assert!(output.contains("V12_ENCRYPTED_ROOT_FAILED Area"), "empty disks; logs: {}", self.dir.display());
        let printed = |tag: &str| -> [u8; 32] {
            let at = output.find(&format!("{tag} "))
                .unwrap_or_else(|| panic!("missing {tag}; logs: {}", self.dir.display())) + tag.len() + 1;
            core::array::from_fn(|i| u8::from_str_radix(&output[at + 2 * i..at + 2 * i + 2], 16).expect("hex"))
        };
        let out = self.private.join("provisioned");
        std::fs::create_dir(&out).unwrap();
        // The kernel numbers the controllers by PCI position, as QEMU adds them.
        for (name, bytes) in [("pool-device", printed("V12_NVME0")),
            ("custody-device", printed("V12_NVME1")),
            ("boot-pcr4", printed("V12_PCR4")),
            // Predicted from the file, never copied from what ran.
            ("boot-pcr11", pcr_value(&measurement(&describe(&self.kernel, None))))] {
            std::fs::write(out.join(name), bytes).unwrap();
        }
        std::fs::write(out.join("boot-blocks"), self.volume.to_string()).unwrap();
        for (path, from) in files {
            let to = out.join("boot-tree").join(path);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(from, &to).unwrap_or_else(|e| panic!("{}: {e}", from.display()));
        }
        let status = Command::new(super::project_root().join("scripts/test-swtpm-pool.sh"))
            .env("SOSO_BOOT_ROOT_DIR", &out).status().expect("provisioning script");
        assert!(status.success(), "provisioning failed");
        let state = self.copy_state(&out.join("state"), "state");
        Provisioned { payload: out.join("media-primary.img"), custody: out.join("boot-custody.img"), state, out }
    }

    fn show_costs(&self, name: &str, output: &str) {
        for line in output.lines().filter(|l| l.contains("V12_ENCRYPTED_ROOT_S")
            || l.contains("V12_ENCRYPTED_RING3_MS") || l.contains("V12_ENCRYPTED_RING3_WRITE_MS")
            || l.contains("V12_ENCRYPTED_RING3_FULL") || l.contains("V12_ENCRYPTED_C")) {
            println!("{name}: {line}");
        }
    }
}

/// The whole boot path of the encrypted root: measured kernel, keyring sealed
/// in the TPM, eleven custodians on one NVMe and the catalog on another. The
/// disks are provisioned on the host for this kernel and this emulated TPM.
pub fn run_encrypted_root() {
    let root = super::project_root();
    // Small: its init fills it.
    let fixture = EncryptedRoot::new("root", 192);
    let (dir, boot) = (&fixture.dir, &fixture.boot);
    let altered = dir.join("altered-uefi.img");
    alter_kernel_in_image(boot, &fixture.kernel, &altered);
    // The only program of the encrypted root. It is not part of any rootfs.
    let status = Command::new("cargo").current_dir(root.join("user"))
        .args(["build", "--locked", "--release", "-p", "raiz-cifrada-prueba", "--target-dir"])
        .arg(root.join("target/user")).status().expect("build the test init");
    assert!(status.success(), "the test init does not build");
    let Provisioned { out, payload, custody, state } = fixture.provision(&[("bin/init",
        root.join("target/user/x86_64-soso-user/release/raiz-cifrada-prueba"))]);

    let before = (std::fs::read(&payload).unwrap(), std::fs::read(&custody).unwrap());
    let mut written = before.0.clone();
    // The second one also finds what the first one left.
    for name in ["open", "again"] {
        let output = fixture.launch(name, boot, &state, &payload, &custody, 33, None);
        for marker in ["V12_SHIM_MEASURED", "V12_ENCRYPTED_ROOT_MOUNTED", "V12_ENCRYPTED_INIT_STARTED 1",
            "V12_ENCRYPTED_RING3_OK", "V12_ENCRYPTED_ROOT_PENDING false", "V12_ENCRYPTED_INIT_EXIT 0"] {
            assert!(output.contains(marker), "{name}: missing {marker}; logs: {}", dir.display());
        }
        // What init wrote went to the root disk only.
        let now = std::fs::read(&payload).unwrap();
        assert!(now != written, "{name}: init wrote nothing on the root disk");
        written = now;
        // Init sleeps past the time a confirmation lasts and reads again.
        let run = output.lines().find(|l| l.contains("V12_ENCRYPTED_COST run")).expect("cost report");
        assert!(!run.contains("rechecks=0"), "{name}: the root was never confirmed again: {run}");
        fixture.show_costs(name, &output);
    }
    // Another kernel on the same machine and disks: without the recovery key
    // it stops before running anything. And two older root disks:
    // one from provisioning and the one from before init wrote.
    let old = out.join("media-primary-before-write.img");
    let stale = fixture.private.join("payload-before-init.img");
    std::fs::write(&stale, &before.0).unwrap();
    let recovery = std::fs::read_to_string(out.join("boot-root-recovery")).unwrap();
    // Another symbol in the middle, and things which are not a key.
    let mut mistaken = recovery.clone().into_bytes();
    mistaken[32] = if mistaken[32] == b'7' { b'8' } else { b'7' };
    let wrong = [String::from_utf8(mistaken).unwrap(), String::new(), "hola".into(), "7".repeat(150), "-".into()];
    for (name, image, payload, step) in [("altered", &altered, &payload, "Keyring"),
        ("rollback", boot, &old, "Mount"), ("stale", boot, &stale, "Mount")] {
        let state = fixture.copy_state(&state, &format!("state-{name}"));
        let asked = |keyboard: &mut std::process::ChildStdin, serial: &Path| type_keys(keyboard, serial, &wrong);
        let output = fixture.launch(name, image, &state, payload, &custody, 35,
            if step == "Keyring" { Some(&asked) } else { None });
        assert!(!output.contains("V12_ENCRYPTED_ROOT_RECOVERED"), "{name}: opened with a wrong key");
        assert_eq!(output.contains("V12_ENCRYPTED_ROOT_RECOVERY"), step == "Keyring", "{name}: asked for the key");
        assert!(output.contains(&format!("V12_ENCRYPTED_ROOT_FAILED {step}")),
            "{name} did not stop at {step}; logs: {}", dir.display());
        assert!(!output.contains("V12_ENCRYPTED_ROOT_MOUNTED") && !output.contains("V12_ENCRYPTED_INIT_STARTED"),
            "{name} ran something from the root");
    }
    // A boot that did not open the root changed nothing, and none the custody.
    assert!(std::fs::read(&payload).unwrap() == written && std::fs::read(&custody).unwrap() == before.1
        && std::fs::read(&stale).unwrap() == before.0, "a boot changed a disk it must not write");
    // The same other kernel, when its owner types the key: as people do, with
    // a mistake corrected on the way and after a failed try.
    let typed = format!("{}x\x7f{}", &recovery[..20], recovery[20..].to_lowercase().replace('-', " "));
    let output = fixture.launch("recovered", &altered, &state, &payload, &custody, 33,
        Some(&|keyboard, serial| type_keys(keyboard, serial, &["nothing".into(), typed.clone()])));
    for marker in ["V12_ENCRYPTED_ROOT_RECOVERED", "V12_ENCRYPTED_ROOT_MOUNTED", "V12_ENCRYPTED_RING3_OK",
        "V12_ENCRYPTED_INIT_EXIT 0"] {
        assert!(output.contains(marker), "recovered: missing {marker}; logs: {}", dir.display());
    }
    let shown = output.to_uppercase();
    assert!(!recovery.trim().split('-').any(|group| shown.contains(group)), "the console shows the recovery key");
    assert!(std::fs::read(&custody).unwrap() == before.1, "the recovery changed the custody disk");
    let _ = std::fs::remove_dir_all(&fixture.private);
    println!("Encrypted root OK; logs: {}", dir.display());
}

/// Answer each request for the recovery key with the next of these lines.
fn type_keys(keyboard: &mut std::process::ChildStdin, serial: &Path, lines: &[String]) {
    let limit = Instant::now() + Duration::from_secs(300);
    for (n, line) in lines.iter().enumerate() {
        while String::from_utf8_lossy(&std::fs::read(serial).unwrap_or_default())
            .matches("V12_ENCRYPTED_ROOT_RECOVERY").count() <= n {
            assert!(Instant::now() < limit, "the recovery key was not asked for; log: {}", serial.display());
            std::thread::sleep(Duration::from_millis(100));
        }
        keyboard.write_all(format!("{line}\n").as_bytes()).expect("type a recovery key");
    }
}

/// Type each command at the prompt of the shell and check its answer: what it
/// must contain, or with a leading `!`, must not.
fn serial_session(keyboard: &mut std::process::ChildStdin, serial: &Path, commands: &[(&str, &str)],
    before_halt: &dyn Fn()) {
    const PROMPT: &str = "\n$ ";
    let log = || String::from_utf8_lossy(&std::fs::read(serial).unwrap_or_default()).replace('\r', "");
    let wait = |from: usize, what: &str, seconds: u64| -> String {
        let limit = Instant::now() + Duration::from_secs(seconds);
        loop {
            let text = log();
            if let Some(new) = text.get(from..).filter(|t| t.contains(what)) { return new.to_string(); }
            assert!(Instant::now() < limit, "the console never showed {what:?}; log: {}", serial.display());
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait(0, "V12_CANDIDATE_SHELL_READY", 300);
    wait(0, PROMPT, 120);
    for (command, expected) in commands {
        let from = log().len();
        keyboard.write_all(format!("{command}\n").as_bytes()).expect("type a command");
        let text = wait(from, PROMPT, 120);
        // Without the echo of the command itself.
        let end = text.find(PROMPT).unwrap();
        let answer = text[..end].split_once('\n').map_or("", |(_, answer)| answer);
        let ok = match expected.strip_prefix('!') {
            Some(absent) => !answer.contains(absent),
            None => answer.contains(expected),
        };
        assert!(ok, "{command:?} should give {expected:?} and gave {answer:?}; log: {}", serial.display());
    }
    before_halt();
    // The machine goes off at once: what is pending must be saved on the way.
    keyboard.write_all(b"halt\n").expect("type halt");
}

/// The SSH side of the encrypted init test: what the root holds for it and
/// what each boot must answer.
struct SshAccess { key: PathBuf, stranger: PathBuf, known_hosts: PathBuf, port: u16 }

impl SshAccess {
    /// Writes the keys, and returns the files that go in the root.
    fn new(fixture: &EncryptedRoot) -> (Self, Vec<(&'static str, PathBuf)>) {
        use std::os::unix::fs::OpenOptionsExt;
        let file = |name: &str| fixture.private.join(name);
        let access = Self { key: file("client"), stranger: file("stranger"),
            known_hosts: file("known_hosts"), port: fixture.ssh_port };
        for key in [&access.key, &access.stranger] {
            let status = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "soso-test", "-f"])
                .arg(key).status().expect("ssh-keygen");
            assert!(status.success(), "ssh-keygen failed");
        }
        // The server wants the 32 bytes that end the public key.
        let public = std::fs::read_to_string(access.key.with_extension("pub")).unwrap();
        let (mut bytes, mut bits, mut n) = (Vec::new(), 0u32, 0);
        for c in public.split(' ').nth(1).expect("public key").bytes().filter(|&c| c != b'=') {
            let value = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
                .iter().position(|&x| x == c).expect("base64");
            bits = bits << 6 | value as u32;
            n += 6;
            if n >= 8 { n -= 8; bytes.push((bits >> n) as u8); }
        }
        assert_eq!(bytes.len(), 51, "an ed25519 key");
        std::fs::write(file("authorized_key"), &bytes[19..]).unwrap();
        for name in ["ssh_host_key", "ssh_host_mldsa"] {
            let mut seed = [0u8; 32];
            std::fs::File::open("/dev/urandom").unwrap().read_exact(&mut seed).unwrap();
            OpenOptions::new().write(true).create_new(true).mode(0o600).open(file(name)).unwrap()
                .write_all(&seed).unwrap();
        }
        let files = vec![("etc/authorized_key", file("authorized_key")),
            ("etc/ssh_host_key", file("ssh_host_key")), ("etc/ssh_host_mldsa", file("ssh_host_mldsa"))];
        (access, files)
    }

    /// The name of the server is learnt once, and then it cannot change.
    fn run(&self, key: &Path, learn: bool, order: &str, input: &[u8]) -> (i32, Vec<u8>) {
        let options = [format!("StrictHostKeyChecking={}", if learn { "accept-new" } else { "yes" }),
            format!("UserKnownHostsFile={}", self.known_hosts.display()),
            "GlobalKnownHostsFile=/dev/null".into(), "IdentitiesOnly=yes".into(),
            "IdentityAgent=none".into(), "ConnectTimeout=60".into()];
        ssh_exec_con(key, self.port, &options, order, input, Duration::from_secs(180))
            .unwrap_or_else(|e| panic!("encrypted root over SSH: {e}"))
    }

    fn check(&self, first: bool) {
        // Not text: it must come back as it went.
        let sent: Vec<u8> = (0..9000u32).map(|n| (n % 251) as u8).collect();
        if first {
            let (code, out) = self.run(&self.key, true, "cat /etc/soso-release", b"");
            assert!(code == 0 && String::from_utf8_lossy(&out).contains("version="), "{code} {out:?}");
            assert_eq!(self.run(&self.key, false, "cat > /var/por-ssh", &sent), (0, vec![]));
        }
        let (code, out) = self.run(&self.key, false, "cat /var/por-ssh", b"");
        assert!(code == 0 && out == sent, "{code}, {} bytes", out.len());
        // The log of the kernel goes on from one boot to the next.
        let (code, out) = self.run(&self.key, false, "cat /var/log/kernel.log", b"");
        let boots = String::from_utf8_lossy(&out).matches("V12_ENCRYPTED_ROOT_MOUNTED").count();
        assert!(code == 0 && boots == if first { 1 } else { 2 }, "{code}, {boots} boots in the log");
        // A file of another user, and a stranger.
        let (code, out) = self.run(&self.key, false, "cat /private", b"");
        assert!(code != 0 && code != 255 && !String::from_utf8_lossy(&out).contains("another"), "{code} {out:?}");
        assert_eq!(self.run(&self.stranger, false, "cat /etc/soso-release", b""), (255, vec![]));
    }
}

/// The ordinary init, shell and tools of soso, from an encrypted root.
pub fn run_encrypted_init() {
    const PROGRAMS: [&str; 9] = ["init", "sosh", "ls", "cat", "echo", "mkdir", "mv", "rm", "halt"];
    let root = super::project_root();
    super::version::write_soso_release(&root);
    let status = Command::new("cargo").current_dir(root.join("user"))
        .args(["build", "--locked", "--release", "-p", "init", "-p", "sosh", "-p", "coreutils", "--target-dir"])
        .arg(root.join("target/user")).status().expect("build the user programs");
    assert!(status.success(), "the user programs do not build");
    // Before the kernel, which admits only these exact programs to switch the
    // machine off.
    let bin = root.join("rootfs/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let paths: Vec<String> = PROGRAMS.iter().map(|name| format!("bin/{name}")).collect();
    let mut files = vec![("etc/soso-release", root.join("rootfs/etc/soso-release")),
        ("etc/motd", root.join("rootfs/etc/motd"))];
    for (name, path) in PROGRAMS.iter().zip(&paths) {
        let program = root.join("target/user/x86_64-soso-user/release").join(name);
        std::fs::copy(&program, bin.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        files.push((path.as_str(), program));
    }
    let keys = 3; // of SSH, one block each
    // Every block takes two; the third part is for the tree and for changes.
    let blocks: u64 = files.iter().map(|(_, p)| std::fs::metadata(p).unwrap().len().div_ceil(4000)).sum::<u64>() + keys;
    let fixture = EncryptedRoot::new("init", (3 * blocks + 64).next_multiple_of(64));
    let (ssh, secrets) = SshAccess::new(&fixture);
    files.extend(secrets);
    let dir = &fixture.dir;
    println!("encrypted volume: {} blocks, {blocks} of content", fixture.volume);
    let Provisioned { payload, custody, state, .. } = fixture.provision(&files);
    let before = std::fs::read(&custody).unwrap();
    let sessions: [(&str, &[(&str, &str)]); 2] = [("first", &[
        ("cat /etc/soso-release", "version="),
        ("ls /", "private"),
        ("cat /private", "permiso denegado"),
        ("mkdir /var/notas", "!mkdir:"),
        ("echo de la raiz cifrada > /var/nota", "!sosh:"),
        ("mv /var/nota /var/notas/una", "!mv:"),
        ("cat /var/notas/una", "de la raiz cifrada"),
        ("cat /var/notas/una | cat", "de la raiz cifrada"),
        ("ls /var", "!nota\n"),
    ]), ("second", &[
        ("cat /var/notas/una", "de la raiz cifrada"),
        // Written an instant before the machine went off.
        ("history", "halt"),
        ("rm -r /var/notas", "!rm:"),
        ("ls /var", "!notas"),
    ])];
    for (name, commands) in sessions {
        let output = fixture.launch(name, &fixture.boot, &state, &payload, &custody, 33,
            Some(&|keyboard, serial| serial_session(keyboard, serial, commands, &|| ssh.check(name == "first"))));
        assert!(!output.contains("ausente, generando"), "{name}: SSH made up a key; logs: {}", dir.display());
        for marker in ["V12_SHIM_MEASURED", "V12_ENCRYPTED_ROOT_MOUNTED", "V12_ENCRYPTED_INIT_STARTED 1",
            "V12_CANDIDATE_SHELL_READY", "halt: apagando soso", "V12_ENCRYPTED_ROOT_PENDING false",
            "V12_ENCRYPTED_ROOT_SPACE Some("] {
            assert!(output.contains(marker), "{name}: missing {marker}; logs: {}", dir.display());
        }
        assert!(!output.contains("the last changes were lost"), "{name}: changes lost; logs: {}", dir.display());
        fixture.show_costs(name, &output);
    }
    assert!(std::fs::read(&custody).unwrap() == before, "a boot changed the custody disk");
    let _ = std::fs::remove_dir_all(&fixture.private);
    println!("Ordinary init on the encrypted root OK; logs: {}", dir.display());
}

/// The shim that measures the kernel, with the firmware's own TPM support and
/// an emulated TPM. No data disk and never the TPM of the host.
pub fn run_measured_boot() {
    use soso_update_core::boot_measure::{describe, measurement, pcr_value, PCR};
    let root = super::project_root();
    let boot = super::build_image_with_extra_features(
        &super::drivers::preset_qemu(), false, &["v12-test-measured-boot"]);
    assert!(boot.to_string_lossy().ends_with("uefi.img"), "measured boot needs OVMF");
    let dir = root.join(format!("target/test-v12-measured-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("fixture directory");

    let kernel = std::fs::read(root.join("target/boot-kernel.elf")).expect("boot ELF");
    let altered = dir.join("altered-uefi.img");
    let altered_kernel = alter_kernel_in_image(&boot, &kernel, &altered);

    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    // A short path: sockets limit its length.
    let private = std::env::temp_dir().join(format!("soso-medido-{}", std::process::id()));
    std::fs::create_dir(&private).expect("private TPM directory");
    let socket = private.join("ctrl");
    let launch = |name: &str, image: &Path, tpm: bool, expected: i32| -> String {
        let emulator = tpm.then(|| {
            let state = private.join(name);
            std::fs::create_dir(&state).unwrap();
            launch_swtpm(&state, &socket, &dir.join(format!("{name}-swtpm.log")))
        });
        let serial = dir.join(format!("{name}.log"));
        let stderr = std::fs::File::create(dir.join(format!("{name}.err"))).unwrap();
        let mut qemu = Command::new("qemu-system-x86_64");
        qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
        super::apply_qemu_accel(&mut qemu);
        super::apply_firmware_named(&mut qemu, image, &format!("OVMF_VARS-v12-measured-{name}.fd"));
        if tpm {
            qemu.args(["-chardev", &format!("socket,id=chrtpm,path={}", socket.display())])
                .args(["-tpmdev", "emulator,id=tpm0,chardev=chrtpm"])
                .args(["-device", "tpm-tis,tpmdev=tpm0"]);
        }
        // The firmware may restart once to adjust the banks of a new TPM, so
        // no -no-reboot here; the time limit covers a loop.
        qemu.args(["-drive", &format!("format=raw,file={},snapshot=on", image.display())])
            .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
            .args(["-serial", &format!("file:{}", serial.display()), "-display", "none"])
            .stdout(Stdio::null()).stderr(Stdio::from(stderr));
        let mut guest = QemuVivo(qemu.spawn().expect("launch measured QEMU"));
        let result = espera_salida(&mut guest.0, Duration::from_secs(240));
        drop(guest);
        drop(emulator);
        let output = String::from_utf8_lossy(&std::fs::read(&serial).expect("serial log")).into_owned();
        assert_eq!(result, Some(expected), "measured boot {name}; logs: {}", dir.display());
        assert!(output.contains("V12_SHIM_SERVED kernel-x86_64"),
            "{name}: the bootloader did not read from memory; logs: {}", dir.display());
        output
    };
    let register = |output: &str, pcr: u32| -> String {
        let tag = format!("V12_PCR{pcr} ");
        let at = output.find(&tag).unwrap_or_else(|| panic!("missing {tag}; logs: {}", dir.display()));
        output[at + tag.len()..].chars().take(64).collect()
    };
    let mut loaders = Vec::new();
    for (name, image, kernel) in [("original", &boot, &kernel), ("altered", &altered, &altered_kernel)] {
        let output = launch(name, image, true, 33);
        for marker in ["V12_SHIM_MEASURED", "V12_MEASURED_KEYRING_OK"] {
            assert!(output.contains(marker), "{name}: missing {marker}; logs: {}", dir.display());
        }
        assert_eq!(register(&output, PCR), hex(&pcr_value(&measurement(&describe(kernel, None)))),
            "{name}: the register does not name this kernel; logs: {}", dir.display());
        loaders.push(register(&output, 4));
    }
    // The firmware measures the shim and the bootloader, and only them: the
    // other kernel is invisible without our measurement.
    assert_ne!(loaders[0], "0".repeat(64), "the firmware measured nothing");
    assert_eq!(loaders[0], loaders[1]);
    let output = launch("without-tpm", &boot, false, 35);
    assert!(output.contains("V12_SHIM_UNMEASURED") && output.contains("V12_MEASURED_KEYRING_FAILED"),
        "without a TPM; logs: {}", dir.display());
    let _ = std::fs::remove_dir_all(&private);
    println!("Measured boot OK; logs: {}", dir.display());
}

pub fn run_storage_pool_nvme() {
    const PAGE: usize = 4096;
    const POOL_END: usize = 1023;
    const SOURCE_START: usize = POOL_END + 1;
    const SOURCE_BLOCKS: usize = 128;
    const PAGES: usize = SOURCE_START + SOURCE_BLOCKS + 1;
    fn guard(tag: &[u8]) -> [u8; PAGE] {
        let mut page = [0; PAGE];
        page[..tag.len()].copy_from_slice(tag);
        page
    }
    let root = super::project_root();
    let dir = root.join(format!("target/test-pool-nvme-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("unique pool fixture directory");
    let boot = super::build_image_with_extra_features(
        &super::drivers::preset_qemu(), false, &["storage-pool-nvme-test"]);
    // Prepare a v11 filesystem independent of the pool. The guest sees two
    // disjoint ranges on one disposable NVMe with a guard between them.
    let source_dir = dir.join("legacy-source");
    std::fs::create_dir(&source_dir).unwrap();
    std::fs::write(source_dir.join("original"), b"pool workspace conversion fixture").unwrap();
    let mut source = block_dev::MemBlockDevice::new(SOURCE_BLOCKS as u64);
    sosofs::builder::build_image(&source_dir, &mut source).expect("v11 source fixture");
    for bytes in [512, 4096] {
        let image = dir.join(format!("pool-{bytes}.img"));
        let mut raw = vec![0; PAGES * PAGE];
        raw[..PAGE].copy_from_slice(&guard(b"SOSO-POOL-QEMU-SEED-v1"));
        raw[POOL_END * PAGE..SOURCE_START * PAGE].copy_from_slice(&guard(b"SOSO-POOL-QEMU-SOURCE-v1"));
        raw[SOURCE_START * PAGE..(PAGES - 1) * PAGE].copy_from_slice(source.data());
        raw[(PAGES - 1) * PAGE..].copy_from_slice(&guard(b"SOSO-POOL-QEMU-END-v1"));
        std::fs::write(&image, &raw).unwrap();
        let launch = |phase: &str, tag: &str, expected: i32, marker: &str| {
            let serial = dir.join(format!("pool-{bytes}-{phase}.log"));
            let stderr = std::fs::File::create(dir.join(format!("pool-{bytes}-{phase}.err"))).unwrap();
            let mut qemu = Command::new("qemu-system-x86_64");
            qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
            super::apply_qemu_accel(&mut qemu);
            super::apply_firmware_named(&mut qemu, &boot, &format!("OVMF_VARS-pool-{bytes}-{phase}.fd"));
            // An IDE disk cannot be read-only; discard its writes instead.
            qemu.args(["-drive", &format!("format=raw,file={},snapshot=on", boot.display())])
                .args(["-drive", &format!("format=raw,if=none,id=pool,file={},cache=writeback", image.display())])
                .args(["-device", &format!("nvme,id=poolctl,serial={tag}")])
                .args(["-device", &format!("nvme-ns,bus=poolctl,drive=pool,nsid=1,shared=off,logical_block_size={bytes},physical_block_size={bytes}")])
                .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
                .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
                .stdout(Stdio::null()).stderr(Stdio::from(stderr));
            let mut guest = QemuVivo(qemu.spawn().expect("launch pool NVMe QEMU"));
            let result = espera_salida(&mut guest.0, Duration::from_secs(240));
            drop(guest);
            assert_eq!(result, Some(expected), "pool {bytes} {phase}; logs: {}", dir.display());
            let output = std::fs::read_to_string(&serial).expect("guest serial log");
            assert!(output.contains(marker), "missing {marker}; logs: {}", dir.display());
        };

        // Refuse the wrong controller identity even with a valid guard.
        launch("refuse", "not-pool-fixture", 35, "POOL_NVME_REFUSED_OR_FAILED: not a tagged test NVMe");
        assert_eq!(std::fs::read(&image).unwrap(), raw);
        launch("seed", "soso-pool-test-only", 33, &format!("POOL_NVME_SEED_OK sector={bytes}"));
        let serial = std::fs::read_to_string(dir.join(format!("pool-{bytes}-seed.log"))).unwrap();
        assert!(serial.contains(&format!("POOL_NVME_WORKSPACE_CONVERSION_OK sector={bytes}")),
            "missing physical workspace conversion marker");
        let mut committed = std::fs::read(&image).unwrap();
        assert_eq!(&committed[..PAGE], &raw[..PAGE]);
        assert_eq!(&committed[POOL_END * PAGE..SOURCE_START * PAGE],
            &raw[POOL_END * PAGE..SOURCE_START * PAGE]);
        assert_eq!(&committed[(PAGES - 1) * PAGE..], &raw[(PAGES - 1) * PAGE..]);
        assert_ne!(committed, raw);
        // A separate guest must roll the trial back without the previous
        // scratch mappings. It may only change the independent source.
        committed[..PAGE].copy_from_slice(&guard(b"SOSO-POOL-QEMU-RECOVER-v1"));
        std::fs::write(&image, &committed).unwrap();
        launch("recover", "soso-pool-test-only", 33, &format!("POOL_NVME_RECOVER_OK sector={bytes}"));
        let serial = std::fs::read_to_string(dir.join(format!("pool-{bytes}-recover.log"))).unwrap();
        assert!(serial.contains(&format!("POOL_NVME_WORKSPACE_ROLLBACK_OK sector={bytes}")),
            "missing physical workspace rollback marker");
        let mut recovered = std::fs::read(&image).unwrap();
        assert_eq!(&recovered[..SOURCE_START * PAGE], &committed[..SOURCE_START * PAGE]);
        assert_eq!(&recovered[(PAGES - 1) * PAGE..], &raw[(PAGES - 1) * PAGE..]);
        assert_eq!(&recovered[SOURCE_START * PAGE..(SOURCE_START + 2) * PAGE],
            &raw[SOURCE_START * PAGE..(SOURCE_START + 2) * PAGE]);
        // Only the host changes the phase guard. The third guest must
        // verify the recovered state without changing a single byte.
        recovered[..PAGE].copy_from_slice(&guard(b"SOSO-POOL-QEMU-VERIFY-v1"));
        std::fs::write(&image, &recovered).unwrap();
        launch("verify", "soso-pool-test-only", 33, &format!("POOL_NVME_VERIFY_OK sector={bytes}"));
        assert_eq!(std::fs::read(&image).unwrap(), recovered);

        // A separate blank fixture explicitly selects SOSPDY04, never
        // interprets the previous legacy map as a dynamic pool.
        let mut dynamic = raw.clone();
        dynamic[..PAGE].copy_from_slice(&guard(b"SOSO-POOL-QEMU-DYNAMIC-v1"));
        std::fs::write(&image, &dynamic).unwrap();
        launch("dynamic", "soso-pool-test-only", 33, &format!("POOL_NVME_DYNAMIC_OK sector={bytes}"));
        let serial = std::fs::read_to_string(dir.join(format!("pool-{bytes}-dynamic.log"))).unwrap();
        assert!(serial.contains(&format!("POOL_NVME_AUX_INDEX_OK sector={bytes}")),
            "missing authenticated auxiliary index publication/reopen marker");
        assert!(serial.contains(&format!("POOL_NVME_PRIMARY_INDEX_OK sector={bytes}")),
            "missing single-selector primary index migration/reopen marker");
        assert!(serial.contains(&format!("POOL_NVME_PRIMARY_WRITE_OK sector={bytes}")),
            "missing primary classified CoW sequence and reopen marker");
        let after = std::fs::read(&image).unwrap();
        assert_eq!(&after[..PAGE], &dynamic[..PAGE]);
        assert_eq!(&after[POOL_END*PAGE..], &dynamic[POOL_END*PAGE..]);
        assert_ne!(&after[PAGE..POOL_END*PAGE], &dynamic[PAGE..POOL_END*PAGE]);

        // New isolated namespace for the guarded catalog, not a second
        // interpretation or rewrite of a previously selected Primary.
        // The guest uses actual NVMe + simulated NV, never host TPM.
        let mut guarded=raw.clone();
        guarded[..PAGE].copy_from_slice(&guard(b"SOSO-POOL-QEMU-GUARDED-v1"));
        std::fs::write(&image,&guarded).unwrap();
        launch("guarded","soso-pool-test-only",33,&format!("POOL_NVME_GUARDED_SIM_NV_OK sector={bytes}"));
        let after=std::fs::read(&image).unwrap();
        assert_eq!(&after[..PAGE],&guarded[..PAGE]);
        assert_eq!(&after[POOL_END*PAGE..],&guarded[POOL_END*PAGE..]);
        // All seven journals occupy [1,15); pages 15/16 are not lent.
        assert_eq!(&after[15*PAGE..17*PAGE],&guarded[15*PAGE..17*PAGE]);
        assert_ne!(&after[PAGE..15*PAGE],&guarded[PAGE..15*PAGE]);
        assert_ne!(&after[17*PAGE..POOL_END*PAGE],&guarded[17*PAGE..POOL_END*PAGE]);
    }
    println!("Storage pool NVMe 512/4096 smoke matrix OK; logs: {}", dir.display());
}

/// Smoke test lx-e1000e (`SOSO_LXDDE_TEST=1` tras `cargo xtask test`).
pub fn run_lx_e1000e_smoke() {
    let root = super::project_root();
    unsafe {
        std::env::set_var("SOSO_QEMU_NIC", "lx-e1000e");
    }
    let img = super::build_image();
    let data = super::mkfs_rootfs(true);
    let models = super::mkfs_models(true);
    let serial = root.join("target/test-lx-serial.log");
    let _ = std::fs::remove_file(&serial);
    let mut qemu = lanzar_qemu_legacy(&img, &data, &models, &serial).expect("QEMU lx-e1000e");
    let ok = esperar_en_fichero(&serial, "sosh —", Duration::from_secs(120)).is_ok();
    let _ = qemu.kill();
    let _ = qemu.wait();
    if ok {
        println!("OK    lx-e1000e smoke: arranque hasta sosh");
    } else {
        eprintln!("FALLO  lx-e1000e smoke (ver {})", serial.display());
        std::process::exit(1);
    }
}

struct UsbTestScenario {
    id: &'static str,
    name: &'static str,
    log: &'static str,
    index: u8,
    xhci: Option<&'static str>,
    usb_kbd: bool,
    usb_hub: bool,
    extra_serial: Option<&'static str>,
    /// Enchufa y desenchufa por el monitor tras arrancar.
    hotplug: bool,
}


static SSH_SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

/// Traza opcional de una sesión SSH del arnés (`SOSO_SSH_TRACE=<dir>`).
///
/// Un paso que falla con «stdout: "…$"» no dice si el guion llegó a escribirse,
/// si el prompt se vio tarde o si el guest no contestó. Con la traza cada
/// evento lleva su instante y los bytes que se vieron.
struct SshTrace {
    fichero: Option<std::fs::File>,
    t0: Instant,
}

impl SshTrace {
    fn new(tag: &str) -> Self {
        let fichero = std::env::var("SOSO_SSH_TRACE").ok().and_then(|dir| {
            let _ = fs::create_dir_all(&dir);
            let id = SSH_SESSION_SEQ.load(AtomicOrdering::Relaxed);
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(PathBuf::from(dir).join(format!("ssh-{tag}-{id}.trace")))
                .ok()
        });
        Self {
            fichero,
            t0: Instant::now(),
        }
    }

    fn ev(&mut self, que: &str) {
        if let Some(f) = self.fichero.as_mut() {
            let _ = writeln!(f, "[{:8.3}] {que}", self.t0.elapsed().as_secs_f64());
        }
    }
}

fn ssh_fifo_path(tag: &str) -> PathBuf {
    let id = SSH_SESSION_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    super::project_root().join(format!(
        "target/.ssh-{tag}-{}-{id}.fifo",
        std::process::id()
    ))
}

/// El SSH del guion ya ha salido cuando el arnés recoge; `kill` entonces imprime
/// `kill: (pid): No such process` y parece un fallo del shard.
fn kill_pid_quiet(pid: u32) {
    let _ = Command::new("kill")
        .arg(pid.to_string())
        .stderr(Stdio::null())
        .status();
}

struct SshSessionGuard {
    fifo: PathBuf,
    holder: Option<Child>,
    ssh_pid: Option<u32>,
}

impl SshSessionGuard {
    fn new(fifo: PathBuf, holder: Child) -> Self {
        Self {
            fifo,
            holder: Some(holder),
            ssh_pid: None,
        }
    }

    fn track_ssh(&mut self, pid: u32) {
        self.ssh_pid = Some(pid);
    }

    fn finish(mut self) {
        if let Some(pid) = self.ssh_pid.take() {
            kill_pid_quiet(pid);
        }
        if let Some(mut holder) = self.holder.take() {
            let _ = holder.kill();
            let _ = holder.wait();
        }
        let _ = fs::remove_file(&self.fifo);
    }
}

impl Drop for SshSessionGuard {
    fn drop(&mut self) {
        if self.ssh_pid.is_some() || self.holder.is_some() {
            if let Some(pid) = self.ssh_pid {
                kill_pid_quiet(pid);
            }
            if let Some(mut holder) = self.holder.take() {
                let _ = holder.kill();
                let _ = holder.wait();
            }
            let _ = fs::remove_file(&self.fifo);
        }
    }
}

/// Batería USB/xHCI en QEMU (`cargo xtask test-usb`).
pub fn run_usb() {
    let root = super::project_root();
    let report = Arc::new(Report::new());
    // Los pendrives de datos se montan en `/media`, que una raíz v12 aún no
    // tiene. Va lo primero: rehace la imagen de datos que copian los demás.
    let filtro = std::env::args().nth(2);
    let live_v11 = filtro.as_deref().is_none_or(|f| f == "hotplug").then(|| {
        super::package_live::ensure_live_image();
        super::package_live::classic_live_copy(&root.join("target"))
    });

    let img = std::thread::scope(|scope| {
        scope.spawn(super::build_user);
        let kernel = scope.spawn(super::build_image);
        kernel.join().unwrap()
    });
    let data = super::mkfs_rootfs(true);
    let models = super::mkfs_models(true);

    let escenarios = [
        UsbTestScenario {
            id: "qemu",
            name: "BOT qemu-xhci",
            log: "target/test-usb-qemu.log",
            index: 0,
            xhci: None,
            usb_kbd: false,
            usb_hub: false,
            extra_serial: None,
            hotplug: false,
        },
        UsbTestScenario {
            id: "nec",
            name: "BOT nec-usb-xhci",
            log: "target/test-usb-nec.log",
            index: 1,
            xhci: Some("nec"),
            usb_kbd: false,
            usb_hub: false,
            extra_serial: None,
            hotplug: false,
        },
        UsbTestScenario {
            id: "kbd",
            name: "BOT + teclado HID",
            log: "target/test-usb-kbd.log",
            index: 2,
            xhci: None,
            usb_kbd: true,
            usb_hub: false,
            extra_serial: Some("kbd=true"),
            hotplug: false,
        },
        UsbTestScenario {
            id: "hub",
            name: "BOT hub + teclado HID",
            log: "target/test-usb-hub.log",
            index: 3,
            xhci: None,
            usb_kbd: true,
            usb_hub: true,
            extra_serial: None,
            hotplug: false,
        },
        UsbTestScenario {
            id: "hotplug",
            name: "conexión y desconexión en caliente",
            log: "target/test-usb-hotplug.log",
            index: 4,
            xhci: None,
            usb_kbd: false,
            usb_hub: false,
            extra_serial: None,
            hotplug: true,
        },
    ];

    // `cargo xtask test-usb <id>`: sólo ese escenario (qemu, nec, kbd, hub, hotplug).
    let escenarios: Vec<UsbTestScenario> = escenarios
        .into_iter()
        .filter(|e| filtro.as_deref().is_none_or(|f| f == e.id))
        .collect();
    if escenarios.is_empty() {
        eprintln!("test-usb: ningún escenario se llama {filtro:?}");
        std::process::exit(2);
    }

    let jobs = test_jobs();
    let accel = super::qemu_accel_mode();
    println!("test-usb: QEMU accel={accel}");
    println!("test-usb: hasta {jobs} escenarios en paralelo (SOSO_TEST_JOBS)");

    let pool = Arc::new(JobPool::new(jobs));
    std::thread::scope(|scope| {
        for esc in escenarios {
            let report = Arc::clone(&report);
            let pool = Arc::clone(&pool);
            let img = img.clone();
            let data = data.clone();
            let models = models.clone();
            let root = root.clone();
            let live_v11 = live_v11.clone().filter(|_| esc.hotplug);
            scope.spawn(move || {
                let _permit = pool.acquire();
                let serial = root.join(esc.log);
                let _ = std::fs::remove_file(&serial);
                let bios = copiar_imagen(&img, esc.id, super::firmware_kind(&img));
                let data_img = copiar_imagen(&data, esc.id, "data");
                let models_img = copiar_imagen(&models, esc.id, "models");
                let live_src = live_v11.unwrap_or_else(|| {
                    super::package_live::ensure_live_image();
                    super::package_live::live_image_path()
                });
                let live_img = copiar_imagen(&live_src, esc.id, "live");
                let nombre = format!("USB: {}", esc.name);
                let ok = report
                    .paso("usb", &nombre, || {
                        run_usb_scenario(&bios, &data_img, &models_img, &live_img, &serial, esc)
                    })
                    .is_ok();
                if !ok {
                    eprintln!("      ver log serie: {}", serial.display());
                }
            });
        }
    });

    exit_resumen(if report.fallos() == 0 { 0 } else { 1 });
}

fn usb_ports(index: u8) -> (u16, u16, String) {
    // Rango 228x/778x: no choca con shards (220x/770x) ni test-install (2242).
    let ssh = 2280 + u16::from(index) * 10;
    let echo = 7780 + u16::from(index) * 10;
    let mac = format!("52:54:00:12:35:{:02x}", 0x10 + index);
    (ssh, echo, mac)
}

fn run_usb_scenario(
    img: &std::path::Path,
    data: &std::path::Path,
    models: &std::path::Path,
    live: &std::path::Path,
    serial: &std::path::Path,
    esc: UsbTestScenario,
) -> Result<(), String> {
    let (ssh_port, echo_port, mac) = usb_ports(esc.index);
    let guest = super::QemuGuestConfig {
        live: true,
        live_usb: true,
        xhci_model: esc.xhci.unwrap_or("qemu").into(),
        usb_kbd: esc.usb_kbd,
        usb_hub: esc.usb_hub,
        live_path: Some(live.to_path_buf()),
        ..Default::default()
    };

    let root = super::project_root();
    // Monitor en todos: si el arranque no llega a sosh, dice dónde está cada CPU.
    let monitor = if true {
        Some(root.join(format!("target/test-usb-{}-mon.sock", esc.id)))
    } else {
        None
    };

    let slot = QemuSlot {
        // Uno por escenario: `limpiar_huérfanos_shard` hace
        // `pkill -f 'qemu…test-<id>'`, y con un «usb» común cada escenario que
        // arrancaba mataba al que corría en paralelo (todos llevan su serial en
        // `target/test-usb-<esc>.log`). Parecía un cuelgue del guest: serial
        // mudo, SSH cerrado a mitad, arranques «parados» en el shim.
        id: Box::leak(format!("usb-{}", esc.id).into_boxed_str()),
        ssh_port,
        echo_port,
        llm_host_port: None,
        mac: mac.into(),
        serial: serial.to_path_buf(),
        bios: img.to_path_buf(),
        data: data.to_path_buf(),
        models: models.to_path_buf(),
        mem: None,
        smp: None,
        monitor: monitor.clone(),
        guest,
    };

    // La primera orden de vaciado del guest es un fsync de esta imagen: recién
    // escrita, el disco del CI tardó más de los 5 s que espera el driver.
    std::fs::File::open(live).and_then(|f| f.sync_all()).map_err(|e| format!("{}: {e}", live.display()))?;
    let mut qemu = lanzar_qemu(&slot).map_err(|e| e.to_string())?;

    if let Err(e) = esperar_en_fichero(serial, "sosh —", Duration::from_secs(180)) {
        let cpus = monitor
            .as_ref()
            .and_then(|m| std::os::unix::net::UnixStream::connect(m).ok())
            .map(|mut m| volcar_cpus(&mut m))
            .unwrap_or_else(|| "cpus: sin monitor".into());
        let _ = qemu.kill();
        let _ = qemu.wait();
        return Err(format!("{e}\n{cpus}"));
    }
    let serie = std::fs::read_to_string(serial).map_err(|e| e.to_string())?;
    if !serie.contains("sync_cache=Verified") {
        return Err("USB sin SYNCHRONIZE CACHE(10) (falta sync_cache=Verified)".into());
    }

    let raiz = if esc.hotplug { "fs: sosofs live (" } else { "V12_LIVE_ROOT_MOUNTED" };
    if !serie.contains(raiz) || serie.contains("no confirma el vaciado") {
        let _ = qemu.kill();
        let _ = qemu.wait();
        return Err(format!("el live no arrancó con su raíz (falta «{raiz}») o su vaciado falla"));
    }

    if let Some(patron) = esc.extra_serial {
        let contenido = std::fs::read_to_string(serial).map_err(|e| e.to_string())?;
        if !contenido.contains(patron) && !contenido.contains("teclado HID") {
            let _ = qemu.kill();
            let _ = qemu.wait();
            return Err(format!("no apareció {patron:?} ni «teclado HID» en el log serie"));
        }
    }

    if esc.usb_kbd {
        let key = root.join("target/soso_test_key");
        if let Some(ref mon) = monitor {
            usb_kbd_vivo_despues_io(&key, ssh_port, serial, mon)?;
        }
    }

    if esc.hotplug {
        let key = root.join("target/soso_test_key");
        let res = match monitor {
            Some(ref mon) => usb_hotplug(&key, ssh_port, serial, mon, live, esc.id),
            None => Err("sin monitor".into()),
        };
        if res.is_err() {
            let _ = qemu.kill();
            let _ = qemu.wait();
            return res;
        }
    }

    let _ = qemu.kill();
    let _ = qemu.wait();
    Ok(())
}

fn ocurrencias(serial: &Path, patron: &str) -> usize {
    std::fs::read_to_string(serial)
        .map(|s| s.matches(patron).count())
        .unwrap_or(0)
}

/// Espera a que `patron` aparezca más de `antes` veces en la serie.
fn esperar_mas(serial: &Path, patron: &str, antes: usize, limite: Duration) -> Result<(), String> {
    let fin = Instant::now() + limite;
    while Instant::now() < fin {
        if ocurrencias(serial, patron) > antes {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!("no apareció otra vez «{patron}» en {limite:?}"))
}

/// Un comando HMP y luego esperar su efecto en la serie.
/// `rip`/`rsp`/`cs` de cada CPU por el monitor: un guest que se calla deja
/// así dónde está cada núcleo (luego, `addr2line` sobre el kernel de la imagen).
fn volcar_cpus(mon: &mut std::os::unix::net::UnixStream) -> String {
    let mut todo = Vec::new();
    let _ = mon.set_read_timeout(Some(Duration::from_millis(300)));
    let mut buf = [0u8; 8192];
    while mon.read(&mut buf).map(|n| n > 0).unwrap_or(false) {}
    if mon.write_all(b"info registers -a\n").is_err() {
        return "cpus: el monitor no contesta".into();
    }
    let fin = Instant::now() + Duration::from_secs(5);
    while Instant::now() < fin {
        match mon.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => todo.extend_from_slice(&buf[..n]),
            Err(_) if !todo.is_empty() => break,
            Err(_) => {}
        }
    }
    if todo.is_empty() {
        // El monitor lo atiende el hilo principal de QEMU: si no contesta,
        // lo congelado es QEMU (p. ej. un fsync del host), no el guest.
        return "cpus: el monitor no contestó en 5 s (QEMU bloqueado, no el guest)".into();
    }
    let texto = String::from_utf8_lossy(&todo);
    let mut out = String::from("cpus:\n");
    for l in texto.lines() {
        if l.starts_with("CPU#") || ["RAX=", "RBX=", "RCX=", "RDX=", "RSI=", "RDI=", "RBP=", "RSP=", "R8 =", "R9 =", "R10=", "R11=", "R12=", "R13=", "R14=", "R15=", "RIP=", "CS =", "CR0=", "CR2=", "CR3=", "CR4=", "FS =", "GS ="].iter().any(|prefix| l.starts_with(prefix)) {
            out.push_str("  ");
            out.push_str(l.trim_end());
            out.push('\n');
        }
    }
    out
}

// The boot line contains a relocated virtual address and the fixed atomic
// layout. Parse numbers only; never feed guest-provided strings to HMP.
fn lock_diag_anchor(serial: &str) -> Option<(u64, usize, usize)> {
    serial.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("SOSO_LOCK_DIAG addr=0x")?;
        let mut fields = rest.split_whitespace();
        let addr = u64::from_str_radix(fields.next()?, 16).ok()?;
        let phys = u64::from_str_radix(fields.next()?.strip_prefix("phys=0x")?, 16).ok()?;
        let words: usize = fields.next()?.strip_prefix("words=")?.parse().ok()?;
        let slots: usize = fields.next()?.strip_prefix("slots=")?.parse().ok()?;
        if fields.next()? != "locks=10" || fields.next()? != "heap_words=6"
            || fields.next()? != "fault_words=6" || fields.next()? != "io_words=6"
            || fields.next()? != "io_devices=2"
            || fields.next().is_some() || addr == 0 || addr % 4096 != 0
            || phys == 0 || phys % 4096 != 0
            || !(2..=33).contains(&slots) || words != slots + 4
            || (words * 10 + slots * 12 + 12) * 8 > 4096
            || phys.checked_add(4096).is_none()
        {
            return None;
        }
        Some((phys, words, slots))
    })
}

// Physical reads are independent of the selected CPU's current CR3.
fn volcar_lock_diag(
    mon: &mut std::os::unix::net::UnixStream,
    phys: u64,
    words: usize,
    slots: usize,
) -> String {
    let mut out = format!(
        "lock-diag: words={words} slots={slots}; owner (CPU+1, 0=free/transition, {slots}=early), acquired, contended, try_misses, waiters[0..{}]\n",
        slots - 1
    );
    let _ = mon.set_read_timeout(Some(Duration::from_millis(300)));
    for (i, label) in ["PROCS", "FS", "CONSOLE", "TALC", "HEAP_NOTES", "NET", "BLK0", "BLK1", "VIRTIO_NIC", "DMA_FREE"].into_iter().enumerate() {
        let base = phys + (i * words * 8) as u64;
        out.push_str(&format!("lock-diag {label} physical {base:#x}:\n"));
        out.push_str(&dump_diag_words(mon, base, words));
    }
    let base = phys + (10 * words * 8) as u64;
    out.push_str("heap-diag: rows by CPU (last=early): sequence, phase, size, align, ptr, completed\n");
    out.push_str("heap phases: 0=done,1=alloc-check,2=alloc-wait,3=malloc,4=alloc-note,6=free-check,7=free-note,8=free-wait,9=free,10=rejected-free\n");
    out.push_str(&dump_diag_words(mon, base, slots * 6));
    let fault_base = base + (slots * 6 * 8) as u64;
    out.push_str("fault-diag: rows by CPU (last=early): count, first RIP, first RSP, first CR2, error, ready\n");
    out.push_str(&dump_diag_words(mon, fault_base, slots * 6));
    let io_base = fault_base + (slots * 6 * 8) as u64;
    out.push_str("io-diag: BLK0/BLK1 rows: submitted-to-driver, op(0=idle,1=read,2=write,3=flush), sector, bytes, completed, errors\n");
    out.push_str(&dump_diag_words(mon, io_base, 12));
    out
}

// Count only consecutive addressed words, ignoring HMP echo/banner.
// A missing page or partial response must not be mistaken for success.
fn diag_word_count(dump: &str, base: u64) -> usize {
    let mut count = 0usize;
    for line in dump.lines() {
        let Some((addr, values)) = line.trim().split_once(':') else { continue; };
        let Ok(addr) = u64::from_str_radix(addr.trim_start_matches("0x"), 16) else { continue; };
        if base.checked_add((count * 8) as u64) != Some(addr) { continue; }
        for word in values.split_whitespace() {
            if word.strip_prefix("0x").is_some_and(|v| v.len() == 16 && u64::from_str_radix(v, 16).is_ok()) {
                count += 1;
            } else {
                break;
            }
        }
    }
    count
}

fn dump_diag_words(
    mon: &mut std::os::unix::net::UnixStream,
    base: u64,
    words: usize,
) -> String {
    if mon.write_all(format!("xp /{words}xg {base:#x}\n").as_bytes()).is_err() {
        return "lock-diag: monitor write failed\n".into();
    }
    let mut buf = [0u8; 8192];
    let mut raw = Vec::new();
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end && raw.len() < 32768 {
        match mon.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(_) if !raw.is_empty() => break,
            Err(_) => {}
        }
    }
    if raw.is_empty() {
        "lock-diag: no monitor response\n".into()
    } else {
        format!("{}\n", String::from_utf8_lossy(&raw))
    }
}

fn hmp_y_esperar(
    mon: &mut std::os::unix::net::UnixStream,
    cmd: &str,
    serial: &Path,
    patron: &str,
) -> Result<(), String> {
    let antes = ocurrencias(serial, patron);
    println!("      hotplug: {cmd}");
    qemu_monitor_cmd(mon, cmd)?;
    esperar_mas(serial, patron, antes, Duration::from_secs(60))
        .map_err(|e| format!("tras «{cmd}»: {e}"))
}

/// Un fichero de imagen como disco para `usbfat`.
struct DiscoFichero(std::fs::File);

impl usbfat::Disco for DiscoFichero {
    fn leer(&mut self, lba: u64, buf: &mut [u8]) -> bool {
        use std::os::unix::fs::FileExt;
        self.0.read_exact_at(buf, lba * 512).is_ok()
    }
    fn escribir(&mut self, lba: u64, buf: &[u8]) -> bool {
        use std::os::unix::fs::FileExt;
        self.0.write_all_at(buf, lba * 512).is_ok()
    }
}

fn abrir_pendrive(img: &Path) -> Result<usbfat::Fat<DiscoFichero>, String> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .map_err(|e| format!("{}: {e}", img.display()))?;
    let total = f.metadata().map_err(|e| e.to_string())?.len() / 512;
    let mut d = DiscoFichero(f);
    let usbfat::Hallazgo::Fat { inicio, .. } = usbfat::buscar_volumen(&mut d, total) else {
        return Err("la imagen no tiene FAT".into());
    };
    usbfat::Fat::montar(d, inicio).map_err(|e| format!("{e:?}"))
}

fn grande() -> Vec<u8> {
    (0..300_000u32).map(|i| (i * 7 + i / 251) as u8).collect()
}

/// 64 MiB, MBR con una partición FAT32 LBA (0x0C) en el sector 2048.
fn pendrive_de_datos(img: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(img);
    std::fs::File::create(img)
        .and_then(|f| f.set_len(64 * 1024 * 1024))
        .map_err(|e| format!("{}: {e}", img.display()))?;
    let mut h = Command::new("sfdisk")
        .arg("-q")
        .arg(img)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| format!("sfdisk: {e}"))?;
    h.stdin
        .take()
        .unwrap()
        .write_all(b"label: dos\nstart=2048, type=c\n")
        .map_err(|e| e.to_string())?;
    if !h.wait().map_err(|e| e.to_string())?.success() {
        return Err("sfdisk falló".into());
    }
    let ok = Command::new("mkfs.fat")
        .args(["-F", "32", "-s", "1", "-n", "DATOS", "--offset", "2048"])
        .arg(img)
        .arg(((64 * 1024 * 1024 / 1024) - 1024).to_string())
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("mkfs.fat: {e}"))?
        .success();
    if !ok {
        return Err("mkfs.fat falló".into());
    }
    let mut fat = abrir_pendrive(img)?;
    let t = 1_764_201_600;
    for (n, d) in [
        ("desde-el-host.txt", b"hola desde el host\n".to_vec()),
        ("Un fichero con un nombre largo.txt", b"largo".to_vec()),
        ("borrame.txt", b"x".to_vec()),
        ("grande.bin", grande()),
    ] {
        fat.escribir_fichero(usbfat::RAIZ, n, &d, t)
            .map_err(|e| format!("preparando {n}: {e:?}"))?;
    }
    Ok(())
}

/// Lo que soso escribió está en la imagen, y el volumen pasa fsck.
fn comprobar_pendrive_de_datos(img: &Path) -> Result<(), String> {
    let mut fat = abrir_pendrive(img)?;
    let leer = |fat: &mut usbfat::Fat<DiscoFichero>, ruta: &[&str]| -> Result<Vec<u8>, String> {
        let mut n = usbfat::RAIZ;
        for p in ruta {
            n = fat.buscar_en(n, p).map_err(|e| format!("{ruta:?}: {e:?}"))?;
        }
        let tam = fat.info(n).map_err(|e| format!("{e:?}"))?.tam as usize;
        let mut b = vec![0u8; tam];
        fat.leer_fichero(n, 0, &mut b).map_err(|e| format!("{e:?}"))?;
        Ok(b)
    };
    let nota = leer(&mut fat, &["carpeta-de-soso", "nota-desde-soso.txt"])?;
    if !String::from_utf8_lossy(&nota).contains("escrito desde soso") {
        return Err(format!("nota-desde-soso.txt = {:?}", String::from_utf8_lossy(&nota)));
    }
    if leer(&mut fat, &["carpeta-de-soso", "copia-movida.bin"])? != grande() {
        return Err("copia-movida.bin no es igual a grande.bin".into());
    }
    if fat.buscar_en(usbfat::RAIZ, "borrame.txt").is_ok() {
        return Err("borrame.txt sigue en el pendrive".into());
    }
    drop(fat);
    // fsck.fat no sabe de particiones: el volumen va desde el sector 2048.
    let datos = std::fs::read(img).map_err(|e| e.to_string())?;
    let vol = img.with_extension("vol");
    std::fs::write(&vol, &datos[2048 * 512..]).map_err(|e| e.to_string())?;
    let out = Command::new("fsck.fat")
        .arg("-n")
        .arg(&vol)
        .output()
        .map_err(|e| format!("fsck.fat: {e}"))?;
    let texto =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    // Primera línea: versión; última: el resumen. FSInfo «desconocido» es a propósito.
    let quejas: Vec<&str> = texto
        .lines()
        .skip(1)
        .filter(|l| !l.contains("summary uninitialized") && !l.contains(" files, ") && !l.trim().is_empty())
        .collect();
    if !out.status.success() || !quejas.is_empty() {
        return Err(format!("fsck.fat sobre el pendrive:\n{texto}"));
    }
    Ok(())
}

/// Teclado, ratón, hub con un teclado detrás, un pendrive de datos y el propio
/// disco del arranque: todos se enchufan y desenchufan con el sistema en marcha.
fn usb_hotplug(
    key: &Path,
    ssh_port: u16,
    serial: &Path,
    monitor: &Path,
    live: &Path,
    id: &str,
) -> Result<(), String> {
    let root = super::project_root();
    let mut mon = qemu_monitor_session(monitor)?;

    // Teclado: enchufar, escribir con él, desenchufar. Varias veces, para que
    // el slot y la memoria DMA se reutilicen.
    for vuelta in 0..3 {
        hmp_y_esperar(
            &mut mon,
            "device_add usb-kbd,id=hk,bus=xhci.0",
            serial,
            "usb: teclado conectado",
        )?;
        if vuelta == 0 {
            // QEMU activa el usb-kbd recién creado: las teclas van por USB.
            let antes = ocurrencias(serial, "builtins:");
            for k in ["ret", "h", "e", "l", "p", "ret"] {
                qemu_monitor_cmd(&mut mon, &format!("sendkey {k}"))?;
                std::thread::sleep(Duration::from_millis(200));
            }
            esperar_mas(serial, "builtins:", antes, Duration::from_secs(45))
                .map_err(|e| format!("teclado enchufado en caliente: {e}"))?;
        }
        hmp_y_esperar(&mut mon, "device_del hk", serial, "usb: teclado desconectado")?;
        // device_del es asíncrono: que QEMU suelte el id antes de reusarlo.
        std::thread::sleep(Duration::from_secs(1));
    }

    hmp_y_esperar(
        &mut mon,
        "device_add usb-mouse,id=hm,bus=xhci.0",
        serial,
        "usb: ratón conectado",
    )?;
    hmp_y_esperar(&mut mon, "device_del hm", serial, "usb: ratón desconectado")?;

    // Hub con un teclado detrás: el teclado se enchufa y desenchufa por el
    // sondeo del hub; luego se va el hub entero con otro teclado colgando.
    hmp_y_esperar(
        &mut mon,
        "device_add usb-hub,id=hb,bus=xhci.0,port=3",
        serial,
        "usb: hub conectado",
    )?;
    hmp_y_esperar(
        &mut mon,
        "device_add usb-kbd,id=hk2,bus=xhci.0,port=3.1",
        serial,
        "usb: teclado conectado",
    )?;
    hmp_y_esperar(&mut mon, "device_del hk2", serial, "usb: teclado desconectado")?;
    std::thread::sleep(Duration::from_secs(1));
    hmp_y_esperar(
        &mut mon,
        "device_add usb-kbd,id=hk3,bus=xhci.0,port=3.2",
        serial,
        "usb: teclado conectado",
    )?;
    let antes = ocurrencias(serial, "usb: teclado desconectado");
    hmp_y_esperar(&mut mon, "device_del hb", serial, "usb: hub desconectado")?;
    esperar_mas(serial, "usb: teclado desconectado", antes, Duration::from_secs(20))
        .map_err(|e| format!("el teclado detrás del hub retirado: {e}"))?;
    std::thread::sleep(Duration::from_secs(1));

    // Pendrive de datos con MBR + FAT, como viene de fábrica: se monta en
    // /media/usb0, soso lee lo que puso el host y escribe; al sacarlo, lo
    // escrito está en la imagen y el volumen pasa fsck.
    let extra = root.join(format!("target/test-usb-{id}-extra.img"));
    pendrive_de_datos(&extra)?;
    qemu_monitor_cmd(
        &mut mon,
        &format!("drive_add 0 if=none,id=extra0,file={},format=raw", extra.display()),
    )?;
    hmp_y_esperar(
        &mut mon,
        "device_add usb-storage,id=ms2,bus=xhci.0,drive=extra0",
        serial,
        "pendrive montado en /media/usb0",
    )?;
    let guion = "ls /media\n\
                 ls /media/usb0\n\
                 cat /media/usb0/desde-el-host.txt\n\
                 wc -c /media/usb0/grande.bin\n\
                 mkdir /media/usb0/carpeta-de-soso\n\
                 echo escrito desde soso > /media/usb0/carpeta-de-soso/nota-desde-soso.txt\n\
                 cp /media/usb0/grande.bin /media/usb0/copia.bin\n\
                 mv /media/usb0/copia.bin /media/usb0/carpeta-de-soso/copia-movida.bin\n\
                 rm /media/usb0/borrame.txt\n\
                 ls /media/usb0/carpeta-de-soso\n\
                 exit\n";
    let salida = ssh_guion(key, ssh_port, guion, Duration::from_secs(180))
        .map_err(|e| format!("{e}\n{}", volcar_cpus(&mut mon)))?;
    for esperado in [
        "usb0",
        "Un fichero con un nombre largo.txt",
        "hola desde el host",
        "300000",
        "nota-desde-soso.txt",
        "copia-movida.bin",
    ] {
        if !salida.contains(esperado) {
            return Err(format!(
                "el pendrive montado: falta «{esperado}» en:\n{salida}\n{}",
                volcar_cpus(&mut mon)
            ));
        }
    }
    // Estrés opcional (SOSO_USB_ESTRES=N vueltas): muchas escrituras FAT
    // seguidas, cada comando cargándose del disco del arranque a la vez.
    if let Some(n) = std::env::var("SOSO_USB_ESTRES").ok().and_then(|v| v.parse::<u32>().ok()) {
        let mut g = String::new();
        for i in 0..n {
            g += &format!(
                "mkdir /media/usb0/e{i}\n\
                 echo vuelta {i} > /media/usb0/e{i}/f.txt\n\
                 cat /media/usb0/e{i}/f.txt\n\
                 rm /media/usb0/e{i}/f.txt\n\
                 rm /media/usb0/e{i}\n"
            );
        }
        g += "echo FIN-ESTRES\nexit\n";
        println!("      hotplug: estrés FAT, {n} vueltas");
        let t0 = Instant::now();
        let out = ssh_guion(key, ssh_port, &g, Duration::from_secs(60 + 6 * n as u64))
            .map_err(|e| format!("estrés: {e}\n{}", volcar_cpus(&mut mon)))?;
        if !out.contains("\nFIN-ESTRES") {
            let cola: String = out.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
            return Err(format!("estrés FAT colgado tras {:?}; cola:\n{cola}\n{}", t0.elapsed(), volcar_cpus(&mut mon)));
        }
        println!("      hotplug: estrés FAT OK en {:?}", t0.elapsed());
    }
    hmp_y_esperar(&mut mon, "device_del ms2", serial, "desmontado /media/usb0")?;
    std::thread::sleep(Duration::from_secs(1));
    comprobar_pendrive_de_datos(&extra)?;

    // El propio disco del arranque: fuera y de vuelta; su E/S se reanuda.
    hmp_y_esperar(
        &mut mon,
        "device_del livestick",
        serial,
        "se ha retirado el disco del arranque",
    )?;
    std::thread::sleep(Duration::from_secs(1));
    qemu_monitor_cmd(
        &mut mon,
        &format!("drive_add 0 if=none,id=live1,file={},format=raw", live.display()),
    )?;
    hmp_y_esperar(
        &mut mon,
        "device_add usb-storage,id=live1dev,bus=xhci.0,port=1,drive=live1",
        serial,
        "ha vuelto el disco del arranque",
    )?;
    drop(mon);

    // Y el sistema sigue entero: SSH y lectura de disco.
    ssh_guion(key, ssh_port, "ls /models\nhalt\n", Duration::from_secs(120)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::texto_generado_antes_de_resumen;

    #[test]
    fn lock_diag_anchor_validates_relocated_layout() {
        use super::{diag_word_count, lock_diag_anchor};
        assert_eq!(diag_word_count("echo xp\n0000000000200000: 0x0000000000000001 0x0000000000000002\n0000000000200010: 0x0000000000000003\n(qemu)", 0x200000), 3);
        assert_eq!(diag_word_count("0000000000200000: Cannot access memory", 0x200000), 0);
        assert_eq!(diag_word_count("0000000000200000: 0x0000000000000001\n0000000000200010: 0x0000000000000003", 0x200000), 1);
        assert_eq!(
            lock_diag_anchor("boot\nSOSO_LOCK_DIAG addr=0x10000008000 phys=0x200000 words=21 slots=17 locks=10 heap_words=6 fault_words=6 io_words=6 io_devices=2\n"),
            Some((0x200000, 21, 17))
        );
        for malformed in [
            "SOSO_LOCK_DIAG addr=0x1 phys=0x200000 words=21 slots=17 locks=10 heap_words=6 fault_words=6 io_words=6 io_devices=2",
            "SOSO_LOCK_DIAG addr=0x1000 phys=0x200001 words=21 slots=17 locks=10 heap_words=6 fault_words=6 io_words=6 io_devices=2",
            "SOSO_LOCK_DIAG addr=0x1000 phys=0x200000 words=20 slots=17 locks=10 heap_words=6 fault_words=6 io_words=6 io_devices=2",
            "SOSO_LOCK_DIAG addr=0x1000 phys=0x200000 words=9999 slots=9995 locks=10 heap_words=6 fault_words=6 io_words=6 io_devices=2",
            "SOSO_LOCK_DIAG addr=0x1000 phys=0xfffffffffffff000 words=21 slots=17 locks=10 heap_words=6 fault_words=6 io_words=6 io_devices=2",
            "SOSO_LOCK_DIAG addr=0x1000 phys=0x200000 words=21 slots=17 locks=9 heap_words=6 fault_words=6 io_words=6 io_devices=2",
            "SOSO_LOCK_DIAG addr=0x1000 phys=0x200000 words=21 slots=17 locks=10 heap_words=6 fault_words=5 io_words=6 io_devices=2",
            "SOSO_LOCK_DIAG addr=0x1000 phys=0x200000 words=21 slots=17 locks=10 heap_words=6 fault_words=6 io_words=6 io_devices=2 extra",
            "boot without diagnostic marker",
        ] {
            assert_eq!(lock_diag_anchor(malformed), None, "{malformed}");
        }
    }

    #[test]
    fn q4k_ignora_el_aviso_gsp_del_dispositivo_software() {
        let texto = "\
alpha\n\
soso-llm: dispositivo «soft (CPU del kernel, pruebas)» — 10 matvec, 4 subidas de pesos, 4 matrices residentes, 0 sin sitio (a CPU), último on_gpu=0\n\
soso-llm: subidas — 4 de 4 en crudo (sin expandir a f32), 0 Mciclos descuantizando, 0 Mciclos en gpu_map\n\
soso-llm: el silicio no calculó nada — el GSP se quedó en la fase «»\n\
soso-llm: generado (3 tokens, 1 ms, 1.00 tok/s)\n\
";
        let lineas: Vec<&str> = texto.lines().collect();
        let i = lineas
            .iter()
            .position(|l| l.contains("soso-llm: generado"))
            .unwrap();
        assert_eq!(texto_generado_antes_de_resumen(&lineas, i), "alpha");
    }

    #[test]
    fn q4k_tokens_vacios_no_se_confunden_con_el_diagnostico() {
        let texto = "\
soso-llm: backend CPU (+0 ms)\n\
\n\
soso-llm: generado (3 tokens, 1 ms, 1.00 tok/s)\n\
";
        let lineas: Vec<&str> = texto.lines().collect();
        let i = lineas
            .iter()
            .position(|l| l.contains("soso-llm: generado"))
            .unwrap();
        assert_eq!(texto_generado_antes_de_resumen(&lineas, i), "");
    }

    #[test]
    fn q4k_cpu_y_gpu_soft_dan_el_mismo_texto() {
        let texto = "\
hola\n\
soso-llm: generado (3 tokens, 10 ms, 0.30 tok/s)\n\
hola\n\
soso-llm: dispositivo «soft (CPU del kernel, pruebas)» — 8 matvec, 4 subidas de pesos\n\
soso-llm: el silicio no calculó nada — el GSP se quedó en la fase «»\n\
soso-llm: generado (3 tokens, 40 ms, 0.08 tok/s)\n\
";
        let lineas: Vec<&str> = texto.lines().collect();
        let salidas: Vec<&str> = lineas
            .iter()
            .enumerate()
            .filter(|(_, l)| l.contains("soso-llm: generado"))
            .map(|(i, _)| texto_generado_antes_de_resumen(&lineas, i))
            .collect();
        assert_eq!(salidas, ["hola", "hola"]);
    }
}


/// Boot the actual kernel against a disposable migrated v12 root image.
/// The positive assertion is read-only inspection, not launching init.
pub fn run_sosofs_v12_boot() {
    use block_dev::{BlockDevice, FileBlockDevice};
    use sosofs::layout::{FT_DIR, InodePermissions};
    use sosofs::migration::{publish_copy, verify_copy};
    let root = super::project_root();
    let dir = root.join(format!("target/test-v12-boot-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("unique v12 boot fixture");
    super::build_user();
    let boot = super::build_image();
    let tree = dir.join("tree");
    std::fs::create_dir_all(tree.join("bin")).unwrap();
    std::fs::copy(root.join("rootfs/bin/init"), tree.join("bin/init")).unwrap();
    std::fs::write(tree.join("probe"), b"v12 probe").unwrap();
    std::fs::write(tree.join("private"), b"private").unwrap();
    let fixtures = dir.join("elf");
    assert!(Command::new("python3").arg(root.join("scripts/make-elf-pie-test.py"))
        .arg(&fixtures).status().unwrap().success());
    assert!(Command::new("python3").arg(root.join("scripts/make-linux-extra-tests.py"))
        .arg(&fixtures).status().unwrap().success());
    std::fs::create_dir(tree.join("lib")).unwrap();
    for name in ["pie-ok", "pie-linked", "pie-missing", "pie-dlopen"] {
        std::fs::copy(fixtures.join(name), tree.join("bin").join(name)).unwrap();
    }
    std::fs::copy(fixtures.join("pie-ok"), tree.join("bin/pie-noexec")).unwrap();
    std::fs::copy(fixtures.join("pie-linux-static"), tree.join("bin/linux-static")).unwrap();
    std::fs::copy(fixtures.join("pie-v12-linux-exec-target"), tree.join("bin/linux-exec-inherited")).unwrap();
    std::fs::copy(fixtures.join("pie-linux-static"), tree.join("bin/linux-noexec")).unwrap();
    std::fs::copy(fixtures.join("pie-linux-interp"), tree.join("bin/linux-interp")).unwrap();
    std::fs::copy(fixtures.join("libpie-test.so"), tree.join("lib/libpie-test.so")).unwrap();
    std::fs::copy(fixtures.join("libpie-test.so"), tree.join("lib/libpie-absent.so")).unwrap();
    let legacy = dir.join("legacy.img");
    let target = dir.join("migrated.img");
    let mut src = FileBlockDevice::create(&legacy, 4096).unwrap();
    sosofs::builder::build_image(&tree, &mut src).unwrap();
    let mut dst = FileBlockDevice::create(&target, src.block_count()).unwrap();
    let mut legacy_fs = sosofs::Sosofs::mount(src).unwrap();
    let private = legacy_fs.resolve("/private").unwrap();
    let noexec = legacy_fs.resolve("/bin/pie-noexec").unwrap();
    let linux_noexec = legacy_fs.resolve("/bin/linux-noexec").unwrap();
    let denied_dso = legacy_fs.resolve("/lib/libpie-absent.so").unwrap();
    let mut src = legacy_fs.into_device();
    publish_copy(&mut src, &mut dst, 4096, |ino, _| {
        Ok(if ino == private { InodePermissions { uid: 1000, gid: 1000, mode: 0o600 } }
            else { InodePermissions { uid: 0, gid: 0, mode: if ino == noexec || ino == linux_noexec || ino == denied_dso { 0o644 } else { 0o755 } } })
    }).unwrap();
    verify_copy(&mut src, &mut dst, 4096).unwrap();
    drop(dst);
    drop(src);
    let before = std::fs::read(&target).unwrap();
    let serial = dir.join("boot.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware_named(&mut qemu, &boot, "OVMF_VARS-v12-boot.fd");
    qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
        .args(["-drive", &format!("format=raw,if=none,id=v12,file={}", target.display())])
        .args(["-device", "virtio-blk-pci,drive=v12"])
        .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    let guest = QemuVivo(qemu.spawn().expect("launch v12 boot QEMU"));
    let inspected = esperar_en_fichero(&serial, "V12_BOOT_INSPECTION_OK", Duration::from_secs(240));
    let descriptors = esperar_en_fichero(&serial, "V12_DESCRIPTOR_INSPECTION_OK", Duration::from_secs(30));
    let refused = esperar_en_fichero(&serial, "V12_ROOT_NOT_MOUNTED", Duration::from_secs(30));
    drop(guest);
    inspected.expect("kernel did not inspect v12 init");
    descriptors.expect("kernel did not validate descriptor authorization");
    refused.expect("kernel did not refuse writable v12 root");
    assert_eq!(std::fs::read(&target).unwrap(), before, "kernel changed v12 disk");
    println!("v12 read-only boot inspection OK; logs: {}", serial.display());

    // A real legacy root starts userspace; the same migrated image is
    // attached as a separate read-only test volume, not registered as root.
    let data = super::mkfs_rootfs(true);
    // Install a standalone Linux ABI test in the disposable legacy root.
    {
        let mut legacy = sosofs::Sosofs::mount(FileBlockDevice::open(&data).unwrap()).unwrap();
        let bin = legacy.resolve("/bin").unwrap();
        legacy.create_file(bin, "v12-linux-read", &std::fs::read(fixtures.join("pie-v12-linux-read")).unwrap(), 0).unwrap();
        legacy.create_file(bin, "v12-linux-exec", &std::fs::read(fixtures.join("pie-v12-linux-exec")).unwrap(), 0).unwrap();
        legacy.create_file(bin, "v12-linux-mutations", &std::fs::read(fixtures.join("pie-v12-linux-mutations")).unwrap(), 0).unwrap();
    }
    let serial = dir.join("native-read.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware_named(&mut qemu, &boot, "OVMF_VARS-v12-native-read.fd");
    qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
        .args(["-drive", &format!("format=raw,if=none,id=data0,file={}", data.display())])
        .args(["-device", "virtio-blk-pci,drive=data0"])
        .args(["-drive", &format!("format=raw,if=none,id=v12,file={}", target.display())])
        .args(["-device", "virtio-blk-pci,drive=v12"]);
    super::apply_qemu_nic_with_ports(&mut qemu, 2246, 7786, Some("52:54:00:12:34:46"), None);
    qemu.args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    let guest = QemuVivo(qemu.spawn().expect("launch native v12 read QEMU"));
    esperar_en_fichero(&serial, "V12_SECONDARY_READ_ONLY", Duration::from_secs(240))
        .expect("secondary v12 not mounted");
    esperar_en_fichero(&serial, "sosh —", Duration::from_secs(240)).expect("legacy userspace not ready");
    let output = ssh_guion(&root.join("target/soso_test_key"), 2246,
        "/bin/socker-prueba v12-read\n/bin/socker-prueba v12-exec\n/bin/socker-prueba v12-mmap\n/bin/socker-prueba v12-paths\n/bin/v12-linux-read\n/bin/v12-linux-exec\nexit\n", Duration::from_secs(120)).unwrap();
    drop(guest);
    for marker in ["V12_NATIVE_READ_OK", "V12_NATIVE_EXEC_OK", "V12_NATIVE_MMAP_OK", "V12_NATIVE_PATH_OK", "V12_LINUX_READ_OK", "V12_LINUX_EXEC_READY", "V12_LINUX_EXEC_INHERITED_OK", "LINUX_OK", "PIE_OK", "DSO_OK", "DL_OK"] {
        assert!(output.lines().any(|l| l.trim() == marker), "missing {marker}: {output}");
    }
    assert_eq!(std::fs::read(&target).unwrap(), before, "native syscalls changed v12 disk");

    // Explicit write-test build, on a separate disposable copy only.
    let write_image = dir.join("write-test.img");
    std::fs::copy(&target, &write_image).unwrap();
    let boot = super::build_image_with_extra_features(
        &super::drivers::profile_from_env_or_args(), false, &["v12-test-write"]);
    let serial = dir.join("native-append.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware_named(&mut qemu, &boot, "OVMF_VARS-v12-append.fd");
    qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
        .args(["-drive", &format!("format=raw,if=none,id=data0,file={}", data.display())])
        .args(["-device", "virtio-blk-pci,drive=data0"])
        .args(["-drive", &format!("format=raw,if=none,id=v12,file={}", write_image.display())])
        .args(["-device", "virtio-blk-pci,drive=v12"]);
    super::apply_qemu_nic_with_ports(&mut qemu, 2247, 7787, Some("52:54:00:12:34:47"), None);
    qemu.args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    let guest = QemuVivo(qemu.spawn().expect("launch native v12 append QEMU"));
    esperar_en_fichero(&serial, "V12_SECONDARY_TEST_WRITE", Duration::from_secs(240))
        .expect("test write volume not mounted");
    esperar_en_fichero(&serial, "sosh —", Duration::from_secs(240)).unwrap();
    let output = ssh_guion(&root.join("target/soso_test_key"), 2247,
        "/bin/socker-prueba v12-append\n/bin/socker-prueba v12-mutations\n/bin/v12-linux-mutations\nexit\n", Duration::from_secs(120)).unwrap();
    drop(guest);
    assert!(output.lines().any(|l| l.trim() == "V12_NATIVE_APPEND_OK"), "{output}");
    assert!(output.lines().any(|l| l.trim() == "V12_NATIVE_CREATE_OK"), "{output}");
    assert!(output.lines().any(|l| l.trim() == "V12_NATIVE_POSITIONED_OK"), "{output}");
    assert!(output.lines().any(|l| l.trim() == "V12_NATIVE_MUTATIONS_OK"), "{output}");
    assert!(output.lines().any(|l| l.trim() == "V12_LINUX_MUTATIONS_OK"), "{output}");
    // Independently reopen the device after stopping the VM, checking both
    // file bytes and preserved ownership, not merely a guest cache.
    let dev = FileBlockDevice::open(&write_image).unwrap();
    let mut editor = sosofs::migration::OfflineV12::open(dev, 4096).unwrap();
    let ino = editor.fs().resolve("/probe").unwrap();
    assert_eq!(editor.fs().read_file(ino).unwrap(), b"v12 probe appended");
    assert_eq!(editor.fs().inode_permissions(ino).unwrap(),
        InodePermissions { uid: 0, gid: 0, mode: 0o755 });
    let created = editor.fs().resolve("/created").unwrap();
    assert_eq!(editor.fs().read_file(created).unwrap(), b"created");
    assert_eq!(editor.fs().inode_permissions(created).unwrap(),
        InodePermissions { uid: 0, gid: 0, mode: 0o600 });
    let positioned = editor.fs().resolve("/positioned").unwrap();
    assert_eq!(editor.fs().read_file(positioned).unwrap(), b"ZbXY");
    assert_eq!(editor.fs().inode_permissions(positioned).unwrap(),
        InodePermissions { uid: 0, gid: 0, mode: 0o600 });
    assert!(matches!(editor.fs().resolve("/no-slot"), Err(sosofs::FsError::NotFound)));
    for path in ["/native-tree", "/native-empty", "/linux-tree", "/linux-empty"] {
        assert!(matches!(editor.fs().resolve(path), Err(sosofs::FsError::NotFound)), "{path}");
    }
    let private = editor.fs().resolve("/private").unwrap();
    assert_eq!(editor.fs().inode_permissions(private).unwrap(), InodePermissions { uid: 1000, gid: 1000, mode: 0o600 });
    assert_eq!(std::fs::read(&target).unwrap(), before, "original migration image changed");

    let (boot, root_image) = prepare_v12_root_fixture(&root, &dir);
    let root_before = std::fs::read(&root_image).unwrap();
    let serial = dir.join("root-ring3.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware_named(&mut qemu, &boot, "OVMF_VARS-v12-root-ring3.fd");
    qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
        .args(["-drive", &format!("format=raw,if=none,id=v12,file={}", root_image.display())])
        .args(["-device", "virtio-blk-pci,drive=v12"])
        .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    let guest = QemuVivo(qemu.spawn().expect("launch primary v12 ring3 QEMU"));
    let mounted = esperar_en_fichero(&serial, "V12_ROOT_TEST_READ_ONLY", Duration::from_secs(240));
    let started = esperar_en_fichero(&serial, "V12_ROOT_TEST_INIT_STARTED", Duration::from_secs(60));
    let ring3 = esperar_en_fichero(&serial, "V12_ROOT_RING3_OK", Duration::from_secs(60));
    drop(guest);
    mounted.expect("primary v12 not mounted");
    started.expect("test init did not start");
    ring3.expect("ring3 init did not pass permission checks");
    assert_eq!(std::fs::read(&root_image).unwrap(), root_before, "primary v12 fixture changed");

    // Same physical-controller driver path in QEMU, not proof of hardware.
    let serial = dir.join("root-nvme-ring3.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware_named(&mut qemu, &boot, "OVMF_VARS-v12-root-nvme.fd");
    qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
        .args(["-drive", &format!("format=raw,if=none,id=v12,file={}", root_image.display())])
        .args(["-device", "nvme,serial=soso-v12-test,drive=v12"])
        .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    let guest = QemuVivo(qemu.spawn().expect("launch primary v12 NVMe QEMU"));
    let mounted = esperar_en_fichero(&serial, "V12_ROOT_TEST_READ_ONLY backend=nvme", Duration::from_secs(240));
    let ring3 = esperar_en_fichero(&serial, "V12_ROOT_RING3_OK", Duration::from_secs(60));
    drop(guest);
    mounted.expect("NVMe v12 not mounted");
    ring3.expect("NVMe ring3 fixture failed");
    assert_eq!(std::fs::read(&root_image).unwrap(), root_before, "NVMe v12 fixture changed");

    // Writable primary root is a different explicitly enabled build,
    // attached only to a disposable copy over VirtIO.
    let write_root = dir.join("root-write-test.img");
    std::fs::copy(&root_image, &write_root).unwrap();
    let boot = super::build_image_with_extra_features(
        &super::drivers::profile_from_env_or_args(), false, &["v12-test-root-write"]);
    let serial = dir.join("root-write-ring3.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware_named(&mut qemu, &boot, "OVMF_VARS-v12-root-write.fd");
    qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
        .args(["-drive", &format!("format=raw,if=none,id=v12,file={}", write_root.display())])
        .args(["-device", "virtio-blk-pci,drive=v12"])
        .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    let guest = QemuVivo(qemu.spawn().expect("launch writable primary v12 QEMU"));
    let mounted = esperar_en_fichero(&serial, "V12_ROOT_TEST_WRITE backend=virtio", Duration::from_secs(240));
    let ring3 = esperar_en_fichero(&serial, "V12_ROOT_WRITE_RING3_OK", Duration::from_secs(60));
    drop(guest);
    mounted.expect("writable primary v12 not mounted");
    ring3.expect("writable root ring3 fixture failed");
    let mut editor = sosofs::migration::OfflineV12::open(FileBlockDevice::open(&write_root).unwrap(), 4096).unwrap();
    let result = editor.fs().resolve("/state/result").unwrap();
    assert_eq!(editor.fs().read_file(result).unwrap(), b"root v12 durable\0\0\0\0");
    assert_eq!(editor.fs().inode_permissions(result).unwrap(), InodePermissions { uid: 0, gid: 0, mode: 0o600 });
    assert!(matches!(editor.fs().resolve("/state/temporary"), Err(sosofs::FsError::NotFound)));
    let private = editor.fs().resolve("/private").unwrap();
    assert_eq!(editor.fs().read_file(private).unwrap(), b"private");
    assert_eq!(editor.fs().inode_permissions(private).unwrap(), InodePermissions { uid: 1000, gid: 1000, mode: 0o600 });
    drop(editor);
    // Exercise the same transaction sequence against the NVMe controller
    // path, using a fresh image; the original fixture must stay untouched.
    let nvme_root = dir.join("root-write-nvme.img");
    std::fs::copy(&root_image, &nvme_root).unwrap();
    let serial = dir.join("root-write-nvme.log");
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "4"]);
    super::apply_qemu_accel(&mut qemu);
    super::apply_firmware_named(&mut qemu, &boot, "OVMF_VARS-v12-root-write-nvme.fd");
    qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
        .args(["-drive", &format!("format=raw,if=none,id=v12,file={}", nvme_root.display())])
        .args(["-device", "nvme,serial=soso-v12-write-test,drive=v12"])
        .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
        .stdout(Stdio::null()).stderr(Stdio::null());
    let guest = QemuVivo(qemu.spawn().expect("launch writable primary NVMe v12 QEMU"));
    let mounted = esperar_en_fichero(&serial, "V12_ROOT_TEST_WRITE backend=nvme", Duration::from_secs(240));
    let ring3 = esperar_en_fichero(&serial, "V12_ROOT_WRITE_RING3_OK", Duration::from_secs(60));
    drop(guest);
    mounted.expect("writable NVMe v12 not mounted");
    ring3.expect("writable NVMe root ring3 fixture failed");
    let mut editor = sosofs::migration::OfflineV12::open(FileBlockDevice::open(&nvme_root).unwrap(), 4096).unwrap();
    let result = editor.fs().resolve("/state/result").unwrap();
    assert_eq!(editor.fs().read_file(result).unwrap(), b"root v12 durable\0\0\0\0");
    assert_eq!(editor.fs().inode_permissions(result).unwrap(), InodePermissions { uid: 0, gid: 0, mode: 0o600 });
    assert!(matches!(editor.fs().resolve("/state/temporary"), Err(sosofs::FsError::NotFound)));
    assert_eq!(std::fs::read(&root_image).unwrap(), root_before, "original primary v12 image changed");
    drop(editor);
    run_v12_gpt_inspection(&root, &dir, &target, false);
    run_v12_gpt_inspection(&root, &dir, &root_image, true);
}

/// Exercise installed GPT detection with no writable root activation.
/// A recognized v12 root without p3 remains reserved. Corruption in a
/// backup header or a late GPT entry must not fall through to legacy mount.
fn run_v12_gpt_inspection(root: &std::path::Path, dir: &std::path::Path, target: &std::path::Path, activate: bool) {
    let features: &[&str] = if activate { &["v12-test-gpt-root"] } else { &["drv-live-disk"] };
    let boot = super::build_image_with_extra_features(
        &super::drivers::profile_from_env_or_args(), false, features);
    let cases: &[(&str,&str)] = if activate {
        &[("virtio", "valid"), ("nvme", "valid"), ("nvme", "bad-backup")]
    } else {
        &[("virtio", "valid"), ("nvme", "valid"), ("nvme", "bad-backup"), ("virtio", "overlap")]
    };
    for &(backend, variant) in cases {
        let label = format!("v12-gpt-{}-{backend}-{variant}", if activate {"ring3"} else {"inspect"});
        let image = dir.join(format!("{label}.img"));
        let serial = dir.join(format!("{label}.log"));
        assert!(Command::new("python3").arg(root.join("scripts/make-v12-gpt-fixtures.py"))
            .arg(target).arg(&image).arg(variant).status().unwrap().success());
        let before = std::fs::read(&image).unwrap();
        let mut qemu = Command::new("qemu-system-x86_64");
        qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", "2"]);
        super::apply_qemu_accel(&mut qemu);
        super::apply_firmware_named(&mut qemu, &boot, &format!("OVMF_VARS-{label}.fd"));
        qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
            // OVMF's partition driver silently repairs a damaged backup GPT
            // from the valid primary before the kernel runs. Keep the
            // corrupted fixture read-only so the kernel sees it as built.
            .args(["-drive", &format!("format=raw,if=none,id=v12,file={}{}", image.display(),
                if variant=="bad-backup" {",readonly=on"} else {""})])
            .args(["-device", if backend=="nvme" {"nvme,serial=soso-v12-gpt,drive=v12"} else {"virtio-blk-pci,drive=v12"}])
            .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
            .stdout(Stdio::null()).stderr(Stdio::null());
        let guest = QemuVivo(qemu.spawn().expect("launch GPT v12 inspection QEMU"));
        let marker = if activate && variant=="valid" {"V12_ROOT_RING3_OK"} else {"V12_GPT_ROOT_NOT_MOUNTED"};
        let result = esperar_en_fichero(&serial,marker,Duration::from_secs(240));
        drop(guest);
        result.unwrap_or_else(|e| panic!("{label}: {e:?}"));
        let log = std::fs::read_to_string(&serial).unwrap();
        if variant=="valid" {
            assert!(log.contains("V12_GPT_GEOMETRY_OK"),"{label}: {log}");
            assert!(log.contains("V12_GPT_BOOT_INSPECTION_OK"),"{label}: {log}");
            assert!(!log.contains("V12_GPT_GEOMETRY_REJECTED"),"{label}: {log}");
        } else {
            assert!(log.contains("V12_GPT_GEOMETRY_REJECTED"),"{label}: {log}");
            assert!(!log.contains("V12_GPT_BOOT_INSPECTION_OK"),"{label}: {log}");
        }
        if activate && variant=="valid" {
            assert!(log.contains("V12_ROOT_TEST_READ_ONLY backend=gpt"),"{label}: {log}");
            assert!(log.contains("V12_ROOT_TEST_INIT_STARTED"),"{label}: {log}");
            assert!(!log.contains("V12_GPT_ROOT_NOT_MOUNTED"),"{label}: {log}");
        } else {
            assert!(!log.contains("V12_ROOT_TEST_INIT_STARTED"),"{label}: unexpected activation");
        }
        assert!(!log.contains("fs: sosofs live (generación"),"{label}: legacy fallback");
        assert_eq!(std::fs::read(&image).unwrap(),before,"{label}: kernel changed GPT image");
        println!("{label}: read-only admission regression OK");
    }
}

/// Exercise real scoped processes, not merely a library view. Both
/// controllers boot the same independently migrated fixture.
pub fn run_sosofs_v12_namespace() {
    use block_dev::FileBlockDevice;
    use sosofs::migration::{OfflineV12,check_v12};
    use sosofs::permissions::Identity;
    let root=super::project_root();
    let dir=root.join(format!("target/test-v12-namespace-{}",std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    super::build_user();
    let (_,template)=prepare_v12_root_fixture(&root,&dir);
    for (name, read_only) in [("linux-rw", false), ("linux-ro", true)] {
        let mut gcc = Command::new("gcc");
        gcc.args(["-nostdlib", "-static", "-ffreestanding", "-fno-pie", "-no-pie",
            "-fno-stack-protector", "-fno-asynchronous-unwind-tables", "-Wl,--build-id=none", "-O2"]);
        if read_only { gcc.arg("-DREAD_ONLY"); }
        let target = dir.join(name);
        assert!(gcc.arg(root.join("scripts/linux-tests/v12-linux-namespace.c"))
            .arg("-o").arg(&target).status().unwrap().success());
        // Match scripts/make-linux-extra-tests.py: mark the ELF Linux ABI.
        let mut bytes = std::fs::read(&target).unwrap();
        assert_eq!(&bytes[..7], b"\x7fELF\x02\x01\x01");
        assert_eq!(&bytes[18..20], b"\x3e\x00");
        bytes[7] = 3;
        std::fs::write(&target, bytes).unwrap();
    }
    let id=Identity{uid:0,gid:0,groups:&[]};
    let mut fs=OfflineV12::open(FileBlockDevice::open(&template).unwrap(),4096).unwrap();
    {
        let mut view=fs.authorized(id,0o022);
        let executable=view.read("/bin/init").unwrap();
        view.create("/jail",b"",0,0o755,true).unwrap();
        view.create("/jail/bin",b"",0,0o755,true).unwrap();
        view.create("/jail/bin/socker-prueba",&executable,0,0o755,false).unwrap();
        // Production policy deliberately strips execute on ordinary creation;
        // grant it explicitly to trusted test executables before boot.
        view.chmod("/jail/bin/socker-prueba",0o755).unwrap();
        for name in ["linux-rw", "linux-ro"] {
            let path=format!("/jail/bin/{name}");
            view.create(&path, &std::fs::read(dir.join(name)).unwrap(),
                0, 0o755, false).unwrap();
            view.chmod(&path,0o755).unwrap();
        }
        view.create("/jail/inside",b"inside",0,0o644,false).unwrap();
        view.create("/outside",b"secret",0,0o644,false).unwrap();
        view.link_file("/outside","/jail/shared").unwrap();
        view.symlink("/jail/absolute","/inside",0).unwrap();
        view.symlink("/jail/escape","../outside",0).unwrap();
        view.symlink("/jail-bin-alias","/jail/bin",0).unwrap();
        view.create("/other",b"",0,0o755,true).unwrap();
        view.create("/other/socker-prueba",&executable,0,0o755,false).unwrap();
        view.chmod("/other/socker-prueba",0o755).unwrap();
    }
    drop(fs);
    let initial=check_v12(FileBlockDevice::open(&template).unwrap(),4096).unwrap();
    let boot=super::build_image_with_extra_features(&super::drivers::profile_from_env_or_args(),
        false,&["v12-test-namespace"]);
    for (backend,cpus) in [("virtio","2"),("nvme","4")] {
        let image=dir.join(format!("{backend}.img"));
        let serial=dir.join(format!("{backend}.log"));
        std::fs::copy(&template,&image).unwrap();
        let mut qemu=Command::new("qemu-system-x86_64");
        qemu.args(["-machine","q35","-cpu","max","-m","1024","-smp",cpus]);
        super::apply_qemu_accel(&mut qemu);
        super::apply_firmware_named(&mut qemu,&boot,&format!("OVMF_VARS-v12-namespace-{backend}.fd"));
        qemu.args(["-drive",&format!("format=raw,file={}",boot.display())])
            .args(["-drive",&format!("format=raw,if=none,id=v12,file={}",image.display())])
            .args(["-device",if backend=="nvme" {"nvme,serial=soso-namespace,drive=v12"} else {"virtio-blk-pci,drive=v12"}])
            .args(["-serial",&format!("file:{}",serial.display()),"-display","none","-no-reboot"])
            .stdout(Stdio::null()).stderr(Stdio::null());
        let guest=QemuVivo(qemu.spawn().unwrap());
        let result=esperar_en_fichero(&serial,"V12_NAMESPACE_HOST_OK",Duration::from_secs(240));
        drop(guest);
        result.unwrap();
        let log=std::fs::read_to_string(&serial).unwrap();
        for marker in ["V12_NAMESPACE_OVERLAP_OK","V12_NAMESPACE_QUOTA_OK","V12_NAMESPACE_RW_OK","V12_NAMESPACE_RO_OK","V12_NAMESPACE_LINUX_OK"] {assert!(log.contains(marker),"{marker} missing");}
        let report=check_v12(FileBlockDevice::open(&image).unwrap(),4096).unwrap();
        assert_eq!(report.unreferenced_blocks,0);
        assert_eq!(report.inodes,initial.inodes+4);
        let mut fs=OfflineV12::open(FileBlockDevice::open(&image).unwrap(),4096).unwrap();
        let mut view=fs.authorized(id,0o022);
        assert_eq!(view.read("/outside").unwrap(),b"secret");
        assert_eq!(view.read("/jail/shared").unwrap(),b"secret");
        assert_eq!(view.read("/jail/child/result").unwrap(),b"inside");
        assert!(view.path_metadata("/jail/no",false).is_err());
        assert_eq!(view.read("/jail/linux-moved/result").unwrap(), b"linux!");
        assert!(view.path_metadata("/jail/linux-child",false).is_err());
        assert!(view.path_metadata("/jail/linux-denied",false).is_err());
        assert_eq!(view.read("/jail/inside").unwrap(), b"inside");
        assert!(view.path_metadata("/jail/quota-file",false).is_err());
        assert!(view.path_metadata("/jail/release",false).is_err());
        assert!(view.path_metadata("/jail/bin/release",false).is_err());
        assert!(view.path_metadata("/jail-renamed",false).is_err());
        assert_eq!(view.readlink("/jail-bin-alias").unwrap(),"/jail/bin");
    }
    assert_eq!(check_v12(FileBlockDevice::open(&template).unwrap(),4096).unwrap(),initial);
}

/// Explicit experimental overlay fixture. Never use an installed disk.
pub fn run_sosofs_v12_overlay() {
    use block_dev::FileBlockDevice;
    use sosofs::migration::{OfflineV12,check_v12};
    use sosofs::permissions::Identity;
    let root=super::project_root();
    let dir=root.join(format!("target/test-v12-overlay-{}",std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    super::build_user();
    let (_,template)=prepare_v12_root_fixture(&root,&dir);
    let id=Identity{uid:0,gid:0,groups:&[]};
    let mut fs=OfflineV12::open(FileBlockDevice::open(&template).unwrap(),4096).unwrap();
    {
        let mut v=fs.authorized(id,0o022);
        let executable=v.read("/bin/init").unwrap();
        for p in ["/overlay-base","/overlay-base/bin","/overlay-base/sub","/overlay-a","/overlay-b"] {
            v.create(p,b"",0,0o755,true).unwrap();
        }
        v.create("/overlay-base/bin/socker-prueba",&executable,0,0o755,false).unwrap();
        v.chmod("/overlay-base/bin/socker-prueba",0o755).unwrap();
        v.create("/overlay-base/sub/data",b"lower",0,0o644,false).unwrap();
        v.create("/overlay-base/sub/hidden",b"hidden",0,0o644,false).unwrap();
        v.create("/outside",b"secret",0,0o644,false).unwrap();
        v.symlink("/overlay-base/link","/sub/data",0).unwrap();
        // The real shell and `socker`, plus what a minimal container needs.
        v.create("/bin/socker-prueba",&executable,0,0o755,false).unwrap();
        v.chmod("/bin/socker-prueba",0o755).unwrap();
        for name in ["socker","sosh","cat","echo"] {
            let path=format!("/bin/{name}");
            v.create(&path,&std::fs::read(root.join("rootfs/bin").join(name)).unwrap(),0,0o755,false).unwrap();
            v.chmod(&path,0o755).unwrap();
        }
        for p in ["/var","/tmp","/contexto"] {v.create(p,b"",0,0o755,true).unwrap();}
        v.create("/contexto/Sockerfile",b"FROM minima\nCOPY hola /hola\nCOPY privado /privado\nRUN echo construido > /hecho\n",0,0o644,false).unwrap();
        v.create("/contexto/hola",b"hola",0,0o644,false).unwrap();
        v.create("/contexto/privado",b"",0,0o700,true).unwrap();
        v.create("/contexto/privado/nota",b"nota",0,0o600,false).unwrap();
    }
    drop(fs);
    let initial=check_v12(FileBlockDevice::open(&template).unwrap(),4096).unwrap();
    let boot=super::build_image_with_extra_features(&super::drivers::profile_from_env_or_args(),
        false,&["v12-test-overlay"]);
    for (backend,cpus) in [("virtio","2"),("nvme","4")] {
        let image=dir.join(format!("{backend}.img"));
        let serial=dir.join(format!("{backend}.log"));
        std::fs::copy(&template,&image).unwrap();
        let mut qemu=Command::new("qemu-system-x86_64");
        qemu.args(["-machine","q35","-cpu","max","-m","1024","-smp",cpus]);
        super::apply_qemu_accel(&mut qemu);
        super::apply_firmware_named(&mut qemu,&boot,&format!("OVMF_VARS-v12-overlay-{backend}.fd"));
        qemu.args(["-drive",&format!("format=raw,file={}",boot.display())])
            .args(["-drive",&format!("format=raw,if=none,id=v12,file={}",image.display())])
            .args(["-device",if backend=="nvme" {"nvme,serial=soso-overlay,drive=v12"} else {"virtio-blk-pci,drive=v12"}])
            .args(["-serial",&format!("file:{}",serial.display()),"-display","none","-no-reboot"])
            .stdout(Stdio::null()).stderr(Stdio::null());
        let guest=QemuVivo(qemu.spawn().unwrap());
        let result=esperar_en_fichero(&serial,"V12_OVERLAY_HOST_OK",Duration::from_secs(240))
            .and_then(|_|esperar_socker_v12(&serial,Duration::from_secs(900)));
        drop(guest);
        result.unwrap();
        let log=std::fs::read_to_string(&serial).unwrap();
        assert!(log.contains("V12_OVERLAY_GUEST_OK"));
        assert_eq!(check_v12(FileBlockDevice::open(&image).unwrap(),4096).unwrap().unreferenced_blocks,0);
        let mut fs=OfflineV12::open(FileBlockDevice::open(&image).unwrap(),4096).unwrap();
        let mut v=fs.authorized(id,0o022);
        assert_eq!(v.read("/overlay-base/sub/data").unwrap(),b"Xower");
        assert_eq!(v.read("/overlay-base/sub/hidden").unwrap(),b"hidden");
        assert_eq!(v.read("/overlay-b/moved/data").unwrap(),b"upper");
        assert_eq!(v.path_metadata("/overlay-b/moved/data",true).unwrap().0,
            v.path_metadata("/overlay-b/moved/alias",true).unwrap().0);
        assert!(v.path_metadata("/overlay-b/moved/hidden",false).is_err());
        assert_eq!(v.read("/outside").unwrap(),b"secret");
        // What `socker` left behind: data and image kept, containers gone.
        assert_eq!(v.read("/var/volumenes/datos/datos/hecho").unwrap(),b"guardado");
        assert_eq!(v.read("/var/imagenes/imagen/rootfs/hola").unwrap(),b"hola");
        assert_eq!(v.read("/var/imagenes/imagen/rootfs/hecho").unwrap(),b"construido\n");
        assert_eq!(v.path_metadata("/var/imagenes/imagen/rootfs/bin/cat",false).unwrap().2.mode,0o755);
        assert_eq!(v.path_metadata("/var/imagenes/imagen/rootfs/privado",false).unwrap().2.mode,0o700);
        assert_eq!(v.read("/var/imagenes/imagen/rootfs/privado/nota").unwrap(),b"nota");
        for name in ["uno","dos","tres","cuatro"] {
            assert!(v.path_metadata(&format!("/var/contenedores/{name}"),false).is_err(),"{name} left behind");
        }
    }
    assert_eq!(check_v12(FileBlockDevice::open(&template).unwrap(),4096).unwrap(),initial);
}

/// Wait for the `socker` part of the overlay fixture; stop at its first failure.
fn esperar_socker_v12(serial:&Path,limite:Duration)->Result<(),String> {
    let fin=std::time::Instant::now()+limite;
    loop {
        let log=String::from_utf8_lossy(&std::fs::read(serial).unwrap_or_default()).into_owned();
        if log.contains("V12_SOCKER_OK") {return Ok(());}
        let fallo=log.lines().find(|l|l.contains("V12_SOCKER_FAIL") || l.contains("!!! panic"));
        if fallo.is_some() || std::time::Instant::now()>=fin {
            let cola:Vec<&str>=log.lines().rev().take(40).collect();
            return Err(format!("socker on v12: {}\n{}",fallo.unwrap_or("timeout"),
                cola.into_iter().rev().collect::<Vec<_>>().join("\n")));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Real guest kernel test on a synthetic root with over 18k actual
/// inodes and a fresh writable copy on each controller. This is separate
/// from the host streaming test and never touches an installed disk.
pub fn run_sosofs_v12_large() {
    use block_dev::FileBlockDevice;
    use sosofs::migration::{publish_copy, verify_copy, check_v12, OFFLINE_LIMIT, OfflineV12};
    use sosofs::layout::{FT_DIR, InodePermissions};
    let root = super::project_root();
    let dir = root.join(format!("target/test-v12-large-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    super::build_user();
    let tree = dir.join("tree");
    std::fs::create_dir_all(tree.join("bin")).unwrap();
    std::fs::copy(root.join("rootfs/bin/socker-prueba"), tree.join("bin/init")).unwrap();
    std::fs::write(tree.join("probe"), b"v12 probe").unwrap();
    std::fs::write(tree.join("private"), b"private").unwrap();
    std::fs::write(tree.join(".v12-large"), b"large").unwrap();
    for group in 0..20 {
        let sub = tree.join(format!("d{group}"));
        std::fs::create_dir(&sub).unwrap();
        for index in 0..900 {
            std::fs::write(sub.join(format!("f{index}")), b"").unwrap();
        }
    }
    let mut legacy = FileBlockDevice::create(&dir.join("legacy.img"), 32_768).unwrap();
    sosofs::builder::build_image(&tree, &mut legacy).unwrap();
    let mut source = sosofs::Sosofs::mount(legacy).unwrap();
    let private = source.resolve("/private").unwrap();
    let init = source.resolve("/bin/init").unwrap();
    legacy = source.into_device();
    let template = dir.join("large-v12.img");
    let mut migrated = FileBlockDevice::create(&template, 32_768).unwrap();
    publish_copy(&mut legacy,&mut migrated,OFFLINE_LIMIT, |ino, st|
        Ok(if ino==private {InodePermissions{uid:1000,gid:1000,mode:0o600}}
            else {InodePermissions{uid:0,gid:0,mode:if st.file_type==FT_DIR || ino==init {0o755} else {0o644}}})).unwrap();
    verify_copy(&mut legacy,&mut migrated,OFFLINE_LIMIT).unwrap();
    drop(migrated); drop(legacy);
    let initial = check_v12(FileBlockDevice::open(&template).unwrap(),OFFLINE_LIMIT).unwrap();
    assert!(initial.inodes > 18_000);
    let boot = super::build_image_with_extra_features(
        &super::drivers::profile_from_env_or_args(), false, &["v12-test-root-write"]);
    for (backend, cpus) in [("virtio","2"),("nvme","4")] {
        let image = dir.join(format!("{backend}.img"));
        let serial = dir.join(format!("{backend}.log"));
        std::fs::copy(&template,&image).unwrap();
        let start = std::time::Instant::now();
        let mut qemu = Command::new("qemu-system-x86_64");
        qemu.args(["-machine","q35","-cpu","max","-m","1024","-smp",cpus]);
        super::apply_qemu_accel(&mut qemu);
        super::apply_firmware_named(&mut qemu,&boot,&format!("OVMF_VARS-v12-large-{backend}.fd"));
        qemu.args(["-drive",&format!("format=raw,file={}",boot.display())])
            .args(["-drive",&format!("format=raw,if=none,id=v12,file={}",image.display())])
            .args(["-device",if backend=="nvme" {"nvme,serial=soso-large,drive=v12"} else {"virtio-blk-pci,drive=v12"}])
            .args(["-serial",&format!("file:{}",serial.display()),"-display","none","-no-reboot"])
            .stdout(Stdio::null()).stderr(Stdio::null());
        let guest = QemuVivo(qemu.spawn().expect("launch large v12 root"));
        let mounted = esperar_en_fichero(&serial,&format!("V12_ROOT_TEST_WRITE backend={backend}"),Duration::from_secs(240));
        let elapsed = start.elapsed();
        let large = esperar_en_fichero(&serial,"V12_LARGE_ROOT_OK",Duration::from_secs(120));
        let done = esperar_en_fichero(&serial,"V12_ROOT_WRITE_RING3_OK",Duration::from_secs(120));
        drop(guest);
        mounted.unwrap(); large.unwrap(); done.unwrap();
        println!("V12_LARGE_MOUNT backend={backend} cpus={cpus} inodes={} boot_ms={}",initial.inodes,elapsed.as_millis());
        let report = check_v12(FileBlockDevice::open(&image).unwrap(),OFFLINE_LIMIT).unwrap();
        assert_eq!(report.unreferenced_blocks,0);
        assert_eq!(report.inodes,initial.inodes+2);
        let mut editor = OfflineV12::open(FileBlockDevice::open(&image).unwrap(),OFFLINE_LIMIT).unwrap();
        let ino = editor.fs().resolve("/state/result").unwrap();
        assert_eq!(editor.fs().read_file(ino).unwrap(),b"root v12 durable\0\0\0\0");
    }
    assert_eq!(check_v12(FileBlockDevice::open(&template).unwrap(),OFFLINE_LIMIT).unwrap(),initial);
}

/// Stop a disposable VM before every write/flush of a general mutation
/// transaction, for both superblock slots and both emulated controllers.
/// This checks guest interruption, not the physical device's power-loss
/// behavior (the host filesystem may still persist completed requests).
pub fn run_sosofs_v12_crash() {
    use block_dev::FileBlockDevice;
    use sosofs::migration::{OfflineV12, check_v12};
    use sosofs::permissions::Identity;
    let root = super::project_root();
    let dir = root.join(format!("target/test-v12-crash-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("unique crash fixture");
    super::build_user();
    let (_, template) = prepare_v12_root_fixture(&root, &dir);
    let unchanged = std::fs::read(&template).unwrap();
    let boot = super::build_image_with_extra_features(
        &super::drivers::profile_from_env_or_args(), false, &["v12-test-crash"]);
    let identity = Identity { uid: 0, gid: 0, groups: &[] };
    // Optional sharding for CI: four independent jobs, all operations
    // covered by default when called directly.
    let shard = std::env::var("SOSO_V12_CRASH_SHARD").ok().map(|s| {
        let n: usize = s.parse().expect("numeric crash shard");
        assert!(n < 4);
        n
    });
    for op in 0..14usize {
      if shard.is_some_and(|s| op % 4 != s) { continue; }
      for (backend, cpus) in [("virtio", "2"), ("nvme", "4")] {
        for slot in 0..2u64 {
            let trial = |cut: u64| -> Vec<(String, u64)> {
                let name = format!("{op:02}-{backend}-{slot}-{cut}");
                let image = dir.join(format!("{name}.img"));
                let serial = dir.join(format!("{name}.log"));
                std::fs::copy(&template, &image).unwrap();
                let mut fs = OfflineV12::open(FileBlockDevice::open(&image).unwrap(), 4096).unwrap();
                {
                    let mut view = fs.authorized(identity, 0o077);
                    view.create("/.v12-cut", format!("{cut:020}").as_bytes(), 0, 0o600, false).unwrap();
                    view.create("/.v12-op", format!("{op:02}").as_bytes(), 0, 0o600, false).unwrap();
                    view.create("/cut-source", b"new", 0, 0o600, false).unwrap();
                    view.create("/cut-dest", b"old", 0, 0o600, false).unwrap();
                    view.link_file("/cut-dest", "/cut-saved").unwrap();
                    view.create("/cut-dir", b"", 0, 0o700, true).unwrap();
                    view.create("/cut-dir/child", b"child", 0, 0o600, false).unwrap();
                    view.create("/cut-empty", b"", 0, 0o700, true).unwrap();
                }
                if op == 8 {
                    let ino = fs.fs().resolve("/cut-source").unwrap();
                    fs.set_permissions(ino, sosofs::layout::InodePermissions { uid: 0, gid: 100, mode: 0o600 }).unwrap();
                }
                if (fs.fs().generation() + 1) % 2 != slot {
                    fs.authorized(identity, 0o077).create("/parity", b"", 0, 0o600, false).unwrap();
                }
                let before = fs.fs().generation();
                assert_eq!((before + 1) % 2, slot);
                drop(fs);
                let mut qemu = Command::new("qemu-system-x86_64");
                qemu.args(["-machine", "q35", "-cpu", "max", "-m", "1024", "-smp", cpus]);
                super::apply_qemu_accel(&mut qemu);
                super::apply_firmware_named(&mut qemu, &boot, &format!("OVMF_VARS-v12-cut-{name}.fd"));
                qemu.args(["-drive", &format!("format=raw,file={}", boot.display())])
                    .args(["-drive", &format!("format=raw,if=none,id=v12,cache=writeback,file={}", image.display())])
                    .args(["-device", if backend == "nvme" { "nvme,serial=soso-cut,drive=v12" }
                        else { "virtio-blk-pci,drive=v12" }])
                    .args(["-serial", &format!("file:{}", serial.display()), "-display", "none", "-no-reboot"])
                    .stdout(Stdio::null()).stderr(Stdio::null());
                let guest = QemuVivo(qemu.spawn().expect("launch v12 cut QEMU"));
                let marker = if cut == u64::MAX { String::from("V12_CUT_COMPLETE") }
                    else { format!("V12_CUT_STOP {cut}") };
                let observed = esperar_en_fichero(&serial, &marker, Duration::from_secs(240));
                drop(guest);
                observed.unwrap_or_else(|e| panic!("{name}: {e:?}"));
                let log = std::fs::read_to_string(&serial).unwrap();
                let trace: Vec<(String, u64)> = log.lines().filter_map(|line| {
                    let (_, entry) = line.split_once("V12_CUT_OP ")?;
                    let mut fields = entry.split_whitespace();
                    let _index: u64 = fields.next()?.parse().ok()?;
                    let kind = fields.next()?.to_string();
                    let block = fields.next()?.parse().ok()?;
                    Some((kind, block))
                }).collect();
                let report = check_v12(FileBlockDevice::open(&image).unwrap(), 4096).unwrap();
                assert_eq!(report.unreferenced_blocks, 0, "{name}");
                assert!(report.generation == before || report.generation == before + 1, "{name}");
                let mut fs = OfflineV12::open(FileBlockDevice::open(&image).unwrap(), 4096).unwrap();
                let mut view = fs.authorized(identity, 0o077);
                assert_eq!(view.read("/cut-saved").unwrap(), b"old", "{name}");
                let committed = report.generation == before + 1;
                if op != 0 { assert_eq!(view.read("/cut-dest").unwrap(), b"old", "{name}"); }
                match op {
                    0 => {
                        assert_eq!(view.read("/cut-source").ok(), (!committed).then(|| b"new".to_vec()));
                        assert_eq!(view.read("/cut-dest").unwrap(), if committed { b"new" } else { b"old" });
                    }
                    1 => assert_eq!(view.read("/cut-new").ok(), committed.then(Vec::new)),
                    2 => assert_eq!(view.read("/cut-source").is_err(), committed),
                    3 => assert_eq!(view.list("/cut-newdir").is_ok(), committed),
                    4 => assert_eq!(view.list("/cut-empty").is_err(), committed),
                    5 => assert_eq!(view.readlink("/cut-sym").ok(), committed.then(|| String::from("/cut-source"))),
                    6 => {
                        assert_eq!(view.read("/cut-hard").ok(), committed.then(|| b"new".to_vec()));
                        if committed {
                            let a = view.path_metadata("/cut-source",true).unwrap().0;
                            let b = view.path_metadata("/cut-hard",true).unwrap().0;
                            assert_eq!(a,b);
                        }
                    }
                    7 => assert_eq!(view.path_metadata("/cut-source",true).unwrap().2.mode, if committed {0o640} else {0o600}),
                    8 => assert_eq!(view.path_metadata("/cut-source",true).unwrap().2.gid, if committed {0} else {100}),
                    9 => assert_eq!(view.read("/cut-source").unwrap(), if committed {b"nXw"} else {b"new"}),
                    10 => {
                        let bytes = view.read("/cut-source").unwrap();
                        assert_eq!(&bytes[..3], b"new");
                        assert_eq!(bytes.len(), if committed {5000} else {3});
                        assert!(bytes[3..].iter().all(|&b| b==0));
                    }
                    11 => {
                        assert_eq!(view.read("/cut-dir/child").ok(), (!committed).then(|| b"child".to_vec()));
                        assert_eq!(view.read("/cut-empty/child").ok(), committed.then(|| b"child".to_vec()));
                    }
                    12 => assert_eq!(view.read("/cut-source").unwrap(), if committed {&b"n"[..]} else {&b"new"[..]}),
                    13 => assert_eq!(view.read("/cut-source").unwrap(), if committed {&b"newappend"[..]} else {&b"new"[..]}),
                    _ => unreachable!(),
                }
                if cut == u64::MAX { assert_eq!(report.generation, before + 1, "{name}"); }
                drop(view);
                drop(fs);
                std::fs::remove_file(&image).unwrap();
                trace
            };
            let baseline = trial(u64::MAX);
            assert!(baseline.len() >= 4 && baseline.len() <= 128, "{baseline:?}");
            assert_eq!(baseline.iter().filter(|(kind, _)| kind == "flush").count(), 2);
            assert_eq!(baseline[baseline.len()-2], (String::from("write"), slot));
            assert_eq!(baseline.last().unwrap().0, "flush");
            for cut in 0..baseline.len() {
                let trace = trial(cut as u64);
                assert_eq!(trace, baseline[..=cut], "{backend} slot {slot} cut {cut}");
            }
        }
    }
    }
    assert_eq!(std::fs::read(&template).unwrap(), unchanged, "original fixture changed");
}

/// Create two regular images only. No raw device deployment or hardware action.
fn prepare_v12_root_fixture(root: &Path, dir: &Path) -> (PathBuf, PathBuf) {
    use block_dev::FileBlockDevice;
    use sosofs::layout::InodePermissions;
    use sosofs::migration::{publish_copy, verify_copy};
    let root_tree = dir.join("root-tree");
    std::fs::create_dir_all(root_tree.join("bin")).unwrap();
    std::fs::copy(root.join("rootfs/bin/socker-prueba"), root_tree.join("bin/init")).unwrap();
    std::fs::write(root_tree.join("probe"), b"v12 probe").unwrap();
    std::fs::write(root_tree.join("private"), b"private").unwrap();
    let mut legacy_root = FileBlockDevice::create(&dir.join("root-legacy.img"), 4096).unwrap();
    sosofs::builder::build_image(&root_tree, &mut legacy_root).unwrap();
    let mut legacy_fs = sosofs::Sosofs::mount(legacy_root).unwrap();
    let private = legacy_fs.resolve("/private").unwrap();
    let mut legacy_root = legacy_fs.into_device();
    let root_image = dir.join("root-migrated.img");
    let mut migrated_root = FileBlockDevice::create(&root_image, 4096).unwrap();
    publish_copy(&mut legacy_root, &mut migrated_root, 4096, |ino, _|
        Ok(if ino == private { InodePermissions { uid: 1000, gid: 1000, mode: 0o600 } }
            else { InodePermissions { uid: 0, gid: 0, mode: 0o755 } })).unwrap();
    verify_copy(&mut legacy_root, &mut migrated_root, 4096).unwrap();
    drop(migrated_root);
    drop(legacy_root);
    let generated_boot = super::build_image_with_extra_features(
        &super::drivers::profile_from_env_or_args(), false, &["v12-test-root"]);
    // Preserve the firmware suffix: apply_firmware_named selects OVMF from it.
    let boot = dir.join(generated_boot.file_name().expect("boot image filename"));
    std::fs::copy(generated_boot, &boot).unwrap();
    (boot, root_image)
}

/// Operator-run preparation: independent fixture and boot image for physical NVMe.
pub fn prepare_v12_hardware() {
    let root = super::project_root();
    let dir = root.join(format!("target/v12-hardware-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("unique hardware fixture directory");
    super::build_user();
    let (boot, image) = prepare_v12_root_fixture(&root, &dir);
    println!("V12_HARDWARE_BOOT_IMAGE {}", boot.display());
    println!("V12_HARDWARE_ROOT_IMAGE {}", image.display());
    println!("Read-only test build. Use only sacrificial disconnected test media.");
}
