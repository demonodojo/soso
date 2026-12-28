//! The way of the ROG to v12, with the power going off at every stage.
//!
//! As there, soso is on the second NVMe disk and another system on the first,
//! which must come out identical to the last byte. Each stage runs once whole,
//! to know how long it takes, and then from copies of the disk as it was
//! before, killing the virtual machine at several points of the work.
//!
//! A killed QEMU loses what the guest had not written yet. It does not lose
//! what a real disk may keep in its own cache without a flush.
use super::*;
use soso_update_core::txn::{history, journal::Journal, kernel_pair::{self, Phase}, TxnState};

const DONE: &str = "convfin: no existe";
const OLD: &str = "de la actualización";
const NEW: &str = "de la primera en v12";

/// Applied and not tried yet.
const TRIAL: &str = "nvme-ensayo-a-prueba.img";
const APPLY_FROM: &str = "V12_OTA_ESP_CERTIFIED";
const APPLY_TO: &str = "V12_OTA_A2_DECISION_PUBLISHED_REBOOT_REQUIRED";

fn look() -> String { format!("cat {KEEP}\ncat /etc/conversion-marca.txt\ncapa SystemUpdate -- soso-update estado") }

/// The first disk: another system's, with an ESP that has files of its own and
/// one with the name of ours, as an old installation would have left.
pub(super) fn other_disk(dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::FileExt;
    let path = dir.join("nvme-ensayo-ajeno.img");
    crear_disco_ajeno(&path, 2 << 30);
    let run = |cmd: &mut Command| match cmd.output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!("disco ajeno: {}", String::from_utf8_lossy(&o.stderr))),
        Err(e) => Err(format!("disco ajeno: {e}")),
    };
    run(Command::new("mkfs.fat").args(["-F", "32", "--offset", "2048"]).arg(&path).arg("524288"))?;
    let file = std::fs::OpenOptions::new().write(true).open(&path).map_err(|e| e.to_string())?;
    let noise: Vec<u8> = (0..4u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    for part in [2, 3] {
        let (first, _) = crate::package_live::partition_range(&path, part).ok_or("disco ajeno sin particiones")?;
        file.write_all_at(&noise, first * 512).map_err(|e| e.to_string())?;
    }
    let sample = dir.join("nvme-ensayo-muestra");
    std::fs::write(&sample, &noise[..65_536]).map_err(|e| e.to_string())?;
    let volume = format!("{}@@1M", path.display());
    for name in ["::/GRUB.CFG", "::/SOSOTXN.BIN"] {
        run(Command::new("mcopy").args(["-i", &volume]).arg(&sample).arg(name))?;
    }
    std::fs::remove_file(&sample).map_err(|e| e.to_string())?;
    crate::copy_sparse(&path, &path.with_extension("original"));
    Ok(path)
}

impl Machine<'_> {
    /// Nothing the machine did may have reached the other system's disk.
    pub(super) fn other_untouched(&self) -> Result<(), String> {
        let Some(other) = &self.other else { return Ok(()); };
        let same = Command::new("cmp").arg("-s").arg(other).arg(other.with_extension("original"))
            .status().map_err(|e| e.to_string())?;
        if same.success() { Ok(()) } else { Err(format!("el disco ajeno {} ha cambiado", other.display())) }
    }

    /// How long the work between two marks takes when nothing stops it.
    fn measure(&self, image: &Path, name: &str, from: &str, to: &str) -> Result<Duration, String> {
        let (mut guest, serial) = self.boot(image, name)?;
        self.wait_mark(&mut guest, &serial, from)?;
        let start = Instant::now();
        self.wait_mark(&mut guest, &serial, to)?;
        let took = start.elapsed();
        let start = Instant::now();
        while guest.0.try_wait().map_err(|e| e.to_string())?.is_none() {
            if start.elapsed() > LIMIT { return Err(format!("{name}: no reinició; ver {}", serial.display())); }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(took)
    }

    fn wait_mark(&self, guest: &mut Matar, serial: &Path, mark: &str) -> Result<(), String> {
        let start = Instant::now();
        loop {
            // Asked before reading: the last lines of a guest that left count.
            let gone = guest.0.try_wait().map_err(|e| e.to_string())?.is_some();
            if read(serial).contains(mark) { return Ok(()); }
            if gone || start.elapsed() > LIMIT { return Err(format!("falta «{mark}» en {}", serial.display())); }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Pull the plug `after` the mark. False if the machine was already done.
    fn cut(&self, image: &Path, name: &str, from: &str, after: Duration, to: &str) -> Result<bool, String> {
        let (mut guest, serial) = self.boot(image, name)?;
        self.wait_mark(&mut guest, &serial, from)?;
        std::thread::sleep(after);
        drop(guest);
        Ok(!read(&serial).contains(to))
    }

    /// Switch it on again, as often as it restarts by itself, until there is a
    /// shell and nothing left on trial. Then run the script and switch it off.
    fn recover(&self, image: &Path, name: &str, script: &str) -> Result<(String, String), String> {
        let mut history = String::new();
        for attempt in 1..=8 {
            let (mut guest, serial) = self.boot(image, &format!("{name}-{attempt}"))?;
            let start = Instant::now();
            loop {
                let gone = guest.0.try_wait().map_err(|e| e.to_string())?.is_some();
                let log = read(&serial);
                let settled = [("V12_CONVERSION_TRIAL_MOUNTED", "V12_CONVERSION_CONFIRMED"),
                    ("V12_OTA_A2_TRIAL_BOOT_ADMITTED", "V12_OTA_A2_PAIR_CONFIRMED")]
                    .iter().all(|(open, closed)| !log.contains(open) || log.contains(closed));
                if gone || log.contains("sosh —") && settled {
                    history.push_str(&log);
                    if gone { break; }
                    let out = ssh_guion_hasta(self.key, SSH_PORT, &format!("{script}\nconvfin\n"),
                        Duration::from_secs(300), DONE)?;
                    self.switch_off(&mut guest, &serial, name, "halt", "halt: apagando soso")?;
                    return Ok((out, history));
                }
                if start.elapsed() > LIMIT { return Err(format!("{name}: no llegó a una shell; ver {}", serial.display())); }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        Err(format!("{name}: reinicia sin parar"))
    }
}

fn read(serial: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(serial).unwrap_or_default()).into_owned()
}

/// One stage of the work: from which mark to which.
struct Stage<'a> { name: &'a str, from: &'a str, to: &'a str, took: Duration }

/// Cut `stage` at each percentage, from copies of `base`, and hand every disk
/// to `check` once the machine has come back.
fn cuts(pc: &Machine, base: &Path, stage: &Stage, percent: &[u32], script: &str,
    check: &dyn Fn(&Path, &str, &str, &Left) -> Result<&'static str, String>) -> Result<(), String> {
    let image = pc.dir.join("nvme-ensayo-corte.img");
    for p in percent {
        let name = format!("{}-{p}", stage.name);
        let mut after = stage.took * *p / 100;
        loop {
            crate::copy_sparse(base, &image);
            if pc.cut(&image, &name, stage.from, after, stage.to)? { break; }
            if after < Duration::from_millis(5) { return Err(format!("{name}: no hay forma de cortarlo a tiempo")); }
            after = after * 4 / 5;
        }
        let left = Left { phase: phase(&image)?, journal: journal(&image) };
        let (out, log) = pc.recover(&image, &name, script)?;
        if !out.contains("conservado") { return Err(format!("{name}: se perdió {KEEP}: {out}")); }
        let end = check(&image, &out, &log, &left).map_err(|e| format!("{name}: {e}\n{out}"))?;
        intact(&image)?;
        pc.other_untouched()?;
        println!("      {}: corte a los {:.1} s de {:.1} s → {end}", stage.name, after.as_secs_f32(), stage.took.as_secs_f32());
    }
    std::fs::remove_file(&image).map_err(|e| e.to_string())
}

/// What the cut left written: from here on, what must happen is decided.
struct Left { phase: Option<Phase>, journal: Option<TxnState> }

/// Cuts on both sides of the moment that decides the outcome, or they prove
/// only half of it.
#[derive(Default)]
struct Sides { before: std::cell::Cell<u32>, after: std::cell::Cell<u32> }
impl Sides {
    fn count(&self, past: bool) -> &'static str {
        let side = if past { &self.after } else { &self.before };
        side.set(side.get() + 1);
        if past { "versión nueva confirmada" } else { "versión anterior restaurada" }
    }
    fn both(&self) -> Result<(), String> {
        if self.before.get() > 0 && self.after.get() > 0 { return Ok(()); }
        Err(format!("faltan cortes a un lado: {} antes y {} después", self.before.get(), self.after.get()))
    }
}

/// State of the update to 9.8.8 in the journal of the root.
fn journal(image: &Path) -> Option<TxnState> {
    let mut fs = sosofs::migration::OfflineV12::open(Root::open(image, None).ok()?, sosofs::migration::OFFLINE_LIMIT).ok()?;
    let mut view = fs.authorized(sosofs::permissions::Identity { uid: 0, gid: 0, groups: &[] }, 0o077);
    for dir in view.ota_history_list().ok()? {
        let mut copy = |n| view.ota_history_read(&format!("{}/{dir}/diario.{n}", history::BASE), history::MAX_RECORD).ok().flatten();
        let (a, b) = (copy(0), copy(1));
        if let Ok(j) = Journal::pick_native([a.as_deref(), b.as_deref()]) {
            if j.version_nueva == "9.8.8" { return Some(j.estado); }
        }
    }
    None
}

/// How far the change of kernel had got, as the cut left it. None before v12.
fn phase(image: &Path) -> Result<Option<Phase>, String> {
    // A cut in the conversion may leave the root for the next boot to mend.
    if !matches!(state(image), Ok(State::Native)) { return Ok(None); }
    let esp = gpt_part_lba(image, 1).ok_or("sin ESP")?;
    Ok(crate::fat32_write::read_root_file(image, esp, b"SOSONXT MET").ok()
        .and_then(|raw| kernel_pair::pick(&raw).ok()).map(|record| record.phase))
}

/// The whole filesystem, and the models next to it.
fn intact(image: &Path) -> Result<(), String> {
    if state(image)? == State::Native {
        sosofs::migration::check_v12(Root::open(image, None)?, sosofs::migration::OFFLINE_LIMIT)
            .map_err(|e| format!("fsck v12: {e:?}"))?;
    }
    if models(image)?.iter().any(|m| m == "tiny") { Ok(()) } else { Err("faltan modelos".into()) }
}

/// A cut stage of the way to v12 leaves either system whole, never a mixture.
fn either(image: &Path, out: &str, _: &str, _: &Left) -> Result<&'static str, String> {
    match state(image)? {
        State::Legacy if out.contains("se cortó mientras alineaba el disco")
            || out.contains("no llegó a acreditarse") => Ok("sigue en v11"),
        State::Native if out.contains("disco: SosoFS v12") => Ok("acabó en v12"),
        other => Err(format!("el disco quedó en {other:?}")),
    }
}

/// Kernel and files are of the same version, and the machine says which.
fn pair(image: &Path, out: &str, _: &str, _: &Left) -> Result<&'static str, String> {
    expect(image, State::Native, "tras el corte")?;
    match (out.contains(NEW), out.contains(OLD)) {
        (true, false) if out.contains("9.8.8, instalada y confirmada") => Ok("versión nueva confirmada"),
        (false, true) if out.contains("9.8.8, deshecha") => Ok("versión anterior restaurada"),
        _ => Err("kernel, ficheros y registro no cuadran".into()),
    }
}

fn only(wanted: &'static str, found: &'static str) -> Result<&'static str, String> {
    if found == wanted { Ok(found) } else { Err(format!("{found}; debía ser: {wanted}")) }
}

pub(super) fn run(pc: &Machine, installed: &Path, newer: Option<&Path>, part: &str) -> Result<(), String> {
    let start = Instant::now();
    let step = |what: &str| -> Result<(), String> {
        pc.other_untouched()?;
        println!("test-conversion: [OK] {what} ({} s)", start.elapsed().as_secs());
        Ok(())
    };
    let saved = pc.dir.join("nvme-ensayo-v12.img");
    let trial = pc.dir.join(TRIAL);
    if part == "ensayo" { to_v12(pc, installed, newer, &saved, &step)?; }
    if part == "ensayo-v12" && !saved.is_file() {
        return Err(format!("falta {}; ejecuta primero `cargo xtask test-conversion ensayo`", saved.display()));
    }
    if part == "ensayo-prueba" && !trial.is_file() {
        return Err(format!("falta {}; ejecuta primero `cargo xtask test-conversion ensayo`", trial.display()));
    }
    if part != "ensayo-prueba" { update_v12(pc, &saved, &step)?; }
    try_v12(pc, &step)?;
    if part != "ensayo-prueba" { std::fs::remove_file(&saved).map_err(|e| e.to_string())?; }
    Ok(())
}

/// From the machine as it is today to a prepared v12.
fn to_v12(pc: &Machine, installed: &Path, newer: Option<&Path>, saved: &Path,
    step: &dyn Fn(&str) -> Result<(), String>) -> Result<(), String> {
    let disk = pc.dir.join("nvme-ensayo.img");
    let before = pc.dir.join("nvme-ensayo-antes.img");
    let look = format!("cat {KEEP}\nsoso-update estado");
    ask_for_conversion(pc, installed, &disk, newer)?;
    let serial = pc.dir.join("boot-conversion-pedir.log");
    exigir(&serial, "GPT backend=Nvme(1)")?;
    step("soso en el segundo NVMe, tras otro sistema: actualizado y con la conversión pedida")?;

    // Each stage from the disk as the previous one left it.
    let stage = |name: &'static str, from: &'static str, to: &'static str| -> Result<Stage<'static>, String> {
        crate::copy_sparse(&disk, &before);
        let took = pc.measure(&disk, name, from, to)?;
        println!("      {name}: {:.1} s sin cortes", took.as_secs_f32());
        Ok(Stage { name, from, to, took })
    };
    let s = stage("alinear", "V12_REALIGN_STARTED", "V12_REALIGN_DONE")?;
    if root_offset(&disk)? != 0 { return Err("la raíz no quedó alineada".into()); }
    cuts(pc, &before, &s, &[10, 50, 90, 99], &look, &either)?;
    step("cortes mientras alineaba: ninguno pierde datos")?;

    let s = stage("convertir", "V12_CONVERSION_REQUESTED", "V12_CONVERSION_DONE")?;
    expect(&disk, State::Ready, "tras convertir")?;
    cuts(pc, &before, &s, &[10, 50, 90, 99], &look, &either)?;
    step("cortes mientras convertía: ninguno pierde datos")?;

    // After a cut the owner asks again, and it has to work.
    let again = pc.dir.join("nvme-ensayo-otra-vez.img");
    crate::copy_sparse(&before, &again);
    if !pc.cut(&again, "repetir-corte", s.from, s.took / 2, s.to)? { return Err("la conversión no se cortó".into()); }
    pc.recover(&again, "repetir-pedir", "soso-update convertir --experimental --yes")?;
    let (out, log) = pc.recover(&again, "repetir", &look)?;
    if !out.contains("conservado") || !log.contains("V12_CONVERSION_DONE") { return Err(format!("no se pudo repetir: {out}")); }
    expect(&again, State::Native, "al repetir la conversión")?;
    std::fs::remove_file(&again).map_err(|e| e.to_string())?;
    step("conversión cortada y pedida otra vez: llega a v12")?;

    crate::copy_sparse(&disk, &before);
    let (mut guest, serial) = pc.boot(&disk, "estrenar")?;
    pc.wait_mark(&mut guest, &serial, "V12_CONVERSION_TRIAL_MOUNTED")?;
    let trial = Instant::now();
    pc.wait_mark(&mut guest, &serial, "V12_CONVERSION_CONFIRMED")?;
    let took = trial.elapsed();
    let out = ssh_guion_hasta(pc.key, SSH_PORT, &format!("{look}\nconvfin\n"), Duration::from_secs(300), DONE)?;
    if !out.contains("conservado") || !out.contains("disco: SosoFS v12") { return Err(format!("estrenar: {out}")); }
    pc.switch_off(&mut guest, &serial, "estrenar", "halt", "halt: apagando soso")?;
    drop(guest);
    expect(&disk, State::Native, "tras acreditarse")?;
    let s = Stage { name: "acreditar", from: "V12_CONVERSION_TRIAL_MOUNTED", to: "V12_CONVERSION_CONFIRMED", took };
    cuts(pc, &before, &s, &[1, 50, 95], &look, &either)?;
    step("cortes durante el primer arranque en v12: vuelve a v11 o queda acreditado")?;

    let s = stage("preparar", "V12_ESP_PREPARING", "V12_ESP_READY")?;
    cuts(pc, &before, &s, &[5, 25, 50, 75, 95], &look, &|image, out, log, left| {
        if !log.contains("V12_ESP_READY") { return Err("no terminó de prepararse".into()); }
        only("acabó en v12", either(image, out, log, left)?)
    })?;
    std::fs::remove_file(&before).map_err(|e| e.to_string())?;
    std::fs::rename(&disk, saved).map_err(|e| e.to_string())?;
    step("cortes mientras prepara la partición de arranque: siempre la termina")
}

/// An update on v12, cut while it is prepared and applied.
fn update_v12(pc: &Machine, saved: &Path, step: &dyn Fn(&str) -> Result<(), String>) -> Result<(), String> {
    let disk = pc.dir.join("nvme-ensayo.img");
    let before = pc.dir.join("nvme-ensayo-antes.img");
    let look = look();
    let apply = "capa SystemUpdate -- soso-update aplicar --local /var/actualiza-v12";
    crate::copy_sparse(saved, &disk);
    native_release(&disk, "actualiza-v12", "9.8.8", &[("etc/conversion-marca.txt", b"de la primera en v12\n")])?;

    for seconds in [15, 60] {
        let name = format!("instalar-corte-{seconds}");
        let (guest, serial) = pc.boot(&disk, &name)?;
        esperar_en_fichero(&serial, "V12_CANDIDATE_SHELL_READY", LIMIT)?;
        // The session is still waiting for an answer when the machine dies.
        let session = ssh_guion_hasta(pc.key, SSH_PORT, &format!("{apply}\n"), Duration::from_secs(seconds), "armada");
        if session.is_ok_and(|out| out.contains("operación A2 durable y armada")) {
            return Err(format!("{name}: acabó antes del corte"));
        }
        drop(guest);
        if read(&serial).contains("V12_OTA_A2_ARMED") { return Err(format!("{name}: acabó antes del corte")); }
        let (out, _) = pc.recover(&disk, &format!("{name}-vuelta"), &look)?;
        if !out.contains("conservado") || !out.contains(OLD) || out.contains(NEW) { return Err(format!("{name}: {out}")); }
        intact(&disk)?;
        println!("      instalar: corte a los {seconds} s → sigue la versión anterior");
    }
    pc.session(&disk, "instalar", "V12_CANDIDATE_SHELL_READY", apply, &["operación A2 durable y armada"])?;
    step("cortes al preparar la actualización: no cambia nada y después se puede instalar")?;

    crate::copy_sparse(&disk, &before);
    let (from, to) = (APPLY_FROM, APPLY_TO);
    let took = pc.measure(&disk, "aplicar", from, to)?;
    let sides = Sides::default();
    cuts(pc, &before, &Stage { name: "aplicar", from, to, took }, &[10, 50, 75, 90, 99], &look,
        &|image, out, log, left| {
            // Until the new kernel notes that it runs, a cut looks the same as
            // a kernel that hangs, and the loader goes back to the old one.
            // From then on nothing but finishing will do.
            let past = match left.phase {
                Some(Phase::Installed) => false,
                Some(Phase::Booted) => true,
                other => return Err(format!("el kernel quedó en {other:?} tras el corte")),
            };
            only(sides.count(past), pair(image, out, log, left)?)
        })?;
    sides.both()?;
    step("cortes al aplicarla: la deshace si el kernel nuevo no había anotado su arranque; si no, la termina")?;

    std::fs::rename(&disk, pc.dir.join(TRIAL)).map_err(|e| e.to_string())
}

/// The first boot of the new version, and undoing it. The disk applied and not
/// tried yet is kept, to take it up from here.
fn try_v12(pc: &Machine, step: &dyn Fn(&str) -> Result<(), String>) -> Result<(), String> {
    let (disk, before, trial) = (pc.dir.join("nvme-ensayo.img"), pc.dir.join("nvme-ensayo-antes.img"), pc.dir.join(TRIAL));
    let look = look();
    let (from, to) = (APPLY_FROM, APPLY_TO);
    crate::copy_sparse(&trial, &disk);
    let (mut guest, serial) = pc.boot(&disk, "probar")?;
    pc.wait_mark(&mut guest, &serial, "V12_OTA_A2_TRIAL_BOOT_ADMITTED")?;
    let begun = Instant::now();
    pc.wait_mark(&mut guest, &serial, "V12_OTA_A2_PAIR_CONFIRMED")?;
    let took = begun.elapsed();
    let out = ssh_guion_hasta(pc.key, SSH_PORT, &format!("{look}\nconvfin\n"), Duration::from_secs(300), DONE)?;
    pc.switch_off(&mut guest, &serial, "probar", "halt", "halt: apagando soso")?;
    drop(guest);
    only("versión nueva confirmada", pair(&disk, &out, "", &Left { phase: None, journal: None })?)?;
    let s = Stage { name: "probar", from: "V12_OTA_A2_TRIAL_BOOT_ADMITTED", to: "V12_OTA_A2_PAIR_CONFIRMED", took };
    let sides = Sides::default();
    cuts(pc, &trial, &s, &[1, 20, 50, 95, 99], &look, &|image, out, log, left| {
        // The journal says so once network, shell and desktop have worked. What
        // is left then is to copy it to the boot partition.
        let past = match left.journal {
            Some(TxnState::Probando) => false,
            Some(TxnState::Confirmado) => true,
            other => return Err(format!("el diario quedó en {other:?} tras el corte")),
        };
        only(sides.count(past), pair(image, out, log, left)?)
    })?;
    sides.both()?;
    step("cortes mientras se prueba: queda confirmada si ya había demostrado que funciona; si no, vuelve entera a la anterior")?;

    // Undoing it is another installation, and can be cut like any other.
    crate::copy_sparse(&trial, &before);
    if !pc.cut(&before, "deshacer-corte", s.from, Duration::from_millis(100), s.to)? { return Err("no se cortó la prueba".into()); }
    pc.until_restart(&before, "deshacer-decidir", &["V12_OTA_A2_TRIAL_ALREADY_CONSUMED_REVERTING"])?;
    let whole = pc.dir.join("nvme-ensayo-corte.img");
    crate::copy_sparse(&before, &whole);
    let took = pc.measure(&whole, "deshacer", from, to)?;
    cuts(pc, &before, &Stage { name: "deshacer", from, to, took }, &[10, 50, 90], &look,
        &|image, out, log, left| only("versión anterior restaurada", pair(image, out, log, left)?))?;
    step("cortes mientras la deshace: siempre termina de deshacerla")?;

    check_services(pc, &disk)?;
    let report = sosofs::migration::check_v12(Root::open(&disk, None)?, sosofs::migration::OFFLINE_LIMIT)
        .map_err(|e| format!("fsck v12: {e:?}"))?;
    println!("      fsck v12: {} ficheros y directorios, {} bloques sin dueño", report.inodes, report.unreferenced_blocks);
    for image in [&disk, &before, &trial] { std::fs::remove_file(image).map_err(|e| e.to_string())?; }
    step("uso habitual después de todo; el disco del otro sistema, idéntico")
}
