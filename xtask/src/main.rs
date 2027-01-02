//! Herramienta de construcción y ejecución de soso.
//!
//! Uso: `cargo xtask <build|run|gdb>`
//!
//! - `build`: compila el kernel y genera la imagen de disco BIOS.
//! - `run`:   build + lanza QEMU (q35, consola por serie en stdio).
//! - `gdb`:   como `run` pero congelado en el arranque con stub GDB en :1234.

use std::path::{Path, PathBuf};
use std::process::{Command, exit};

#[cfg(test)]
#[path = "../../kernel/src/mm/heap_scan.rs"]
mod heap_scan;

#[cfg(test)]
#[path = "../../kernel/src/drivers/rtl_xid.rs"]
mod rtl_xid;

#[cfg(test)]
mod heap_hueco;

#[cfg(test)]
#[path = "../../kernel/src/arch/fpu_layout.rs"]
mod fpu_layout;
#[cfg(test)]
#[path = "../../kernel/src/entropy_drbg.rs"]
mod entropy_drbg;
#[cfg(test)]
#[path = "../../kernel/src/entropy_seed.rs"]
mod entropy_seed;
#[cfg(test)]
#[path = "../../kernel/src/entropy_lifecycle.rs"]
mod entropy_lifecycle;

mod sal;
mod pkg_pack;
mod legacy_hybrid;
mod legacy_ehci;
mod legacy_fpu_probe;
mod legacy_user;
mod legacy_boot;

fn main() {
    as_user::restore_invoking_env();
    apartar_temporales();
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "run".into());
    if cmd.starts_with("test-install") || cmd == "test-conversion" {
        if let Err(e) = firma::use_test_signer(&project_root()) {
            eprintln!("xtask: clave de pruebas: {e}");
            exit(1);
        }
    }
    match cmd.as_str() {
        "sal-build" => sal::build(&std::env::args().skip(2).collect::<Vec<_>>()),
        "sal-build-legacy-sdk" => sal::build_legacy_sdk(&std::env::args().skip(2).collect::<Vec<_>>()),
        "sal-paquete" => sal::paquete(&std::env::args().skip(2).collect::<Vec<_>>()),
        // Antes bajaba un toolchain empaquetado por pin; ahora sal-build ya
        // usa la versión publicada de config/sal-version.
        "sal-fetch" => sal::build(&[]),
        "test-sal" => sal::test(),
        "build" => {
            build_image();
        }
        "run" => {
            // `SOSO_BOOT_IMAGE=<ruta>`: arranca esa imagen ya hecha (T42/C-119: la que
            // se construyó dentro de soso) en vez de construir una.
            let img = std::env::var_os("SOSO_BOOT_IMAGE")
                .map(PathBuf::from)
                .unwrap_or_else(build_image);
            run_qemu(&img, false);
        }
        "gdb" => {
            let img = build_image();
            run_qemu(&img, true);
        }
        "fb-shot" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            fb_shot::run(&args);
        }
        "mkfs" => {
            build_user();
            mkfs(true);
        }
        "test-llm-api" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            test_llm_api::run(&args);
        }
        // T35: el agente nativo dentro del guest contra el modelo del mismo guest.
        "test-agent-native" => {
            let mut args: Vec<String> = std::env::args().skip(2).collect();
            args.push("--agente-nativo".into());
            test_llm_api::run(&args);
        }
        // T37: agente nativo + Forja (agente=soso, inferencia=soso, build=host).
        "test-agent-forja" => {
            let mut args: Vec<String> = std::env::args().skip(2).collect();
            args.push("--agente-forja".into());
            test_llm_api::run(&args);
        }
        "test-storage-pool-nvme" => test::run_storage_pool_nvme(),
        "test-v12-encrypted-ram" => test::run_encrypted_catalog_ram(),
        "test-v12-measured-boot" => test::run_measured_boot(),
        "test-v12-encrypted-root" => test::run_encrypted_root(),
        "test-v12-encrypted-init" => test::run_encrypted_init(),
        "test" => {
            test::run();
            if matches!(
                std::env::var("SOSO_LXDDE_TEST").as_deref(),
                Ok("1") | Ok("true")
            ) {
                test::run_lx_e1000e_smoke();
            }
        }
        "convert-gguf" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            convert_gguf(&args);
        }
        "fetch-hf" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            fetch_hf::run(&args);
        }
        "fetch-whisper" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            fetch_whisper::run(&args);
        }
        "package-usb" => {
            package_usb();
        }
        "package-usb-live" => {
            package_live::run();
        }
        "build-legacy-jitter-probe" => {
            let Some(dir) = std::env::args().nth(2) else {
                eprintln!("uso: cargo xtask build-legacy-jitter-probe DIRECTORIO_NUEVO");
                std::process::exit(2);
            };
            if let Err(e) = legacy_fpu_probe::build_jitter(std::path::Path::new(&dir)) {
                eprintln!("legacy jitter: {e}");
                std::process::exit(1);
            }
        }
        "test-legacy-jitter-boot" => {
            let Some(dir) = std::env::args().nth(2) else {
                eprintln!("uso: cargo xtask test-legacy-jitter-boot DIRECTORIO_NUEVO");
                std::process::exit(2);
            };
            if let Err(e) = legacy_boot::run_jitter(std::path::Path::new(&dir)) {
                eprintln!("legacy jitter: {e}");
                std::process::exit(1);
            }
        }
        "prepare-legacy-hybrid" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [bios, live, output, confirmation] = args.as_slice() else {
                eprintln!("uso: cargo xtask prepare-legacy-hybrid BIOS.img LIVE.img OUTPUT.img --qemu-only");
                exit(2);
            };
            if confirmation != "--qemu-only" {
                eprintln!("prepare-legacy-hybrid: requiere --qemu-only");
                exit(2);
            }
            if let Err(e) = legacy_hybrid::prepare(Path::new(bios), Path::new(live), Path::new(output)) {
                eprintln!("prepare-legacy-hybrid: {e}");
                exit(1);
            }
        }
        "test-legacy-hybrid-probe" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [probes, output] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-hybrid-probe PROBE_DIR OUTPUT");
                exit(2);
            };
            if let Err(e) = legacy_hybrid::test_probe(Path::new(probes), Path::new(output)) {
                eprintln!("test-legacy-hybrid-probe: {e}");
                exit(1);
            }
        }
        "test-legacy-boot" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [output] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-boot OUTPUT");
                exit(2);
            };
            if let Err(e) = legacy_boot::run(Path::new(output)) {
                eprintln!("test-legacy-boot: {e}");
                exit(1);
            }
        }
        "build-legacy-user" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [output] = args.as_slice() else {
                eprintln!("uso: cargo xtask build-legacy-user OUTPUT");
                exit(2);
            };
            if let Err(e) = legacy_user::build(Path::new(output)) {
                eprintln!("build-legacy-user: {e}");
                exit(1);
            }
        }
        "test-legacy-hardware" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [logdir] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-hardware LOGDIR");
                exit(2);
            };
            if let Err(e) = legacy_fpu_probe::run_hardware(Path::new(logdir)) {
                eprintln!("test-legacy-hardware: {e}");
                exit(1);
            }
        }
        "test-legacy-ehci" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [logdir] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-ehci LOGDIR");
                exit(2);
            };
            if let Err(e) = legacy_ehci::run(Path::new(logdir)) {
                eprintln!("test-legacy-ehci: {e}");
                exit(1);
            }
        }
        "test-legacy-ehci-storage" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [logdir] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-ehci-storage LOGDIR");
                exit(2);
            };
            if let Err(e) = legacy_ehci::run_storage(Path::new(logdir)) {
                eprintln!("test-legacy-ehci-storage: {e}");
                exit(1);
            }
        }
        "test-legacy-ehci-boot" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [logdir] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-ehci-boot LOGDIR");
                exit(2);
            };
            if let Err(e) = legacy_ehci::run_boot(Path::new(logdir)) {
                eprintln!("test-legacy-ehci-boot: {e}");
                exit(1);
            }
        }
        "test-legacy-ehci-boot-rejected" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [logdir] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-ehci-boot-rejected LOGDIR");
                exit(2);
            };
            if let Err(e) = legacy_ehci::run_boot_rejected(Path::new(logdir)) {
                eprintln!("test-legacy-ehci-boot-rejected: {e}");
                exit(1);
            }
        }
        "test-legacy-ehci-boot-2ctrl" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [logdir] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-ehci-boot-2ctrl LOGDIR");
                exit(2);
            };
            if let Err(e) = legacy_ehci::run_boot_second_controller(Path::new(logdir)) {
                eprintln!("test-legacy-ehci-boot-2ctrl: {e}");
                exit(1);
            }
        }
        "test-legacy-fpu" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [logdir] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-fpu LOGDIR");
                exit(2);
            };
            if let Err(e) = legacy_fpu_probe::run(Path::new(logdir)) {
                eprintln!("test-legacy-fpu: {e}");
                exit(1);
            }
        }
        "test-legacy-hybrid" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [image, logdir, firmware, transport] = args.as_slice() else {
                eprintln!("uso: cargo xtask test-legacy-hybrid IMAGE.img LOGDIR bios|uefi virtio|usb");
                exit(2);
            };
            if let Err(e) = legacy_hybrid::test_boot(Path::new(image), Path::new(logdir), firmware, transport) {
                eprintln!("test-legacy-hybrid: {e}");
                exit(1);
            }
        }
        "install-disk" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            install_disk::run(&args);
        }
        "flash-usb-live" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            flash_usb_live::run(&args);
        }
        "sosolog" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            sosolog::run(&args);
        }
        "lx-build" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            lx_build::run(&args);
        }
        "fit-drivers" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            drivers::run_fit_drivers(&args);
        }
        "driver-add" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            drivers::run_driver_add(&args);
        }
        "bench-llm" => {
            bench::run();
        }
        "g1-check" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            g1_check::run(&args);
        }
        "g3-check" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            g3_check::run(&args);
        }
        "hw-matrix" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            hw_matrix::run(&args);
        }
        "test-distributed-llm" => {
            test_distributed::run();
        }
        "test-distributed-llm-3" => {
            test_distributed::run_3();
        }
        "test-distributed-llm-auto" => {
            test_distributed::run_auto();
        }
        "test-distributed-llm-serve" => {
            test_distributed::run_serve();
        }
        "test-usb" => {
            test::run_usb();
        }
        "prepare-v12-hardware" => {
            test::prepare_v12_hardware();
        }
        "test-v12-namespace" => {
            test::run_sosofs_v12_namespace();
        }
        "test-v12-overlay" => {
            test::run_sosofs_v12_overlay();
        }
        "test-v12-large" => {
            test::run_sosofs_v12_large();
        }
        "test-v12-crash" => {
            test::run_sosofs_v12_crash();
        }
        "test-v12-boot" => {
            test::run_sosofs_v12_boot();
        }
        "test-install" => {
            test_install::run(false);
        }
        "test-installer" => {
            if let Err(e) = test_install::conversion::installer::run() {
                eprintln!("test-installer: {e}");
                exit(1);
            }
        }
        "test-conversion" => {
            // For iterating on the last installed disk; test-install runs it too.
            // `servicios`: only microphone, models and power, a quarter of the time.
            // `resto`: from the disks left by a run that failed in its last steps.
            let part = std::env::args().nth(2);
            if let Err(e) = test_install::conversion::run_only(part.as_deref()) {
                eprintln!("test-conversion: {e}");
                exit(1);
            }
        }
        "test-install-v12" => {
            test_install::run(true);
        }
        "test-install-v12-a1" => {
            // Explicit acceptance mode: the kernel that ships, which first
            // prepares its own ESP; direct UEFI boot, and no update without
            // the capability for it.
            unsafe { std::env::set_var("SOSO_V12_TEST_A1","1"); }
            test_install::run(true);
        }
        "test-install-v12-contenedores" => {
            // `socker` over SSH on the installed root, with the opt-in feature.
            unsafe { std::env::set_var("SOSO_V12_TEST_CONTAINERS","1"); }
            test_install::run(true);
        }
        "test-install-v12-a2" => {
            // Disposable QEMU-only shim and kernel writers. Never use on
            // hardware; the production shim and OTA policy remain read-only.
            unsafe {
                std::env::set_var("SOSO_V12_TEST_OTA_GUEST_WRITE","1");
            }
            test_install::run(true);
        }
        "test-install-v12-a2-ciclo" => {
            // Only the real A->B lifecycle, on the candidate disk left by a
            // previous full run. For iterating; the full suite is the gate.
            unsafe {
                std::env::set_var("SOSO_V12_TEST_OTA_GUEST_WRITE","1");
            }
            let only = std::env::args().nth(2);
            if let Err(e) = test_install::run_a2_lifecycles_only(only.as_deref()) {
                eprintln!("test-install-v12-a2-ciclo: {e}");
                exit(1);
            }
        }
        "ota-check-boot-pins" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [image, release, shim, loader, kernel] = args.as_slice() else {
                eprintln!("uso: cargo xtask ota-check-boot-pins IMAGEN RELEASE SHA_SHIM SHA_LOADER SHA_KERNEL");
                exit(2);
            };
            if let Err(e) = ota_image::check_boot_pins(Path::new(image), release, [shim, loader, kernel]) {
                eprintln!("xtask ota-check-boot-pins: {e}");
                exit(1);
            }
            println!("Los tres binarios coinciden con los hashes externos. No equivale a Secure Boot.");
        }
        "ota-prepare-image" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let [source, target, flag] = args.as_slice() else {
                eprintln!("uso: cargo xtask ota-prepare-image ORIGEN DESTINO --offline-test-copy");
                exit(2);
            };
            if flag != "--offline-test-copy" {
                eprintln!("requiere --offline-test-copy; no instalar ni arrancar con binarios antiguos");
                exit(2);
            }
            if let Err(e) = ota_image::prepare_copy(Path::new(source), Path::new(target)) {
                eprintln!("xtask ota-prepare-image: {e}");
                exit(1);
            }
            println!("Copia de pruebas preparada; NO acreditada para despliegue. Usar sólo con lectores compatibles.");
        }
        "ota-expand-record" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            if let Err(e) = ota_expand_record(&args) {
                eprintln!("xtask ota-expand-record: {e}");
                exit(1);
            }
        }
        "test-update" => {
            // Un argumento suelto filtra las fases por nombre: cada ciclo
            // completo son cuatro arranques largos, y depurar una sola fase a
            // veinticinco minutos la vuelta no es depurar.
            let filtro = std::env::args().nth(2);
            test_update::run(filtro.as_deref());
        }
        "test-probe" => {
            // Las sondas de T33 que necesitan reiniciar la máquina. Un
            // argumento suelto filtra por nombre.
            let filtro = std::env::args().nth(2);
            test_probe::run(filtro.as_deref());
        }
        "test-resize" => {
            test_resize::run();
        }
        "pkg-pack" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            pkg_pack::run(&args);
        }
        // `firma-crear principal|reserva`: pide la contraseña en la terminal.
        "firma-crear" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            if let Err(e) = firma::create(&project_root(), &args) {
                eprintln!("xtask firma-crear: {e}");
                exit(1);
            }
        }
        // `pkg-publicar`: copia al catálogo del repositorio (rootfs/share/paquetes)
        // las versiones nuevas que el build dejó en target/capas/paquetes.
        "pkg-publicar" => match pkg_pack::publicar(&project_root()) {
            Ok(hechas) if hechas.is_empty() => println!("xtask pkg-publicar: nada nuevo que publicar"),
            Ok(hechas) => {
                for h in &hechas {
                    println!("xtask pkg-publicar: {h}");
                }
                println!("xtask pkg-publicar: commitea rootfs/share/paquetes para publicarlas");
            }
            Err(e) => {
                eprintln!("xtask pkg-publicar: {e}");
                std::process::exit(1);
            }
        },
        // `pkg-indice DIR`: rehace `DIR/indice.txt` con todos los paquetes del
        // árbol `<nombre>/<versión>/` (catálogos de otros repositorios, como salvi).
        "pkg-indice" => {
            let Some(dir) = std::env::args().nth(2) else {
                eprintln!("uso: cargo xtask pkg-indice DIR");
                std::process::exit(2);
            };
            if let Err(e) = pkg_pack::generar_indice_en(Path::new(&dir), |_| true) {
                eprintln!("xtask pkg-indice: {e}");
                std::process::exit(1);
            }
            println!("xtask pkg-indice: {dir}/indice.txt");
        }
        "check" => {
            check::run();
        }
        "memcheck" => {
            let filter: Vec<String> = std::env::args().skip(2).collect();
            memcheck::run(&filter);
        }
        "release" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            release::run(&args);
        }
        "release-firmar" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            if let Err(e) = release::firmar_borrador(&args) {
                eprintln!("xtask release-firmar: {e}");
                exit(1);
            }
        }
        "placa-kernel" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            release::placa_kernel(&args);
        }
        "forja-out" => {
            forja_out();
        }
        "sync-src" => {
            sync_src();
        }
        "rust-bootstrap" => {
            rust_bootstrap(false);
        }
        "rust-build-std" => {
            rust_bootstrap(true);
        }
        "sosomfs-check" => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            sosomfs_check::run(&args);
        }
        other => {
            eprintln!(
                "comando desconocido: {other} \
                 (usa build | run | gdb | mkfs | test | test-usb | test-install | test-installer | test-conversion | test-install-v12 | test-install-v12-a1 | test-install-v12-contenedores | test-v12-boot | test-v12-namespace | test-v12-overlay | test-v12-large | test-v12-crash | prepare-v12-hardware | test-update | test-resize | check | memcheck | release | placa-kernel | forja-out | sync-src | rust-bootstrap | rust-build-std | sosomfs-check | test-distributed-llm | test-distributed-llm-3 | convert-gguf | fetch-hf | fetch-whisper | package-usb | package-usb-live | install-disk | flash-usb-live | sosolog | lx-build | fit-drivers | driver-add | bench-llm | g1-check | g3-check | hw-matrix)"
            );
            exit(2);
        }
    }
}

mod fb_shot;
mod bench;
mod as_user;
mod check;
mod memcheck;
mod drivers;
mod fat32_write;
mod fetch_hf;
mod firma;
mod fetch_whisper;
mod flash_usb_live;
mod g1_check;
mod g3_check;
mod hw_matrix;
#[cfg(test)]
mod pci_stable;
#[cfg(test)]
mod elf_mmap_rules;
mod elf_wx;
mod install_disk;
mod llm_ports;
mod live_models;
mod lx_build;
mod package_live;
mod release;
mod rtc_host;
mod sosolog;
mod test;
mod test_distributed;
mod test_llm_api;
mod sosomfs_check;
mod test_install;
mod test_resize;
mod sosofs_img;
mod ota_image;
mod test_probe;
mod test_update;
mod version;

fn convert_gguf(args: &[String]) {
    let root = project_root();
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&root)
        .args(["run", "-q", "-p", "convert-gguf", "--"]);
    for a in args {
        cmd.arg(a);
    }
    let status = cmd.status().expect("convert-gguf");
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
}

fn project_root() -> PathBuf {
    // xtask vive en <root>/xtask
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

/// `/tmp` tiene cuota por usuario (~12 GiB) y ya está llena. `cc`, la FAT del
/// bootloader (`NamedTempFile`) y el empaquetado live escriben ahí si
/// `TMPDIR` no dice otra cosa.
fn apartar_temporales() {
    let actual = std::env::temp_dir();
    if actual != Path::new("/tmp") && actual != Path::new("/var/tmp") {
        return;
    }
    let tmp = project_root().join("target/tmp");
    std::fs::create_dir_all(&tmp).expect("no se pudo crear target/tmp");
    unsafe { std::env::set_var("TMPDIR", &tmp) };
}

/// Copia el último `cargo xtask release` a `rootfs/var/forja-out/` (bucle OTA local).
fn forja_out() {
    let root = project_root();
    let ver = version::read_version(&root);
    let src = root.join(format!("target/release-soso/v{ver}"));
    if !src.join("manifest.txt").is_file() {
        eprintln!("forja-out: no hay release en {} — ejecuta `cargo xtask release`", src.display());
        exit(1);
    }
    let dst = root.join("rootfs/var/forja-out");
    std::fs::create_dir_all(&dst).expect("mkdir forja-out");
    for name in ["rootfs.pack", "kernel-x86_64", "manifest.txt"] {
        std::fs::copy(src.join(name), dst.join(name))
            .unwrap_or_else(|e| panic!("copiar {name}: {e}"));
    }
    println!("forja-out: {} → rootfs/var/forja-out/", src.display());
}

/// Copia fuentes de desarrollo a `rootfs/src/soso/` (excluidas del pack OTA).
fn sync_src() {
    let root = project_root();
    let dst_base = root.join("rootfs/src/soso");
    const PATHS: &[&str] = &[
        "user/init",
        "user/libsoso",
        "user/coreutils",
        "user/soso-forja",
        "user/soso-git",
        "user/hola-std",
        "user/soso-std-test",
        "user/soso-test-sosofs",
        "crates/soso-abi",
        // `libsoso` depende de `soso-alloc` (T74) y éste del `linked_list_allocator`
        // vendorizado: sin ellos el build de Forja no resuelve el workspace.
        "crates/soso-alloc",
        "crates/soso-std",
        "crates/soso-update-core",
        "vendor/linked_list_allocator",
        "config/rust-soso",
        "tools/sosoas",
        "tools/wild-soso",
    ];
    let mut files = 0usize;
    for rel in PATHS {
        let src = root.join(rel);
        if !src.exists() {
            eprintln!("sync-src: omitido (no existe) {}", src.display());
            continue;
        }
        let dst = dst_base.join(rel);
        files += copy_tree_filtered(&src, &dst);
    }
    let targets = dst_base.join("targets");
    std::fs::create_dir_all(&targets).expect("mkdir targets");
    std::fs::copy(
        root.join("targets/x86_64-unknown-soso.json"),
        targets.join("x86_64-unknown-soso.json"),
    )
    .expect("copiar target JSON");
    files += 1;
    println!(
        "sync-src: {files} ficheros → {}",
        dst_base.display()
    );
}

fn copy_tree_filtered(src: &Path, dst: &Path) -> usize {
    let mut n = 0usize;
    if src.is_file() {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::copy(src, dst).expect("copiar");
        return 1;
    }
    std::fs::create_dir_all(dst).expect("mkdir");
    let Ok(rd) = std::fs::read_dir(src) else {
        return 0;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let s = name.to_string_lossy();
        if s == "target" || s == ".git" || s.starts_with('.') {
            continue;
        }
        n += copy_tree_filtered(&e.path(), &dst.join(name));
    }
    n
}

/// Dónde vive el fork de `rust-lang/rust`.
///
/// **Tiene que dar lo mismo que `scripts/soso-rust-bootstrap.sh`**, que usa
/// `${SOSO_RUST_VENDOR:-${XDG_CACHE_HOME:-$HOME/.cache}/soso-rust-vendor}`.
/// Aquí faltaba el `.cache` cuando `XDG_CACHE_HOME` no está definida —lo
/// normal en un arranque de sesión—, así que `xtask` apuntaba a
/// `$HOME/soso-rust-vendor`, que no existe nunca, y `rust-build-std` moría con
/// «x.py: No such file or directory» señalando a un `x.py` que sí estaba
/// (T71). El test de abajo ata las dos rutas para que no se separen otra vez.
fn vendor_rust() -> PathBuf {
    let leer = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    vendor_rust_de(
        leer("SOSO_RUST_VENDOR").as_deref(),
        leer("XDG_CACHE_HOME").as_deref(),
        leer("HOME").as_deref(),
    )
}

/// La misma regla, sin leer el entorno, para poder compararla con la del
/// script en un test sin mutar variables de proceso.
fn vendor_rust_de(soso: Option<&str>, xdg: Option<&str>, home: Option<&str>) -> PathBuf {
    if let Some(v) = soso {
        return PathBuf::from(v);
    }
    let cache = match (xdg, home) {
        (Some(c), _) => PathBuf::from(c),
        (None, Some(h)) => PathBuf::from(h).join(".cache"),
        (None, None) => PathBuf::from("/tmp"),
    };
    cache.join("soso-rust-vendor")
}

#[cfg(test)]
mod vendor_rust_tests {
    use super::vendor_rust_de;
    use std::process::Command;

    /// Pregunta al **script** dónde cae el vendor con un entorno dado. Es la
    /// otra implementación de la misma regla; si se separan, se separan aquí.
    fn segun_el_script(xdg: Option<&str>, home: Option<&str>) -> String {
        let script = super::project_root().join("scripts/soso-rust-bootstrap.sh");
        let linea = std::fs::read_to_string(&script)
            .expect("leer el bootstrap")
            .lines()
            .find(|l| l.trim_start().starts_with("VENDOR="))
            .expect("el bootstrap define VENDOR=")
            .trim()
            .to_string();
        let mut c = Command::new("bash");
        c.arg("-c").arg(format!("{linea}; printf '%s' \"$VENDOR\""));
        c.env_remove("SOSO_RUST_VENDOR").env_remove("XDG_CACHE_HOME").env_remove("HOME");
        if let Some(x) = xdg {
            c.env("XDG_CACHE_HOME", x);
        }
        if let Some(h) = home {
            c.env("HOME", h);
        }
        let o = c.output().expect("bash");
        assert!(o.status.success(), "el script falló: {o:?}");
        String::from_utf8(o.stdout).expect("utf8")
    }

    #[test]
    fn xtask_y_el_bootstrap_ponen_el_vendor_en_el_mismo_sitio() {
        // Sin XDG_CACHE_HOME — el caso normal, y el que estaba roto (T71):
        // xtask decía $HOME/soso-rust-vendor, sin `.cache`.
        let esperado = segun_el_script(None, Some("/tmp/casa"));
        let obtenido = vendor_rust_de(None, None, Some("/tmp/casa"));
        assert_eq!(obtenido.to_str().unwrap(), esperado);
        assert!(esperado.contains("/.cache/"), "el script sí pone .cache: {esperado}");

        // Con XDG_CACHE_HOME, que sí coincidía antes.
        let esperado = segun_el_script(Some("/tmp/cache"), Some("/tmp/casa"));
        let obtenido = vendor_rust_de(None, Some("/tmp/cache"), Some("/tmp/casa"));
        assert_eq!(obtenido.to_str().unwrap(), esperado);
    }

    #[test]
    fn soso_rust_vendor_manda_sobre_todo() {
        let v = vendor_rust_de(Some("/otro/sitio"), Some("/tmp/cache"), Some("/tmp/casa"));
        assert_eq!(v.to_str().unwrap(), "/otro/sitio");
    }
}

fn stage_rustc(vendor: &std::path::Path) -> Option<std::path::PathBuf> {
    let host = vendor.join("build-soso");
    let Ok(rd) = std::fs::read_dir(&host) else {
        return None;
    };
    for ent in rd.flatten() {
        let candidate = ent.path().join("stage2/bin/rustc");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn t39_build_smoke(
    root: &std::path::Path,
    vendor: &std::path::Path,
    target: &str,
) -> Result<(), String> {
    let libdir = soso_improve_core::sysroot::buscar_lib_sysroot(vendor, target)
        .ok_or_else(|| "sysroot lib no encontrado".to_string())?;
    // `rustc --print sysroot` del stage2 apunta al directorio que contiene `lib/rustlib/`.
    let sysroot = libdir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .ok_or_else(|| "sysroot base no deducible".to_string())?;
    let rustc = stage_rustc(vendor).ok_or_else(|| "rustc del stage no encontrado".to_string())?;
    let out_dir = root.join("target/self-improvement/tasks/T39");
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let out_bin = out_dir.join("std-soso-smoke");
    let smoke_src = root.join("config/rust-soso/std-soso-smoke/src/main.rs");
    let mut path = std::env::var("PATH").unwrap_or_default();
    path = format!("{}:{}", root.join("target/release").display(), path);
    let st = Command::new(&rustc)
        .arg(smoke_src)
        .arg("-o")
        .arg(&out_bin)
        .arg("-Zunstable-options")
        .arg("--target")
        .arg(target)
        .arg("--sysroot")
        .arg(&sysroot)
        .arg("--edition")
        .arg("2021")
        .arg("-C")
        .arg("link-arg=--no-gc-sections")
        .env("PATH", path)
        .env("RUST_TARGET_PATH", vendor)
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err(format!(
            "rustc smoke exit {}",
            st.code().unwrap_or(1)
        ));
    }
    let guest_bin = root.join("rootfs/bin/std-soso-smoke");
    std::fs::copy(&out_bin, &guest_bin).map_err(|e| e.to_string())?;
    Ok(())
}

fn rust_bootstrap(build_std: bool) {
    let root = project_root();
    let script = root.join("scripts/soso-rust-bootstrap.sh");
    let st = Command::new("bash")
        .arg(&script)
        .status()
        .unwrap_or_else(|e| panic!("rust-bootstrap: {e}"));
    if !st.success() {
        exit(st.code().unwrap_or(1));
    }
    if !build_std {
        return;
    }
    let vendor = vendor_rust();
    if !vendor.join("x.py").is_file() {
        eprintln!(
            "rust-build-std: no hay vendor en {} (falta x.py).\n\
             Lo prepara `scripts/soso-rust-bootstrap.sh`; con SOSO_RUST_VENDOR se elige otro sitio.",
            vendor.display()
        );
        exit(1);
    }
    let mut path = std::env::var("PATH").unwrap_or_default();
    // `target/release` del **workspace**: `sosoas` y `wild-soso` son miembros,
    // así que `tools/sosoas/target/` y `tools/wild-soso/target/` no existen
    // nunca y ponerlos en el PATH no añadía nada (T68).
    path = format!("{}:{}", root.join("target/release").display(), path);
    let log_dir = root.join("target/self-improvement/tasks/T39");
    std::fs::create_dir_all(&log_dir).ok();
    let log_path = log_dir.join("build-std.txt");
    let log_file = std::fs::File::create(&log_path)
        .unwrap_or_else(|e| panic!("rust-build-std: log {}: {e}", log_path.display()));
    let xpy = vendor.join("x.py");
    let st = Command::new(&xpy)
        .current_dir(&vendor)
        .env("PATH", path)
        .env("SOSO_RUST_VENDOR", &vendor)
        // El bootstrap de rust valida el target **antes** de compilar y no
        // mira el JSON que el script deja en la raíz del vendor si nadie le
        // dice dónde buscarlo: «x86_64-unknown-soso: No such target exists».
        .env("RUST_TARGET_PATH", &vendor)
        .args(["build", "library/std", "--target", "x86_64-unknown-soso"])
        .stdout(std::process::Stdio::from(
            log_file.try_clone().expect("log clone"),
        ))
        .stderr(std::process::Stdio::from(log_file))
        .status()
        .unwrap_or_else(|e| panic!("{}: {e}", xpy.display()));
    let code = st.code().unwrap_or(1);
    if !st.success() {
        eprintln!(
            "rust-build-std: falló (exit {code}) — revisa {}/build-soso/ y {}",
            vendor.display(),
            log_path.display()
        );
        exit(code);
    }
    let target = "x86_64-unknown-soso";
    if let Some(libdir) = soso_improve_core::sysroot::buscar_lib_sysroot(&vendor, target) {
        match soso_improve_core::sysroot::catalogar_rlibs(&libdir) {
            Ok(entries) => {
                let manifiesto =
                    soso_improve_core::sysroot::render_manifiesto(target, &entries);
                let man_path = log_dir.join("sysroot-manifiesto.txt");
                std::fs::write(&man_path, manifiesto.as_bytes())
                    .unwrap_or_else(|e| panic!("escribir {}: {e}", man_path.display()));
            }
            Err(e) => eprintln!("rust-build-std: manifiesto: {e}"),
        }
    } else {
        eprintln!("rust-build-std: no encontré rustlib/{target}/lib bajo build-soso");
    }
    if let Err(e) = t39_build_smoke(&root, &vendor, target) {
        eprintln!("rust-build-std: humo host (compilar): {e}");
    }
}

/// Firmware de arranque: `SOSO_FIRMWARE=bios|uefi` (**default uefi**).
///
/// Era BIOS, pero el cargador de la imagen BIOS deja de arrancar cuando el
/// kernel crece: medido el 2026-09-16, 30,92 MB arranca y 31,32 MB da **cero
/// bytes** de serie, sin error de QEMU y sin llegar a imprimir el cargador.
/// Parece una regresión gravísima del arranque y no lo es. UEFI no tiene ese
/// techo, es lo que usa la placa real y es el camino que el kernel seguirá
/// engordando (el aplicador de U5 va dentro). Con `bios` sigue disponible a
/// mano, con la advertencia de que el margen es estrecho.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Firmware {
    Bios,
    Uefi,
}

pub(crate) fn firmware() -> Firmware {
    match std::env::var("SOSO_FIRMWARE").unwrap_or_default().to_ascii_lowercase().as_str() {
        "bios" => Firmware::Bios,
        _ => Firmware::Uefi,
    }
}

/// Rutas típicas de OVMF; override con `SOSO_OVMF_CODE` / `SOSO_OVMF_VARS`.
pub(crate) fn ovmf_paths() -> Option<(PathBuf, PathBuf)> {
    if let (Some(code), Some(vars)) = (
        std::env::var_os("SOSO_OVMF_CODE"),
        std::env::var_os("SOSO_OVMF_VARS"),
    ) {
        let code = PathBuf::from(code);
        let vars = PathBuf::from(vars);
        if code.exists() && vars.exists() {
            return Some((code, vars));
        }
    }
    const CANDIDATES: &[(&str, &str)] = &[
        (
            "/usr/share/OVMF/OVMF_CODE_4M.fd",
            "/usr/share/OVMF/OVMF_VARS_4M.fd",
        ),
        (
            "/usr/share/OVMF/OVMF_CODE.fd",
            "/usr/share/OVMF/OVMF_VARS.fd",
        ),
        (
            "/usr/share/edk2/ovmf/OVMF_CODE.fd",
            "/usr/share/edk2/ovmf/OVMF_VARS.fd",
        ),
        (
            "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
            "/usr/share/edk2-ovmf/x64/OVMF_VARS.fd",
        ),
    ];
    for &(code, vars) in CANDIDATES {
        let code = PathBuf::from(code);
        let vars = PathBuf::from(vars);
        if code.exists() && vars.exists() {
            return Some((code, vars));
        }
    }
    None
}

/// Copia escribible de OVMF_VARS (QEMU la muta).
fn ovmf_vars_writable_named(src: &Path, name: &str) -> PathBuf {
    let dst = project_root().join("target").join(name);
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::copy(src, &dst).expect("no se pudo copiar OVMF_VARS");
    dst
}

/// Compila el kernel y genera imágenes BIOS + UEFI. Devuelve la que
/// corresponda a `SOSO_FIRMWARE` (BIOS por defecto; si se pide UEFI y no
/// hay OVMF, avisa y cae a BIOS).
pub(crate) fn soso_heap_debug_enabled() -> bool {
    matches!(
        std::env::var("SOSO_HEAP_DEBUG").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

fn apply_heap_debug_env(cmd: &mut Command) {
    if soso_heap_debug_enabled() {
        cmd.env("SOSO_HEAP_DEBUG", "1");
    }
}

pub(crate) fn build_image() -> PathBuf {
    build_image_with_profile(&drivers::profile_from_env_or_args(), false)
}

pub(crate) fn build_image_with_profile(
    profile: &drivers::DriverProfile,
    reserve_update_slots: bool,
) -> PathBuf {
    build_image_with_extra_features(profile, reserve_update_slots, &[])
}

// The native linker resolves DT_NEEDED by basename under /lib, with at
// most eight objects including the executable. Discover the same closure
// on the trusted build host; never run the guest ELF or use host ld.so.
fn desktop_needed(output: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for line in output.lines() {
        let Some((_, rest)) = line.split_once("(NEEDED)") else { continue; };
        let name = rest.split_once('[').and_then(|(_, n)| n.strip_suffix(']'))
            .ok_or("malformed readelf NEEDED entry")?;
        if name.is_empty() || name.len() > 128 || matches!(name, "." | "..")
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'.'|b'_'|b'-')) {
            return Err("invalid desktop dependency basename".into());
        }
        names.push(name.to_owned());
        if names.len() > 8 { return Err("too many desktop dependency entries".into()); }
    }
    Ok(names)
}

fn desktop_digests(root: &Path) -> Result<(String, std::collections::BTreeMap<String,String>),String> {
    let rootfs = root.join("rootfs").canonicalize().map_err(|e|e.to_string())?;
    let mut todo = vec![(String::new(),rootfs.join("bin/soso-wm"))];
    let mut main = String::new();
    let mut libs = std::collections::BTreeMap::new();
    while let Some((name,path)) = todo.pop() {
        if !name.is_empty() && libs.contains_key(&name) { continue; }
        if !name.is_empty() && libs.len() >= 7 { return Err("desktop ELF closure exceeds 8 objects".into()); }
        let path = path.canonicalize().map_err(|e|format!("{}: {e}",path.display()))?;
        let meta = path.metadata().map_err(|e|e.to_string())?;
        if !path.starts_with(&rootfs) || !meta.is_file() || meta.len() > 16*1024*1024 {
            return Err(format!("invalid desktop ELF artifact {}",path.display()));
        }
        let bytes = std::fs::read(&path).map_err(|e|e.to_string())?;
        if bytes.len() < 64 || bytes.len() > 16*1024*1024
            || bytes.get(..7) != Some(b"\x7fELF\x02\x01\x01")
            || bytes.get(18..20) != Some(b"\x3e\x00") {
            return Err(format!("invalid x86-64 ELF {}",path.display()));
        }
        let out = Command::new("readelf").env("LC_ALL","C").args(["-dW","--"])
            .arg(&path).output().map_err(|e|format!("readelf: {e}"))?;
        if !out.status.success() { return Err(format!("readelf failed for {}",path.display())); }
        let deps = desktop_needed(std::str::from_utf8(&out.stdout).map_err(|e|e.to_string())?)?;
        if (!name.is_empty() || !deps.is_empty()) && bytes.get(16..18) != Some(b"\x03\x00") {
            return Err("desktop dynamic objects must be ET_DYN".into());
        }
        let digest = soso_update_core::hex_sha256(&bytes);
        if name.is_empty() { main = digest; } else { libs.insert(name,digest); }
        for dep in deps {
            if !libs.contains_key(&dep) {
                todo.push((dep.clone(),rootfs.join("lib").join(dep)));
            }
        }
    }
    Ok((main,libs))
}

#[cfg(test)]
mod desktop_digest_tests {
    use super::desktop_needed;
    #[test]
    fn native_needed_basename_only() {
        assert_eq!(desktop_needed(" 0x1 (NEEDED) Shared library: [liba.so.1]\n").unwrap(),
            vec!["liba.so.1".to_owned()]);
        for bad in ["../liba.so","/lib/a.so",".","..","x=y","x y",""] {
            assert!(desktop_needed(&format!(" 0x1 (NEEDED) Shared library: [{bad}]")).is_err());
        }
        assert!(desktop_needed(" 0x1 (NEEDED) malformed").is_err());
        assert!(desktop_needed(&" 0x1 (NEEDED) [a.so]\n".repeat(9)).is_err());
    }
}

// Explicitly used by disposable-image tests; normal images pass no extra features.
fn build_image_with_extra_features(profile: &drivers::DriverProfile,
    reserve_update_slots: bool, extra: &[&str]) -> PathBuf {
    let root = project_root();
    let _as_user = as_user::as_invoking_user_for_build(&root);
    let ports = drivers::lx_ports_for_build(profile);
    if !ports.is_empty() {
        lx_build::run(&ports);
    } else if lxdde_enabled() {
        lx_build::run(&["all".into()]);
    }
    let target = root.join("kernel/x86_64-soso.json");
    let mut feats = drivers::kernel_feature_args(profile);
    feats.extend(extra.iter().map(|f| f.to_string()));
    let mut cmd = Command::new("cargo");
    as_user::apply_invoking_user(&mut cmd);
    cmd.current_dir(root.join("kernel"))
        .args([
            "build",
            "--target",
            target.to_str().unwrap(),
            "--target-dir",
            root.join("target/kernel").to_str().unwrap(),
            "--features",
            &feats.join(","),
        ]);
    if feats.iter().any(|f| f == "lxdde") {
        if let Some(mode) = profile.lxdde_mode.clone().or_else(lxdde_mode_env) {
            cmd.env("SOSO_LXDDE_MODE", mode);
        }
    }
    // Explicit desktop profiles pin the host-built executable and its DSOs.
    // The guest must load exactly these bytes from its v12 root.
    let probe = feats.iter().any(|f| f == "v12-test-desktop" || f == "v12-test-desktop-apps");
    let digests = if probe || feats.iter().any(|f| f == "v12-a1-desktop") {
        match desktop_digests(&root) {
            Ok(d) => Some(d),
            Err(e) if probe => panic!("desktop probe requires trusted host-built WM and native DSO closure: {e}"),
            // The normal kernel still builds without the Sal desktop; it then
            // refuses to start one on a v12 root. `release` does not allow it.
            Err(e) => { eprintln!("aviso: kernel sin escritorio para raíces v12 ({e})"); None }
        }
    } else { None };
    if let Some((main, libs)) = digests {
        let manifest = libs.iter().map(|(name,digest)| format!("{name}={digest}"))
            .collect::<Vec<_>>().join("\n");
        cmd.env("SOSO_V12_WM_SHA256", main);
        cmd.env("SOSO_V12_WM_DSOS", manifest);
    } else {
        cmd.env_remove("SOSO_V12_WM_SHA256");
        cmd.env_remove("SOSO_V12_WM_DSOS");
    }
    cmd.env("SOSO_VERSION", version::read_version(&root));
    cmd.env("SOSO_BUILD", version::git_build(&root));
    firma::kernel_env(&root, &mut cmd);
    // «sudo de capacidades» (docs/PLAN-CAPACIDADES-SSH.md): la política va
    // compilada en el kernel con el digest del binario que viaja en la imagen.
    // Sin binario no hay entrada y la elevación falla cerrada. El kernel se
    // recompila solo si el digest cambia (cargo sigue `option_env!`).
    for (bin, var) in [("soso-update", "SOSO_CAPA_SOSO_UPDATE_SHA256"),
        ("soso-llm", "SOSO_CAPA_SOSO_LLM_SHA256"), ("soso-comp", "SOSO_CAPA_SOSO_COMP_SHA256"),
        ("soso-voz", "SOSO_CAPA_SOSO_VOZ_SHA256"), ("soso-hf", "SOSO_CAPA_SOSO_HF_SHA256"),
        ("soso-install", "SOSO_CAPA_SOSO_INSTALL_SHA256"), ("sosh", "SOSO_CAPA_SOSH_SHA256"),
        ("socker", "SOSO_CAPA_SOCKER_SHA256"),
        ("halt", "SOSO_CAPA_HALT_SHA256"), ("reboot", "SOSO_CAPA_REBOOT_SHA256")] {
        match std::fs::read(root.join("rootfs/bin").join(bin)) {
            Ok(bytes) => { cmd.env(var, soso_update_core::hex_sha256(&bytes)); }
            Err(_) => { cmd.env_remove(var); }
        }
    }
    // `SOSO_FB_ROT=0|90|180|270|auto`: rotación de la consola framebuffer.
    if let Ok(rot) = std::env::var("SOSO_FB_ROT") {
        cmd.env("SOSO_FB_ROT", rot);
    }
    apply_heap_debug_env(&mut cmd);
    let status = cmd.status().expect("no se pudo ejecutar cargo");
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }

    // `SOSO_KERNEL_ELF=<ruta>`: empaqueta ese ELF en vez del recién compilado
    // (T42/C-119: probar un kernel que se compiló dentro de soso).
    let kernel_elf = std::env::var_os("SOSO_KERNEL_ELF")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target/kernel/x86_64-soso/debug/kernel"));
    // The disposable OTA writer builds must measure the exact compact ELF
    // placed in the ESP. Strip before packaging, never after booting.
    let kernel_elf = if feats.iter().any(|f| f == "v12-test-ota-guest-write") {
        assert!(std::env::var_os("SOSO_KERNEL_ELF").is_none(),
            "A2 fixture requires the freshly built development ELF");
        let dir = root.join("target");
        let bytes = test_install::terminal_rehearsal_kernel_elf(&root, &dir)
            .expect("compact A2 boot ELF");
        let compact = dir.join("a2-boot-kernel.elf");
        std::fs::write(&compact, &bytes).expect("write compact A2 boot ELF");
        std::fs::write(dir.join("boot-kernel.elf"), &bytes).expect("write boot ELF");
        println!("A2 boot ELF: {} bytes, SHA-256 {}", bytes.len(),
            soso_update_core::hex_sha256(&bytes));
        compact
    } else {
        // Lo que se arranca va sin símbolos, igual que la release: con ellos
        // pasa de 64 MiB y no cabe en SOSOKRN.BIN, así que el shim no puede
        // guardar la copia para volver atrás. El ELF con símbolos sigue en
        // `target/kernel` para gdb.
        let compact = root.join("target/boot-kernel.elf");
        std::fs::copy(&kernel_elf, &compact).expect("copy boot ELF");
        release::strip_kernel(&compact);
        compact
    };
    let mut builder = bootloader::DiskImageBuilder::new(kernel_elf);

    // Shim UEFI de diagnóstico (boot-shim/): el loader real viaja como
    // efi/boot/bootsoso.efi y BOOTMARK.TXT recoge la marca de que el firmware
    // llegó a ejecutarnos. bootx64.efi se sustituye por el shim tras generar
    // la imagen (el builder no permite pisar sus ficheros internos).
    let shim = if feats.iter()
        .any(|f| f == "v12-test-measured-boot" || f == "v12-test-encrypted-root") {
        // The fixture is about the shim: never fall back to an image without it.
        Some(build_boot_shim_with(&root, &["measured-boot"]).expect("measured shim"))
    } else {
        build_boot_shim(&root)
    };
    if let Some(ref shim) = shim {
        // Allocate the shim at its actual size. After building, exchange its
        // directory allocation with the builder's real BOOTX64.EFI.
        builder.set_file_contents("efi/boot/bootsoso.efi".into(),
            std::fs::read(shim).expect("read boot-shim.efi"));
        builder.set_file_contents("bootmark.txt".into(), vec![b'\n'; 4096]);
    }
    if reserve_update_slots {
        builder.set_file_contents("SOSOUPD.TXT".into(), vec![b'\n'; soso_abi::UPD_MAILBOX_SIZE]);
        builder.set_file_contents(
            "SOSOKRN.BIN".into(),
            vec![0u8; soso_update_core::UPD_KERNEL_SLOT_SIZE],
        );
        builder.set_file_contents(
            "SOSOKRN.MET".into(),
            vec![b'\n'; soso_update_core::KERNEL_META_SIZE],
        );
        builder.set_file_contents(
            "SOSONXT.BIN".into(),
            vec![0u8; soso_update_core::UPD_KERNEL_SLOT_SIZE],
        );
        builder.set_file_contents(
            "SOSONXT.MET".into(),
            vec![b'\n'; soso_abi::UPD_KERNEL_STAGE_META_SIZE],
        );
        println!(
            "ESP: huecos de actualización (SOSOUPD.TXT + SOSOKRN.BIN {} MiB + SOSOKRN.MET)",
            soso_update_core::UPD_KERNEL_SLOT_SIZE / (1024 * 1024)
        );
    }

    let bios = root.join("target/soso-bios.img");
    builder
        .create_bios_image(&bios)
        .expect("fallo creando la imagen BIOS");
    println!("imagen BIOS: {}", bios.display());

    let uefi = root.join("target/soso-uefi.img");
    builder
        .create_uefi_image(&uefi)
        .expect("fallo creando la imagen UEFI");
    println!("imagen UEFI: {}", uefi.display());

    if let Some(shim) = shim {
        install_boot_shim(&uefi, &shim);
    }

    match firmware() {
        Firmware::Uefi => {
            if ovmf_paths().is_none() {
                eprintln!(
                    "xtask: sin OVMF (instala ovmf o define \
                     SOSO_OVMF_CODE/SOSO_OVMF_VARS); usando BIOS, que sólo \
                     arranca si el kernel está por debajo de ~31 MB"
                );
                bios
            } else {
                uefi
            }
        }
        Firmware::Bios => bios,
    }
}

/// Compila `boot-shim/` para x86_64-unknown-uefi y devuelve la ruta del .efi.
/// Best-effort: sin el target instalado avisa y la imagen queda estándar.
pub(crate) fn build_boot_shim(root: &Path) -> Option<PathBuf> {
    build_boot_shim_with(root, &[])
}

fn build_boot_shim_with(root: &Path, features: &[&str]) -> Option<PathBuf> {
    let target_dir = root.join("target/boot-shim");
    let mut cmd = Command::new("cargo");
    as_user::apply_invoking_user(&mut cmd);
    let mut args=vec![
        "build".to_string(),
        "--manifest-path".to_string(),
        root.join("boot-shim/Cargo.toml").to_str().unwrap().to_string(),
        "--release".to_string(),
        "--target".to_string(),
        "x86_64-unknown-uefi".to_string(),
        "--target-dir".to_string(),
        target_dir.to_str().unwrap().to_string(),
    ];
    if !features.is_empty() {
        args.extend(["--features".to_string(), features.join(",")]);
    }
    let status=cmd.args(&args).status();
    if !matches!(&status, Ok(s) if s.success()) {
        eprintln!(
            "xtask: aviso: boot-shim no compiló (¿rustup target add x86_64-unknown-uefi?); \
             imagen UEFI sin shim/BOOTMARK"
        );
        return None;
    }
    let efi = target_dir.join("x86_64-unknown-uefi/release/boot-shim.efi");
    efi.exists().then_some(efi)
}

/// The shim also travels in the rootfs: a machine that converts itself to
/// SosoFS v12 renews its own from there (kernel/src/drivers/espnativa.rs).
pub(crate) const ROOTFS_SHIM: &str = "rootfs/lib/soso/bootx64.efi";
fn stage_boot_shim(root: &Path) {
    let dest = root.join(ROOTFS_SHIM);
    let Some(shim) = build_boot_shim(root) else {
        // Never ship the shim of another build.
        let _ = std::fs::remove_file(&dest);
        return;
    };
    std::fs::create_dir_all(dest.parent().unwrap()).expect("crear rootfs/lib/soso");
    if std::fs::read(&dest).ok() != std::fs::read(&shim).ok() {
        std::fs::copy(&shim, &dest).expect("copiar el shim al rootfs");
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644)).expect("permisos del shim");
}

/// Install the shim by exchanging the two already allocated EFI files.
/// Never return a partially prepared image to the QEMU or release caller.
fn install_boot_shim(uefi_img: &Path, shim: &Path) {
    let data = std::fs::read(shim).expect("leer boot-shim.efi");
    let p1 = gpt_first_partition_lba(uefi_img).expect("GPT missing from UEFI image");
    let dir = [*b"EFI        ", *b"BOOT       "];
    let loader = fat32_write::read_in_dir(uefi_img, p1, &dir, b"BOOTX64 EFI")
        .expect("read original EFI loader");
    assert!(data.starts_with(b"MZ") && loader.starts_with(b"MZ"),
        "invalid PE header in UEFI images");
    assert_eq!(fat32_write::read_in_dir(uefi_img, p1, &dir, b"BOOTSOSOEFI")
        .expect("read allocated shim"), data);
    fat32_write::swap_offline_file_allocations(uefi_img, p1, &dir,
        b"BOOTX64 EFI", b"BOOTSOSOEFI").expect("install UEFI shim");
    assert_eq!(fat32_write::read_in_dir(uefi_img, p1, &dir, b"BOOTX64 EFI")
        .expect("verify installed shim"), data);
    assert_eq!(fat32_write::read_in_dir(uefi_img, p1, &dir, b"BOOTSOSOEFI")
        .expect("verify retained loader"), loader);
    println!("shim UEFI OK: bootx64.efi ← boot-shim ({} B; loader real {} B en efi/boot/bootsoso.efi)",
        data.len(), loader.len());
}

/// Primer LBA de la partición 1 leyendo la cabecera GPT de la imagen.
pub(crate) fn gpt_first_partition_lba(img: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(img).ok()?;
    let mut hdr = [0u8; 512];
    f.seek(SeekFrom::Start(512)).ok()?;
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != b"EFI PART" {
        return None;
    }
    let parts_lba = u64::from_le_bytes(hdr[72..80].try_into().ok()?);
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().ok()?) as usize;
    let mut ent = vec![0u8; entry_size.max(128)];
    f.seek(SeekFrom::Start(parts_lba * 512)).ok()?;
    f.read_exact(&mut ent).ok()?;
    if ent[0..16].iter().all(|&b| b == 0) {
        return None;
    }
    Some(u64::from_le_bytes(ent[32..40].try_into().ok()?))
}

/// `"uefi"` o `"bios"` según la imagen, para nombrar copias sin perder el dato.
pub(crate) fn firmware_kind(img: &Path) -> &'static str {
    match img.file_name().and_then(|n| n.to_str()) {
        Some(n) if n.ends_with("uefi.img") => "uefi",
        _ => "bios",
    }
}

/// Añade a `qemu` los drives de firmware (pflash OVMF) si la imagen es UEFI.
/// `ovmf_vars_name`: fichero bajo `target/` para NVRAM (p. ej. varias QEMU a la vez).
pub(crate) fn apply_firmware(qemu: &mut Command, img: &Path) {
    apply_firmware_named(qemu, img, "OVMF_VARS.fd");
}

pub(crate) fn apply_firmware_named(qemu: &mut Command, img: &Path, ovmf_vars_name: &str) {
    // Por sufijo, no por nombre exacto: la suite arranca **copias por shard**
    // (`test-sys-uefi.img`), y comparar con "soso-uefi.img" hacía que una
    // imagen UEFI se lanzara sin OVMF. El síntoma era un guest mudo —cero bytes
    // de serie— que parecía una regresión del arranque.
    let is_uefi = img
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with("uefi.img"));
    if !is_uefi {
        return;
    }
    let Some((code, vars_src)) = ovmf_paths() else {
        return;
    };
    let vars = ovmf_vars_writable_named(&vars_src, ovmf_vars_name);
    let code_arg = format!(
        "if=pflash,format=raw,readonly=on,file={}",
        code.display()
    );
    let vars_arg = format!("if=pflash,format=raw,file={}", vars.display());
    qemu.args(["-drive", &code_arg]);
    qemu.args(["-drive", &vars_arg]);
}

/// Compila el workspace user/ (release) y copia los ELF a rootfs/bin.
pub(crate) fn build_user() -> bool {
    let root = project_root();
    let _as_user = as_user::as_invoking_user_for_build(&root);
    version::write_soso_release(&root);
    let mut cmd = Command::new("cargo");
    as_user::apply_invoking_user(&mut cmd);
    apply_heap_debug_env(&mut cmd);
    // /tmp tiene cuota por usuario (~12 GiB) y cc deja ahí el .s intermedio.
    // Con la cuota llena, ring falla con «Disk quota exceeded» aunque el
    // disco del proyecto tenga sitio.
    let tmp = root.join("target/tmp");
    std::fs::create_dir_all(&tmp).expect("no se pudo crear target/tmp");
    let mut build_args=vec!["build","--release"];
    if std::env::var_os("SOSO_V12_TEST_OTA_GUEST_WRITE").is_some() {
        build_args.extend(["--features","soso-update/v12-test-ota-guest-write"]);
    }
    build_args.push("--target-dir");
    let status = cmd
        .env("TMPDIR", &tmp)
        .current_dir(root.join("user"))
        .args(build_args)
        .arg(root.join("target/user"))
        .status()
        .expect("no se pudo compilar user/");
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
    stage_boot_shim(&root);
    let out = root.join("target/user/x86_64-soso-user/release");
    let bin = root.join("rootfs/bin");
    std::fs::create_dir_all(&bin).expect("no se pudo crear rootfs/bin");
    let mut cambiado = false;
    for prog in [
        "init",
        "sosh",
        "ls",
        "cat",
        "echo",
        "printf",
        "mkdir",
        "rm",
        "hexdump",
        "log",
        "ip",
        "ps",
        "kill",
        "uname",
        "ping",
        "dns",
        "tcpconn",
        "sftp-server",
        "bajar",
        "redmon",
        "halt",
        "reboot",
        "capa",
        "soso-llm",
        "soso-gfx-demo",
        "soso-install",
        "soso-hf",
        "soso-voz",
        "ask-modelo",
        "soso-update",
        "soso-pkg",
        "socker",
        "socker-prueba",
        "soso-resize",
        "soso-ed",
        "soso-forja",
        "cp",
        "mv",
        "grep",
        "diff",
        "find",
        "wc",
        "head",
        "tail",
        "stat",
        "fondo",
        "bateria",
        "hola-std",
        "soso-std-test",
        "soso-git",
        "soso-test-sosofs",
        "soso-rustc",
        "wild-soso",
        "soso-improve",
        "soso-agent-probe",
        "notifybug",
        "soso-tls",
        "tls",
        "ssh",
    ] {
        let src = out.join(prog);
        let dst = bin.join(prog);
        let nuevo = std::fs::read(&src).ok().map(|elf| pkg_pack::firmado_si_publicado(&root, prog, elf));
        if nuevo.is_none() || nuevo != std::fs::read(&dst).ok() {
            std::fs::copy(&src, &dst).expect("no se pudo copiar el binario");
            std::fs::write(&dst, nuevo.unwrap_or_default()).expect("no se pudo copiar el binario");
            cambiado = true;
        }
    }
    cambiado |= sal::install(&root);
    write_paquete_prueba(&root);
    // El catálogo del build va a una capa en target/, no al repositorio:
    // se regenera entera y `mkfs-soso` la superpone a /share/paquetes.
    let catalogo = pkg_pack::capa_catalogo(&root);
    let _ = std::fs::remove_dir_all(&catalogo);
    let _ = std::fs::create_dir_all(&catalogo);
    if let Err(e) = pkg_pack::materializar_opencode_sal_en_rootfs(&root, &catalogo) {
        eprintln!("aviso: opencode-sal no empaquetado: {e}");
    }
    if let Err(e) = pkg_pack::fixture_opencode_sal(&root, &catalogo, &capa_paquetes_prueba(&root)) {
        eprintln!("xtask: aviso: fixture opencode-sal: {e}");
    }
    if let Err(e) = pkg_pack::materializar_soso_web_en_rootfs(&root, &catalogo) {
        eprintln!("xtask: aviso: paquete soso-web: {e}");
    }
    if let Err(e) = pkg_pack::materializar_paquetes_sistema(&root, &catalogo) {
        eprintln!("xtask: aviso: paquetes del sistema no empaquetados: {e}");
    }
    cambiado
}

/// Capa con los fixtures de paquetes, montada en `/share/paquetes-prueba`
/// de la imagen (`mkfs-soso --capa`). Vive en `target/` para que las
/// pruebas no escriban en directorios del repositorio.
pub(crate) fn capa_paquetes_prueba(root: &Path) -> PathBuf {
    root.join("target/capas/paquetes-prueba")
}

/// Fixture `/share/paquetes-prueba/{v1,v2,origen-a,origen-b}` para
/// `cargo xtask test` (soso-pkg), regenerado entero en cada build.
fn write_paquete_prueba(root: &Path) {
    // Ubicación antigua, dentro del repositorio: ya no se genera ahí y
    // chocaría con la capa al montar la imagen.
    let vieja = root.join("rootfs/share/paquetes-prueba");
    if vieja.exists() {
        eprintln!("xtask: retiro {} (los fixtures van ahora en target/capas)", vieja.display());
        let _ = std::fs::remove_dir_all(&vieja);
    }
    let base = capa_paquetes_prueba(root);
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::create_dir_all(&base);
    use soso_update_core::hex_sha256;
    let elf = root.join("target/user/x86_64-soso-user/release/pkg-demo");
    let Ok(data) = std::fs::read(&elf) else {
        eprintln!("xtask: aviso: no hay pkg-demo; omito paquetes-prueba");
        return;
    };
    let hash = hex_sha256(&data);
    for (ver, dir) in [("1.0.0", "v1"), ("1.1.0", "v2")] {
        let dst = base.join(dir);
        let _ = std::fs::create_dir_all(dst.join("bin"));
        let man = format!(
            "SOSOPKG v1\nnombre=demo\nversion={ver}\nf {hash} {} bin/pkg-demo\n",
            data.len()
        );
        let _ = std::fs::write(dst.join("paquete.txt"), man);
        let _ = std::fs::write(dst.join("paquete.pack"), &data);
        let _ = std::fs::write(dst.join("bin/pkg-demo"), &data);
    }
    // Dos repositorios para `soso-pkg … --origen A --origen B`: `demo` 2.0.0
    // está en B y depende de `demo-base`, que sólo está en A. Así se prueba que
    // las dependencias se resuelven entre orígenes, como `sal` (repositorio de
    // Sal) con `soso-pkg` (repositorio de soso).
    let publicar = |origen: &str, nombre: &str, ver: &str, bin: &str, dep: Option<&str>| {
        let Ok((_, pack, mut man)) = soso_pkg_core::empaquetar::empaquetar(
            nombre,
            ver,
            None,
            vec![(format!("bin/{bin}"), data.clone())],
        ) else {
            return;
        };
        if let Some(dep) = dep {
            man.dependencias.push(soso_pkg_core::Dependency {
                nombre: dep.into(),
                version: ">=1.0.0".into(),
            });
        }
        let dst = base.join(origen).join(nombre).join(ver);
        let _ = std::fs::create_dir_all(&dst);
        let _ = std::fs::write(dst.join("paquete.txt"), man.format());
        let _ = std::fs::write(dst.join("paquete.pack"), &pack);
    };
    publicar("origen-a", "demo-base", "1.0.0", "pkg-base", None);
    publicar("origen-b", "demo", "2.0.0", "pkg-demo", Some("demo-base"));
    for origen in ["origen-a", "origen-b"] {
        if let Err(e) = pkg_pack::generar_indice_en(&base.join(origen), |_| true) {
            eprintln!("xtask: aviso: índice de {origen}: {e}");
        }
    }
}

/// mtime más reciente de un árbol de directorios.
fn newest_mtime(dir: &Path) -> std::time::SystemTime {
    let mut newest = std::time::SystemTime::UNIX_EPOCH;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let t = if e.path().is_dir() {
                newest_mtime(&e.path())
            } else {
                e.metadata().and_then(|m| m.modified()).unwrap_or(newest)
            };
            newest = newest.max(t);
        }
    }
    newest
}

/// Tamaño total en bytes de un árbol (para dimensionar sosofs).
fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                total += dir_size_bytes(&p);
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

/// MiB mínimo para empaquetar sosofs (contenido + margen CoW + suelo firmware).
pub(crate) fn rootfs_pack_mib(root: &Path) -> u64 {
    let content_mib = rootfs_content_mib(root);
    let fw_min = rootfs_firmware_min_mib(root);
    content_mib.max(fw_min)
}

/// MiB de espacio de trabajo en QEMU (`SOSO_ROOTFS_SIZE`, sparse tras mkfs).
pub(crate) fn rootfs_workspace_mib() -> u64 {
    rootfs_workspace_mib_inner()
}

fn rootfs_workspace_mib_inner() -> u64 {
    let raw = std::env::var("SOSO_ROOTFS_SIZE").unwrap_or_else(|_| "32G".into());
    let bytes = live_models::parse_capacity_env(&raw).unwrap_or_else(|e| {
        eprintln!("mkfs: SOSO_ROOTFS_SIZE inválido ({e}); uso 32G");
        32 * 1024 * 1024 * 1024
    });
    ((bytes + 1024 * 1024 - 1) / (1024 * 1024)).max(64)
}

/// Modo de tamaño al generar `soso-data.img`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootfsImgMode {
    /// Solo el tamaño empaquetado (USB live / flash incremental).
    PackOnly,
    /// Empaquetado + `ftruncate` sparse a `SOSO_ROOTFS_SIZE` (QEMU).
    Workspace,
}

fn rootfs_content_mib(root: &Path) -> u64 {
    let content = dir_size_bytes(&root.join("rootfs"));
    // Metadatos sosofs + margen CoW: ~25 % + 16 MiB.
    let need_bytes = content.saturating_mul(5) / 4 + 16 * 1024 * 1024;
    let need_mib = (need_bytes + 1024 * 1024 - 1) / (1024 * 1024);
    ((need_mib + 63) / 64) * 64
}

fn rootfs_firmware_min_mib(root: &Path) -> u64 {
    let fw_gb205 = root.join("rootfs/lib/firmware/nvidia/gb205/gsp/bootloader-570.144.bin");
    let fw_ga102 = root.join("rootfs/lib/firmware/nvidia/ga102/gsp/bootloader-570.144.bin");
    let fw_ga107 = root.join("rootfs/lib/firmware/nvidia/ga107/gsp/bootloader-570.144.bin");
    let ampere = fw_ga102.exists() || fw_ga107.exists();
    let blackwell = fw_gb205.exists();
    match (ampere, blackwell) {
        (true, true) => 256,
        (true, false) | (false, true) => 128,
        (false, false) => 64,
    }
}

/// Disco de datos persistente (virtio-blk 0) con sosofs desde rootfs/.
/// Q04 para el paso guest «órdenes y códigos de salida».
///
/// `rootfs/var/` no está en el repositorio: sin esto la imagen del CI no tiene
/// `esperado.json` y `verificar protocolo` falla con errno -2.
fn sembrar_fixtures_cli(root: &Path) {
    let origen = root.join("tests/self-improvement/cases/reservado/Q04");
    let destino = root.join("rootfs/var/self-improvement/fixtures-cli/reservado/Q04");
    std::fs::create_dir_all(&destino).unwrap_or_else(|e| {
        eprintln!("fixtures-cli: no pude crear {}: {e}", destino.display());
        exit(1);
    });
    for nombre in ["esperado.json", "correcta.json", "incorrecta.json"] {
        let desde = origen.join(nombre);
        let hacia = destino.join(nombre);
        std::fs::copy(&desde, &hacia).unwrap_or_else(|e| {
            eprintln!(
                "fixtures-cli: no pude copiar {} → {}: {e}",
                desde.display(),
                hacia.display()
            );
            exit(1);
        });
    }
}

pub(crate) fn mkfs_rootfs(force: bool) -> PathBuf {
    mkfs_rootfs_with_profile(force, &drivers::profile_from_env_or_args(), RootfsImgMode::Workspace)
}

/// Deja `rootfs/` como va a la imagen: firmware del perfil y fixtures.
pub(crate) fn preparar_arbol_rootfs(root: &Path, profile: &drivers::DriverProfile) {
    if profile.kernel_features.iter().any(|f| f == "drv-gpu-nvidia" || f == "drv-all") {
        pack_nvidia_firmware(root);
    }
    if profile.lxdde_ports.iter().any(|p| p == "ath11k") {
        pack_ath11k_firmware(root);
    }
    drivers::filter_rootfs_firmware(&root.join("rootfs"), profile);
    sembrar_fixtures_cli(root);
}

/// Raíz SosoFS v12 de un live, para una partición de `bytes`.
///
/// Un volumen v12 no crece al montarse, así que nace con el tamaño de su
/// partición. El fichero se corta en el último bloque ocupado: lo de detrás
/// está libre y grabarlo sólo sería tiempo.
pub(crate) fn mkfs_live_root_v12(profile: &drivers::DriverProfile, bytes: u64) -> PathBuf {
    let root = project_root();
    let _as_user = as_user::as_invoking_user_for_build(&root);
    preparar_arbol_rootfs(&root, profile);
    let capa = capa_paquetes_prueba(&root);
    let catalogo = pkg_pack::capa_catalogo(&root);
    let path = root.join("target/soso-live-root.img");
    // `mkfs-soso --v12` no pisa nada que exista.
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            eprintln!("mkfs: no pude sustituir {}: {e}", path.display());
            exit(1);
        }
        _ => {}
    }
    let mut cmd = Command::new("cargo");
    as_user::apply_invoking_user(&mut cmd);
    let status = cmd
        .current_dir(&root)
        .args(["run", "-q", "--release", "-p", "mkfs-soso", "--", "--v12"])
        .args(catalogo.is_dir().then(|| format!("--capa=share/paquetes={}", catalogo.display())))
        .args(capa.is_dir().then(|| format!("--capa=share/paquetes-prueba={}", capa.display())))
        .arg(root.join("rootfs"))
        .arg(&path)
        .arg((bytes / (1024 * 1024)).to_string())
        .arg(client_pubkey())
        .status()
        .expect("no se pudo ejecutar mkfs-soso");
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
    let cortar = || -> Result<(), String> {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&path).map_err(|e| e.to_string())?;
        let usados = sosofs::uso::bloques_en_uso(|b, buf| {
            f.read_exact_at(buf, b * block_dev::BLOCK_SIZE as u64).is_ok()
        })
        .ok_or("superbloques ilegibles")?;
        f.set_len(usados * block_dev::BLOCK_SIZE as u64).map_err(|e| e.to_string())
    };
    if let Err(e) = cortar() {
        eprintln!("mkfs: {}: {e}", path.display());
        exit(1);
    }
    path
}

pub(crate) fn mkfs_rootfs_with_profile(
    force: bool,
    profile: &drivers::DriverProfile,
    mode: RootfsImgMode,
) -> PathBuf {
    let root = project_root();
    let _as_user = as_user::as_invoking_user_for_build(&root);
    preparar_arbol_rootfs(&root, profile);
    let path = root.join("target/soso-data.img");
    let capa = capa_paquetes_prueba(&root);
    let catalogo = pkg_pack::capa_catalogo(&root);
    let vieja = path
        .metadata()
        .and_then(|m| m.modified())
        .map(|img| {
            newest_mtime(&root.join("rootfs"))
                .max(newest_mtime(&capa))
                .max(newest_mtime(&catalogo))
                > img
        })
        .unwrap_or(true);
    if path.exists() && !force && !vieja {
        return path;
    }
    let pubkey = client_pubkey();
    let pack_mib = rootfs_pack_mib(&root);
    let workspace_mib = rootfs_workspace_mib();
    eprintln!(
        "mkfs: empaquetado {} MiB (contenido ~{} MiB, suelo firmware {} MiB)",
        pack_mib,
        rootfs_content_mib(&root),
        rootfs_firmware_min_mib(&root)
    );
    if mode == RootfsImgMode::Workspace && workspace_mib > pack_mib {
        eprintln!("mkfs: espacio QEMU {} MiB (sparse tras formatear)", workspace_mib);
    }
    let mut cmd = Command::new("cargo");
    as_user::apply_invoking_user(&mut cmd);
    let status = cmd
        .current_dir(&root)
        .args(["run", "-q", "-p", "mkfs-soso", "--"])
        .args(catalogo.is_dir().then(|| format!("--capa=share/paquetes={}", catalogo.display())))
        .args(capa.is_dir().then(|| format!("--capa=share/paquetes-prueba={}", capa.display())))
        .arg(root.join("rootfs"))
        .arg(&path)
        .arg(pack_mib.to_string())
        .arg(&pubkey)
        .status()
        .expect("no se pudo ejecutar mkfs-soso");
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
    if mode == RootfsImgMode::Workspace && workspace_mib > pack_mib {
        let bytes = workspace_mib * 1024 * 1024;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_len(bytes))
            .unwrap_or_else(|e| {
                eprintln!("mkfs: no pude ampliar {} a {workspace_mib} MiB: {e}", path.display());
                exit(1);
            });
    }
    path
}

/// Disco de modelos (virtio-blk 1) con sosomfs. Por defecto empaqueta el
/// modelo sintético tiny; `SOSO_MODELS_DIR=<dir>` usa un modelo propio
/// (p. ej. el resultado de `cargo xtask convert-gguf`).
pub(crate) fn mkfs_models(force: bool) -> PathBuf {
    let root = project_root();
    let path = root.join("target/soso-models.img");
    let custom = std::env::var_os("SOSO_MODELS_DIR").map(PathBuf::from);
    let model_src = custom
        .clone()
        .unwrap_or_else(|| root.join("target/tiny-model"));
    if custom.is_some() {
        if !model_src.join("manifest.som").exists() {
            eprintln!(
                "xtask: SOSO_MODELS_DIR={} no contiene manifest.som",
                model_src.display()
            );
            exit(1);
        }
    } else {
        // regenerar siempre: un tiny-model viejo puede tener un formato
        // .som anterior y es barato de reconstruir
        let status = Command::new("cargo")
            .current_dir(&root)
            .args(["run", "-q", "--release", "-p", "mkmodel-soso", "--"])
            .arg(&model_src)
            .status()
            .expect("mkmodel-soso");
        if !status.success() {
            exit(status.code().unwrap_or(1));
        }
        // tiny-huge: attn_q ≥2 MiB → sosomfs ALIGN_HUGE_2M; smoke del camino
        // huge en handle_mmap_fault vía ask (el tiny normal no lo ejercita).
        let huge_src = root.join("target/tiny-huge-model");
        let status = Command::new("cargo")
            .current_dir(&root)
            .args(["run", "-q", "--release", "-p", "mkmodel-soso", "--"])
            .args([
                "--name",
                "tiny-huge",
                "--layers",
                "1",
                "--hidden",
                "768",
                "--ffn",
                "512",
                "--vocab",
                "512",
                huge_src.to_str().unwrap(),
            ])
            .status()
            .expect("mkmodel-soso tiny-huge");
        if !status.success() {
            exit(status.code().unwrap_or(1));
        }
        // tiny-moe en la misma imagen de modelos (Mixtral-style MoE para E2E).
        let moe_src = root.join("target/tiny-moe-model");
        let status = Command::new("cargo")
            .current_dir(&root)
            .args(["run", "-q", "--release", "-p", "mkmodel-soso", "--"])
            .args(["--moe", moe_src.to_str().unwrap()])
            .status()
            .expect("mkmodel-soso tiny-moe");
        if !status.success() {
            exit(status.code().unwrap_or(1));
        }
        // tiny-mla: smoke MLA + KV latente en el disco de modelos por defecto.
        let mla_src = root.join("target/tiny-mla-model");
        let status = Command::new("cargo")
            .current_dir(&root)
            .args(["run", "-q", "--release", "-p", "mkmodel-soso", "--"])
            .args([
                "--attn",
                "mla",
                "--name",
                "tiny-mla",
                "--layers",
                "1",
                mla_src.to_str().unwrap(),
            ])
            .status()
            .expect("mkmodel-soso tiny-mla");
        if !status.success() {
            exit(status.code().unwrap_or(1));
        }
        // tiny-q4k: el ÚNICO modelo cuantizado de la imagen, y sin él todo el
        // camino de pesos Q4_K en el dispositivo —subida en crudo y comando
        // `MATVQ`— quedaría sin ejercitar en la suite. Q4_K exige hidden y ffn
        // múltiplos de 256 (una fila = número entero de superbloques).
        let q4k_src = root.join("target/tiny-q4k-model");
        let status = Command::new("cargo")
            .current_dir(&root)
            .args(["run", "-q", "--release", "-p", "mkmodel-soso", "--"])
            .args([
                "--quant",
                "q4_k",
                "--name",
                "tiny-q4k",
                "--layers",
                "2",
                "--hidden",
                "256",
                "--ffn",
                "512",
                q4k_src.to_str().unwrap(),
            ])
            .status()
            .expect("mkmodel-soso tiny-q4k");
        if !status.success() {
            exit(status.code().unwrap_or(1));
        }
        // tiny-latent-moe: MoE con FFN latente en la imagen por defecto.
        let latent_moe_src = root.join("target/tiny-latent-moe-model");
        let status = Command::new("cargo")
            .current_dir(&root)
            .args(["run", "-q", "--release", "-p", "mkmodel-soso", "--"])
            .args([
                "--moe",
                "--ffn-kind",
                "latent-moe",
                "--name",
                "tiny-latent-moe",
                "--layers",
                "1",
                latent_moe_src.to_str().unwrap(),
            ])
            .status()
            .expect("mkmodel-soso tiny-latent-moe");
        if !status.success() {
            exit(status.code().unwrap_or(1));
        }
        let asr_src = fetch_whisper::asr_model_dir(&root);
        if !asr_src.join("manifest.som").exists() {
            let status = Command::new("cargo")
                .current_dir(&root)
                .args(["run", "-q", "--release", "-p", "mkmodel-soso", "--"])
                .args(["--asr", root.join("target/tiny-asr-model").to_str().unwrap()])
                .status()
                .expect("mkmodel-soso tiny-asr");
            if !status.success() {
                exit(status.code().unwrap_or(1));
            }
        }
    }
    let vieja = path
        .metadata()
        .and_then(|m| m.modified())
        .map(|img| newest_mtime(&model_src) > img)
        .unwrap_or(true);
    // con modelo propio se reconstruye siempre: la imagen puede venir de otro dir
    if path.exists() && !force && !vieja && custom.is_none() {
        return path;
    }
    let size = std::env::var("SOSO_MODELS_SIZE").unwrap_or_else(|_| "8G".into());
    let mut mkfs_args = vec![
        "run".to_string(),
        "-q".to_string(),
        "--release".to_string(),
        "-p".to_string(),
        "mkfs-sosomfs".to_string(),
        "--".to_string(),
        model_src.to_string_lossy().into_owned(),
    ];
    if custom.is_none() {
        mkfs_args.push(root.join("target/tiny-huge-model").to_string_lossy().into_owned());
        mkfs_args.push(root.join("target/tiny-moe-model").to_string_lossy().into_owned());
        mkfs_args.push(root.join("target/tiny-mla-model").to_string_lossy().into_owned());
        mkfs_args.push(
            root.join("target/tiny-latent-moe-model")
                .to_string_lossy()
                .into_owned(),
        );
        mkfs_args.push(root.join("target/tiny-q4k-model").to_string_lossy().into_owned());
        let asr_dir = fetch_whisper::asr_model_dir(&root);
        mkfs_args.push(asr_dir.to_string_lossy().into_owned());
    }
    mkfs_args.push(path.to_string_lossy().into_owned());
    mkfs_args.push("--size".into());
    mkfs_args.push(size);
    let status = Command::new("cargo")
        .current_dir(&root)
        .args(&mkfs_args)
        .status()
        .expect("mkfs-sosomfs");
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
    path
}

/// Disco de modelos para el live USB.
///
/// `primary` va delante de `tiny` en sosomfs (el demo usa el primero de `/models`).
/// `SOSO_MODELS_SIZE` puede forzar el tamaño de imagen; si no, se calcula del árbol.
pub(crate) fn mkfs_models_live_for_dirs(
    force: bool,
    primary: &Path,
    tiny: Option<&Path>,
) -> PathBuf {
    let root = project_root();
    let path = root.join("target/soso-models-live.img");

    if !primary.join("manifest.som").exists() {
        eprintln!(
            "xtask: {} no contiene manifest.som",
            primary.display()
        );
        exit(1);
    }
    if let Some(t) = tiny {
        if !t.join("manifest.som").exists() {
            eprintln!("xtask: {} no contiene manifest.som", t.display());
            exit(1);
        }
    }

    let size = std::env::var("SOSO_MODELS_SIZE").unwrap_or_else(|_| {
        if let Some(t) = tiny {
            live_models::suggest_models_image_size(primary, t)
        } else {
            live_models::suggest_models_image_size(primary, primary)
        }
    });

    let vieja = path.metadata().and_then(|m| m.modified()).map(|img| {
        newest_mtime(primary) > img || tiny.map(|t| newest_mtime(t) > img).unwrap_or(false)
    }).unwrap_or(true);
    if path.exists() && !force && !vieja {
        return path;
    }

    let label = match tiny {
        Some(t) => format!(
            "{} + {} ({})",
            primary.file_name().unwrap().to_string_lossy(),
            t.file_name().unwrap().to_string_lossy(),
            size
        ),
        None => format!("{} ({})", primary.display(), size),
    };
    println!("package-usb-live: modelos {label}");

    let mut cmd = Command::new("cargo");
    cmd.current_dir(&root)
        .args(["run", "-q", "--release", "-p", "mkfs-sosomfs", "--"])
        .arg(primary);
    if let Some(t) = tiny {
        cmd.arg(t);
    }
    if let Some(asr) = std::env::var_os("SOSO_ASR_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let w = root.join("target/whisper-tiny-model");
            w.join("manifest.som").exists().then_some(w)
        })
    {
        if asr.join("manifest.som").exists() {
            cmd.arg(&asr);
            println!("package-usb-live: SOSO_ASR_DIR={}", asr.display());
        }
    }
    cmd.arg(&path).arg("--size").arg(&size);
    let status = cmd.status().expect("mkfs-sosomfs live");
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
    path
}

/// Regenera ambos discos (rootfs + modelos).
fn mkfs(force: bool) -> (PathBuf, PathBuf) {
    (mkfs_rootfs(force), mkfs_models(force))
}

/// Clave pública ed25519 a autorizar en el FS. Usa ~/.ssh/id_ed25519.pub
/// si existe; si no, genera un par de test dedicado en target/ con
/// ssh-keygen (para que `cargo xtask test` pueda conectar).
fn client_pubkey() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let user = PathBuf::from(&home).join(".ssh/id_ed25519.pub");
        if user.exists() {
            return user;
        }
    }
    let key = project_root().join("target/soso_test_key");
    let pubk = project_root().join("target/soso_test_key.pub");
    if !pubk.exists() {
        let _ = std::fs::remove_file(&key);
        let status = Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-N", "", "-C", "soso-test", "-f"])
            .arg(&key)
            .status()
            .expect("no se pudo ejecutar ssh-keygen para la clave de test");
        if !status.success() {
            exit(status.code().unwrap_or(1));
        }
        println!("xtask: clave de test generada en {}", key.display());
    }
    pubk
}

/// Memoria y nº de CPUs de QEMU, configurables por entorno:
/// `SOSO_QEMU_MEM=64G SOSO_QEMU_SMP=8 cargo xtask run`.
pub(crate) fn qemu_mem() -> String {
    std::env::var("SOSO_QEMU_MEM").unwrap_or_else(|_| "2G".into())
}

pub(crate) fn qemu_smp() -> String {
    std::env::var("SOSO_QEMU_SMP").unwrap_or_else(|_| "1".into())
}

/// Modelo explícito; max sigue siendo el valor de las suites existentes.
fn qemu_cpu_model(value: Option<&str>) -> &str {
    match value {
        None => "max",
        Some(value) => {
            assert!(!value.trim().is_empty(), "SOSO_QEMU_CPU vacío");
            value.trim()
        }
    }
}

pub(crate) fn qemu_cpu() -> String {
    let value = std::env::var("SOSO_QEMU_CPU").ok();
    qemu_cpu_model(value.as_deref()).to_owned()
}

#[cfg(test)]
mod qemu_cpu_tests {
    use super::qemu_cpu_model;

    #[test]
    fn default_preserves_existing_suites() {
        assert_eq!(qemu_cpu_model(None), "max");
    }

    #[test]
    fn old_cpu_models_do_not_gain_unsupported_features() {
        for model in ["Nehalem", "SandyBridge", "Haswell", "max"] {
            assert_eq!(qemu_cpu_model(Some(model)), model);
        }
        assert_eq!(qemu_cpu_model(Some(" Nehalem ")), "Nehalem");
        assert_eq!(qemu_cpu_model(Some("Haswell,-avx2")), "Haswell,-avx2");
    }

    #[test]
    #[should_panic(expected = "SOSO_QEMU_CPU vacío")]
    fn empty_model_is_rejected() {
        qemu_cpu_model(Some(" "));
    }
}

/// Backend gráfico de QEMU (`-display`). Default `none` (CI y consola serie).
/// Escritorio / `soso-wm`: `SOSO_QEMU_DISPLAY=gtk` o `sdl` (requiere `qemu-system-gui`
/// y sesión gráfica con `DISPLAY` o `WAYLAND_DISPLAY`).
pub(crate) fn qemu_display() -> String {
    std::env::var("SOSO_QEMU_DISPLAY").unwrap_or_else(|_| "none".into())
}

/// `/dev/kvm` legible por el usuario actual.
pub(crate) fn kvm_usable() -> bool {
    let kvm = Path::new("/dev/kvm");
    kvm.exists()
        && std::fs::OpenOptions::new()
            .read(true)
            .open(kvm)
            .is_ok()
}

/// Acelerador QEMU: auto (`kvm` si hay `/dev/kvm`, si no TCG), o
/// `SOSO_QEMU_ACCEL=kvm|tcg`.
pub(crate) fn qemu_accel_mode() -> &'static str {
    match std::env::var("SOSO_QEMU_ACCEL").as_deref() {
        Ok("tcg") => "tcg",
        Ok("kvm") => {
            if kvm_usable() {
                "kvm"
            } else {
                eprintln!("xtask: SOSO_QEMU_ACCEL=kvm pero /dev/kvm no usable; TCG");
                "tcg"
            }
        }
        Ok(other) => {
            eprintln!("xtask: SOSO_QEMU_ACCEL={other} desconocido; auto");
            if kvm_usable() {
                "kvm"
            } else {
                "tcg"
            }
        }
        Err(_) => {
            if kvm_usable() {
                "kvm"
            } else {
                "tcg"
            }
        }
    }
}

pub(crate) fn apply_qemu_accel(qemu: &mut Command) {
    if qemu_accel_mode() == "kvm" {
        qemu.args(["-accel", "kvm"]);
    }
}

/// Default de `SOSO_TEST_JOBS`: 4 con KVM, 2 en TCG.
pub(crate) fn test_jobs_default() -> usize {
    if qemu_accel_mode() == "kvm" {
        4
    } else {
        2
    }
}

/// Perfil de dispositivos/QEMU para una instancia concreta (evita mutar el entorno).
#[derive(Clone, Debug)]
pub(crate) struct QemuGuestConfig {
    pub live: bool,
    pub live_usb: bool,
    pub xhci_model: String,
    pub usb_kbd: bool,
    pub usb_tablet: bool,
    pub usb_hub: bool,
    pub trace_usb: bool,
    pub nvme: bool,
    pub nvme_root: bool,
    /// Disco GPT live; `None` → `target/usb-live/soso-live.img`.
    pub live_path: Option<std::path::PathBuf>,
}

impl Default for QemuGuestConfig {
    fn default() -> Self {
        Self {
            live: false,
            live_usb: false,
            xhci_model: String::from("qemu"),
            usb_kbd: false,
            usb_tablet: false,
            usb_hub: false,
            trace_usb: false,
            nvme: false,
            nvme_root: false,
            live_path: None,
        }
    }
}

impl QemuGuestConfig {
    pub fn from_env() -> Self {
        Self {
            live: qemu_live(),
            live_usb: qemu_live_usb(),
            xhci_model: qemu_xhci_model(),
            usb_kbd: qemu_usb_kbd(),
            usb_tablet: qemu_usb_tablet(),
            usb_hub: qemu_usb_hub(),
            trace_usb: qemu_trace_usb(),
            nvme: qemu_nvme(),
            nvme_root: qemu_nvme_root(),
            live_path: None,
        }
    }
}

/// `SOSO_QEMU_NVME=1`: añade un NVMe con la imagen de modelos (además de virtio).
/// `SOSO_QEMU_NVME_IMG=<ruta>`: imagen raw para ese NVMe (p. ej. disco fake Linux).
pub(crate) fn qemu_nvme() -> bool {
    matches!(
        std::env::var("SOSO_QEMU_NVME").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// `SOSO_QEMU_NVME_ROOT=1`: rootfs en NVMe ctrl 0; omite virtio-blk0; models en NVMe ctrl 1.
pub(crate) fn qemu_nvme_root() -> bool {
    matches!(
        std::env::var("SOSO_QEMU_NVME_ROOT").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// `SOSO_QEMU_LIVE=1`: un solo disco con `soso-live.img` (GPT part2/3).
/// `SOSO_QEMU_LIVE_USB=1`: mismo disco vía xHCI + usb-storage (prueba BOT).
/// `SOSO_QEMU_XHCI=qemu|nec`: modelo del controlador (default `qemu`).
/// `SOSO_QEMU_USB_KBD=1`: añade `usb-kbd` al bus xHCI (HID boot).
/// `SOSO_QEMU_USB_TABLET=1`: añade `usb-tablet` (HID absoluto, prueba touchpad).
/// `SOSO_QEMU_USB_HOST=VID:PID`: passthrough de dispositivo USB real (requiere acceso a `/dev/bus/usb`).
/// `SOSO_QEMU_TRACE_USB=1`: trazas `usb_xhci_*` en `target/qemu-usb-trace.log`.
pub(crate) fn qemu_live() -> bool {
    matches!(
        std::env::var("SOSO_QEMU_LIVE").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    ) || qemu_live_usb()
}

pub(crate) fn qemu_live_usb() -> bool {
    matches!(
        std::env::var("SOSO_QEMU_LIVE_USB").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// `SOSO_QEMU_XHCI=qemu|nec` — default `qemu`.
pub(crate) fn qemu_xhci_model() -> String {
    std::env::var("SOSO_QEMU_XHCI").unwrap_or_else(|_| "qemu".into())
}

/// `SOSO_QEMU_USB_KBD=1`: teclado HID emulado en el bus xHCI.
pub(crate) fn qemu_usb_kbd() -> bool {
    env_flag("SOSO_QEMU_USB_KBD")
}

pub(crate) fn qemu_usb_tablet() -> bool {
    env_flag("SOSO_QEMU_USB_TABLET")
}

/// `SOSO_QEMU_USB_HUB=1`: storage/kbd detrás de `usb-hub` en xHCI.
pub(crate) fn qemu_usb_hub() -> bool {
    env_flag("SOSO_QEMU_USB_HUB")
}

/// `SOSO_QEMU_USB_HOST=VID:PID` — passthrough USB (hex, con o sin `0x`).
pub(crate) fn qemu_usb_host() -> Option<(u16, u16)> {
    let spec = std::env::var("SOSO_QEMU_USB_HOST").ok()?;
    let (vid_s, pid_s) = spec.split_once(':')?;
    let parse = |s: &str| u16::from_str_radix(s.trim().trim_start_matches("0x").trim_start_matches("0X"), 16).ok();
    Some((parse(vid_s)?, parse(pid_s)?))
}

/// `SOSO_QEMU_TRACE_USB=1`: volcado de trazas xHCI de QEMU.
pub(crate) fn qemu_trace_usb() -> bool {
    env_flag("SOSO_QEMU_TRACE_USB")
}

/// `SOSO_QEMU_NIC=e1000e|lx-e1000e` sustituye virtio-net; default virtio.
pub(crate) fn qemu_nic() -> String {
    std::env::var("SOSO_QEMU_NIC").unwrap_or_else(|_| "virtio".into())
}

pub(crate) fn lxdde_enabled() -> bool {
    matches!(
        std::env::var("SOSO_LXDDE").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    ) || matches!(
        qemu_nic().to_ascii_lowercase().as_str(),
        "lx-e1000e" | "lx_e1000e"
    ) || matches!(
        std::env::var("SOSO_LXDDE_MODE").as_deref(),
        Ok(m) if m.contains("nouveau") || m.contains("iwlwifi")
    ) || std::env::var("SOSO_QEMU_GPU").is_ok()
        || std::env::var("SOSO_QEMU_NIC")
            .map(|v| v.starts_with("vfio:"))
            .unwrap_or(false)
}

pub(crate) fn lxdde_mode_env() -> Option<String> {
    if let Ok(m) = std::env::var("SOSO_LXDDE_MODE") {
        return Some(m);
    }
    if std::env::var("SOSO_QEMU_GPU").is_ok() {
        return Some("nouveau".into());
    }
    match qemu_nic().to_ascii_lowercase().as_str() {
        "lx-e1000e" | "lx_e1000e" => Some("e1000e".into()),
        _ => None,
    }
}

/// Repuebla el firmware de ath11k si el perfil lo va a necesitar.
///
/// Simétrico a `pack_nvidia_firmware`: los perfiles que no usan WiFi Qualcomm
/// **borran** `rootfs/lib/firmware/ath11k` del árbol de trabajo al filtrar, así
/// que sin esto un build con otro perfil dejaría al de la Steam Deck sin
/// firmware hasta volver a ejecutar el script a mano.
fn pack_ath11k_firmware(root: &Path) {
    let script = root.join("scripts/l6-pack-ath11k-fw.sh");
    if !script.exists() {
        return;
    }
    if root
        .join("rootfs/lib/firmware/ath11k/WCN6855/hw2.1/amss.bin")
        .exists()
    {
        return;
    }
    let status = Command::new("bash").arg(&script).current_dir(root).status();
    match status {
        Ok(s) if s.success() => {}
        _ => println!(
            "xtask: aviso — ejecutar ./scripts/l6-pack-ath11k-fw.sh para el WiFi de la Steam Deck"
        ),
    }
}

fn pack_nvidia_firmware(root: &Path) {
    let script = root.join("scripts/l6-pack-firmware.sh");
    if !script.exists() {
        return;
    }
    let fw_gb205 = root.join("rootfs/lib/firmware/nvidia/gb205/gsp/bootloader-570.144.bin");
    let fw_ga107 = root.join("rootfs/lib/firmware/nvidia/ga107/gsp/bootloader-570.144.bin");
    if fw_gb205.exists() || fw_ga107.exists() {
        return;
    }
    let status = Command::new("bash")
        .arg(&script)
        .current_dir(root)
        .status();
    match status {
        Ok(s) if s.success() => {}
        _ => println!(
            "xtask: aviso — ejecutar ./scripts/l6-pack-firmware.sh para GSP (gb205/ga107)"
        ),
    }
}

/// Copia una imagen de disco preservando agujeros sparse.
///
/// `std::fs::copy` lee los ceros y los escribe, así que un `soso-data.img` de
/// 32 GiB hueco (~300 MiB reales) pasa a ocupar 32 GiB en el destino. `cp
/// --sparse=always` deja los agujeros; `--reflink=auto` comparte bloques si el
/// FS lo permite (btrfs/xfs) y si no cae al copiado sparse.
pub(crate) fn copy_sparse(src: &Path, dst: &Path) {
    let status = Command::new("cp")
        .args(["--sparse=always", "--reflink=auto", "--force", "--"])
        .arg(src)
        .arg(dst)
        .status()
        .unwrap_or_else(|e| {
            panic!("cp {} → {}: {e}", src.display(), dst.display())
        });
    if !status.success() {
        panic!(
            "cp --sparse=always {} → {} falló ({status})",
            src.display(),
            dst.display()
        );
    }
}

fn nvme_copy(src: &Path, dst_name: &str) -> PathBuf {
    let dst = project_root().join("target").join(dst_name);
    copy_sparse(src, &dst);
    dst
}

/// Discos de QEMU: virtio (default), NVMe extra para modelos, o solo NVMe para root+models.
pub(crate) fn apply_qemu_disks(
    qemu: &mut Command,
    data: &Path,
    models: &Path,
    cfg: &QemuGuestConfig,
) {
    if cfg.live {
        package_live::ensure_live_image();
        let live = cfg
            .live_path
            .clone()
            .unwrap_or_else(package_live::live_image_path);
        qemu.args([
            "-drive",
            &format!("file={},format=raw,if=none,id=live0", live.display()),
        ]);
        if cfg.live_usb {
            println!("xtask: modo live USB (drive) → {}", live.display());
        } else {
            qemu.args(["-device", "virtio-blk-pci,drive=live0"]);
            println!("xtask: modo live virtio → {}", live.display());
        }
        if cfg.nvme {
            let nvme_img = std::env::var("SOSO_QEMU_NVME_IMG")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| nvme_copy(models, "soso-models-nvme.img"));
            qemu.args([
                "-drive",
                &format!("file={},format=raw,if=none,id=nvme0", nvme_img.display()),
            ]);
            qemu.args(["-device", "nvme,serial=soso,drive=nvme0"]);
            println!("xtask: NVMe extra → {}", nvme_img.display());
        }
        return;
    }

    if cfg.nvme_root {
        let nvme_root = nvme_copy(data, "soso-data-nvme.img");
        let nvme_models = nvme_copy(models, "soso-models-nvme.img");
        qemu.args([
            "-drive",
            &format!("file={},format=raw,if=none,id=nvme0", nvme_root.display()),
        ]);
        qemu.args(["-device", "nvme,serial=soso-root,drive=nvme0"]);
        qemu.args([
            "-drive",
            &format!("file={},format=raw,if=none,id=nvme1", nvme_models.display()),
        ]);
        qemu.args(["-device", "nvme,serial=soso-models,drive=nvme1"]);
        return;
    }

    qemu.args(["-drive", &format!("file={},format=raw,if=none,id=data0", data.display())])
        .args(["-device", "virtio-blk-pci,drive=data0"])
        .args(["-drive", &format!("file={},format=raw,if=none,id=data1", models.display())])
        .args(["-device", "virtio-blk-pci,drive=data1"]);

    if cfg.nvme {
        let nvme_img = std::env::var("SOSO_QEMU_NVME_IMG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| nvme_copy(models, "soso-models-nvme.img"));
        qemu.args([
            "-drive",
            &format!("file={},format=raw,if=none,id=nvme0", nvme_img.display()),
        ]);
        qemu.args(["-device", "nvme,serial=soso,drive=nvme0"]);
    }
}

pub(crate) fn apply_qemu_nic(qemu: &mut Command) {
    apply_qemu_nic_with_ports(qemu, 2222, 7777, None, llm_ports::llm_host_port_from_env());
}

/// NIC slirp con reenvío SSH/echo configurables (tests en paralelo).
pub(crate) fn apply_qemu_nic_with_ports(
    qemu: &mut Command,
    ssh_port: u16,
    echo_port: u16,
    mac: Option<&str>,
    llm_host_port: Option<u16>,
) {
    let mac = mac
        .map(String::from)
        .or_else(|| std::env::var("SOSO_QEMU_MAC").ok())
        .unwrap_or_else(|| "52:54:00:12:34:15".into());
    let forwards = llm_ports::SlirpForwards {
        echo_port,
        ssh_port,
        llm_host_port,
    };
    match qemu_nic().to_ascii_lowercase().as_str() {
        s if s.starts_with("vfio:") => {
            let bdf = s.strip_prefix("vfio:").unwrap_or("");
            println!("xtask: NIC VFIO passthrough {bdf} (sin slirp)");
            if llm_host_port.is_some() {
                println!(
                    "xtask: aviso: VFIO no reenvía el API LLM; accede por la IP del guest (puerto guest {})",
                    llm_ports::GUEST_LLM_HTTP_PORT
                );
            }
            qemu.args(["-device", &format!("vfio-pci,host={bdf}")]);
        }
        "e1000e" | "e1000" => {
            let netdev = llm_ports::build_user_netdev(&forwards)
                .unwrap_or_else(|e| panic!("xtask: forwards NIC inválidos: {e}"));
            if llm_host_port.is_some() {
                println!("xtask: NIC {}", llm_ports::describe_forwards(&forwards));
            }
            qemu.args(["-netdev", &netdev]);
            qemu.args(["-device", &format!("e1000e,netdev=net0,mac={mac}")]);
        }
        "lx-e1000e" | "lx_e1000e" => {
            let netdev = llm_ports::build_user_netdev(&forwards)
                .unwrap_or_else(|e| panic!("xtask: forwards NIC inválidos: {e}"));
            if llm_host_port.is_some() {
                println!("xtask: NIC {}", llm_ports::describe_forwards(&forwards));
            }
            qemu.args(["-netdev", &netdev]);
            qemu.args(["-device", &format!("e1000e,netdev=net0,mac={mac}")]);
        }
        _ => {
            let netdev = llm_ports::build_user_netdev(&forwards)
                .unwrap_or_else(|e| panic!("xtask: forwards NIC inválidos: {e}"));
            if llm_host_port.is_some() {
                println!("xtask: NIC {}", llm_ports::describe_forwards(&forwards));
            }
            qemu.args(["-netdev", &netdev]);
            qemu.args(["-device", &format!("virtio-net-pci,netdev=net0,mac={mac}")]);
        }
    }
    // `SOSO_QEMU_PCAP=fichero`: QEMU guarda todo lo que pasa por la NIC slirp
    // en un pcap (`tcpdump -r`). Para diagnosticar red sin tocar el guest.
    if let Ok(pcap) = std::env::var("SOSO_QEMU_PCAP")
        && !qemu_nic().to_ascii_lowercase().starts_with("vfio:")
    {
        println!("xtask: capturando la red en {pcap}");
        qemu.args(["-object", &format!("filter-dump,id=pcap0,netdev=net0,file={pcap}")]);
    }
}

/// Controlador xHCI y dispositivos USB (storage live, teclado, passthrough, trazas).
pub(crate) fn apply_qemu_usb(qemu: &mut Command, cfg: &QemuGuestConfig) {
    let live_storage = cfg.live_usb && cfg.live;
    let host = qemu_usb_host();
    let kbd = cfg.usb_kbd;
    let tablet = cfg.usb_tablet;
    let hub = cfg.usb_hub;
    let need_xhci = live_storage || kbd || tablet || host.is_some();

    if need_xhci {
        let model = cfg.xhci_model.to_ascii_lowercase();
        let dev = match model.as_str() {
            "nec" | "nec-usb-xhci" => "nec-usb-xhci,id=xhci",
            _ => "qemu-xhci,id=xhci",
        };
        qemu.args(["-device", dev]);
        println!("xtask: xHCI ({model})");

        let (storage_bus, storage_port) = if hub {
            qemu.args(["-device", "usb-hub,bus=xhci.0,port=1"]);
            println!("xtask: usb-hub en puerto 1 de xHCI");
            ("xhci.0", "1.1")
        } else {
            ("xhci.0", "1")
        };

        if live_storage {
            qemu.args([
                "-device",
                &format!(
                    "usb-storage,id=livestick,bus={storage_bus},port={storage_port},drive=live0"
                ),
            ]);
            let live = cfg
                .live_path
                .as_ref()
                .cloned()
                .unwrap_or_else(package_live::live_image_path);
            println!("xtask: usb-storage BOT → {}", live.display());
        }
        if kbd {
            let kbd_port = if hub { "1.2" } else { "2" };
            qemu.args([
                "-device",
                &format!("usb-kbd,bus={storage_bus},port={kbd_port}"),
            ]);
            println!(
                "xtask: usb-kbd en bus xHCI{}",
                if hub { " (hub puerto 2)" } else { "" }
            );
        }
        if tablet {
            let tablet_port = if hub {
                if kbd { "1.3" } else { "1.2" }
            } else if kbd {
                "3"
            } else {
                "2"
            };
            qemu.args([
                "-device",
                &format!("usb-tablet,bus={storage_bus},port={tablet_port}"),
            ]);
            println!("xtask: usb-tablet en bus xHCI (puerto {tablet_port})");
        }
        if let Some((vid, pid)) = host {
            qemu.args([
                "-device",
                &format!(
                    "usb-host,bus=xhci.0,vendorid=0x{vid:04x},productid=0x{pid:04x}"
                ),
            ]);
            println!("xtask: usb-host passthrough {vid:04x}:{pid:04x} (requiere /dev/bus/usb)");
        }
    }

    if cfg.trace_usb {
        let trace_log = project_root().join("target/qemu-usb-trace.log");
        if let Some(parent) = trace_log.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        qemu.args([
            "-trace",
            "usb_xhci_*",
            "-D",
            &trace_log.display().to_string(),
        ]);
        println!("xtask: trazas USB → {}", trace_log.display());
    }
}

/// `SOSO_QEMU_GPU=vfio:BB:DD.F` — passthrough VFIO de GPU NVIDIA (G1).
pub(crate) fn apply_qemu_gpu(qemu: &mut Command) {
    let Ok(spec) = std::env::var("SOSO_QEMU_GPU") else {
        return;
    };
    let Some(bdf) = spec.strip_prefix("vfio:") else {
        eprintln!("xtask: SOSO_QEMU_GPU debe ser vfio:BB:DD.F (got {spec})");
        return;
    };
    let arg = format!("vfio-pci,host={bdf}");
    qemu.args(["-device", &arg]);
    println!("xtask: GPU VFIO {arg}");
}

/// `SOSO_QEMU_AUDIO=1` añade Intel HDA + duplex para captura en QEMU.
pub(crate) fn apply_qemu_audio(qemu: &mut Command) {
    if std::env::var("SOSO_QEMU_AUDIO").ok().as_deref() != Some("1") {
        return;
    }
    let backend = std::env::var("SOSO_QEMU_AUDIO_BACKEND").unwrap_or_else(|_| "pa".into());
    qemu.args([
        "-audiodev",
        &format!("{backend},id=snd0"),
        "-device",
        "intel-hda",
        "-device",
        "hda-duplex,audiodev=snd0",
    ]);
    println!("xtask: audio QEMU (intel-hda + hda-duplex, backend={backend})");
}

fn package_usb() {
    build_user();
    let root = project_root();
    let _ = build_image();
    let uefi = root.join("target/soso-uefi.img");
    if !uefi.exists() {
        eprintln!("xtask: falta {}", uefi.display());
        exit(1);
    }
    let data = mkfs_rootfs(true);
    let models = mkfs_models(true);
    let out = root.join("target/usb-package");
    std::fs::create_dir_all(&out).expect("crear target/usb-package");
    for (src, name) in [
        (&uefi, "soso-uefi.img"),
        (&data, "soso-data.img"),
        (&models, "soso-models.img"),
    ] {
        let dst = out.join(name);
        copy_sparse(src, &dst);
        println!("package-usb: {}", dst.display());
    }

    let flash = out.join("FLASH.txt");
    let flash_body = format!(
        r#"soso — paquete UEFI + discos para bring-up en placa (L5c)

Artefactos en este directorio:
  soso-uefi.img   — imagen de arranque UEFI (kernel en ESP)
  soso-data.img   — rootfs sosofs (virtio-blk o NVMe según hw)
  soso-models.img — modelos sosomfs (segundo NVMe o virtio-blk1)

1) USB de arranque (ESP)
   Identifica el stick (ej. /dev/sdX). ¡DESTRUYE el contenido del dispositivo!

   sudo dd if=soso-uefi.img of=/dev/sdX bs=4M status=progress conv=fsync

   Arranca la placa con UEFI desde USB.

2) Rootfs en NVMe del host (cuando no hay virtio-blk)
   sudo dd if=soso-data.img of=/dev/nvme0n1 bs=4M status=progress conv=fsync

3) Modelos en segundo NVMe (o disco dedicado)
   sudo dd if=soso-models.img of=/dev/nvme1n1 bs=4M status=progress conv=fsync

   Si solo hay un NVMe: copia rootfs y models en particiones distintas
   (mkfs/parted manual) o usa un SSD USB para modelos.

4) Verificación en la placa
   - Consola serie o GOP: log MCFG, nvme[0]/nvme[1], NIC PCI ID
   - DHCP, ssh root@<ip>, soso-llm run <modelo>

Generado: {gen}
"#,
        gen = chrono_lite_now()
    );
    std::fs::write(&flash, flash_body).expect("escribir FLASH.txt");
    println!("package-usb: {}", flash.display());
    println!("\n✅ Paquete listo en {}", out.display());
}

fn chrono_lite_now() -> String {
    use std::process::Command;
    Command::new("date")
        .arg("-Iseconds")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

pub(crate) fn run_qemu(img: &Path, gdb: bool) {
    // `SOSO_REUSE_DATA=1`: arranca con las imágenes de datos que ya hay, sin
    // recompilar el userspace ni rehacer el rootfs. Lo que el guest escribió
    // en la sesión anterior (p. ej. un `target/` de cargo de media hora de
    // compilación) sobrevive; sólo cambia el kernel.
    let reutilizar = std::env::var("SOSO_REUSE_DATA").is_ok_and(|v| v == "1");
    let (data, models) = if reutilizar {
        let root = project_root();
        (
            // `SOSO_DATA_IMG`: otra imagen de datos (p. ej. la de un guest que compila cosas
            // durante horas): `cargo xtask test/run` recrean `target/soso-data.img` y borran
            // todo lo que hubiera dentro.
            std::env::var_os("SOSO_DATA_IMG")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("target/soso-data.img")),
            root.join("target/soso-models.img"),
        )
    } else {
        build_user();
        mkfs(false)
    };
    let display = qemu_display();
    let mut qemu = Command::new("qemu-system-x86_64");
    let cpu = qemu_cpu();
    println!("xtask: QEMU CPU {cpu}");
    qemu.args(["-machine", "q35"])
        .args(["-cpu", &cpu])
        .args(["-m", &qemu_mem()])
        .args(["-smp", &qemu_smp()]);
    apply_qemu_accel(&mut qemu);
    apply_firmware(&mut qemu, img);
    qemu.args(["-drive", &format!("format=raw,file={}", img.display())]);
    apply_qemu_disks(&mut qemu, &data, &models, &QemuGuestConfig::from_env());
    apply_qemu_usb(&mut qemu, &QemuGuestConfig::from_env());
    apply_qemu_nic(&mut qemu);
    apply_qemu_gpu(&mut qemu);
    apply_qemu_audio(&mut qemu);
    if display != "none" {
        if std::env::var("DISPLAY").is_err() && std::env::var("WAYLAND_DISPLAY").is_err() {
            eprintln!(
                "xtask: aviso — SOSO_QEMU_DISPLAY={display} pero no hay DISPLAY ni WAYLAND_DISPLAY"
            );
        }
        println!("xtask: QEMU -display {display}");
    }
    // `SOSO_QEMU_ACPITABLE=<fichero>`: una tabla ACPI más (p. ej. la SSDT de batería
    // sintética de `cargo run -p soso-bateria --example ssdt`). QEMU no tiene batería.
    if let Some(t) = std::env::var_os("SOSO_QEMU_ACPITABLE") {
        qemu.args(["-acpitable", &format!("file={}", PathBuf::from(t).display())]);
        println!("xtask: tabla ACPI extra {:?}", PathBuf::from(std::env::var_os("SOSO_QEMU_ACPITABLE").unwrap()));
    }
    // `SOSO_QEMU_MONITOR=<socket>`: monitor en un socket UNIX y serie a
    // `<socket>.serial.log`, para manejar el guest desde fuera (screendump,
    // sendkey). Sin él, mon:stdio multiplexa monitor y serie: Ctrl-A X sale,
    // Ctrl-A C monitor.
    if let Some(sock) = std::env::var_os("SOSO_QEMU_MONITOR") {
        let sock = PathBuf::from(sock);
        let serie = format!("{}.serial.log", sock.display());
        qemu.args(["-monitor", &format!("unix:{},server,nowait", sock.display())])
            .args(["-serial", &format!("file:{serie}")]);
    } else {
        qemu.args(["-serial", "mon:stdio"]);
    }
    // `SOSO_QEMU_QMP=<socket>`: canal QMP para inyectar ratón absoluto y clics
    // (`input-send-event`) sin ventana; lo usa `scripts/wm-probe.py`.
    if let Some(sock) = std::env::var_os("SOSO_QEMU_QMP") {
        qemu.args([
            "-qmp",
            &format!("unix:{},server,nowait", PathBuf::from(sock).display()),
        ]);
    }
    qemu.args(["-display", &display])
        // Dispositivo de salida para tests: out 0xf4 -> exit((valor << 1) | 1)
        .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
        .arg("-no-reboot");
    if gdb {
        // Congelado en arranque; conectar con: gdb -ex 'target remote :1234'
        qemu.args(["-s", "-S"]);
    }
    let status = qemu.status().expect("no se pudo ejecutar qemu-system-x86_64 (¿está instalado?)");
    exit(status.code().unwrap_or(0));
}

/** Prepare an expanded record file, never mutate an ESP or disk image.
 * The output is a new regular file, not an installed transaction. */
fn ota_expand_record(args: &[String]) -> Result<(), String> {
    use std::io::{Read, Write};
    use soso_update_core::txn::bootrec::{expand_legacy_offline, BootLayout, BootRecord, BOOTREC_SIZE};
    let [source, target, release, offline] = args else {
        return Err("uso: cargo xtask ota-expand-record ORIGEN DESTINO RELEASE --offline".into());
    };
    if offline != "--offline" || release.is_empty() {
        return Err("requiere --offline y la release instalada".into());
    }
    let input = std::fs::File::open(source).map_err(|e| e.to_string())?;
    let meta = input.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() != BOOTREC_SIZE as u64 {
        return Err("el origen debe ser un fichero regular de 4096 bytes".into());
    }
    let mut before = Vec::new();
    input.take(BOOTREC_SIZE as u64 + 1).read_to_end(&mut before).map_err(|e| e.to_string())?;
    let expanded = expand_legacy_offline(&before, release)
        .map_err(|e| format!("migración rechazada: {e:?}"))?;
    let mut output = std::fs::OpenOptions::new().write(true).create_new(true)
        .open(target).map_err(|e| e.to_string())?;
    output.write_all(&expanded).and_then(|_| output.sync_all()).map_err(|e| e.to_string())?;
    drop(output);
    let after = std::fs::read(target).map_err(|e| e.to_string())?;
    if after != expanded {
        return Err("la relectura no coincide; no usar el destino".into());
    }
    let old = BootRecord::pick(&before);
    let new = BootRecord::pick_layout(BootLayout::Native, &after);
    if old != new { return Err("la decisión no coincide; no usar el destino".into()); }
    println!("Registro preparado: {} bytes. NO instalado en la ESP.", after.len());
    println!("Requiere acreditación del shim, kernel, diario inactivo y alineación de 4 KiB antes de instalar.");
    Ok(())
}
