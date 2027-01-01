#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

extern crate alloc;

mod arch;
mod drivers;
mod entropy;
#[cfg(any(feature = "legacy-jitter-probe", feature = "legacy-jitter-qemu-boot"))]
mod jitter_probe;
#[cfg(any(feature = "legacy-qemu-entropy", feature = "legacy-jitter-qemu-boot"))]
mod entropy_drbg;
#[cfg(feature = "legacy-jitter-qemu-boot")]
mod entropy_lifecycle;
#[cfg(feature = "legacy-jitter-qemu-boot")]
mod entropy_seed;
mod fs;
#[cfg(feature = "v12-test-encrypted-ram")]
mod encrypted_catalog_test;
mod fs_resize;
mod vfs;
mod kshell;
mod mm;
mod net;
mod qemu;
mod som_import;
mod task;
mod time;
mod version;
#[cfg(feature = "v12-ota")]
mod ota_boot_identity;

#[cfg(feature = "lxdde")]
mod lxdde;

use alloc::vec::Vec;
use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::info::FrameBufferInfo;
use bootloader_api::{BootInfo, entry_point};
use core::panic::PanicInfo;

// Necesitamos toda la memoria física mapeada para recorrer tablas de páginas.
static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    // La pila de arranque (la de `kshell::run` sin disco) por defecto es de
    // 80 KiB y la cripto de dev pide marcos de cientos de KiB.
    config.kernel_stack_size = 512 * 1024;
    config
};

// El bootloader entra con `push 0; jmp _start`, es decir con la pila ya en
// la convención post-`call` (rsp%16==8), así que la alineación que exige
// SSE en el camino normal la da `entry_point!` sin más. Los trampolines en
// asm que fijan rsp a mano (schedule_landing) sí deben cuidarla.
entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // Lo PRIMERO: habilitar SSE por hardware. El kernel se compila con
    // +sse2 (lo exige la cripto de sunset) y el bootloader lo deja
    // deshabilitado; cualquier instrucción XMM antes de esto falla.
    arch::sse::enable();
    #[cfg(any(feature = "legacy-qemu-boot", feature = "legacy-jitter-qemu-boot"))]
    if !qemu::bajo_hypervisor() {
        // This kernel is for a disposable VM only, never touch hardware.
        x86_64::instructions::interrupts::disable();
        loop { x86_64::instructions::hlt(); }
    }
    if cfg!(feature = "legacy-fpu-probe") {
        #[cfg(feature = "legacy-fpu-probe")]
        {
            x86_64::instructions::interrupts::disable();
            // The test image must never continue into modern userspace,
            // disk initialization or entropy-consuming services.
            if !qemu::bajo_hypervisor() {
                loop { x86_64::instructions::hlt(); }
            }
            arch::fpu::probe_fx();
            println!("LEGACY_FPU_PROBE_FXSAVE_OK");
            qemu::exit(qemu::ExitCode::Success);
        }
    }
    #[cfg(feature = "v12-ota")]
    ota_boot_identity::capture(boot_info);

    println!("soso {} ({})", version::version(), version::build());
    #[cfg(all(feature="v12-test-ota-guest-write",feature="v12-test-ota-kernel-generation-b"))]
    println!("V12_A2_TEST_KERNEL_B");
    #[cfg(all(feature="v12-test-ota-guest-write",not(feature="v12-test-ota-kernel-generation-b")))]
    println!("V12_A2_TEST_KERNEL_A");
    // Runtime address of a known ELF symbol, for offline PIE symbolization.
    // No fixed load address assumption: the bootloader can relocate the kernel.
    println!("SOSO_KERNEL_SYMBOL kernel_main={:#x}", kernel_main as *const () as u64);

    // Copiar RSDP y framebuffer antes de que mm::init tome boot_info.
    let rsdp = match boot_info.rsdp_addr {
        bootloader_api::info::Optional::Some(r) => Some(r),
        _ => None,
    };
    let fb: Option<(u64, FrameBufferInfo)> = match &mut boot_info.framebuffer {
        bootloader_api::info::Optional::Some(fb) => {
            let info = fb.info();
            let start = fb.buffer_mut().as_mut_ptr() as u64;
            Some((start, info))
        }
        _ => None,
    };

    arch::init();
    mm::init(boot_info);
    arch::percpu::log_lock_diag_anchor();

    if let Some((start, info)) = fb {
        drivers::fb::init(start, info);
        if let Some((w, h, mapped_h, stride, bpp, cell)) = drivers::fb::info_log() {
            klogln!("fb: {w}x{h} mapped_h={mapped_h} stride={stride} bpp={bpp} cell={cell}px");
        }
        if let Some((grados, lw, lh)) = drivers::fb::rot_log() {
            klogln!("fb: rot={grados} consola {lw}x{lh}");
        }
        // Tipo de memoria del GOP: sin WC cada scroll en placa son millones
        // de stores UC serializados (ROG 2026-09-11).
        match drivers::fb::mem_log() {
            Some((phys, Some(n))) => klogln!("fb: fís=0x{phys:x} WC {n} páginas"),
            Some((phys, None)) => klogln!("fb: fís=0x{phys:x} sin WC (PAT no disponible)"),
            None => {}
        }
    }
    #[cfg(feature = "legacy-hardware-probe")]
    legacy_hardware_inventory(rsdp);
    #[cfg(feature = "legacy-jitter-probe")]
    jitter_probe::run();
    drivers::scanout::boot_log();

    // En placa sin COM1 la consola es sólo el framebuffer y el teclado PS/2.
    if drivers::serial::present() {
        klogln!("serial: COM1 0x3F8 presente");
    } else {
        klogln!("serial: COM1 0x3F8 ausente (consola = framebuffer + PS/2)");
    }

    klogln!(
        "memoria: {} MiB libres tras el heap",
        mm::FRAME_ALLOC.get().unwrap().lock().free_frames() * 4096 / (1024 * 1024)
    );

    // Checkpoints «boot:»: en hardware real sin serie, la pantalla es la única
    // traza; el último marcador visible acota dónde se colgó el arranque.
    println!("boot: memtest");
    mm::memtest::run();
    if mm::heap::debug_enabled() {
        println!("boot: heap audit (SOSO_HEAP_DEBUG)");
        mm::heap::audit("post-memtest");
    }

    // Autotests rápidos de arranque: heap e IDT.
    let cuadrados: Vec<u64> = (1..=10).map(|n| n * n).collect();
    assert_eq!(cuadrados.last(), Some(&100));
    x86_64::instructions::interrupts::int3();

    // ACPI (MADT/MCFG) → IOAPIC → APs. Sin RSDP: monocore + ECAM fallback.
    println!("boot: acpi/smp");
    match rsdp {
        Some(r) => {
            arch::acpi::init(r);
            arch::ioapic::init();
            arch::smp::init(r);
        }
        None => klogln!("smp: sin RSDP del bootloader; monocore"),
    }

    // Reloj fino, antes de que nadie mida o espere. El tick va a 1 kHz, así que
    // sin esto la unidad más pequeña de tiempo del kernel son 1 ms: los bucles
    // de espera de la GPU pagaban un tick entero por lanzamiento y el matvec
    // residente salía a 137 ms/capa (2026-08-02).
    println!("boot: tsc");
    arch::tsc::calibrate();
    #[cfg(feature = "tpm-probe")]
    drivers::tpm::probe();
    // Los APs ya tienen timer LAPIC. La BSP seguía atada al IRQ0; si el PIT
    // no avanza no hay preempción ni `pit::tick` y Ctrl-C no corta un `ask`
    // en marcha. El timer LAPIC no pasa por IOAPIC (x2APIC sin remap).
    if arch::pit::ticks() == 0 {
        // Este vector no sólo desaloja: también es el único punto donde se
        // sondea la pila de red cuando llega a usuario. Va al mismo `HZ` que
        // el PIT para que un paquete no espere más de 1 ms.
        arch::apic::timer_periodico(arch::pit::HZ as u32);
        klogln!("apic: timer BSP (IRQ0 mudo) a {} Hz", arch::pit::HZ);
    }
    arch::rtc::init();

    #[cfg(feature = "v12-test-measured-boot")]
    drivers::tpm::measured_boot_fixture();

    // RAM-only crypto fixture terminates before storage discovery or mounts.
    #[cfg(feature = "v12-test-encrypted-ram")]
    encrypted_catalog_test::run();

    // Antes de PCI y de cualquier DMA: si el firmware dejó el IOMMU AMD-Vi
    // traduciendo, los descriptores que programemos se abortarían en silencio.
    println!("boot: iommu");
    arch::iommu::init();

    println!("boot: pci");
    drivers::pci::init_ecam();
    drivers::pci::init();
    #[cfg(feature = "legacy-ehci-probe")]
    {
        x86_64::instructions::interrupts::disable();
        let ok = drivers::ehci::probe();
        if crate::qemu::bajo_hypervisor() {
            crate::qemu::exit(if ok { crate::qemu::ExitCode::Success } else { crate::qemu::ExitCode::Failed });
        }
        loop { x86_64::instructions::hlt(); }
    }
    #[cfg(feature = "legacy-ehci-storage-probe")]
    {
        x86_64::instructions::interrupts::disable();
        println!("LEGACY_EHCI_STORAGE_START");
        drivers::usb_storage::init();
        let ok = drivers::ehci::storage_probe();
        if crate::qemu::bajo_hypervisor() {
            crate::qemu::exit(if ok { crate::qemu::ExitCode::Success } else { crate::qemu::ExitCode::Failed });
        }
        loop { x86_64::instructions::hlt(); }
    }
    #[cfg(feature = "legacy-qemu-entropy")]
    entropy::init_virtual();
    #[cfg(feature = "legacy-jitter-qemu-boot")]
    entropy::init_jitter_qemu();
    #[cfg(any(feature = "legacy-qemu-boot", feature = "legacy-jitter-qemu-boot"))]
    {
        if entropy::word().is_err() {
            println!("LEGACY_QEMU_ENTROPY_REQUIRED");
            qemu::exit(qemu::ExitCode::Failed);
        }
        println!("LEGACY_QEMU_ENTROPY_READY");
        println!("LEGACY_QEMU_CPUS={}", arch::smp::CPUS_ONLINE.load(core::sync::atomic::Ordering::Acquire));
    }
    #[cfg(feature = "drv-nvme")]
    {
        println!("boot: nvme");
        drivers::nvme::init();
    }
    // Before any other storage driver, and always before any user code.
    #[cfg(feature = "v12-encrypted-root")]
    drivers::encrypted_root::boot();
    // Dedicated fixture exits before any other storage driver or mount.
    #[cfg(feature = "storage-pool-nvme-test")]
    drivers::pool_test::run();
    #[cfg(feature = "drv-virtio-blk")]
    {
        println!("boot: virtio-blk");
        drivers::virtio_blk::init();
    }
    #[cfg(feature = "drv-usb")]
    {
        println!("boot: usb");
        drivers::usb_storage::init();
    }
    #[cfg(feature = "drv-live-disk")]
    {
        println!("boot: live-disk");
        drivers::live_disk::init();
        #[cfg(feature = "legacy-ehci-qemu-boot")]
        {
            let usb = drivers::live_disk::backend()
                == Some(drivers::live_disk::LiveBackend::Usb)
                && drivers::ehci::present();
            if usb {
                println!("LEGACY_EHCI_BOOT_BACKEND_USB");
            } else {
                println!("LEGACY_EHCI_BOOT_BACKEND_REJECTED");
                qemu::exit(qemu::ExitCode::Failed);
            }
        }
        drivers::updslot::detect_layout();
        // La identidad decide a dónde van los logs, así que se lee antes que
        // el log FAT y antes de montar sosofs.
        drivers::modo::init();
        drivers::fatlog::init();
        drivers::drvlog::init();
        drivers::bootreq::init();
        drivers::updslot::init();
        drivers::wificonf::init();
    }
    println!("boot: kbd");
    drivers::kbd::init();
    drivers::mouse::init();
    drivers::hid_i2c::init();
    #[cfg(feature = "drv-live-disk")]
    drivers::fatlog::flush_checkpoint();
    #[cfg(feature = "drv-hda")]
    {
        println!("boot: hda");
        drivers::hda::init();
    }
    // Antes que lxdde: el bring-up GSP pide sus blobs por VFS
    // (`lx_request_firmware` → `/lib/firmware/…`) y sin montar falla en fw_loading.
    println!("boot: fs");
    fs::init();
    // Logs nativos en cuanto hay sosofs y **antes** del bring-up de firmware:
    // lo capturado en RAM desde el primer `println!` se vuelca aquí, que es lo
    // que hace útil el fichero cuando el arranque siguiente no llega tan lejos.
    if !task::v12_io::root_candidate() { drivers::logfs::init(); }
    // Recuperador de actualizaciones: **antes** de cargar firmware de `/lib` y
    // de arrancar `/bin/init`. Si una actualización se quedó a medias, nadie
    // puede consumir un `/lib` mezclado ni ejecutar un `/bin/init` que quizá
    // sea el nuevo con el resto viejo.
    #[cfg(feature = "v12-ota")]
    drivers::espnativa::preparar();
    #[cfg(feature = "drv-live-disk")]
    let pareja_coherente = drivers::txnaplica::recuperar();
    #[cfg(not(feature = "drv-live-disk"))]
    let pareja_coherente = true;
    #[cfg(feature = "v12-installed-root")]
    drivers::conversion::check_mounted(pareja_coherente);
    if !pareja_coherente && task::v12_io::root_test() {
        task::v12_io::quarantine_ota_root();
        println!("V12_OTA_ROOT_QUARANTINED");
    }
    if pareja_coherente && task::v12_io::root_candidate() { drivers::logfs::init(); }
    // Antes de lxdde: mientras espera al firmware de la WiFi sondea la red, y
    // eso arranca ya el servidor SSH. Sin las claves leídas se inventaba una
    // identidad y no autorizaba a nadie en todo el arranque.
    net::ssh::set_v12_boot_allowed(pareja_coherente || cfg!(feature = "v12-ssh-rescue"));
    net::ssh::load_v12_boot_credentials();
    #[cfg(feature="v12-installed-root")]
    if pareja_coherente { fs::mount_candidate_models(); }
    #[cfg(feature="lxdde")]
    task::v12_io::admit_firmware_at_boot(pareja_coherente);
    #[cfg(feature = "drv-live-disk")]
    drivers::fatlog::flush_checkpoint();
    println!("boot: ethernet");
    #[cfg(feature = "lxdde")]
    {
        let modes = lxdde_modes();
        if !modes.is_off() {
            lxdde::init(modes);
            // La línea del arranque sale antes de la GPU y no puede saber si hay
            // head de NVDisplay; ésta es la que vale para el escritorio.
            drivers::scanout::boot_log();
        }
        // Sin la feature de GPU (perfil Steam Deck: lxdde sólo para el WiFi) no existe el
        // módulo `nvidia_probe`.
        #[cfg(feature = "drv-gpu-nvidia")]
        if modes.nouveau {
            drivers::nvidia_probe::init();
        }
        // Sólo el puerto lxdde e1000e compite por este chip; el iwlwifi es
        // otro dispositivo, y gatear también por él dejaba la ethernet sin
        // arrancar en el live (iwlwifi siempre activo ahí).
        if !modes.e1000e {
            #[cfg(feature = "drv-e1000e")]
            let _ = drivers::e1000e::init();
        }
    }
    #[cfg(all(not(feature = "lxdde"), feature = "drv-e1000e"))]
    let _ = drivers::e1000e::init();
    #[cfg(feature = "drv-live-disk")]
    drivers::fatlog::flush_checkpoint();
    #[cfg(feature = "drv-gpu-nvidia")]
    {
        println!("boot: gpu");
        drivers::gpu::init();
        drivers::nvidia_probe::init();
        drivers::nvidia_compute::init();
    }
    #[cfg(feature = "drv-live-disk")]
    drivers::fatlog::flush_checkpoint();
    #[cfg(feature = "drv-rtl8169")]
    let _ = drivers::rtl8169::init();
    println!("boot: red");
    net::init();
    #[cfg(feature = "drv-live-disk")]
    drivers::fatlog::flush_checkpoint();
    #[cfg(feature = "lxdde")]
    if lxdde_modes().iwlwifi && crate::lxdde::wifi_alive() {
        let rc = net::wifi_wpa::autoconnect();
        if rc == 0 {
            net::on_wifi_connected();
            println!("wifi: conectado (autoconnect)");
        }
    }
    // Autodescubrimiento: informe parseable en serie; en live también en ESP.
    // En NVMe instalado se omite si `/etc/soso-hw` coincide con el bus actual.
    #[cfg(feature = "drv-live-disk")]
    {
        if drivers::hw_inv::debe_informar() {
            drivers::registry::print_hwscan();
            let _ = drivers::drvlog::flush();
            if pareja_coherente { drivers::hw_inv::guardar(); }
        } else {
            klogln!("hwscan: inventario sin cambios");
        }
    }
    #[cfg(not(feature = "drv-live-disk"))]
    drivers::registry::print_hwscan();
    println!("boot: task");
    #[cfg(feature = "drv-live-disk")]
    drivers::fatlog::flush_checkpoint();
    task::init();

    #[cfg(any(feature = "legacy-qemu-boot", feature = "legacy-jitter-qemu-boot"))]
    {
        // The isolated fixture must have been constructed for this profile.
        // Never start ordinary init, the installer or an OTA trial.
        let marker = vfs::resolve("/etc/legacy-qemu-fixture").ok()
            .and_then(|ino| vfs::read_file(ino).ok());
        if marker.as_deref() != Some(b"legacy-qemu-fixture-v1\n") || !pareja_coherente {
            println!("LEGACY_QEMU_FIXTURE_REJECTED");
            qemu::exit(qemu::ExitCode::Failed);
        }
        match task::spawn("/bin/init", "legacy-acceptance", 0) {
            Ok(pid) => {
                println!("LEGACY_QEMU_INIT={pid}");
                task::schedule();
            }
            Err(e) => {
                println!("LEGACY_QEMU_INIT_FAILED {e}");
                qemu::exit(qemu::ExitCode::Failed);
            }
        }
    }

    #[cfg(feature = "v12-encrypted-root")]
    if task::v12_io::encrypted_root() { drivers::encrypted_root::launch_init(); }

    #[cfg(any(feature = "v12-test-root", feature = "v12-root"))]
    if task::v12_io::root_test() {
        if !pareja_coherente {
            println!("V12_ROOT_INIT_BLOCKED: incoherent kernel/rootfs update");
            kshell::run();
        }
        // The candidate boots the actual init entry point, but remains
        // unprivileged until V3 defines and validates service capability
        // admission. The installed GPT candidate is explicitly opted in,
        // with only the certified root partition writable. Models and OTA
        // recovery remain disabled until their own acceptance tests pass.
        let arg = if cfg!(feature = "v12-test-crash") { "v12-root-crash" }
            else if cfg!(feature="v12-test-overlay") {"v12-root-overlay"}
            else if cfg!(feature="v12-test-namespace") {"v12-root-namespace"}
            else if task::v12_io::root_candidate() { "v12-candidate" }
            else if task::v12_io::root_write_test() { "v12-root-write" }
            else { "v12-root" };
        match task::spawn("/bin/init", arg, 0) {
            Ok(pid) => {
                println!("V12_ROOT_TEST_INIT_STARTED {pid}");
                // Keep init as the first user process (PID 1). The probe
                // does not inherit init's descriptors or capabilities.
                #[cfg(feature="v12-test-desktop")]
                if task::v12_io::root_candidate() {
                    let mode = if cfg!(feature="v12-test-desktop-apps") { "--prueba-v12" } else { "--fotograma" };
                    match task::spawn("/bin/soso-wm", mode, 0) {
                        Ok(pid) => println!("V12_DESKTOP_TEST_STARTED {pid}"),
                        Err(e) => println!("V12_DESKTOP_TEST_REJECTED {e}"),
                    }
                }
                #[cfg(all(feature="v12-a1-desktop", not(feature="v12-test-desktop")))]
                if task::v12_io::root_candidate() {
                    // The desktop itself never gets the GPU: only the exact
                    // compositor it asks for does (task/elevacion.rs).
                    match task::spawn("/bin/soso-wm", "", 0) {
                        Ok(pid) => println!("V12_A1_DESKTOP_STARTED {pid}"),
                        Err(e) => println!("V12_A1_DESKTOP_REJECTED {e}"),
                    }
                }
                task::schedule();
            }
            Err(e) => {
                println!("V12_ROOT_TEST_INIT_FAILED {e}");
                // An update whose init does not even start can never be
                // accredited. The next boot rolls it back: do not wait for
                // somebody to switch the machine off.
                #[cfg(feature = "v12-ota")]
                if task::v12_io::a2_trial_admitted() {
                    println!("V12_OTA_A2_TRIAL_HOPELESS_REBOOTING");
                    arch::power::solicitar(true);
                }
            }
        }
        kshell::run();
    }

    // Si hay un init de usuario, arranca en ring 3; si no, kernel-shell.
    // Con una pareja kernel/rootfs incoherente no se lanza nada de usuario:
    // se queda en la consola de emergencia para diagnosticar.
    let hay_init = pareja_coherente && crate::vfs::resolve("/bin/init").is_ok();
    if !pareja_coherente {
        println!("init: no arranco con una actualización a medias — usa el USB live");
    }
    if hay_init {
        match task::spawn("/bin/init", "", 0) {
            Ok(pid) => {
                println!("task: /bin/init lanzado (pid {pid})");
                task::schedule();
            }
            Err(e) => println!("task: fallo lanzando /bin/init (errno {e})"),
        }
    } else {
        println!("init: sin /bin/init — ¿live sin montar? (busca «live:» / «usb:» arriba)");
    }
    kshell::run();
}

#[cfg(feature = "lxdde")]
fn lxdde_modes() -> lxdde::LxddeModes {
    lxdde::LxddeModes::from_env()
}

extern "sysv64" fn panic_print_shim(info: u64, _b: u64) -> u64 {
    let info = unsafe { &*(info as *const PanicInfo<'_>) };
    println!("\n!!! panic: {info}");
    0
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    use core::sync::atomic::{AtomicBool, Ordering};
    static EN_PANICO: AtomicBool = AtomicBool::new(false);
    x86_64::instructions::interrupts::disable();
    // Panic anidado (p. ej. fallo formateando el mensaje): salir sin imprimir
    // para no girar sobre un lock ya tomado.
    if EN_PANICO.swap(true, Ordering::SeqCst) {
        qemu::exit(qemu::ExitCode::Failed);
    }
    // Los locks de consola pueden estar tomados por el contexto interrumpido;
    // sin soltarlos el panic no llegaría ni a la serie ni a la pantalla.
    unsafe { drivers::serial::SERIAL1.force_unlock() };
    unsafe { drivers::fb::force_unlock() };
    unsafe { drivers::logbuf::force_unlock() };
    // Imprimir con rsp realineado: un panic desde un handler x86-interrupt
    // con código de error llega con rsp%16==8 y el fmt puede hacer movaps.
    arch::interrupts::con_rsp_alineado(
        panic_print_shim,
        info as *const PanicInfo<'_> as u64,
        0,
    );
    // El volcado del log va por el disco live (USB en placa): si el panic saltó
    // con ese candado cogido, sin soltarlo el flush gira para siempre y el
    // pendrive se queda con el log del arranque anterior.
    #[cfg(feature = "drv-usb")]
    unsafe {
        drivers::usb_storage::force_unlock()
    };
    #[cfg(feature = "drv-live-disk")]
    let _ = drivers::fatlog::flush();
    // Un solo intento, y sólo si nadie tiene el FS tomado: ver `logfs`.
    drivers::logfs::drenar_si_seguro();
    qemu::exit(qemu::ExitCode::Failed);
}


#[cfg(all(feature = "legacy-hardware-probe", any(feature = "legacy-qemu-boot", feature = "legacy-fpu-probe", feature = "v12-ota")))]
compile_error!("legacy hardware inventory must be built independently");
#[cfg(all(feature = "legacy-jitter-probe", any(feature = "legacy-hardware-probe", feature = "legacy-qemu-boot", feature = "legacy-qemu-entropy", feature = "legacy-fpu-probe", feature = "v12-ota", feature = "drv-all")))]
compile_error!("legacy jitter probe must be built independently");
#[cfg(all(feature = "legacy-jitter-qemu-boot", any(feature = "legacy-qemu-boot", feature = "legacy-qemu-entropy", feature = "legacy-jitter-probe", feature = "legacy-hardware-probe", feature = "legacy-fpu-probe", feature = "v12-ota", feature = "drv-all")))]
compile_error!("legacy jitter QEMU fixture must be built independently");
#[cfg(all(feature = "legacy-ehci-probe", any(feature = "legacy-qemu-boot", feature = "legacy-qemu-entropy", feature = "legacy-jitter-probe", feature = "legacy-hardware-probe", feature = "legacy-jitter-qemu-boot", feature = "legacy-fpu-probe", feature = "legacy-ehci-storage-probe", feature = "v12-ota", feature = "drv-all")))]
compile_error!("legacy EHCI probe must be built independently");
#[cfg(all(feature = "legacy-ehci-storage-probe", any(feature = "legacy-qemu-boot", feature = "legacy-qemu-entropy", feature = "legacy-jitter-probe", feature = "legacy-hardware-probe", feature = "legacy-jitter-qemu-boot", feature = "legacy-fpu-probe", feature = "legacy-ehci-probe", feature = "v12-ota", feature = "drv-all")))]
compile_error!("legacy EHCI storage probe must be built independently");
#[cfg(all(feature = "legacy-ehci-qemu-boot", any(feature = "legacy-qemu-boot", feature = "legacy-qemu-entropy", feature = "legacy-jitter-probe", feature = "legacy-hardware-probe", feature = "legacy-fpu-probe", feature = "legacy-ehci-probe", feature = "legacy-ehci-storage-probe", feature = "v12-ota", feature = "drv-all")))]
compile_error!("legacy EHCI QEMU fixture must be built independently");

/// Stop before SMP, IOMMU, PCI BAR sizing, disk/USB drivers, entropy and
/// networking. The physical report remains visible after the final HLT.
#[cfg(feature = "legacy-hardware-probe")]
fn legacy_hardware_inventory(rsdp: Option<u64>) -> ! {
    x86_64::instructions::interrupts::disable();
    let f = core::arch::x86_64::__cpuid(1);
    println!("LEGACY_HW_PROBE: read-only inventory; no disks mounted");
    println!("LEGACY_HW_CPU eax={:08x} sse42={} rdrand={} avx={}",
        f.eax, (f.ecx >> 20) & 1, (f.ecx >> 30) & 1, (f.ecx >> 28) & 1);
    let fb_ok = if let Some((w, h, mapped_h, stride, bpp, _)) = drivers::fb::info_log() {
        println!("LEGACY_HW_FRAMEBUFFER={w}x{h} stride={stride} bpp={bpp}");
        w > 0 && h > 0 && mapped_h > 0 && stride >= w && bpp > 0
    } else {
        println!("LEGACY_HW_FRAMEBUFFER=absent");
        false
    };
    if let Some(r) = rsdp { arch::acpi::init(r); }
    // Table presence is only a firmware hint: it does not prove that a TPM
    // is enabled, usable, or provides trusted entropy. Do not touch it here.
    let tcpa = arch::acpi::tabla_bytes(b"TCPA").is_some();
    let tpm2 = arch::acpi::tabla_bytes(b"TPM2").is_some();
    println!("LEGACY_HW_TPM_TABLES TCPA={} TPM2={}", tcpa as u8, tpm2 as u8);
    // AML byte matches are leads only, not evaluated ACPI device objects.
    let mut pnp = false;
    let mut msft = false;
    for sig in [b"DSDT", b"SSDT"] {
        arch::acpi::each_table(sig, |aml| {
            pnp |= aml.windows(7).any(|s| s == b"PNP0C31")
                || aml.windows(5).any(|s| s == [0x0c, 0x41, 0xd0, 0x0c, 0x31]);
            msft |= aml.windows(8).any(|s| s == b"MSFT0101");
        });
    }
    println!("LEGACY_HW_TPM_AML PNP0C31={} MSFT0101={}", pnp as u8, msft as u8);
    let (storage, usb, gpu) = drivers::pci::legacy_readonly_inventory();
    println!("LEGACY_HW_COUNTS storage={storage} usb={usb} gpu={gpu}");
    let ok = fb_ok && storage != 0 && gpu != 0;
    if ok { println!("LEGACY_HW_PROBE_COMPLETE"); }
    else { println!("LEGACY_HW_PROBE_INCOMPLETE"); }
    println!("No disk writes. Power off to finish.");
    if qemu::bajo_hypervisor() {
        qemu::exit(if ok { qemu::ExitCode::Success } else { qemu::ExitCode::Failed });
    }
    loop { x86_64::instructions::hlt(); }
}
