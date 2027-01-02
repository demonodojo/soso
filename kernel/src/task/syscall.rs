//! Entrada de syscalls (instrucción `syscall` → MSRs STAR/LSTAR/SFMASK)
//! y despacho de las 14 llamadas de soso.
//!
//! Contrato con el usuario (ver soso-abi): nº en rax, args en
//! rdi/rsi/rdx/r10, retorno en rax (negativo = -errno). El kernel preserva
//! rsp y los callee-saved; el resto quedan clobber.

use super::addrspace::{BRK_MAX, USER_MAX};
use super::pipe;
use super::{Context, Fd, FD_NUMBER_BOUND, State};
use crate::arch::gdt;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::arch::naked_asm;
use soso_abi as abi;
use sosofs::FsError;
use x86_64::VirtAddr;
use x86_64::registers::model_specific::{Efer, EferFlags, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;

pub fn init_msrs() {
    let s = gdt::selectors();
    unsafe {
        Efer::update(|f| {
            f.insert(EferFlags::SYSTEM_CALL_EXTENSIONS);
            f.insert(EferFlags::NO_EXECUTE_ENABLE);
        });
        Star::write(s.ucode, s.udata, s.kcode, s.kdata).expect("layout GDT inválido para STAR");
        LStar::write(VirtAddr::new(syscall_entry as *const () as u64));
        // La CPU limpia estos flags al entrar: interrupciones fuera hasta
        // que la pila de kernel esté puesta.
        SFMask::write(
            RFlags::INTERRUPT_FLAG
                | RFlags::TRAP_FLAG
                | RFlags::DIRECTION_FLAG
                | RFlags::ALIGNMENT_CHECK,
        );
    }
}

/// Como `init_msrs` pero para un AP: STAR/SFMASK son iguales (mismo GDT
/// compartido), solo cambia LSTAR — apunta a `ap_syscall_entry`, que usa la
/// pila/scratch de ESTE core vía GS en vez de los símbolos fijos de la BSP
/// (`gdt::KSTACK`/`USER_RSP_SCRATCH`, que reventarían si dos cores
/// syscalleasen a la vez).
pub fn init_msrs_ap() {
    let s = gdt::selectors();
    unsafe {
        Efer::update(|f| {
            f.insert(EferFlags::SYSTEM_CALL_EXTENSIONS);
            f.insert(EferFlags::NO_EXECUTE_ENABLE);
        });
        Star::write(s.ucode, s.udata, s.kcode, s.kdata).expect("layout GDT inválido para STAR");
        LStar::write(VirtAddr::new(ap_syscall_entry as *const () as u64));
        SFMask::write(
            RFlags::INTERRUPT_FLAG
                | RFlags::TRAP_FLAG
                | RFlags::DIRECTION_FLAG
                | RFlags::ALIGNMENT_CHECK,
        );
    }
}

/// Marco que syscall_entry deja en la pila (campos en orden de memoria
/// ascendente = push inverso).
#[repr(C)]
pub struct SyscallFrame {
    pub r10: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub nr: u64,
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub user_rsp: u64,
    pub rflags: u64,
    pub rip: u64,
    /// `r9` y `r8` se apilan los primeros (la syscall los preserva); sólo
    /// hacen falta para armar el contexto completo al entregar una señal.
    pub r9: u64,
    pub r8: u64,
}

static mut USER_RSP_SCRATCH: u64 = 0;

#[unsafe(naked)]
extern "C" fn syscall_entry() {
    naked_asm!(
        // rcx = rip de usuario, r11 = rflags; rsp aún es el del usuario.
        // `r8` y `r9` también: la instrucción `syscall` sólo clobbea rcx y
        // r11, y el asignador deja la alineación viva en `r8` a través de
        // ella. Si el kernel los pisa, el puntero devuelto se desalinea y
        // el `memset` siguiente escribe fuera del mapeo.
        "mov [rip + {scratch}], rsp",
        "lea rsp, [rip + {kstack}]",
        "add rsp, {size}",
        "push r8",
        "push r9",
        "push rcx",
        "push r11",
        "push [rip + {scratch}]",
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rax",
        "push rdi",
        "push rsi",
        "push rdx",
        "push r10",
        // `cld` **antes de llamar a Rust**. La CPU limpia TF, NT, RF, VM e IF
        // al entrar por una puerta de interrupción, pero **no DF**: si ring 3
        // corría con DF=1, el kernel hereda la bandera y todo `rep movs`/
        // `rep stos` —o sea `memcpy` y `memset`— copia hacia atrás. Linux hace
        // este mismo `cld` en sus rutas de entrada por esta razón exacta.
        "cld",
        "mov rdi, rsp",
        // 16 pushes (128 B) desde el tope alineado dejan rsp%16==0 antes
        // del call, que es lo que la ABI pide (dispatch entra con %16==8).
        "sti", // con la pila puesta ya pueden entrar ticks
        "call {dispatch}",
        "cli",
        // Linux x86-64 preserves all argument registers across SYSCALL.
        // Leave the saved user RSP on the kernel stack until the final load:
        // using RDX as a stack-switch scratch corrupts libc's live values.
        "pop r10",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "add rsp, 8", // nr (RAX already holds the result)
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "mov r11, [rsp + 8]",
        "mov rcx, [rsp + 16]",
        "mov r9, [rsp + 24]",
        "mov r8, [rsp + 32]",
        "mov rsp, [rsp]",
        "sysretq",
        scratch = sym USER_RSP_SCRATCH,
        kstack = sym gdt::KSTACK,
        size = const gdt::KSTACK_SIZE,
        dispatch = sym dispatch,
    )
}

/// Como `syscall_entry` pero para un AP: el rsp de usuario y la pila de
/// kernel se leen de los campos por-CPU (GS), no de `USER_RSP_SCRATCH`/
/// `gdt::KSTACK` — dos cores en syscall a la vez no pueden pisarse. El
/// cuerpo (`dispatch`) es el mismo: `SyscallFrame` tiene idéntico layout.
#[unsafe(naked)]
extern "C" fn ap_syscall_entry() {
    naked_asm!(
        "mov gs:[{scratch}], rsp",
        "mov rsp, gs:[{kstack}]",
        "push r8",
        "push r9",
        "push rcx",
        "push r11",
        "push gs:[{scratch}]",
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rax",
        "push rdi",
        "push rsi",
        "push rdx",
        "push r10",
        // `cld` **antes de llamar a Rust**. La CPU limpia TF, NT, RF, VM e IF
        // al entrar por una puerta de interrupción, pero **no DF**: si ring 3
        // corría con DF=1, el kernel hereda la bandera y todo `rep movs`/
        // `rep stos` —o sea `memcpy` y `memset`— copia hacia atrás. Linux hace
        // este mismo `cld` en sus rutas de entrada por esta razón exacta.
        "cld",
        "mov rdi, rsp",
        "sti",
        "call {dispatch}",
        "cli",
        // Linux x86-64 preserves all argument registers across SYSCALL.
        // Leave the saved user RSP on the kernel stack until the final load:
        // using RDX as a stack-switch scratch corrupts libc's live values.
        "pop r10",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "add rsp, 8", // nr (RAX already holds the result)
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "mov r11, [rsp + 8]",
        "mov rcx, [rsp + 16]",
        "mov r9, [rsp + 24]",
        "mov r8, [rsp + 32]",
        "mov rsp, [rsp]",
        "sysretq",
        scratch = const crate::arch::percpu::OFF_SYSCALL_SCRATCH,
        kstack = const crate::arch::percpu::OFF_KSTACK_TOP,
        dispatch = sym dispatch,
    )
}

/// Contexto para reanudar tras una syscall bloqueante.
/// Linux x86-64 conserva los registros de argumentos también al replanificar.
/// RAX queda inicialmente a cero (resultado por defecto); el despertar puede
/// sustituirlo. RCX/R11 reflejan los clobbers arquitectónicos de SYSCALL.
fn ctx_from_frame(f: &SyscallFrame) -> Context {
    Context {
        r15: f.r15,
        r14: f.r14,
        r13: f.r13,
        r12: f.r12,
        rbp: f.rbp,
        rbx: f.rbx,
        rdi: f.rdi,
        rsi: f.rsi,
        rdx: f.rdx,
        r10: f.r10,
        r8: f.r8,
        r9: f.r9,
        rcx: f.rip,
        r11: f.rflags,
        rip: f.rip,
        rsp: f.user_rsp,
        rflags: f.rflags,
        ..Context::default()
    }
}

/// Native ABI policy for confined processes. New native syscalls are denied
/// until explicitly reviewed. Linux has a separate, restricted dispatcher;
/// never interpret its syscall numbers as native operations.
fn container_native_syscall_allowed(nr: u64) -> bool {
    matches!(nr,
        abi::SYS_EXIT
        | abi::SYS_READ
        | abi::SYS_WRITE
        | abi::SYS_WRITE_TIMEOUT
        | abi::SYS_OPEN
        | abi::SYS_CLOSE
        | abi::SYS_SEEK
        | abi::SYS_STAT
        | abi::SYS_GETDENTS
        | abi::SYS_MKDIR
        | abi::SYS_UNLINK
        | abi::SYS_FLOCK
        | abi::SYS_FTRUNCATE
        | abi::SYS_EXIT_GROUP
        | abi::SYS_SPAWN
        | abi::SYS_WAIT
        | abi::SYS_SBRK
        | abi::SYS_SLEEP_MS
        | abi::SYS_MMAP
        | abi::SYS_MUNMAP
        | abi::SYS_PIPE
        | abi::SYS_SPAWN_IO
        | abi::SYS_CHDIR
        | abi::SYS_GETCWD
        | abi::SYS_THREAD_SPAWN
        | abi::SYS_FUTEX
        | abi::SYS_NCPU
        | abi::SYS_UPTIME_MS
        | abi::SYS_TCP_CONNECT
        | abi::SYS_TCP_LISTEN
        | abi::SYS_TCP_ACCEPT
        | abi::SYS_READ_TIMEOUT
        | abi::SYS_DNS_RESOLVE
        | abi::SYS_GETPID
        | abi::SYS_KILL
        | abi::SYS_SETPGID
        | abi::SYS_SETSID
        | abi::SYS_TCSETPGRP
        | abi::SYS_PTY_OPEN
        | abi::SYS_PTY_RESIZE
        | abi::SYS_TTY_SIZE
        | abi::SYS_ISATTY
        | abi::SYS_ESPERAR
        | abi::SYS_TCP_ADDRS
        | abi::SYS_DUP
        | abi::SYS_UDP_BIND
        | abi::SYS_TCP_SHUTDOWN
        | abi::SYS_UDP_SEND_TO
        | abi::SYS_UDP_RECV_FROM
        | abi::SYS_SIGACTION
        | abi::SYS_SIGRETURN
        | abi::SYS_SIGPROCMASK
        | abi::SYS_SIGPENDING
        | abi::SYS_ALARM
        | abi::SYS_WAITPID
        | abi::SYS_SHM_CREATE
        | abi::SYS_SHM_MAP
        | abi::SYS_SHM_FREE
        | abi::SYS_SHM_GRANT
        | abi::SYS_TCP_PEER_PID
        | abi::SYS_DLOPEN
        | abi::SYS_DLSYM
        | abi::SYS_DLCLOSE
        | abi::SYS_SYMLINK
        | abi::SYS_READLINK
        | abi::SYS_LSTAT
        | abi::SYS_STAT_V12
        | abi::SYS_LINK
        | abi::SYS_CAP_DROP
        | abi::SYS_RESTRICT_SYSCALLS
        | abi::SYS_VERSION
        | abi::SYS_RENAME
        | abi::SYS_TRUNCATE
        | abi::SYS_CLOCK_GETTIME
        | abi::SYS_DUP2
        | abi::SYS_FSTAT
        | abi::SYS_UTIME
        | abi::SYS_FSYNC
        | abi::SYS_SCHED_YIELD
        | abi::SYS_GETRANDOM
        | abi::SYS_SET_TLS
        | abi::SYS_MPROTECT
        | abi::SYS_MREMAP
        | abi::SYS_PWRITE
        | abi::SYS_GETENV
        | abi::SYS_NETINFO
        | abi::SYS_PING
        | abi::SYS_PSLIST
        | 202 | 257 // native compatibility aliases: futex, openat
    ) || (matches!(nr,abi::SYS_CHMOD|abi::SYS_CHOWN) && super::with_current(|p|p.v12_scope.is_some()))
}

/// Explicit permission classes for global resources. No physical-device
/// delegation is supported until object ownership and DMA isolation exist.
#[derive(Clone, Copy)]
enum HostDevice {
    Gpu,
    Audio,
    DisplayInput,
    Wifi,
    DiskRead,
    DiskWrite,
    Firmware,
    Shutdown,
    ModelStore,
    GlobalNetwork,
    KernelLog,
    KernelLogRead,
    HostTelemetry,
}
fn host_device_syscall(nr: u64) -> Option<HostDevice> {
    match nr {
        abi::SYS_GPU_INFO | abi::SYS_GPU_ALLOC | abi::SYS_GPU_MAP | abi::SYS_GPU_READ | abi::SYS_GPU_FREE | abi::SYS_GPU_SUBMIT | abi::SYS_GPU_WAIT => Some(HostDevice::Gpu),
        abi::SYS_AUDIO_OPEN | abi::SYS_AUDIO_READ | abi::SYS_AUDIO_CLOSE => Some(HostDevice::Audio),
        abi::SYS_FB_INFO | abi::SYS_FB_SET_MODE | abi::SYS_FB_PRESENT | abi::SYS_FB_PRESENT_RECT | abi::SYS_FB_KEEPALIVE | abi::SYS_INPUT_POLL => Some(HostDevice::DisplayInput),
        abi::SYS_WIFI_SCAN | abi::SYS_WIFI_STATUS | abi::SYS_WIFI_CONNECT => Some(HostDevice::Wifi),
        abi::SYS_DISK_LIST | abi::SYS_DISK_READ => Some(HostDevice::DiskRead),
        abi::SYS_DISK_WRITE | abi::SYS_DISK_FLUSH | abi::SYS_DISK_RETIRE | abi::SYS_FS_RESIZE => Some(HostDevice::DiskWrite),
        abi::SYS_BOOTREQ_READ | abi::SYS_BOOTREQ_WRITE | abi::SYS_UPD_READ | abi::SYS_UPD_WRITE | abi::SYS_TXN_LOCK | abi::SYS_TXN_CONFIRM | abi::SYS_TXN_ARM_A2 | abi::SYS_TXN_ADMIT => Some(HostDevice::Firmware),
        abi::SYS_HALT => Some(HostDevice::Shutdown),
        abi::SYS_SOM_BEGIN | abi::SYS_SOM_PUT | abi::SYS_SOM_COMMIT | abi::SYS_SOM_ABORT | abi::SYS_SOM_SCRATCH_ALLOC | abi::SYS_SOM_SCRATCH_WRITE | abi::SYS_SOM_SCRATCH_READ | abi::SYS_SOM_SCRATCH_FREE | abi::SYS_SOM_REMOVE => Some(HostDevice::ModelStore),
        abi::SYS_NETCFG => Some(HostDevice::GlobalNetwork),
        abi::SYS_FATLOG_FLUSH => Some(HostDevice::KernelLog),
        abi::SYS_LOG_READ => Some(HostDevice::KernelLogRead),
        abi::SYS_BATERIA | abi::SYS_MEMINFO | abi::SYS_IOSTAT | abi::SYS_FSINFO => Some(HostDevice::HostTelemetry),
        _ => None,
    }
}
/// Namespace and budget administration is a host-only authority. Ordinary
/// descendants inherit their policy and cannot supply new limits.
fn namespace_configuration_allowed() -> bool {
    super::with_current(|p| p.credentials.allows(p.contenedor, super::Capability::ContainerAdmin))
}

fn host_device_allowed(credentials: super::Credentials, contenedor: u64, device: HostDevice) -> bool {
    use super::Capability as C;
    let capability = match device {
        HostDevice::Gpu => C::Gpu,
        HostDevice::Audio => C::Audio,
        HostDevice::DisplayInput => C::DisplayInput,
        HostDevice::Wifi => C::Wifi,
        HostDevice::DiskRead => C::DiskRead,
        HostDevice::DiskWrite => C::DiskWrite,
        HostDevice::Firmware => C::SystemUpdate,
        HostDevice::Shutdown => C::Shutdown,
        HostDevice::ModelStore => C::ModelStore,
        HostDevice::GlobalNetwork => C::NetAdmin,
        HostDevice::KernelLog => C::LogWrite,
        HostDevice::KernelLogRead => C::LogRead,
        HostDevice::HostTelemetry => C::Telemetry,
    };
    credentials.allows(contenedor, capability)
}

// Fixed-size ring: no allocations, user arguments, pathnames or payloads
// in the denial path. Not shared with the user-writable application log.
struct SecurityAudit {
    next: u64,
    records: [abi::SecurityAuditRecord; abi::SECURITY_AUDIT_CAPACITY],
}
static SECURITY_AUDIT: spin::Mutex<SecurityAudit> = spin::Mutex::new(SecurityAudit {
    next: 0,
    records: [abi::SecurityAuditRecord {
        sequence: 0, monotonic_ns: 0, pid: 0, namespace: 0, uid: 0,
        linux_abi: 0, syscall: 0, errno: 0,
    }; abi::SECURITY_AUDIT_CAPACITY],
});
fn audit_denial(pid: u64, namespace: u64, uid: u32, linux: bool, nr: u64, error: i64) {
    let now = crate::time::monotonic_ns();
    let mut audit = SECURITY_AUDIT.lock();
    let Some(sequence) = audit.next.checked_add(1) else { return; };
    let slot = (audit.next % abi::SECURITY_AUDIT_CAPACITY as u64) as usize;
    audit.records[slot] = abi::SecurityAuditRecord {
        sequence, monotonic_ns: now, pid, namespace, uid: u64::from(uid),
        linux_abi: u64::from(linux), syscall: nr, errno: error,
    };
    audit.next = sequence;
}
/// Capability elevation (`SYS_CAP_REQUEST` and its spawn-time decision) is
/// audited for grants as well as denials: `errno == 0` marks a grant. The
/// record has no field for the mask, so it also goes to the kernel log.
pub(super) fn audit_capability(pid: u64, namespace: u64, uid: u32, mask: u64, error: i64) {
    crate::klogln!("capa: pid {} máscara {:#x} → {}", pid, mask,
        if error == 0 { "concedida" } else { "denegada" });
    audit_denial(pid, namespace, uid, false, abi::SYS_CAP_REQUEST, error);
}
fn sys_security_audit_read(index: u64, out: u64) -> Result<u64, i64> {
    if !super::with_current(|p| p.credentials.allows(p.contenedor, super::Capability::SecurityAdmin)) {
        return Err(-abi::EPERM);
    }
    let record = {
        let audit = SECURITY_AUDIT.lock();
        if index >= audit.next.min(abi::SECURITY_AUDIT_CAPACITY as u64) { return Err(-abi::ENOENT); }
        audit.records[((audit.next - 1 - index) % abi::SECURITY_AUDIT_CAPACITY as u64) as usize]
    };
    // All fields are fixed-width integers; no implicit padding or user data.
    let bytes = unsafe { core::slice::from_raw_parts(
        (&record as *const abi::SecurityAuditRecord).cast::<u8>(),
        core::mem::size_of::<abi::SecurityAuditRecord>()) };
    let mut dst = user_slice_mut(out, bytes.len() as u64)?;
    dst.as_mut_slice().copy_from_slice(bytes);
    dst.flush()?;
    Ok(0)
}

/// On a v12 root PID 1 holds no capabilities, yet only PID 1 may accredit the
/// trial it just booted. Admit that single argument-less call instead of
/// granting init SystemUpdate, which would also let it write the ESP and arm.
/// The handler still requires an admitted trial: a converted root, or an
/// update on the disposable fixture. It may also ask, and only ask, whether
/// there is a trial: it decides whether to accredit it. The encrypted root has
/// no trials yet, and there the answer is that there is none.
fn pid1_trial_confirmation(contenedor: u64, nr: u64, a1: u64) -> bool {
    cfg!(any(feature = "v12-installed-root", feature = "v12-encrypted-root"))
        && contenedor == 0 && super::current_pid() == 1
        && (nr == abi::SYS_TXN_CONFIRM || nr == abi::SYS_TXN_LOCK && a1 == abi::TXN_LOCK_ESTADO)
}

extern "C" fn dispatch(f: &mut SyscallFrame) -> i64 {
    super::pty::drenar_cierres();
    drenar_fds_aplazados();
    // ¿Entra alguien con DF puesto? `f.rflags` es el r11 que guardó `syscall`,
    // o sea las banderas **de ring 3**, que el `cld` de la entrada no altera.
    // Aquí es donde se vería un proceso que dejó DF=1: por el temporizador casi
    // nunca se cae dentro de esa ventana.
    if f.rflags & 0x400 != 0 {
        static DF_SYSCALL: core::sync::atomic::AtomicBool =
            core::sync::atomic::AtomicBool::new(false);
        if !DF_SYSCALL.swap(true, core::sync::atomic::Ordering::Relaxed) {
            crate::println!(
                "!!! DF=1 en syscall {}: rip={:#x} rflags={:#x} pid={}",
                f.nr,
                f.rip,
                f.rflags,
                super::current_pid()
            );
        }
    }
    let (a1, a2, a3, a4, a5) = (f.rdi, f.rsi, f.rdx, f.r10, f.r8);
    // Ctrl-C con la shell en marcha (copiando `ask`): no la mata; esta
    // syscall sale con EINTR para que suelte el socket.
    if f.nr != abi::SYS_EXIT && super::tomar_sigint_pendiente() {
        return -abi::EINTR;
    }
    let (linux, contenedor, credentials) = super::with_current(|p|
        (p.space.as_ref().is_some_and(|s|s.is_linux_abi()), p.contenedor, p.credentials));
    let r = if credentials.syscall_restricted(linux, f.nr) {
        audit_denial(super::current_pid(), contenedor, credentials.uid(), linux, f.nr, -abi::EPERM);
        Err(-abi::EPERM)
    } else if linux {
        if contenedor != 0 && !container_linux_syscall_allowed(f.nr) {
            audit_denial(super::current_pid(), contenedor, credentials.uid(), true, f.nr, -abi::ENOSYS);
            Err(-abi::ENOSYS)
        } else { dispatch_linux(f) }
    } else if (host_device_syscall(f.nr)
        .is_some_and(|dev| !host_device_allowed(credentials, contenedor, dev))
        // A fixed, public policy string is not a firmware read capability.
        // Confined namespaces retain the ordinary syscall restrictions.
        && !(contenedor==0 && f.nr==abi::SYS_UPD_READ && matches!(a1,abi::UPD_WHICH_POLICY|abi::UPD_WHICH_CONVERSION))
        // The updater must know whether an update and its undo fit.
        && !(contenedor==0 && f.nr==abi::SYS_FSINFO
            && credentials.allows(contenedor, super::Capability::SystemUpdate))
        && !pid1_trial_confirmation(contenedor, f.nr, a1))
        || (contenedor != 0 && !container_native_syscall_allowed(f.nr))
        || (f.nr == abi::SYS_SECURITY_AUDIT_READ && !credentials.allows(contenedor, super::Capability::SecurityAdmin)) {
        audit_denial(super::current_pid(), contenedor, credentials.uid(), false, f.nr, -abi::EPERM);
        Err(-abi::EPERM)
    } else { match f.nr {
        abi::SYS_EXIT => {
            let code = a1 as u8;
            if code == 101 && a2 != 0 && host_device_allowed(credentials, contenedor, HostDevice::KernelLog) {
                super::panic_current(f.rip, a2);
            }
            super::exit_current(code)
        }
        abi::SYS_READ => sys_read(f, a1, a2, a3),
        abi::SYS_WRITE => sys_write(f, a1, a2, a3),
        abi::SYS_WRITE_TIMEOUT => sys_write_plazo(f, a1, a2, a3, Some(a4)),
        abi::SYS_OPEN => {
            // glibc `close` es la syscall 3 de Linux. Aquí el 3 es
            // `open` (puntero, longitud, flags). Un descriptor cabe
            // bajo el rango de direcciones nativas de código/usuario.
            // Sin esto, cerrar el objeto recién creado se leía como
            // `open` y `user_str` respondía ENAMETOOLONG.
            if a1 < FD_NUMBER_BOUND as u64 {
                sys_close(a1)
            } else {
                sys_open(a1, a2, a3)
            }
        },
        abi::SYS_CLOSE => sys_close(a1),
        abi::SYS_SEEK => sys_seek(a1, a2 as i64, a3),
        abi::SYS_STAT => sys_stat(a1, a2, a3),
        abi::SYS_GETDENTS => sys_getdents(a1, a2, a3),
        abi::SYS_MKDIR => sys_mkdir(a1, a2),
        abi::SYS_UNLINK => sys_unlink(a1, a2),
        abi::SYS_FLOCK => sys_flock(f, a1, a2),
        abi::SYS_FTRUNCATE => sys_ftruncate(a1, a2),
        abi::SYS_EXIT_GROUP => super::exit_group(a1 as u8),
        abi::SYS_SPAWN => sys_spawn(a1, a2, a3, a4),
        abi::SYS_WAIT => sys_wait(f),
        abi::SYS_SBRK => sys_sbrk(a1 as i64),
        abi::SYS_SLEEP_MS => super::block_current(
            ctx_from_frame(f),
            State::Sleeping(crate::arch::pit::uptime_ms().saturating_add(a1)),
        ),
        abi::SYS_HALT => {
            // glibc (el rustc estático enlaza libstdc++) llama
            // `rt_sigprocmask`, syscall 14 de Linux, con r10 = 8 (tamaño
            // del sigset). Aquí el 14 es HALT y `SIG_UNBLOCK` (1) reiniciaba
            // el guest. El `reboot` de soso deja r10 a 0.
            if a4 == 8 {
                Ok(0)
            } else {
                // Primero el rastro: si el GSP o el USB revienta después, el
                // pendrive ya lleva `halt: apagando`. En el ROG el fini iba
                // delante y el panic no llegó al SOSOLOG. `power::solicitar`
                // imprime, vuelca y luego apaga o reinicia.
                crate::arch::power::solicitar(a1 == abi::HALT_REINICIAR);
            }
        }
        abi::SYS_MMAP => sys_mmap(a1, a2, a3, a4),
        abi::SYS_MUNMAP => sys_munmap(a1, a2),
        #[cfg(feature = "drv-gpu-nvidia")]
        abi::SYS_GPU_INFO => sys_gpu_info(a1),
        #[cfg(not(feature = "drv-gpu-nvidia"))]
        abi::SYS_GPU_INFO => Err(-abi::ENOSYS),
        #[cfg(feature = "drv-gpu-nvidia")]
        abi::SYS_GPU_ALLOC => sys_gpu_alloc(a1, a2),
        #[cfg(not(feature = "drv-gpu-nvidia"))]
        abi::SYS_GPU_ALLOC => Err(-abi::ENOSYS),
        #[cfg(feature = "drv-gpu-nvidia")]
        abi::SYS_GPU_MAP => sys_gpu_map(a1, a2, a3),
        #[cfg(not(feature = "drv-gpu-nvidia"))]
        abi::SYS_GPU_MAP => Err(-abi::ENOSYS),
        #[cfg(feature = "drv-gpu-nvidia")]
        abi::SYS_GPU_READ => sys_gpu_read(a1, a2, a3, a4),
        #[cfg(not(feature = "drv-gpu-nvidia"))]
        abi::SYS_GPU_READ => Err(-abi::ENOSYS),
        #[cfg(feature = "drv-gpu-nvidia")]
        abi::SYS_GPU_FREE => crate::drivers::gpu::free(a1).map_err(|e| -e),
        #[cfg(not(feature = "drv-gpu-nvidia"))]
        abi::SYS_GPU_FREE => Err(-abi::ENOSYS),
        #[cfg(feature = "drv-gpu-nvidia")]
        abi::SYS_GPU_SUBMIT => sys_gpu_submit(a1, a2),
        #[cfg(not(feature = "drv-gpu-nvidia"))]
        abi::SYS_GPU_SUBMIT => Err(-abi::ENOSYS),
        #[cfg(feature = "drv-gpu-nvidia")]
        abi::SYS_GPU_WAIT => crate::drivers::gpu::wait_fence(a1).map_err(|e| -e),
        #[cfg(not(feature = "drv-gpu-nvidia"))]
        abi::SYS_GPU_WAIT => Err(-abi::ENOSYS),
        abi::SYS_PIPE => sys_pipe(),
        abi::SYS_SPAWN_IO => sys_spawn_io(a1, a2, a3, a4, a5),
        abi::SYS_CHDIR => sys_chdir(a1, a2),
        abi::SYS_GETCWD => sys_getcwd(a1, a2),
        abi::SYS_THREAD_SPAWN => sys_thread_spawn(a1, a2, a3, a4),
        abi::SYS_FUTEX => sys_futex(f, a1, a2, a3, a4),
        abi::SYS_NCPU => Ok(crate::arch::smp::CPUS_ONLINE.load(
            core::sync::atomic::Ordering::Relaxed,
        ) as u64),
        abi::SYS_UPTIME_MS => Ok(crate::arch::pit::uptime_ms()),
        abi::SYS_TCP_CONNECT => sys_tcp_connect(f, a1, a2),
        abi::SYS_TCP_LISTEN => sys_tcp_listen(a1, a2),
        abi::SYS_TCP_ACCEPT => sys_tcp_accept(f, a1, a2, a3),
        abi::SYS_READ_TIMEOUT => sys_read_timeout(f, a1, a2, a3, a4),
        abi::SYS_MEMINFO => sys_meminfo(a1),
        abi::SYS_IOSTAT => sys_iostat(a1),
        abi::SYS_DISK_LIST => sys_disk_list(a1, a2),
        abi::SYS_DISK_READ => sys_disk_read(a1, a2, a3, a4),
        abi::SYS_DISK_WRITE => sys_disk_write(a1, a2, a3, a4),
        abi::SYS_DISK_FLUSH => crate::drivers::raw_disk::flush(a1).map(|()| 0),
        abi::SYS_DISK_RETIRE => sys_disk_retire(a1, a2, a3, a4),
        abi::SYS_DNS_RESOLVE => sys_dns_resolve(a1, a2, a3),
        abi::SYS_BOOTREQ_WRITE => sys_bootreq_write(a1, a2),
        abi::SYS_BOOTREQ_READ => sys_bootreq_read(a1, a2),
        abi::SYS_SOM_BEGIN => crate::som_import::begin(a1, a2).map(|_| 0),
        abi::SYS_SOM_PUT => crate::som_import::put(a1, a2, a3, a4).map(|_| 0),
        abi::SYS_SOM_COMMIT => crate::som_import::commit().map(|_| 0),
        abi::SYS_SOM_ABORT => crate::som_import::abort().map(|_| 0),
        abi::SYS_SOM_REMOVE => crate::som_import::remove(a1, a2).map(|_| 0),
        abi::SYS_SOM_SCRATCH_ALLOC => crate::som_import::scratch_alloc(a1),
        abi::SYS_SOM_SCRATCH_WRITE => {
            crate::som_import::scratch_write(a1, a2, a3, a4).map(|_| 0)
        }
        abi::SYS_SOM_SCRATCH_READ => {
            crate::som_import::scratch_read(a1, a2, a3, a4).map(|_| 0)
        }
        abi::SYS_SOM_SCRATCH_FREE => crate::som_import::scratch_free().map(|_| 0),
        abi::SYS_GETPID => Ok(super::current_vista()),
        abi::SYS_BOOT_ID => sys_boot_id(),
        abi::SYS_KILL => sys_kill(a1 as i64, a2),
        abi::SYS_SETPGID => sys_setpgid(a1, a2),
        abi::SYS_SETSID => sys_setsid(),
        abi::SYS_TCSETPGRP => sys_tcsetpgrp(a1),
        abi::SYS_WIFI_SCAN => sys_wifi_scan(a1, a2),
        abi::SYS_WIFI_STATUS => sys_wifi_status(a1),
        abi::SYS_WIFI_CONNECT => sys_wifi_connect(a1, a2, a3, a4),
        #[cfg(feature = "drv-hda")]
        abi::SYS_AUDIO_OPEN => sys_audio_open(a1),
        #[cfg(not(feature = "drv-hda"))]
        abi::SYS_AUDIO_OPEN => Err(-abi::ENOSYS),
        #[cfg(feature = "drv-hda")]
        abi::SYS_AUDIO_READ => sys_audio_read(a1, a2, a3),
        #[cfg(not(feature = "drv-hda"))]
        abi::SYS_AUDIO_READ => Err(-abi::ENOSYS),
        #[cfg(feature = "drv-hda")]
        abi::SYS_AUDIO_CLOSE => sys_audio_close(),
        #[cfg(not(feature = "drv-hda"))]
        abi::SYS_AUDIO_CLOSE => Err(-abi::ENOSYS),
        abi::SYS_FB_INFO => sys_fb_info(a1),
        abi::SYS_FB_SET_MODE => sys_fb_set_mode(a1),
        abi::SYS_FB_PRESENT => sys_fb_present(a1, a2),
        abi::SYS_FB_PRESENT_RECT => sys_fb_present_rect(a1, a2, a3, a4),
        abi::SYS_FB_KEEPALIVE => sys_fb_keepalive(a1),
        abi::SYS_INPUT_POLL => sys_input_poll(a1, a2),
        abi::SYS_PTY_OPEN => sys_pty_open(),
        abi::SYS_PTY_RESIZE => sys_pty_resize(a1, a2, a3),
        abi::SYS_TTY_SIZE => sys_tty_size(),
        abi::SYS_ISATTY => sys_isatty(a1),
        abi::SYS_ESPERAR => sys_esperar(f, a1, a2, a3),
        abi::SYS_BATERIA => sys_bateria(a1, a2),
        abi::SYS_TCP_ADDRS => sys_tcp_addrs(a1, a2),
        abi::SYS_DUP => sys_dup(a1),
        abi::SYS_UDP_BIND => sys_udp_bind(a1),
        abi::SYS_TCP_SHUTDOWN => sys_tcp_shutdown(a1),
        abi::SYS_UDP_SEND_TO => sys_udp_send_to(a1, a2, a3, a4),
        abi::SYS_UDP_RECV_FROM => sys_udp_recv_from(f, a1, a2, a3, a4),
        abi::SYS_SIGACTION => sys_sigaction(a1, a2, a3, a4),
        abi::SYS_SIGRETURN => sys_sigreturn(f),
        abi::SYS_SIGPROCMASK => sys_sigprocmask(a1, a2),
        abi::SYS_SIGPENDING => super::with_current(|p| Ok(p.senales.pendientes)),
        abi::SYS_ALARM => sys_alarm(a1),
        abi::SYS_WAITPID => sys_waitpid(f, a1 as i64, a2),
        abi::SYS_SHM_CREATE => sys_shm_create(a1),
        abi::SYS_SHM_MAP => sys_shm_map(a1),
        abi::SYS_SHM_FREE => sys_shm_free(a1),
        abi::SYS_SHM_GRANT => sys_shm_grant(a1, a2),
        abi::SYS_TCP_PEER_PID => sys_tcp_peer_pid(a1),
        abi::SYS_DLOPEN => sys_dlopen(a1,a2),
        abi::SYS_DLSYM => sys_dlsym(a1,a2,a3),
        abi::SYS_DLCLOSE => sys_dlclose(a1),
        abi::SYS_SYMLINK => sys_symlink(a1,a2,a3,a4),
        abi::SYS_READLINK => sys_readlink(a1,a2,a3,a4),
        abi::SYS_LSTAT => sys_lstat(a1,a2,a3),
        abi::SYS_STAT_V12 => sys_stat_v12(a1,a2,a3),
        abi::SYS_OTA_KERNEL_IDENTITY => sys_ota_kernel_identity(a1),
        abi::SYS_LINK => sys_link(a1,a2,a3,a4),
        abi::SYS_VERSION => sys_version(a1, a2),
        abi::SYS_UPD_WRITE => sys_upd_write(a1, a2, a3, a4),
        abi::SYS_UPD_READ => sys_upd_read(a1, a2, a3, a4),
        abi::SYS_RENAME => sys_rename(a1, a2, a3, a4),
        abi::SYS_CHMOD if a3 <= 0o7777 => native_v12_mutation(a1,a2,
            |path| super::v12_io::PathMutation::Chmod(path,a3 as u16)),
        abi::SYS_CHOWN => native_v12_chown(a1,a2,a3,a4,false),
        abi::SYS_CHOWN_ADMIN => native_v12_chown(a1,a2,a3,a4,true),
        abi::SYS_TRUNCATE => sys_truncate(a1, a2, a3),
        abi::SYS_CLOCK_GETTIME => sys_clock_gettime(a1, a2),
        abi::SYS_DUP2 => sys_dup2(a1, a2),
        abi::SYS_FSTAT => sys_fstat(a1, a2),
        abi::SYS_UTIME => sys_utime(a1, a2, a3),
        abi::SYS_FSYNC => sys_fsync(a1),
        abi::SYS_SCHED_YIELD => sys_sched_yield(f),
        abi::SYS_GETRANDOM => sys_getrandom(a1, a2, a3),
        abi::SYS_SET_TLS => sys_set_tls(a1),
        abi::SYS_MPROTECT => sys_mprotect(a1, a2, a3),
        abi::SYS_MREMAP => sys_mremap(a1, a2, a3, a4),
        abi::SYS_PWRITE => sys_pwrite(a1, a2, a3, a4, false),
        abi::SYS_GETENV => sys_getenv(a1, a2, a3, a4),
        abi::SYS_FS_RESIZE => sys_fs_resize(a1, a2, a3),
        abi::SYS_FATLOG_FLUSH => sys_fatlog_flush(a1),
        abi::SYS_LOG_READ => sys_log_read(a1, a2, a3),
        abi::SYS_SECURITY_AUDIT_READ => sys_security_audit_read(a1, a2),
        abi::SYS_CAP_DROP => super::drop_current_capabilities(a1),
        abi::SYS_CAP_REVOKE_CHILD => super::revoke_child_capabilities(a1, a2),
        abi::SYS_CAP_REQUEST => super::request_spawn_capabilities(a1),
        abi::SYS_RESTRICT_SYSCALLS => super::restrict_current_syscalls(a1),
        abi::SYS_NETINFO => sys_netinfo(a1),
        abi::SYS_NETCFG => sys_netcfg(a1, a2, a3),
        abi::SYS_FSINFO => sys_fsinfo(a1),
        abi::SYS_TXN_CONFIRM => sys_txn_confirm(),
        abi::SYS_TXN_ARM_A2 => sys_txn_arm_a2(),
        abi::SYS_TXN_ADMIT => sys_txn_admit(),
        abi::SYS_PING => sys_ping(a1, a2),
        abi::SYS_TXN_LOCK => sys_txn_lock(a1, a2),
        abi::SYS_PSLIST => sys_pslist(a1, a2),
        // glibc (`pthread_once` y el resto de nptl) usa la syscall 202 de
        // Linux. Ese número no es un servicio de soso, así que caía en
        // `ENOSYS` y `__libc_fatal` abortaba. Los argumentos de Linux van
        // (uaddr, op, val, timeout); los de soso van (op, uaddr, val, nwake).
        202 => sys_linux_futex(f, a1, a2, a3, a4),
        // glibc `open`/`openat` usa la syscall 257 de Linux (`openat`).
        // LLVM abre el objeto con ella (`raw_fd_ostream`) y, sin este
        // número, el kernel devolvía ENOSYS: rustc abortaba en
        // `llvm_err` con «Function not implemented» antes de encolar
        // el WorkItem. Los argumentos de Linux son
        // (dirfd, ruta C, flags, mode); soso abre con (ptr, len, flags).
        257 => sys_linux_openat(a1, a2, a3, 0o666),
        _ => Err(-abi::ENOSYS),
    }};
    let ret = match r {
        Ok(v) => v as i64,
        Err(e) => e,
    };
    if super::senal::QUIZA.load(core::sync::atomic::Ordering::Relaxed) {
        al_volver_de_syscall(f, ret);
    }
    ret
}

/// Salida de una syscall con una señal entregable (o el proceso parado): en
/// vez de volver con `sysret`, se guarda el contexto completo —con el
/// resultado en `rax`— y la FPU, y se cede al planificador, que arma el
/// manejador (o no elige al proceso mientras esté parado). No vuelve si hay
/// algo que hacer.
fn al_volver_de_syscall(f: &SyscallFrame, ret: i64) {
    x86_64::instructions::interrupts::disable();
    let me = super::current_pid();
    let mut morir = None;
    let hay = {
        let mut procs = super::PROCS.lock();
        match procs.iter_mut().find(|p| p.pid == me) {
            Some(p) if p.kill_pending => {
                morir = Some(p.kill_code);
                false
            }
            Some(p) if p.senales.detenido || p.senales.entregables() != 0 => {
                // La ABI declara los vectoriales caller-saved, pero x87/MXCSR
                // y lo que el kernel no haya tocado son del usuario.
                unsafe { crate::arch::fpu::save(&mut p.fpu) };
                true
            }
            _ => false,
        }
    };
    if let Some(code) = morir {
        super::exit_current(code);
    }
    if !hay {
        x86_64::instructions::interrupts::enable();
        return;
    }
    let ctx = Context {
        r15: f.r15,
        r14: f.r14,
        r13: f.r13,
        r12: f.r12,
        // `sysret` deja rcx = rip y r11 = rflags.
        r11: f.rflags,
        r10: f.r10,
        r9: f.r9,
        r8: f.r8,
        rdi: f.rdi,
        rsi: f.rsi,
        rbp: f.rbp,
        rbx: f.rbx,
        rdx: f.rdx,
        rcx: f.rip,
        rax: ret as u64,
        rip: f.rip,
        rsp: f.user_rsp,
        rflags: f.rflags,
    };
    super::block_current(ctx, State::Runnable);
}

// ---- acceso a memoria de usuario ----
// Prefaulting is not a permission grant: another thread may change the
// mapping before a copy. Use read_user/write_user for caller buffers so
// the final permission check and physical copy share the page-table lock.

/// Las páginas del rango están mapeadas y con los permisos pedidos. Un solo
/// candado para todo el rango: es el camino rápido y el habitual.
fn range_present(ptr: u64, len: u64, need_write: bool) -> bool {
    super::with_current(|p| p.space.as_ref().unwrap().range_ok(ptr, len, need_write))
}

/// Valida un rango de usuario, **materializando las páginas de `mmap` que el
/// proceso pidió y todavía no ha tocado**.
///
/// Antes esto sólo miraba las tablas, y una región de `mmap` recién creada no
/// tiene páginas hasta que el proceso escribe en ella: cualquier syscall a la que
/// le pases un búfer así contestaba EFAULT aunque el búfer fuese perfectamente
/// legítimo. Lo encontró el camino de GPU (`gpu_read` sobre una página mmap virgen
/// daba -14 sin más explicación), pero el agujero no era de la GPU: le pasa igual a
/// un `read()` con destino en un mmap sin estrenar. Se materializa por el MISMO
/// camino que la falta de página (`handle_mmap_fault`), así que sólo se rellenan
/// páginas dentro de una región declarada y con los permisos que declaró — un
/// puntero inventado sigue siendo EFAULT.
fn user_range_ok(ptr: u64, len: u64, need_write: bool) -> bool {
    user_range_materialize(ptr, len, need_write, MAX_SYSCALL_BUF)
}

/// Techo de un búfer de syscall normal (`read`, `write`, `send`…). Es una guarda
/// de cordura contra longitudes disparatadas, no un límite del hardware.
const MAX_SYSCALL_BUF: u64 = 16 * 1024 * 1024;
/// Largest v12 read or write per call; longer requests are short, as usual.
const V12_IO_MAX: u64 = sosofs::permissions::DESCRIPTOR_IO_MAX as u64;
/// Every write is one transaction. Containers have a budget per transaction,
/// so they keep committing page by page.
fn v12_write_limit() -> u64 {
    if super::current_contenedor() == 0 { V12_IO_MAX } else { 4096 }
}
// Random-access buffers live in the kernel heap, outside user-page quotas.
// Host retains the existing 256 MiB compiler workload ceiling.
fn file_buffer_limit() -> usize {
    if super::current_contenedor() == 0 { 256 * 1024 * 1024 } else { 32 * 1024 * 1024 }
}
fn check_file_buffer(end: u64, limit: usize) -> Result<usize, i64> {
    if end > limit as u64 { return Err(-abi::ENOMEM); }
    Ok(end as usize)
}

/// Techo de las syscalls de transferencia masiva (`gpu_map`, `gpu_read`), donde
/// el tamaño de verdad lo pone el búfer del dispositivo y se comprueba aparte.
///
/// AVERÍA (2026-08-17): estas dos pasaban por el techo de 16 MiB de arriba y
/// **cualquier tensor mayor daba EFAULT**. Los `ffn_up`/`ffn_down` de TinyLlama
/// son 5632×2048 → 44 MiB en f32, así que en la primera capa del primer token
/// `soso-llm` cortaba el offload con «subida de pesos» y parecía avería de la
/// GPU. No se vio antes porque todo lo probado quedaba por debajo:
/// `bench-model` es 1024/3072 (12 MiB) y `attn_q` de TinyLlama son 16 MiB
/// EXACTOS, que pasan por un byte porque la comparación es `>`.
const MAX_BULK_BUF: u64 = 1024 * 1024 * 1024;

/// Materializa y valida un rango de usuario con el techo que le corresponda.
fn user_range_materialize(ptr: u64, len: u64, need_write: bool, max_len: u64) -> bool {
    if len == 0 {
        return true;
    }
    if ptr == 0 || len > max_len || ptr.checked_add(len).is_none_or(|e| e > USER_MAX) {
        return false;
    }
    if range_present(ptr, len, need_write) {
        return true;
    }
    // Camino lento. `handle_mmap_fault` toma `with_current` por su cuenta, así que
    // NO puede llamarse desde dentro del cierre de `range_present`: sería el mismo
    // candado dos veces.
    //
    // Se recorre en tramos de 2 MiB y sólo se baja a página en el tramo que falte:
    // con un tensor de 44 MiB, ir de 4 KiB en 4 KiB eran ~11 000 `with_current`
    // (uno por página) aunque estuviera todo presente menos el final. Y encaja con
    // `handle_mmap_fault`, que en regiones de fichero mapea 2 MiB de una vez.
    const TRAMO: u64 = 2 * 1024 * 1024;
    let fin = ptr + len;
    let mut base = ptr & !(TRAMO - 1);
    while base < fin {
        let tramo_ini = base.max(ptr);
        let tramo_fin = (base + TRAMO).min(fin);
        if !range_present(tramo_ini, tramo_fin - tramo_ini, need_write) {
            let mut page = tramo_ini & !0xfff;
            while page < tramo_fin {
                if !range_present(page, 1, need_write) && !super::handle_mmap_fault(page, need_write)
                {
                    return false;
                }
                page += 4096;
            }
        }
        base += TRAMO;
    }
    range_present(ptr, len, need_write)
}

/// Igual que `user_range_ok` pero para las syscalls de transferencia masiva.
fn user_range_ok_bulk(ptr: u64, len: u64, need_write: bool) -> bool {
    user_range_materialize(ptr, len, need_write, MAX_BULK_BUF)
}

/// Copia de un búfer de usuario. Se suelta al salir de la syscall: antes se
/// `leak`eaba cada copia y el WM, con miles de syscalls por segundo, llenaba la
/// tabla de centinelas del heap en segundos.
pub(crate) fn user_slice(ptr: u64, len: u64) -> Result<alloc::boxed::Box<[u8]>, i64> {
    if len == 0 {
        return Ok(alloc::boxed::Box::default());
    }
    if ptr == 0 || len > MAX_SYSCALL_BUF || ptr.checked_add(len).is_none_or(|end| end > USER_MAX) {
        return Err(-abi::EFAULT);
    }
    // In the experimental reclaim kernel, pin the complete input window
    // before prefaulting so earlier pages cannot be evicted while bringing
    // later ones in. The guard owns no locks during the fault or copy.
    #[cfg(feature = "v12-test-model-reclaim")]
    let space = super::current_space().ok_or(-abi::EFAULT)?;
    #[cfg(feature = "v12-test-model-reclaim")]
    let _pin = crate::mm::reclaim::DmaPinGuard::new(&space, ptr, len)
        .ok_or(-abi::ENOMEM)?;
    if !user_range_ok(ptr, len, false) {
        return Err(-abi::EFAULT);
    }
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(len as usize).map_err(|_| -abi::ENOMEM)?;
    v.resize(len as usize, 0u8);
    super::uaccess::copy_from_user(ptr, &mut v)?;
    Ok(v.into_boxed_slice())
}

pub(crate) fn user_slice_mut(ptr: u64, len: u64) -> Result<UserBufMut, i64> {
    let space = super::current_space().ok_or(-abi::EFAULT)?;
    if len == 0 {
        return Ok(UserBufMut {
            ptr,
            data: alloc::boxed::Box::default(),
            space,
        });
    }
    if !user_range_ok(ptr, len, true) {
        return Err(-abi::EFAULT);
    }
    let mut v = alloc::vec![0u8; len as usize];
    super::uaccess::copy_from_user(ptr, &mut v)?;
    Ok(UserBufMut {
        ptr,
        data: v.into_boxed_slice(),
        space,
    })
}

pub struct UserBufMut {
    ptr: u64,
    data: alloc::boxed::Box<[u8]>,
    /// Espacio del proceso, capturado al entrar en la syscall.
    ///
    /// `flush` corre dentro de `with_fd`, que ya tiene `PROCS` cogido (`sys_read`
    /// de un fichero vuelca ahí lo que leyó de la caché). Volver a pedirlo con
    /// `copy_to_user` era un abrazo mortal en el mismo núcleo y dejaba la
    /// máquina entera girando en `PROCS.lock()` al primer `read`.
    space: super::addrspace::AddrSpace,
}

impl UserBufMut {
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.data
    }

    pub fn flush(self) -> Result<(), i64> {
        super::uaccess::copy_to_space(&self.space, self.ptr, &self.data)
    }
}

impl core::ops::Deref for UserBufMut {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.data
    }
}

impl core::ops::DerefMut for UserBufMut {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }
}

pub(crate) fn user_str(ptr: u64, len: u64) -> Result<String, i64> {
    user_str_max(ptr, len, 4096)
}

/// Como `user_str` con otro tope: un argumento de `rustc` puede pasar de 4 KiB
/// (el `--check-cfg` de `smoltcp` lista todas sus features) sin ser una ruta.
pub(crate) fn user_str_max(ptr: u64, len: u64, max: u64) -> Result<String, i64> {
    if len > max {
        return Err(-abi::ENAMETOOLONG);
    }
    String::from_utf8(user_slice(ptr, len)?.into_vec()).map_err(|_| -abi::EINVAL)
}

// ---- helpers de VFS ----

pub fn fs_errno(e: FsError) -> i64 {
    -match e {
        FsError::NotFound => abi::ENOENT,
        FsError::NotADir => abi::ENOTDIR,
        FsError::NotAFile => abi::EISDIR,
        FsError::NameTooLong => abi::ENAMETOOLONG,
        FsError::NoSpace => abi::ENOSPC,
        FsError::Exists => abi::EEXIST,
        FsError::DirNotEmpty => abi::ENOTEMPTY,
        FsError::ReadOnly => abi::EROFS,
        FsError::SymlinkLoop => 40, // ELOOP
        _ => abi::EIO,
    }
}

fn with_vfs<R>(f: impl FnOnce() -> Result<R, FsError>) -> Result<R, i64> {
    f().map_err(fs_errno)
}

/// Ruta de usuario resuelta contra el cwd del proceso actual.
///
/// Devuelve la ruta **real**: dentro de un contenedor (socker) lleva delante
/// la raíz del proceso. Es el único punto por el que pasan las rutas de las
/// syscalls de ficheros; no resolver rutas de usuario por otro camino.
fn resolve_user_path(path_ptr:u64,path_len:u64)->Result<String,i64>{
    let raw = user_str(path_ptr,path_len)?;
    resolve_path_snapshot(&raw,true,false)
}
// All routing and authorization checks for a syscall must use the same
// kernel-owned copy, never fetch a user pointer again after classification.
// Route relative paths using a kernel-owned cwd snapshot. Preserve all
// components for the v12 permission-aware resolver; never collapse '..'
// lexically or fall back into legacy after selecting a protected mount.
struct RoutedPath {
    raw: String,
    anchor: Option<(u64, String, String)>,
}
impl core::ops::Deref for RoutedPath {
    type Target = str;
    fn deref(&self) -> &str { &self.raw }
}
impl RoutedPath {
    fn request(&self) -> Option<super::v12_io::PathRequest<'_>> {
        if let Some((ino, hint, tail)) = &self.anchor {
            return Some(super::v12_io::PathRequest::Relative {
                ino: *ino, hint: super::v12_io::path(hint)?, tail,
            });
        }
        super::v12_io::path(&self.raw).map(super::v12_io::PathRequest::Absolute)
    }
}
fn v12_route_from(raw: &str, cwd: &str, cwd_v12: Option<u64>) -> RoutedPath {
    let relative = !raw.is_empty() && !raw.starts_with('/');
    if relative && super::v12_io::reserved(cwd) {
        let anchor = cwd_v12.map(|ino| (ino, String::from(cwd), String::from(raw)));
        return RoutedPath { raw: alloc::format!("{}/{}", cwd.trim_end_matches('/'), raw), anchor };
    }
    if relative && cwd == "/" {
        let candidate = alloc::format!("/{raw}");
        if super::v12_io::reserved(&candidate) { return RoutedPath { raw: candidate, anchor: None }; }
    }
    RoutedPath { raw: String::from(raw), anchor: None }
}
fn v12_route(raw: &str) -> RoutedPath {
    let (cwd, anchor) = super::with_current(|p| (p.cwd.clone(), p.cwd_v12));
    v12_route_from(raw, &cwd, anchor)
}

fn resolve_path_snapshot(raw:&str,follow:bool,missing:bool)->Result<String,i64>{
    if super::v12_io::reserved(&v12_route(raw)) { return Err(-abi::ENOSYS); }
    let (raiz,capas,montajes,cwd)=super::with_current(|p|(p.raiz.clone(),p.capas.clone(),p.montajes.clone(),p.cwd.clone()));
    let v=super::path::follow_links(&raiz,&capas,&montajes,&cwd,raw,follow,missing)?;
    if let Some(real)=super::path::en_volumen(&montajes,&v){return Ok(real)}
    super::path::abs_path_raiz(&raiz,"/",&v)
}

/// Separa una ruta absoluta en (inode del padre, nombre final).
fn resolve_parent(abs: &str) -> Result<(u64, String), i64> {
    let path = abs.trim_end_matches('/');
    if path.is_empty() || path == "." {
        return Err(-abi::EINVAL);
    }
    let (parent, name) = match path.rfind('/') {
        Some(0) => ("/", &path[1..]),
        Some(i) => (&path[..i], &path[i + 1..]),
        None => return Err(-abi::EINVAL),
    };
    if name.is_empty() || name == "." {
        return Err(-abi::EINVAL);
    }
    let dir = with_vfs(|| crate::vfs::resolve(parent))?;
    Ok((dir, String::from(name)))
}

// --- Capas de socker (C2) -------------------------------------------------
//
// `resolve_user_path` devuelve la ruta con la raíz de escritura puesta. Con
// capas, la lectura (`open` sin escritura, `stat`, `chdir`, el ejecutable) se
// resuelve con `resolver_visible`, que devuelve la ruta **real** ganadora
// (escritura, luego capas de arriba abajo) o ENOENT si un whiteout oculta el
// fichero. La escritura hace antes copy-up y trabaja siempre en la capa de
// escritura; el borrado deja whiteout cuando el fichero también vive abajo.

/// (raíz de escritura, capas) del proceso actual.
fn raiz_y_capas() -> (String, Vec<String>) {
    super::with_current(|p| (p.raiz.clone(), p.capas.clone()))
}

fn raiz_de_montaje(real: &str) -> Option<String> {
    super::with_current(|p| p.montajes.iter()
        .filter(|m| m.contiene_real(real))
        .max_by_key(|m| m.origen.len())
        .map(|m| m.origen.clone()))
}

/// Ruta real ganadora de `real` (ya con la raíz puesta) por capas, o ENOENT.
/// Sin capas (o sin raíz) es exactamente `real`.
fn resolver_visible(real: &str) -> Result<String, i64> {
    let (raiz, capas) = raiz_y_capas();
    if capas.is_empty() || raiz.is_empty() {
        return Ok(real.to_string());
    }
    let Some(virtual_) = super::capas::a_virtual(&raiz, real) else { return Ok(real.to_string()) };
    let (ganadora, _) = super::capas::buscar(&raiz, &capas, &virtual_)?;
    Ok(ganadora)
}

/// Padre real en la capa de escritura de `real` (ya con raíz), creando la
/// cadena de directorios que falte. Devuelve (inodo del padre, nombre).
fn padre_en_escritura(real: &str) -> Result<(u64, String), i64> {
    let (raiz, capas) = raiz_y_capas();
    if capas.is_empty() || raiz.is_empty() {
        return resolve_parent(real);
    }
    let Some(virtual_) = super::capas::a_virtual(&raiz, real) else { return resolve_parent(real) };
    super::capas::padre_escritura(&raiz, &capas, &virtual_)
}

fn with_fd<R>(fd: u64, f: impl FnOnce(&mut Fd) -> Result<R, i64>) -> Result<R, i64> {
    super::with_current(|p| {
        let slot = p
            .fds
            .get_mut(fd as usize)
            .and_then(|s| s.as_mut())
            .ok_or(-abi::EBADF)?;
        f(slot)
    })
}

fn alloc_fd(p:&mut super::Process,fd:Fd)->Result<u64,i64>{
    let index=p.fds.first_free(0)?;
    p.fds.reserve_slot(index)?;
    p.fds.replace_reserved(index,Some(fd));
    Ok(index as u64)
}

pub(crate) fn alloc_fd_for_process(p: &mut super::Process, fd: Fd) -> Option<u64> {
    alloc_fd(p, fd).ok()
}

fn fd_ok_for_stdin(fd: &Fd) -> bool {
    if let Fd::V12Read {lease,..}=fd {return lease.readable();}
    matches!(
        fd,
        Fd::Tty | Fd::File { .. } | Fd::LazyFile { .. } | Fd::PipeRead(_) | Fd::Tcp { .. }
    )
}

fn fd_ok_for_stdout(fd: &Fd) -> bool {
    if let Fd::V12Read {lease,..}=fd {return lease.writable();}
    matches!(
        fd,
        Fd::Tty
            | Fd::Log
            | Fd::WriteBuf { .. }
            | Fd::StreamWrite { .. }
            | Fd::PipeWrite(_)
            | Fd::Tcp { .. }
    )
}

const STREAM_FLUSH: usize = 256 * 1024;

/// Foto de la cuota de disco (C4) para atravesar caminos que ya tienen
/// `PROCS` cogido: `disco_actual` no bloquea (ver su doc en `task/mod.rs`),
/// pero ni así debe llamarse desde dentro de un `with_current`/`with_fd`,
/// donde el propio proceso ya retiene el candado y el `try_lock` daría
/// siempre «sin cuota» en silencio. En esos sitios la foto se toma **antes**
/// de entrar y se pasa como `(tope, raíz)`.
type CuotaDisco = (u64, alloc::string::String);

fn cuota_actual() -> CuotaDisco {
    super::disco_actual()
}

/// Syscall entry points run outside PROCS. Wait for the authoritative quota
/// snapshot instead of treating contention from another CPU as unlimited disk.
/// Do not call from process teardown or any closure already holding PROCS.
fn cuota_syscall() -> CuotaDisco {
    super::with_current(|p| (p.disco_tope_bytes, p.raiz.clone()))
}

/// Cuota de disco C4: ¿cabe publicar `extra` bytes más en la raíz de la foto
/// sin pasar su tope? Comparten esta puerta el volcado de caché
/// (`WriteBuf`), el streaming y la conversión entre ambos: los tres acaban
/// publicando bytes en la capa de escritura. La foto se toma **fuera** de
/// todo `with_current`/`with_fd` (o se devuelve «sin cuota» de la foto):
/// `PROCS` no es reentrante y volver a pedirlo dentro era el deadlock C4.
fn comprobar_cabe_disco(cuota: &CuotaDisco, extra: u64) -> Result<(), i64> {
    if extra == 0 {
        return Ok(());
    }
    let (tope, raiz_actual) = cuota;
    if *tope == 0 || raiz_actual.is_empty() {
        return Ok(());
    }
    let ocupado = super::capas::ocupado(raiz_actual)?;
    if ocupado.saturating_add(extra) > *tope {
        return Err(-abi::ENOSPC);
    }
    Ok(())
}

/// Hueco que queda en la raíz de la foto para **este** fichero: el tope
/// menos lo que ya ocupa el árbol, más lo que este fichero ya ocupaba en
/// disco (que no se cobra dos veces). Lo usa el volcado al cerrar: si el
/// contenido no cabe entero, se publica recortado a este tamaño y el resto
/// se pierde — el `ENOSPC` ya se avisó en el `write` (o el proceso murió y
/// no hay nadie a quien avisar).
fn hueco_para(cuota: &CuotaDisco, previo: u64) -> Option<usize> {
    let (tope, raiz_actual) = cuota;
    if *tope == 0 || raiz_actual.is_empty() {
        return None;
    }
    let ocupado = super::capas::ocupado(raiz_actual).unwrap_or(u64::MAX);
    let hueco = tope.saturating_sub(ocupado).saturating_add(previo);
    Some((hueco as usize).min(usize::MAX))
}

fn flush_stream_write(
    cuota: &CuotaDisco,
    dir: u64,
    name: &str,
    inode: &mut Option<u64>,
    buf: &mut Vec<u8>,
) -> Result<(), i64> {
    if buf.is_empty() {
        // Sin bytes pendientes no hay nada que volcar… salvo que el fichero
        // todavía no exista: `open(O_CREAT)` no toca el disco (la entrada se
        // materializa aquí, al cerrar o hacer fsync), así que crear y cerrar
        // sin escribir tiene que dejar un fichero vacío. Sin esto, un segundo
        // `open(O_CREAT|O_EXCL)` sobre él triunfaba en vez de dar EEXIST
        // (lo cazaba `soso-test-sosofs`). Se comprueba la existencia con un
        // lookup, y no con `inode`, porque `inode` es None también al abrir un
        // fichero EXISTENTE con O_WRONLY sin O_APPEND — ahí cerrar sin escribir
        // debe dejarlo intacto, no truncarlo a cero.
        if inode.is_none() && with_vfs(|| crate::vfs::lookup(dir, name)).is_err() {
            let mtime = crate::time::wall_secs();
            let ino = with_vfs(|| crate::vfs::create_file(dir, name, &[], mtime))?;
            *inode = Some(ino);
        }
        return Ok(());
    }
    // Cuota C4: todo lo que se va a publicar cuenta. Si el streaming
    // supera el tope a mitad de camino, el llamante ve ENOSPC en el
    // `write` que disparó este vaciado, y el resto del búfer se queda en
    // RAM hasta el siguiente intento (al cerrar se intentará otra vez, y
    // si sigue sin caber, se pierde: el error ya se avisó al escribir).
    comprobar_cabe_disco(cuota, buf.len() as u64)?;
    let mtime = crate::time::wall_secs();
    if let Some(ino) = *inode {
        with_vfs(|| crate::vfs::append_file(ino, buf, mtime))?;
    } else {
        let ino = with_vfs(|| crate::vfs::create_file(dir, name, buf, mtime))?;
        *inode = Some(ino);
    }
    buf.clear();
    Ok(())
}

/// Tabla 0–3 cuando no hay que heredar fds del padre (tty / log / cerrado).
///
/// El kernel lanza `/bin/init` así, con `current_pid() == 0`. Antes, tres
/// tty cortocircuitaban `with_current`; al añadir fd 3 el spawn de init
/// paniqueaba (`sin proceso actual` en `task/mod.rs`).
fn fds_from_sentinels(stdio: [u64; 4]) -> Result<alloc::vec::Vec<Option<Fd>>, i64> {
    let mut out = alloc::vec![
        Some(Fd::Tty),
        Some(Fd::Tty),
        Some(Fd::Tty),
        Some(Fd::Log),
    ];
    for (slot, spec) in stdio.into_iter().enumerate() {
        if spec == abi::FD_KERNEL_LOG {
            if slot != 3 {
                return Err(-abi::EINVAL);
            }
            out[3] = Some(Fd::Log);
            continue;
        }
        if spec == abi::FD_CLOSED {
            out[slot] = None;
            continue;
        }
        if abi::stdio_es_tty(spec) {
            // En fd 3, «heredar» es el canal de registro de siempre (como en
            // Linux: lo que no se redirige se hereda). Serie o PTY ahí no
            // significan nada.
            if slot == 3 && spec != abi::FD_INHERIT_TTY {
                return Err(-abi::EINVAL);
            }
            continue;
        }
        return Err(-abi::EINVAL);
    }
    Ok(out)
}

/// Tabla de fds del hijo. Si se tira sin `into_fds`, lo que se movió del
/// padre vuelve a su sitio: un ENOENT/ENOMEM no debe vaciar stdin de sosh.
pub struct ChildStdio {
    fds: alloc::vec::Vec<Option<Fd>>,
    /// (índice en el padre, slot 0–3 del hijo, CLOEXEC original)
    taken: alloc::vec::Vec<(usize, usize, bool)>,
    /// Slots del hijo que son duplicados (`2>&1`): si el spawn se aborta hay
    /// que soltarlos para devolver las referencias de pipes.
    dups: alloc::vec::Vec<usize>,
    committed: bool,
}

impl ChildStdio {
    fn from_vec(fds: alloc::vec::Vec<Option<Fd>>) -> Self {
        Self {
            fds,
            taken: alloc::vec::Vec::new(),
            dups: alloc::vec::Vec::new(),
            committed: false,
        }
    }

    pub(crate) fn reissue_v12(&mut self, source: Option<(&super::Process, u64)>,
        target: sosofs::permissions::DescriptorOwner, credentials: super::Credentials) -> Result<(),i64> {
        let mut replacements = alloc::vec::Vec::new();
        let mut issued: alloc::collections::BTreeMap<usize,alloc::sync::Arc<super::v12_io::ReadLease>> =
            alloc::collections::BTreeMap::new();
        for (index,slot) in self.fds.iter().enumerate() {
            if let Some(Fd::V12Read {lease,pos,..}) = slot {
                let (p,epoch)=source.ok_or(-abi::EACCES)?;
                let owner=sosofs::permissions::DescriptorOwner {process:p.fds.id(),epoch,namespace:p.contenedor};
                let key=alloc::sync::Arc::as_ptr(lease) as usize;
                let next=if let Some(existing)=issued.get(&key) {existing.clone()}
                    else {
                        let next=if owner.namespace==0 && target.namespace!=0 {
                            lease.delegate_output(owner,p.credentials,target,credentials)?
                        } else {lease.delegate(owner,p.credentials,target,credentials)?};
                        issued.insert(key,next.clone());
                        next
                    };
                replacements.push((index,Fd::V12Read{lease:next,pos:pos.clone(),cloexec:false}));
            }
        }
        for (index,fd) in replacements {self.fds[index]=Some(fd);}
        Ok(())
    }

    pub(crate) fn slot_count(&self)->usize{self.fds.len()}

    pub fn into_fds(mut self) -> alloc::vec::Vec<Option<Fd>> {
        self.committed = true;
        self.taken.clear();
        self.dups.clear();
        core::mem::take(&mut self.fds)
    }
}

impl Drop for ChildStdio {
    fn drop(&mut self) {
        if self.committed || self.taken.is_empty() {
            return;
        }
        let taken = core::mem::take(&mut self.taken);
        let dups = core::mem::take(&mut self.dups);
        let fds = &mut self.fds;
        for slot in dups {
            if let Some(fd) = fds.get_mut(slot).and_then(|s| s.take()) {
                let _ = drop_fd(fd);
            }
        }
        super::with_current(|p| {
            for (parent_slot, child_slot, cloexec) in taken {
                let Some(fd) = fds.get_mut(child_slot).and_then(|s| s.take()) else {
                    continue;
                };
                // Do not overwrite a descriptor reused by a sibling.
                if p.fds.get(parent_slot).is_some_and(|s|s.is_some())
                    || p.fds.reserve_storage(parent_slot).is_err(){
                    let cuota=alloc::sync::Arc::new((p.disco_tope_bytes,p.raiz.clone()));
                    defer_exec_close(p,fd,&cuota);
                    continue;
                }
                p.fds.replace_reserved(parent_slot,Some(fd));
                p.fds.set_legacy_cloexec(parent_slot, cloexec);
            }
        });
    }
}

/// Construye la tabla inicial de fds del hijo según `stdio` (0–3).
/// What a child's stdio may carry when it crosses into another root.
pub enum CruceRaiz {
    /// Same root and mount policy as the parent.
    No,
    /// New root or `exec` into a container. `ro` holds every inode under the
    /// child's read-only volumes; `None` means they could not be enumerated
    /// and every inherited file writer is refused.
    /// `v12_output` admits write-only v12 files as stdout or stderr. Set it
    /// only after checking that the caller holds ContainerAdmin.
    Si { ro: Option<alloc::collections::BTreeSet<u64>>, v12_output: bool },
}

pub fn build_child_fds(stdio: [u64; 4], cruce: &CruceRaiz) -> Result<ChildStdio, i64> {
    if stdio.iter().all(|&f| abi::stdio_es_centinela(f)) {
        return Ok(ChildStdio::from_vec(fds_from_sentinels(stdio)?));
    }
    super::with_current(|p| {
        for (slot, &spec) in stdio.iter().enumerate() {
            if spec == abi::FD_KERNEL_LOG {
                if slot != 3 {
                    return Err(-abi::EINVAL);
                }
                continue;
            }
            if spec == abi::FD_CLOSED {
                continue;
            }
            if abi::stdio_es_tty(spec) {
                // `-1` (`FD_INHERIT_TTY`) en fd 3 deja el canal de registro
                // por defecto; antes daba EINVAL y en Linux funciona.
                if slot == 3 && spec != abi::FD_INHERIT_TTY {
                    return Err(-abi::EINVAL);
                }
                continue;
            }
            let fd = p
                .fds
                .get(spec as usize)
                .and_then(|s| s.as_ref())
                .ok_or(-abi::EBADF)?;
            // Namespace changes must not carry a v12 capability admitted
            // against a different root, nor a writer that would bypass one of
            // the child's read-only volumes. Ordinary host files (Socker's
            // log, a redirected stdin) keep their redirection behavior.
            if let CruceRaiz::Si { ro, v12_output } = cruce {
                let protegido = |ino: u64| ro.as_ref().is_none_or(|r| r.contains(&ino));
                let denegar = match fd {
                    Fd::V12Read { lease, .. } => !(*v12_output && matches!(slot, 1 | 2)
                        && lease.output_only()),
                    Fd::WriteBuf { inode, dir, .. } => protegido(*inode) || protegido(*dir),
                    Fd::StreamWrite { inode, dir, .. } => inode.is_some_and(&protegido) || protegido(*dir),
                    _ => false,
                };
                if denegar { return Err(-abi::EACCES); }
            }
            let ok = if slot == 0 {
                fd_ok_for_stdin(fd)
            } else {
                fd_ok_for_stdout(fd)
            };
            if !ok {
                return Err(-abi::EBADF);
            }
        }
        let mut out = alloc::vec![
            Some(Fd::Tty),
            Some(Fd::Tty),
            Some(Fd::Tty),
            Some(Fd::Log),
        ];
        let mut taken: alloc::vec::Vec<(usize, usize, bool)> = alloc::vec::Vec::new();
        let mut dups = alloc::vec::Vec::new();
        for (slot, spec) in stdio.into_iter().enumerate() {
            if abi::stdio_es_tty(spec) {
                continue;
            }
            if spec == abi::FD_KERNEL_LOG {
                out[3] = Some(Fd::Log);
                continue;
            }
            if spec == abi::FD_CLOSED {
                out[slot] = None;
                continue;
            }
            let parent_slot = spec as usize;
            // A v12 reference is not itself a transferable capability. Keep
            // the parent's entry until child admission reissues it; failed
            // spawn must never consume the parent's authorized descriptor.
            if let Some(Fd::V12Read {lease,pos,..}) = p.fds.get(parent_slot).and_then(|s|s.as_ref()) {
                out[slot]=Some(Fd::V12Read{lease:lease.clone(),pos:pos.clone(),cloexec:false});
                continue;
            }
            // Mismo fd del padre en dos ranuras (`2>&1`): el original se
            // mueve a la primera y las demás reciben un duplicado. Con un
            // `take()` más, la segunda se quedaba cerrada.
            if let Some(&(_, first, _)) = taken.iter().find(|&&(ps, _, _)| ps == parent_slot) {
                out[slot] = out[first].as_ref().map(clone_fd);
                if out[slot].is_some() {
                    dups.push(slot);
                }
                continue;
            }
            let cloexec = p.fds.legacy_cloexec(parent_slot);
            out[slot] = p.fds.get_mut(parent_slot).and_then(|s| s.take());
            if out[slot].is_some() {
                p.fds.set_legacy_cloexec(parent_slot, false);
                taken.push((parent_slot, slot, cloexec));
            }
        }
        Ok(ChildStdio {
            fds: out,
            taken,
            dups,
            committed: false,
        })
    })
}

/// Publica el contenido de la caché si este descriptor es el **último** sobre
/// ese inodo, y suelta la referencia.
///
/// `pendiente` devuelve una copia en vez de escribir dentro del candado:
/// publicar toca el VFS, y hacerlo con el candado de la caché cogido monta un
/// abrazo mortal con cualquier otro camino que abra un fichero.
fn volcar_si_es_el_ultimo(cuota: &CuotaDisco, inode: u64) -> Result<(), i64> {
    let Some(mut cierre) = super::fcache::iniciar_cierre(inode) else {
        return Ok(());
    };
    // The final-close guard removes the entry even on a failed publication.
    // No CACHE lock is held during filesystem operations.
    if let Some((dir, name, mut datos)) = cierre.pendiente.take() {
        let mtime = crate::time::wall_secs();
        if !name.is_empty() {
            let previo = with_vfs(|| crate::vfs::stat_inode(inode))
                .map(|st| st.size.get())
                .unwrap_or(0);
            let extra = (datos.len() as u64).saturating_sub(previo);
            if comprobar_cabe_disco(cuota, extra).is_err() {
                if let Some(hueco) = hueco_para(cuota, previo) {
                    datos.truncate(hueco.min(datos.len()));
                }
            }
            with_vfs(|| crate::vfs::publish_file(inode,dir,&name,&datos,mtime))?;
        }
    }
    Ok(())
}

/// Detach the failed connect's descriptor while PROCS is held. Do not
/// acquire NET here: SSH polls under NET and calls into PROCS (ABBA).
/// The deferred queue retains the socket reference until the next scheduler
/// pass, outside PROCS. Never close an unrelated replacement descriptor.
pub(super) fn defer_close_tcp_fd(p: &mut super::Process, fd: u64, expected_slot: usize) {
    let Some(entry) = p.fds.get_mut(fd as usize) else {
        return;
    };
    if matches!(entry.as_ref(), Some(Fd::Tcp { slot }) if *slot == expected_slot) {
        if let Some(closed) = entry.take() {
            p.fds.set_legacy_cloexec(fd as usize, false);
            aplazar_cierre(closed, p.pid);
        }
    }
}

/// Cierra un fd y aplica efectos secundarios (commit, pipes).
pub fn drop_fd(fd: Fd) -> Result<(), i64> {
    drop_fd_con(super::current_pid(), &cuota_actual(), fd)
}

/// Close using the descriptor owner's identity, not the current CPU's task.
/// The caller supplies the quota snapshot; never reacquire PROCS here.
fn drop_fd_con(owner_pid: u64, cuota: &CuotaDisco, fd: Fd) -> Result<(), i64> {
    match fd {
        Fd::WriteBuf { inode, protegida, .. } => {
            if let Err(e) = sigue_pudiendo_publicar_de(owner_pid, protegida) {
                // The descriptor has already been detached, even on EROFS.
                super::fcache::cerrar(inode);
                return Err(e);
            }
            volcar_si_es_el_ultimo(cuota, inode)?;
        }
        Fd::StreamWrite {
            dir,
            name,
            mut inode,
            mut buf,
            protegida,
            ..
        } => {
            sigue_pudiendo_publicar_de(owner_pid, protegida)?;
            flush_stream_write(cuota, dir, &name, &mut inode, &mut buf)?;
        }
        Fd::File { inode, .. } => {
            // También un lector puede ser el último: si un escritor cerró
            // mientras este descriptor seguía abierto, el contenido sucio
            // todavía está en la caché y el que lo publica es quien apaga la
            // luz. Sin esto, la escritura se perdía en silencio.
            volcar_si_es_el_ultimo(cuota, inode)?;
        }
        Fd::PipeRead(id) => pipe::close_reader(id),
        Fd::PipeWrite(id) => pipe::close_writer(id),
        Fd::Tcp { slot } => crate::net::tcp_close(slot),
        Fd::Udp { slot } => crate::net::udp_close(slot),
        Fd::PtyMaster(slot) => super::pty::close_master(slot),
        _ => {}
    }
    Ok(())
}

/// Cierra todos los fds abiertos de un proceso (p. ej. al hacer exit).
/// Descriptores de procesos muertos cuyo cierre se aplaza (ver
/// [`aplazar_cierre_fds`]).
struct DeferredFd {
    fd: Fd,
    owner_pid: u64,
    cuota: Option<alloc::sync::Arc<CuotaDisco>>,
}
static FDS_APLAZADOS: spin::Mutex<Vec<DeferredFd>> = spin::Mutex::new(Vec::new());
static HAY_FDS_APLAZADOS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static DRAINING_FDS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

struct DeferredDrain;
impl Drop for DeferredDrain {
    fn drop(&mut self) {
        DRAINING_FDS.store(false, core::sync::atomic::Ordering::Release);
    }
}

/// Saca los descriptores de la tabla para cerrarlos más tarde, en
/// [`drenar_fds_aplazados`].
///
/// Para quien mata procesos con el candado de la red cogido: `kill_console`
/// desde el cierre de una sesión SSH. Cerrar ahí un socket TCP vuelve a pedir
/// ese candado: con un core la máquina se quedaba girando en `tcp_close` (con
/// varios, era un ABBA contra `kill`, que va PROCS → red). Hacía falta que
/// sobreviviera al cierre de la sesión un proceso con un socket y fuera de la
/// CPU — `soso-wm --prueba-web` o `--prueba-layout` desde SSH.
fn aplazar_cierre_fds(p: &mut super::Process) {
    // Capture the dying owner's quota and identity while the process table
    // is still locked. The scheduler/SSH drainer may run on another CPU.
    let cuota = alloc::sync::Arc::new((p.disco_tope_bytes, p.raiz.clone()));
    let pid = p.pid;
    for slot in p.fds.iter_mut() {
        if let Some(fd) = slot.take() {
            queue_fd_close(fd, pid, Some(cuota.clone()));
        }
    }
}

/// Encola un descriptor para [`drenar_fds_aplazados`]. Con las interrupciones
/// cerradas: también se llega aquí desde el temporizador (un proceso muerto
/// que se desaloja), y la lista la vacía el planificador en el mismo core.
pub(super) fn defer_exec_close(p: &super::Process, fd: Fd, cuota: &alloc::sync::Arc<CuotaDisco>) {
    release_last_flock(p, &fd);
    queue_fd_close(fd, p.pid, Some(cuota.clone()));
}

// Only sockets without file publication use the no-quota queue path.
fn aplazar_cierre(fd: Fd, pid: u64) { queue_fd_close(fd, pid, None); }
pub(super) fn defer_uninstalled_tcp(slot:usize,pid:u64){aplazar_cierre(Fd::Tcp{slot},pid);}

fn queue_fd_close(fd: Fd, owner_pid: u64, cuota: Option<alloc::sync::Arc<CuotaDisco>>) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut pending = FDS_APLAZADOS.lock();
        pending.push(DeferredFd { fd, owner_pid, cuota });
        // The flag describes the queue under the same lock as its contents.
        HAY_FDS_APLAZADOS.store(true, core::sync::atomic::Ordering::Release);
    });
}

/// Cierra lo aplazado por [`aplazar_cierre_fds`] o un connect fallido.
/// Debe ejecutarse sin NET ni PROCS: el cierre TCP/UDP toma NET y
/// SSH toma PROCS mientras mantiene NET.
pub fn drenar_fds_aplazados() {
    use core::sync::atomic::Ordering;
    if !HAY_FDS_APLAZADOS.load(Ordering::Acquire)
        || DRAINING_FDS.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err()
    {
        return;
    }
    // A competing scheduler/syscall never spins for the drainer: it may be
    // closing a socket or performing filesystem I/O. New work remains queued
    // for the next pass. No queue mutex is held during any close callback.
    let _drain = DeferredDrain;
    let lista = x86_64::instructions::interrupts::without_interrupts(|| {
        let mut pending = FDS_APLAZADOS.lock();
        let lista = core::mem::take(&mut *pending);
        HAY_FDS_APLAZADOS.store(false, Ordering::Release);
        lista
    });
    let sin_cuota: CuotaDisco = (0, alloc::string::String::new());
    for DeferredFd { fd, owner_pid, cuota } in lista {
        if let Fd::PtyMaster(pty) = fd {
            super::pty::cerrar_master_diferido(pty);
            continue;
        }
        let _ = drop_fd_con(owner_pid, cuota.as_deref().unwrap_or(&sin_cuota), fd);
    }
}

/// Cierra los fds de un proceso que muere. Los llamadores tienen `PROCS`
/// cogido, así que lo que pediría otro candado se aplaza:
/// - el maestro de un pty volvería a pedir `PROCS` (se cierra en
///   `pty::drenar_cierres`);
/// - un socket TCP pide el candado de la red, y el servicio SSH lo tiene
///   mientras pide `PROCS`: matar a un proceso con sockets (el escritorio, con
///   Ctrl+Alt+Retroceso o el vigilante) con una sesión SSH viva colgaba la
///   máquina entera. Se cierra en [`drenar_fds_aplazados`], al principio de la
///   siguiente vuelta del planificador.
/// Suelta la referencia de un hilo o proceso que muere a su tabla de
/// descriptores. Sólo el **último** que la usa la cierra ([`close_all_fds`]):
/// un hilo que termina no puede cerrarle los sockets ni las tuberías a sus
/// hermanos. Los demás se quedan con una tabla vacía, que ya no retiene nada.
pub fn soltar_fds(fds: &mut super::TablaFds, owner_pid: u64) {
    if fds.es_la_ultima() {
        // Los cerrojos de `flock` son del proceso: mueren con su último hilo.
        // Uno que sobrevive a su dueño no es un candado, es un bloqueo.
        super::cerrojo::soltar_todos(fds.id());
        close_all_fds(fds, owner_pid);
    } else {
        *fds = super::TablaFds::nueva(Vec::new());
    }
}

/// Como [`soltar_fds`], pero aplazando todos los cierres
/// ([`aplazar_cierre_fds`]): para quien tiene el candado de la red cogido.
pub fn soltar_fds_aplazando(p: &mut super::Process) {
    if p.fds.es_la_ultima() {
        super::cerrojo::soltar_todos(p.fds.id());
        aplazar_cierre_fds(p);
    } else {
        p.fds = super::TablaFds::nueva(Vec::new());
    }
}

/// Detach only legacy filesystem descriptors from the final table of a
/// task exiting on its own CPU. Called with PROCS held, while the task is
/// still Running. No other thread shares this table. Keep pipe, socket, PTY
/// and protected v12 lease teardown on the existing path.
pub(super) fn take_exit_files(p: &mut super::Process) -> Vec<Fd> {
    let mut files = Vec::new();
    if p.state != State::Running || !p.fds.es_la_ultima() {
        return files;
    }
    // A failed allocation leaves all descriptors in the table for the
    // existing synchronous close path.
    if files.try_reserve_exact(p.fds.len()).is_err() {
        return files;
    }
    for slot in p.fds.iter_mut() {
        if matches!(slot.as_ref(), Some(Fd::File { .. } | Fd::WriteBuf { .. } | Fd::StreamWrite { .. })) {
            if let Some(fd) = slot.take() {
                files.push(fd);
            }
        }
    }
    files
}

/// Finish detached files synchronously, with no PROCS/NET guard. The
/// exiting process remains Running until this returns; wait cannot yet
/// report WAIT_EXIT. Retain the normal teardown quota policy.
pub(super) fn close_exit_files(owner_pid: u64, files: Vec<Fd>) {
    let cuota: CuotaDisco = (0, alloc::string::String::new());
    for fd in files {
        let _ = drop_fd_con(owner_pid, &cuota, fd);
    }
}

// These are the descriptor kinds that can publish legacy file data on
// close. Check and detach only while PROCS owns the final descriptor table.
fn legacy_file_close(fd: &Fd) -> bool {
    matches!(fd, Fd::File { .. } | Fd::WriteBuf { .. } | Fd::StreamWrite { .. })
}

pub(super) fn has_death_files(p: &super::Process) -> bool {
    p.fds.es_la_ultima() && p.fds.iter().flatten().any(legacy_file_close)
}

pub(super) fn take_death_file(p: &mut super::Process) -> Option<Fd> {
    if !p.fds.es_la_ultima() { return None; }
    let slot = p.fds.iter_mut().find(|slot| slot.as_ref().is_some_and(legacy_file_close))?;
    slot.take()
}

pub(super) fn close_death_file(owner_pid: u64, fd: Fd) {
    // Match the existing normal/remote teardown quota policy.
    let cuota: CuotaDisco = (0, alloc::string::String::new());
    let _ = drop_fd_con(owner_pid, &cuota, fd);
}

fn close_all_fds(fds: &mut super::TablaFds, owner_pid: u64) {
    // Preserve synchronous publication before wait/exit and the existing
    // teardown quota policy (writes already checked it). Do not recurse into
    // PROCS to retrieve a quota while the caller owns the process table.
    let cuota: CuotaDisco = (0, alloc::string::String::new());
    for slot in fds.iter_mut() {
        if let Some(fd) = slot.take() {
            match fd {
                Fd::PtyMaster(pty) => super::pty::cerrar_master_diferido(pty),
                Fd::Tcp { .. } | Fd::Udp { .. } => aplazar_cierre(fd, owner_pid),
                fd => {
                    let _ = drop_fd_con(owner_pid, &cuota, fd);
                }
            }
        }
    }
}

// ---- las syscalls ----

/// Tubería sin lectores: SIGPIPE al que escribe (por defecto lo mata con 141)
/// y, si la ignora o la captura, `EPIPE`. Sólo tuberías: en un socket, un
/// cliente que cierra no debe tumbar al demonio que le escribía.
fn epipe() -> i64 {
    let me = super::current_pid();
    super::senal_a(me, abi::SIGPIPE);
    -abi::EPIPE
}

fn sys_write(f: &mut SyscallFrame, fd: u64, buf: u64, len: u64) -> Result<u64, i64> {
    sys_write_plazo(f, fd, buf, len, None)
}

/// `write`; `plazo_ms` (sólo `SYS_WRITE_TIMEOUT`) cambia cuánto espera un
/// socket TCP sin sitio: `Some(0)` no duerme. El resto de fds no lo mira.
fn sys_write_plazo(
    f: &mut SyscallFrame,
    fd: u64,
    buf: u64,
    len: u64,
    plazo_ms: Option<u64>,
) -> Result<u64, i64> {
    if with_fd(fd, |slot| Ok(matches!(slot, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        let data = user_slice(buf, len.min(v12_write_limit()))?;
        return with_fd(fd, |slot| {
            let Fd::V12Read { lease, pos, .. } = slot else { return Err(-abi::EBADF); };
            let mut pos = pos.lock();
            if lease.positioned() {
                let next = pos.checked_add(data.len()).ok_or(-abi::EINVAL)?;
                let n = lease.write_at(owner, credentials, *pos, &data, crate::time::wall_secs())?;
                debug_assert_eq!(n, data.len());
                *pos = next;
                Ok(n as u64)
            } else {
                let (n, end) = lease.append(owner, credentials, &data, crate::time::wall_secs())?;
                if n != 0 { *pos = end; }
                Ok(n as u64)
            }
        });
    }
    // Escritura corta por encima del techo, igual que `sys_read`.
    let len = len.min(MAX_SYSCALL_BUF);
    let pipe_id = with_fd(fd, |slot| {
        Ok(match slot {
            Fd::PipeWrite(id) => Some(*id),
            _ => None,
        })
    })?;
    if let Some(id) = pipe_id {
        if len == 0 {
            return Ok(0);
        }
        // ANTES de tocar `buf`. Este camino se saltaba la validación por completo
        // —`user_slice` está más abajo, sólo para los fd que no son pipe ni
        // socket—, así que un puntero ajeno tumbaba el kernel desde ring 3.
        if !user_range_ok(buf, len, false) {
            return Err(-abi::EFAULT);
        }
        if pipe::no_readers(id) {
            return Err(epipe());
        }
        let espacio = super::current_space().ok_or(-abi::EFAULT)?;
        let n = pipe::try_write(id, &espacio, buf, len)
            .map_err(|e| if e == -abi::EPIPE { epipe() } else { e })?;
        if n > 0 {
            return Ok(n);
        }
        if pipe::no_readers(id) {
            return Err(epipe());
        }
        drop(espacio);
        super::block_current(
            ctx_from_frame(f),
            State::WaitingPipe {
                pipe_id: id,
                buf,
                len,
                write: true,
                deadline_ms: 0,
            },
        );
    }
    let tcp_slot = with_fd(fd, |slot| {
        Ok(match slot {
            Fd::Tcp { slot } => Some(*slot),
            _ => None,
        })
    })?;
    if let Some(slot) = tcp_slot {
        if len == 0 {
            // Sondeo sin dormir: askd lo usa en cada capa para ver si el
            // cliente cerró (Ctrl-C). Un write vacío no manda datos.
            if crate::net::tcp_cerrado_seguro(slot) {
                return Err(-abi::EPIPE);
            }
            return Ok(0);
        }
        if !user_range_ok(buf, len, false) {
            return Err(-abi::EFAULT);
        }
        let espacio = super::current_space().ok_or(-abi::EFAULT)?;
        let n = crate::net::tcp_try_write(slot, &espacio, buf, len)?;
        if n > 0 {
            return Ok(n);
        }
        if plazo_ms == Some(0) {
            return Err(-abi::EAGAIN);
        }
        // Sin plazo, un `can_send` que no vuelve deja el proceso dormido para
        // siempre. El ClientHello del handshake se escribe **antes** de la
        // lectura con plazo: si esta escritura no regresa, ese plazo no llega
        // a armarse (`soso-update aplicar` se queda en «conectado»). Cada
        // escritura que sí encola bytes vuelve y el llamante repite, así que
        // el plazo es de progreso, no de la transferencia entera.
        drop(espacio);
        super::block_current(
            ctx_from_frame(f),
            State::WaitingSocket {
                slot,
                buf,
                len,
                write: true,
                accept: false,
                connect: false,
                result_fd: 0,
                deadline_ms: socket_deadline(plazo_ms.unwrap_or(TCP_WRITE_DEADLINE_MS)),
            },
        );
    }
    let is_log = with_fd(fd, |slot| Ok(matches!(slot, Fd::Log)))?;
    if is_log {
        if !super::with_current(|p| host_device_allowed(p.credentials, p.contenedor, HostDevice::KernelLog)) {
            return Err(-abi::EPERM);
        }
        if len == 0 {
            return Ok(0);
        }
        let data = user_slice(buf, len)?;
        let (pid, name) = super::with_current(|p| (p.pid, p.name.clone()));
        crate::drivers::applog::append_record(pid, &name, &data);
        return Ok(len);
    }
    let data = user_slice(buf, len)?;
    let pty_slot = with_fd(fd, |slot| {
        Ok(match slot {
            Fd::PtyMaster(s) => Some(super::pty::MasterPin::new(*s)),
            _ => None,
        })
    })?;
    if let Some(slot) = pty_slot {
        super::pty::master_write(slot.slot(), &data);
        return Ok(len);
    }
    // La consola y la cuota C4 se leen fuera de with_fd (que ya tiene
    // tomado PROCS): la foto de la cuota no debe cogerse desde dentro.
    let console = super::with_current(|p| p.console);
    let cuota = cuota_syscall();
    let buffer_limit = file_buffer_limit();
    with_fd(fd, |f| match f {
        Fd::Virtual{kind,acc,..} if *kind<=2 && *acc!=0=>Ok(len),
        Fd::Tty => {
            console.write_bytes(&data);
            Ok(len)
        }
        Fd::WriteBuf { inode, pos, .. } => {
            // Por encima de esto un fichero pasa a streaming (sólo añade). 16 MiB
            // dejaba sin acceso aleatorio el `.rmeta` de `core` (~70 MB): rustc
            // rellena la raíz con `seek` + `write` al final y salía «invalid
            // metadata». 256 MiB cubre rlibs y rmetas; los modelos de
            // `/var/models` no pasan por aquí (ver `sys_open`).
            const THRESH: usize = 256 * 1024 * 1024;
            let offset = *pos.lock();
            let end = offset.checked_add(data.len()).ok_or(-abi::EINVAL)?;
            if buffer_limit < THRESH { check_file_buffer(end as u64, buffer_limit)?; }
            if end > THRESH {
                // Streaming conversion cannot split a shared open description.
                if alloc::sync::Arc::strong_count(pos) != 1 { return Err(-abi::ENOMEM); }
                if with_vfs(||crate::vfs::stat_inode(*inode)).is_ok_and(|st|st._pad[..4]!=[0;4]) {return Err(-abi::ENOMEM)}
                convert_writebuf_to_stream(&cuota, f, &data)?;
                return Ok(len);
            }
            // Cuota C4: si el tamaño resultante ya supera lo que quedaría
            // en disco, se deniega antes de tocar la caché — el error se ve
            // en el `write` mismo y el contenido anterior queda intacto.
            // El crecimiento neto se estima contra lo que el inodo ocupa
            // hoy en disco; el volcado con corte parcial cubre el caso en
            // que entre tanto otro fichero del contenedor haya crecido.
            {
                let fin = end as u64;
                let previo = with_vfs(|| crate::vfs::stat_inode(*inode))
                    .map(|st| st.size.get())
                    .unwrap_or(0);
                comprobar_cabe_disco(&cuota, fin.saturating_sub(previo))?;
            }
            super::fcache::escribir(*inode, offset, &data).ok_or(-abi::EIO)?;
            *pos.lock() = end;
            Ok(len)
        }
        Fd::StreamWrite {
            dir,
            name,
            inode,
            pos,
            buf,
            protegida,
        } => {
            // El streaming vuelca a sosofs según llega, así que aquí es donde
            // hay que plantarse: si mientras tanto ha empezado una
            // actualización, este contenido ya no puede llegar al disco.
            sigue_pudiendo_publicar(*protegida)?;
            // Cuota C4: antes de aceptar los bytes, el vaciado que
            // disparan tiene que caber en disco. Si no cabe, este `write`
            // recibe ENOSPC aunque el búfer ya esté en RAM.
            {
                let previo = inode
                    .and_then(|ino| crate::vfs::stat_inode(ino).ok())
                    .map(|st| st.size.get())
                    .unwrap_or(0);
                let fin = (*pos + data.len()) as u64;
                comprobar_cabe_disco(&cuota, fin.saturating_sub(previo))?;
            }
            *pos += data.len();
            let end = buf.len().checked_add(data.len()).ok_or(-abi::EINVAL)?;
            check_file_buffer(end as u64, buffer_limit)?;
            buf.try_reserve(data.len()).map_err(|_| -abi::ENOMEM)?;
            buf.extend_from_slice(&data);
            while buf.len() >= STREAM_FLUSH {
                let chunk: Vec<u8> = buf.drain(..STREAM_FLUSH).collect();
                let mtime = crate::time::wall_secs();
                if let Some(ino) = *inode {
                    with_vfs(|| crate::vfs::append_file(ino, &chunk, mtime))?;
                } else {
                    let ino = with_vfs(|| crate::vfs::create_file(*dir, name, &chunk, mtime))?;
                    *inode = Some(ino);
                }
            }
            Ok(len)
        }
        _ => Err(-abi::EBADF),
    })
}

fn sys_read(f: &mut SyscallFrame, fd: u64, buf: u64, len: u64) -> Result<u64, i64> {
    if with_fd(fd, |slot| Ok(matches!(slot, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        let mut dst = user_slice_mut(buf, len.min(V12_IO_MAX))?;
        return with_fd(fd, |slot| {
            let Fd::V12Read { lease, pos, .. } = slot else { return Err(-abi::EBADF); };
            let mut pos = pos.lock();
            let n = lease.read(owner, credentials, *pos, dst.as_mut_slice())?;
            dst.flush()?;
            *pos = pos.checked_add(n).ok_or(-abi::EINVAL)?;
            Ok(n as u64)
        });
    }
    // Un `read` por encima del techo de búfer no es un error: es una lectura corta, y
    // quien lee en bucle sigue. `cargo` lee la salida de `rustc` con `read_to_end`, que pide
    // todo el hueco de un `Vec` que ya pasa de 16 MiB, y daba EFAULT («bad address»).
    let len = len.min(MAX_SYSCALL_BUF);
    // El búfer intermedio (`user_slice_mut`) sólo lo usan el PTY, la tty y los
    // ficheros; pipe y socket copian directo al espacio del proceso. Antes se
    // reservaba y se rellenaba con lo que hubiera en `buf` en **cada** lectura,
    // también de un socket — y si la lectura dormía, se perdía (ver
    // `block_current`).
    let pipe_id = with_fd(fd, |slot| {
        Ok(match slot {
            Fd::PipeRead(id) => Some(*id),
            _ => None,
        })
    })?;
    let pty_slot = with_fd(fd, |slot| {
        Ok(match slot {
            Fd::PtyMaster(s) => Some(super::pty::MasterPin::new(*s)),
            _ => None,
        })
    })?;
    if let Some(slot) = pty_slot {
        if len == 0 {
            return Ok(0);
        }
        let mut dst = user_slice_mut(buf, len)?;
        let n = super::pty::master_try_read(slot.slot(), dst.as_mut_slice());
        if n > 0 {
            dst.flush()?;
            return Ok(n as u64);
        }
        return Err(-abi::EAGAIN);
    }
    if let Some(id) = pipe_id {
        if len == 0 {
            return Ok(0);
        }
        if !user_range_ok(buf, len, true) {
            return Err(-abi::EFAULT);
        }
        let espacio = super::current_space().ok_or(-abi::EFAULT)?;
        let n = pipe::try_read(id, &espacio, buf, len);
        if n > 0 {
            return Ok(n);
        }
        if pipe::write_closed(id) {
            return Ok(0);
        }
        drop(espacio);
        super::block_current(
            ctx_from_frame(f),
            State::WaitingPipe {
                pipe_id: id,
                buf,
                len,
                write: false,
                deadline_ms: 0,
            },
        );
    }
    let tcp_slot = with_fd(fd, |slot| {
        Ok(match slot {
            Fd::Tcp { slot } => Some(*slot),
            _ => None,
        })
    })?;
    if let Some(slot) = tcp_slot {
        if len == 0 {
            return Ok(0);
        }
        if !user_range_ok(buf, len, true) {
            return Err(-abi::EFAULT);
        }
        let espacio = super::current_space().ok_or(-abi::EFAULT)?;
        let n = crate::net::tcp_try_read(slot, &espacio, buf, len)?;
        if n > 0 {
            return Ok(n);
        }
        // `tcp_cerrado_seguro`, no `!tcp_is_connected`: devolver 0 aquí es
        // decirle EOF al proceso, y eso no se puede hacer cuando la respuesta
        // real es «no he podido mirar».
        if crate::net::tcp_cerrado_seguro(slot) {
            return Ok(0);
        }
        drop(espacio);
        super::block_current(
            ctx_from_frame(f),
            State::WaitingSocket {
                slot,
                buf,
                len,
                write: false,
                accept: false,
                connect: false,
                result_fd: 0,
                deadline_ms: 0,
            },
        );
    }
    // ¿Es la tty? El caso bloqueante no puede resolverse dentro de with_fd
    // (block_current no retorna), así que se distingue antes.
    let es_tty = with_fd(fd, |f| Ok(matches!(f, Fd::Tty)))?;
    let mut dst = user_slice_mut(buf, len)?;
    if es_tty {
        if len == 0 {
            return Ok(0);
        }
        let console = super::with_current(|p| p.console);
        match super::tty_tomar(console, dst.as_mut_slice()) {
            super::LecturaTty::Datos(n) => {
                dst.flush()?;
                return Ok(n);
            }
            super::LecturaTty::Eof => return Ok(0),
            super::LecturaTty::Nada => {}
        }
        // Sin datos: a dormir hasta que lleguen (el scheduler hace la copia).
        drop(dst);
        super::block_current(
            ctx_from_frame(f),
            State::WaitingTty {
                buf,
                len,
                deadline_ms: 0,
            },
        );
    }
    with_fd(fd, |f| match f {
        Fd::Virtual{kind,acc,data,pos}=>{
            if *acc==1{return Err(-abi::EBADF)}
            match *kind {
                1=>Ok(0),
                2=>{dst.as_mut_slice().fill(0);dst.flush()?;Ok(len)},
                4|5=>{
                    crate::entropy::fill(dst.as_mut_slice()).map_err(|_| -abi::EIO)?;
                    dst.flush()?;Ok(len)
                },
                8..=10=>Err(-abi::EISDIR),
                3|6|7=>{let mut cursor=pos.lock();let n=dst.len().min(data.len().saturating_sub(*cursor));
                    if n==0{return Ok(0)}
                    dst.as_mut_slice()[..n].copy_from_slice(&data[*cursor..*cursor+n]);
                    dst.flush()?;*cursor+=n;Ok(n as u64)},
                _=>Err(-abi::EBADF),
            }
        }
        Fd::File { inode, pos } => {
            // Se lee de la caché, no de una copia del descriptor: por eso un
            // lector abierto antes ve lo que escribe otro (N-001).
            let n = super::fcache::leer(*inode, *pos, dst.as_mut_slice()).ok_or(-abi::EIO)?;
            *pos += n;
            dst.flush()?;
            Ok(n as u64)
        }
        // Un fichero abierto para escribir también se puede leer: `fatfs` abre su
        // imagen con `read(true).write(true)` y relee lo que acaba de formatear.
        // El contenido vive en la caché por inodo, así que se lee de ahí.
        Fd::WriteBuf { inode, pos, .. } => {
            let mut pos = pos.lock();
            let n = super::fcache::leer(*inode, *pos, dst.as_mut_slice()).ok_or(-abi::EIO)?;
            *pos += n;
            dst.flush()?;
            Ok(n as u64)
        }
        Fd::LazyFile { inode, size, pos } => {
            let n = dst.len().min(size.saturating_sub(*pos));
            if n == 0 {
                return Ok(0);
            }
            with_vfs(|| crate::vfs::read_file_range(*inode, *pos, n, &mut dst.as_mut_slice()[..n]))?;
            *pos += n;
            dst.flush()?;
            Ok(n as u64)
        }
        Fd::Dir { .. } => Err(-abi::EISDIR),
        _ => Err(-abi::EBADF),
    })
}

/// Único punto donde se decide si este proceso puede escribir esta ruta
/// ahora mismo. Se comprueba **antes** de abrir o resolver el padre: si la
/// respuesta es que no, tampoco hay que crear el directorio de paso.
fn puede_escribir(path: &str) -> Result<(), i64> {
    // Check the canonical real path, not its original user spelling. This
    // also denies writes through aliases and follows the selected mount.
    if super::with_current(|p| p.contenedor != 0 && p.montajes.iter()
        .any(|m| m.solo_lectura && m.contiene_real(path))) {
        return Err(-abi::EROFS);
    }
    // Namespace anchors belong to the host, not to the contained process.
    // In particular, resolving virtual "/" must never authorize a directory
    // entry mutation in the parent of the container root or a mounted volume.
    let anchor = super::with_current(|p| {
        p.contenedor != 0 && (p.raiz.as_str() == path
            || p.montajes.iter().any(|m| m.origen.as_str() == path))
    });
    if anchor {
        return Err(-abi::EPERM);
    }
    // Defense in depth: resolved writes must remain within the writable root
    // or an explicitly configured volume, with component-aware boundaries.
    let allowed = super::with_current(|p| {
        let within = |root: &str| !root.is_empty() && path.strip_prefix(root)
            .is_some_and(|tail| tail.starts_with('/'));
        p.contenedor == 0 || within(&p.raiz)
            || p.montajes.iter().any(|m| !m.solo_lectura && within(&m.origen))
    });
    if !allowed { return Err(-abi::EPERM); }
    crate::drivers::txnlock::comprobar_escritura(super::current_pid(), path)
}

/// Un fichero administrado que se abrió **antes** de que empezara la
/// actualización no puede publicarse después: el punto ya copió su contenido
/// viejo, y dejarlo pasar es exactamente la grieta que la exclusión cierra.
/// Se comprueba al publicar, que es cuando el contenido llega de verdad al
/// disco.
fn sigue_pudiendo_publicar(protegida: bool) -> Result<(), i64> {
    sigue_pudiendo_publicar_de(super::current_pid(), protegida)
}

fn sigue_pudiendo_publicar_de(owner_pid: u64, protegida: bool) -> Result<(), i64> {
    if !protegida {
        return Ok(());
    }
    crate::drivers::txnlock::comprobar_ruta_administrada(owner_pid)
}

fn sys_open(path_ptr: u64, path_len: u64, flags: u64) -> Result<u64, i64> {
    let raw = user_str(path_ptr, path_len)?;
    open_path_snapshot(&raw, flags)
}
fn open_path_snapshot(raw: &str, flags: u64) -> Result<u64, i64> {
    open_path_with_mode(raw, flags, 0o666)
}

fn open_path_with_mode(raw: &str, flags: u64, requested: u16) -> Result<u64, i64> {
    let routed = v12_route(raw);
    // Native callers on the opt-in v12 root keep Soso's historical
    // implicit create-on-write behavior. Linux openat reaches the routed
    // path directly with explicit Linux create flags.
    let flags = if super::v12_io::root_test() && super::v12_io::reserved(&routed)
        && flags & abi::O_WRONLY != 0 && flags & abi::O_RDWR == 0 {
        flags | abi::O_CREAT
    } else { flags };
    open_routed_path(&routed, flags, requested)
}

fn open_v12_at(path: super::v12_io::AtPath<'_>, flags: u64, requested: u16, cloexec: bool, nofollow: bool) -> Result<u64,i64> {
    // A write-only/read-write overlay open can copy up even without
    // O_CREAT or O_TRUNC. Reserve FD capacity before any such mutation.
    if flags & (abi::O_CREAT | abi::O_EXCL | abi::O_TRUNC | abi::O_WRONLY | abi::O_RDWR) != 0
        && flags != super::v12_io::DIRECTORY_OPEN {
        let (owner, credentials) = super::current_file_authority()?;
        // Reserve the process FD capacity before publishing the name.
        // Keep the process identity and slot stable across the bounded
        // transaction; same PROCS -> VOLUME order as v12 write/read.
        return super::with_current(|p| {
            let space = p.space.as_ref().ok_or(-abi::ESRCH)?;
            if p.fds.id() != owner.process || p.contenedor != owner.namespace
                || space.id() != owner.epoch || p.credentials != credentials {
                return Err(-abi::EACCES);
            }
            let slot=p.fds.first_free(0)?;
            p.fds.reserve_slot(slot)?;
            let lease = super::v12_io::open_mutating(path, owner, credentials, flags, requested, p.v12_scope, nofollow)?;
            let fd = Some(Fd::V12Read { lease, pos: alloc::sync::Arc::new(spin::Mutex::new(0)), cloexec });
            p.fds.replace_reserved(slot,fd);
            Ok(slot as u64)
        });
    }
    let lease = super::v12_io::open_at_options(path, flags, nofollow)?;
    return super::with_current(|p| alloc_fd(p, Fd::V12Read { lease, pos: alloc::sync::Arc::new(spin::Mutex::new(0)), cloexec }));
}

fn open_routed_path(routed: &RoutedPath, flags: u64, requested: u16) -> Result<u64,i64> {
    let raw = routed.raw.as_str();
    // Reject an already-full table before allocating cache data, copying up
    // a layer or publishing a create. Final FD admission remains authoritative;
    // a concurrent thread may still consume the last slot after this check.
    super::with_current(|p|p.fds.reserve_free(1))?;
    if super::v12_io::reserved(raw) {
        // A reserved v12 path must never fall back to legacy VFS, even if
        // routing could not supply an authenticated request.
        let path = routed.request().ok_or(-abi::EINVAL)?;
        return open_v12_at(super::v12_io::AtPath::Request(path), flags, requested, false, false);
    }
    // This new access mode has not been implemented by the legacy VFS.
    if flags & abi::O_RDWR != 0 { return Err(-abi::ENOSYS); }
    // Native Soso O_WRONLY historically creates a missing file on the
    // unlayered filesystem, even without O_CREAT (init, sosh, legacy tools).
    // Only the final component may be absent; layered creation policy is
    // still enforced below, after following links and selecting the mount.
    let allow_missing = flags & (abi::O_WRONLY | abi::O_CREAT) != 0;
    let path = resolve_path_snapshot(raw,flags & (abi::O_CREAT|abi::O_EXCL)!=(abi::O_CREAT|abi::O_EXCL),allow_missing)?;
    // Capas (C2): con escritura se hace copy-up antes de tocar nada y se
    // trabaja en la capa de escritura; en lectura se abre la ruta ganadora.
    // Global mounts are not implicitly visible inside confined roots.
    let (raiz_c, capas_c) = raiz_y_capas();
    let con_capas = !capas_c.is_empty() && !raiz_c.is_empty() && super::capas::a_virtual(&raiz_c, &path).is_some();
    let path = if con_capas && flags & abi::O_WRONLY != 0 && !super::path::sin_raiz(&path) {
        let virtual_ = super::capas::a_virtual(&raiz_c, &path).ok_or(-abi::EINVAL)?;
        puede_escribir(&path)?;
        if flags & abi::O_EXCL != 0 && flags & abi::O_CREAT != 0 && super::capas::existe_visible(&raiz_c, &capas_c, &virtual_) {
            return Err(-abi::EEXIST);
        }
        if super::capas::existe_visible(&raiz_c, &capas_c, &virtual_) {
            // Copy-up: al abrir para escribir, el contenido de la capa
            // inferior pasa primero a la capa de escritura (directorios
            // incluidos). Con `O_TRUNC` se vacía igualmente abajo.
            super::capas::copy_up(&raiz_c, &capas_c, &virtual_)?;
        } else if flags & abi::O_CREAT == 0 {
            return Err(-abi::ENOENT);
        }
        path.clone()
    } else if con_capas && flags & abi::O_WRONLY == 0 {
        resolver_visible(&path)?
    } else {
        path.clone()
    };
    let nuevo = if flags & abi::O_WRONLY != 0 {
        puede_escribir(&path)?;
        let (dir, name) = if con_capas {
            padre_en_escritura(&path)?
        } else {
            resolve_parent(&path)?
        };
        let lookup = with_vfs(|| crate::vfs::lookup(dir, &name));
        let exists = lookup.is_ok();
        if flags & abi::O_EXCL != 0 && flags & abi::O_CREAT != 0 && exists {
            return Err(-abi::EEXIST);
        }
        if exists {
            let ino = lookup.unwrap();
            if with_vfs(|| crate::vfs::stat_inode(ino))?.file_type == sosofs::layout::FT_DIR {
                return Err(-abi::EISDIR);
            }
        }
        // T65: `O_CREAT|O_EXCL` **reserva el nombre ahora**, no al cerrar.
        //
        // Antes la entrada de directorio se materializaba en el volcado, así
        // que mientras el primer descriptor seguía abierto el `lookup` de un
        // segundo `O_EXCL` no encontraba nada y **ganaban los dos**. Y `O_EXCL`
        // es la única exclusión mutua que tiene soso —no hay `flock` ni
        // `fcntl`—, así que de ella depende el `crear_exclusivo` del contrato
        // durable de T46.
        //
        // Crear el fichero vacío aquí cierra la ventana: el segundo llega,
        // encuentra la entrada y recibe `EEXIST`.
        let mut reservado = None;
        if flags & abi::O_CREAT != 0 && flags & abi::O_EXCL != 0 && !exists {
            let mtime = crate::time::wall_secs();
            let ino = with_vfs(|| crate::vfs::create_file_exclusive(dir, &name, &[], mtime))?;
            reservado = Some(ino);
        }
        if exists {
            let ino=lookup.unwrap();
            let st=with_vfs(||crate::vfs::stat_inode(ino))?;
            if st.nlink()>1 || st._pad[..4]!=[0;4] {
                if st.size.get()>1024*1024 {return Err(-abi::EINVAL)}
                super::fcache::abrir(ino,dir,&name,||with_vfs(||crate::vfs::read_file(ino)))?;
                let pos=if flags & abi::O_APPEND!=0 {super::fcache::largo(ino).unwrap_or(0)} else {0};
                if flags & abi::O_TRUNC!=0 {super::fcache::truncar(ino,0).ok_or(-abi::EIO)?;}
                let fd=Fd::WriteBuf{inode:ino,dir,name,pos:alloc::sync::Arc::new(spin::Mutex::new(if flags & abi::O_TRUNC!=0{0}else{pos})),protegida:soso_update_core::es_administrada(&path)};
                return super::with_current(|p|alloc_fd(p,fd));
            }
        }
        let mut data = Vec::new();
        let mut append_ino = reservado;
        let mut append_pos = 0usize;
        if exists && flags & abi::O_APPEND != 0 {
            let ino = lookup.unwrap();
            if with_vfs(|| crate::vfs::stat_inode(ino))?.file_type == sosofs::layout::FT_FILE {
                append_ino = Some(ino);
                append_pos = with_vfs(|| crate::vfs::stat_inode(ino))?.size.get() as usize;
                if !path.starts_with("/var/") && !path.starts_with("/tmp/") {
                    data = with_vfs(|| crate::vfs::read_file(ino))?;
                }
            }
        }
        // N-001: reescribir un fichero que ya existe **no puede acortarlo**.
        //
        // Sin esto, abrir para escribir, ir a un offset y poner unos bytes
        // dejaba el fichero con sólo esos bytes: `StreamWrite` acumula lo
        // escrito y al cerrar hace `create_file`, que **reemplaza**. T33 lo
        // midió (`compartir/escritura-conserva-el-resto`): cinco bytes en el
        // offset 0 de un fichero de sesenta lo dejaban en cinco.
        //
        // Se carga el contenido para que las escrituras caigan **encima** y la
        // cola sobreviva. `WriteBuf` ya hacía exactamente eso y estaba muerta
        // tras un `let stream = true`; lo único que faltaba era elegirla.
        //
        // Con tope, y por una razón medida: cargar un fichero al abrirlo cuesta
        // leerlo entero, y por `/var/models/` pasan shards de cientos de MB que
        // hoy se escriben en streaming. Por encima del tope se conserva la
        // conducta de siempre, y queda dicho como límite.
        const CARGA_MAX: u64 = 1024 * 1024;
        let mut cargado = false;
        if exists && reservado.is_none() && flags & abi::O_APPEND == 0 && flags & abi::O_TRUNC == 0 {
            let ino = lookup.unwrap();
            let st = with_vfs(|| crate::vfs::stat_inode(ino))?;
            if st.file_type == sosofs::layout::FT_FILE && st.size.get() <= CARGA_MAX {
                cargado = true;
            }
        }
        if flags & abi::O_TRUNC != 0 {
            data.clear();
            append_pos = 0;
        }
        let pos = if cargado {
            // Reescritura: se empieza por el principio, como en POSIX sin
            // `O_APPEND`. Quien quiera añadir usa `O_APPEND` o `seek`.
            0
        } else if append_ino.is_some() && (path.starts_with("/var/") || path.starts_with("/tmp/")) {
            append_pos
        } else if flags & abi::O_TRUNC != 0 || !exists {
            0
        } else {
            data.len()
        };
        let protegida = soso_update_core::es_administrada(&path);
        if cargado {
            // El búfer lleva el fichero entero: al cerrar se reemplaza con él,
            // que es **una** transacción, igual que antes. Y si crece por
            // encima de 16 MiB, `convert_writebuf_to_stream` lo pasa a
            // streaming solo.
            {
                let ino = lookup.unwrap();
                super::fcache::abrir(ino, dir, &name, || with_vfs(|| crate::vfs::read_file(ino)))?;
                Fd::WriteBuf { inode: ino, dir, name, pos: alloc::sync::Arc::new(spin::Mutex::new(pos)), protegida }
            }
        } else if (!exists || flags & abi::O_TRUNC != 0)
            && flags & abi::O_APPEND == 0
            && !path.starts_with("/var/models")
        {
            // También un fichero que ya existe y se abre con `O_TRUNC` (`File::create`,
            // `read(true).write(true).truncate(true)`): va a la caché vacío y se
            // puede releer, que es lo que hace `fatfs` con su imagen. Antes caía en
            // `StreamWrite`, que sólo añade y no se puede leer (EBADF).
            // Fichero nuevo: va en la caché (`WriteBuf`), con acceso aleatorio.
            // Con `StreamWrite`, que sólo añade, `seek` + `write` escribían al
            // final: rustc rellena la posición de la raíz del `.rmeta` yendo
            // al byte 8, y el fichero salía con ese campo a cero y 8 bytes de
            // más («corrupt metadata»). Si crece por encima de 16 MiB,
            // `convert_writebuf_to_stream` lo pasa a streaming.
            let ino = match reservado {
                Some(ino) => ino,
                None if exists => lookup.unwrap(),
                None => {
                    let mtime = crate::time::wall_secs();
                    with_vfs(|| crate::vfs::create_file(dir, &name, &[], mtime))?
                }
            };
            super::fcache::abrir(ino, dir, &name, || Ok(Vec::new()))?;
            if exists {
                // Si otro descriptor ya lo tenía en la caché, `abrir` conserva su
                // contenido: `O_TRUNC` lo vacía igualmente.
                super::fcache::truncar(ino, 0).ok_or(-abi::EIO)?;
            }
            Fd::WriteBuf { inode: ino, dir, name, pos: alloc::sync::Arc::new(spin::Mutex::new(0)), protegida }
        } else {
            Fd::StreamWrite {
                dir,
                name,
                inode: append_ino,
                pos,
                buf: Vec::new(),
                protegida,
            }
        }
    } else {
        let ino = with_vfs(|| crate::vfs::resolve(&path))?;
        let st = with_vfs(|| crate::vfs::stat_inode(ino))?;
        if st.file_type == sosofs::layout::FT_DIR {
            // Capas (C2): el listado fusionado tapa por nombre y respeta los
            // whiteouts; el directorio `.socker-ocultos` no se enseña.
            let entries = if con_capas {
                let virtual_ = super::capas::a_virtual(&raiz_c, &path).ok_or(-abi::ENOENT)?;
                let lista = super::capas::entradas(&raiz_c, &capas_c, &virtual_)?;
                lista.into_iter().map(|(name, child, file_type)| {
                    let mut d = abi::Dirent { ino: child, file_type, name_len: name.len().min(abi::NAME_MAX) as u8, ..abi::Dirent::default() };
                    let n = name.len().min(abi::NAME_MAX);
                    d.name[..n].copy_from_slice(&name.as_bytes()[..n]);
                    d
                }).collect::<Vec<_>>()
            } else {
                with_vfs(|| crate::vfs::read_dir(ino))?
                    .into_iter()
                    .map(|(name, child)| {
                        let st = with_vfs(|| crate::vfs::stat_inode(child))?;
                        let mut d = abi::Dirent {
                            ino: child,
                            file_type: st.file_type,
                            name_len: name.len().min(abi::NAME_MAX) as u8,
                            ..abi::Dirent::default()
                        };
                        let n = name.len().min(abi::NAME_MAX);
                        d.name[..n].copy_from_slice(&name.as_bytes()[..n]);
                        Ok(d)
                    })
                    .collect::<Result<Vec<_>, i64>>()?
            };
            Fd::Dir { entries, pos: 0 }
        } else {
            let st = with_vfs(|| crate::vfs::stat_inode(ino))?;
            // Los shards de modelos van SIEMPRE en lazy, pese al umbral.
            //
            // `map_file` de soso-llm hace open → stat → mmap → close, y el
            // volumen de modelos es de sólo lectura: nadie lee un shard por el
            // fd. Pero el builder rellena los shards de streaming a múltiplos
            // de 64 KiB (`ALIGN_GPU_DMA_64K`) y `stat` devuelve el tamaño CON
            // relleno, así que los shards pequeños caían justo del lado eager:
            // se leía el shard entero —por la ruta con CRC de segmento, la
            // cara—, se copiaba al heap del kernel, y el `close()` inmediato lo
            // tiraba. Después las faltas de página lo volvían a leer entero.
            if st.size.get() > abi::LAZY_FILE_THRESHOLD || crate::vfs::is_sosomfs(ino) {
                Fd::LazyFile {
                    inode: ino,
                    size: st.size.get() as usize,
                    pos: 0,
                }
            } else {
                {
                    let (pdir, pname) = resolve_parent(&path).unwrap_or((0, String::new()));
                    super::fcache::abrir(ino, pdir, &pname, || with_vfs(|| crate::vfs::read_file(ino)))?;
                    Fd::File { inode: ino, pos: 0 }
                }
            }
        }
    };
    super::with_current(|p| alloc_fd(p, nuevo))
}

fn sys_close(fd: u64) -> Result<u64, i64> {
    let cerrado = super::with_current(|p| {
        let cerrado = p.fds.take(fd as usize).ok_or(-abi::EBADF)?;
        // El cerrojo de `flock` se va con el último descriptor del proceso
        // sobre ese fichero (en Linux, con el de la descripción abierta; sin
        // `fork`, aquí son lo mismo salvo `dup`, que también lo comparte).
        release_last_flock(p, &cerrado);
        p.fds.set_legacy_cloexec(fd as usize, false);
        Ok::<_, i64>(cerrado)
    })?;
    drop_fd_con(super::current_pid(), &cuota_syscall(), cerrado)?;
    Ok(0)
}

fn sys_seek(fd: u64, off: i64, whence: u64) -> Result<u64, i64> {
    if with_fd(fd, |f| Ok(matches!(f, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        return with_fd(fd, |slot| {
            let Fd::V12Read { lease, pos, .. } = slot else { return Err(-abi::EBADF); };
            let (_, st, _) = lease.metadata(owner, credentials)?;
            let mut pos = pos.lock();
            if lease.directory() {
                if whence != abi::SEEK_SET || off != 0 { return Err(-abi::EINVAL); }
                *pos = 0;
                return Ok(0);
            }
            let base = match whence {
                abi::SEEK_SET => 0,
                abi::SEEK_CUR => i64::try_from(*pos).map_err(|_| -abi::EINVAL)?,
                abi::SEEK_END => i64::try_from(st.size.get()).map_err(|_| -abi::EINVAL)?,
                _ => return Err(-abi::EINVAL),
            };
            let next = base.checked_add(off).filter(|n| *n >= 0).ok_or(-abi::EINVAL)?;
            *pos = next as usize;
            Ok(next as u64)
        });
    }
    with_fd(fd, |f| {
        let (pos, len) = match f {
            Fd::File { inode, pos } => {
                let len = super::fcache::largo(*inode).unwrap_or(0);
                (pos, len)
            }
            Fd::LazyFile { size, pos, .. } => (pos, *size),
            Fd::WriteBuf { inode, pos, .. } => {
                let mut pos = pos.lock();
                let base = match whence {
                    abi::SEEK_SET => 0,
                    abi::SEEK_CUR => i64::try_from(*pos).map_err(|_| -abi::EINVAL)?,
                    abi::SEEK_END => i64::try_from(super::fcache::largo(*inode).unwrap_or(0)).map_err(|_| -abi::EINVAL)?,
                    _ => return Err(-abi::EINVAL),
                };
                let next = base.checked_add(off).filter(|n| *n >= 0).ok_or(-abi::EINVAL)?;
                *pos = next as usize;
                return Ok(next as u64);
            }
            Fd::StreamWrite { pos, buf, .. } => {
                let len = *pos + buf.len();
                (pos, len)
            }
            _ => return Err(-abi::ESPIPE),
        };
        let base = match whence {
            abi::SEEK_SET => 0,
            abi::SEEK_CUR => *pos as i64,
            abi::SEEK_END => len as i64,
            _ => return Err(-abi::EINVAL),
        };
        let nuevo = base.checked_add(off).ok_or(-abi::EINVAL)?;
        if nuevo < 0 {
            return Err(-abi::EINVAL);
        }
        *pos = nuevo as usize;
        Ok(*pos as u64)
    })
}

fn v12_native_stat(path: super::v12_io::PathRequest<'_>, follow: bool, out: u64) -> Result<u64, i64> {
    let (ino, st, _) = super::v12_io::path_metadata(path, follow)?;
    let stat = abi::Stat { ino, size: st.size.get(), mtime: st.mtime.get(),
        file_type: st.file_type, _pad: [0; 7] };
    let bytes = unsafe { core::slice::from_raw_parts((&stat as *const abi::Stat).cast::<u8>(),
        core::mem::size_of::<abi::Stat>()) };
    linux_copyout(out, bytes)
}
fn sys_ota_kernel_identity(out:u64)->Result<u64,i64> {
    #[cfg(feature="v12-ota")]
    {
        if !super::v12_io::installed_root() || super::v12_io::ota_quarantined() {
            match super::v12_io::ota_quarantine_site() {
                Some(site) => crate::klogln!("V12_OTA_IDENTITY_REFUSED installed={} quarantined_at={}:{}",
                    super::v12_io::installed_root(), site.file(), site.line()),
                None => crate::klogln!("V12_OTA_IDENTITY_REFUSED installed={} quarantined={}",
                    super::v12_io::installed_root(), super::v12_io::ota_quarantined()),
            }
            return Err(-abi::EACCES);
        }
        let Some(measured)=crate::ota_boot_identity::measured() else {
            crate::klogln!("V12_OTA_IDENTITY_UNMEASURED reason={}",
                crate::ota_boot_identity::skipped_reason());
            return Err(-abi::ENOTSUP);
        };
        let hash=soso_update_core::hash::decode_hex_sha256(&measured.hash).ok_or(-abi::EIO)?;
        let identity=abi::OtaKernelIdentity{size:measured.size,sha256:hash};
        let bytes=unsafe{core::slice::from_raw_parts(
            (&identity as *const abi::OtaKernelIdentity).cast::<u8>(),
            core::mem::size_of::<abi::OtaKernelIdentity>())};
        // The contract (soso-update) is the copied length, like a read.
        linux_copyout(out,bytes).map(|_|bytes.len() as u64)
    }
    #[cfg(not(feature="v12-ota"))]
    {
        let _=out;
        Err(-abi::ENOTSUP)
    }
}

fn sys_stat_v12(path_ptr:u64,path_len:u64,out:u64)->Result<u64,i64> {
    let raw=user_str(path_ptr,path_len)?;
    let raw=v12_route(&raw);
    if !super::v12_io::reserved(&raw){return Err(-abi::ENOSYS);}
    let (ino,st,perms)=super::v12_io::path_metadata(raw.request().ok_or(-abi::EINVAL)?,false)?;
    let stat=abi::StatV12{ino,size:st.size.get(),mtime:st.mtime.get(),
        uid:perms.uid,gid:perms.gid,nlink:u32::from(st.nlink()),mode:perms.mode,
        file_type:st.file_type,_pad:0};
    let bytes=unsafe{core::slice::from_raw_parts((&stat as *const abi::StatV12).cast::<u8>(),
        core::mem::size_of::<abi::StatV12>())};
    linux_copyout(out,bytes)
}
fn sys_stat(path_ptr: u64, path_len: u64, out: u64) -> Result<u64, i64> {
    let raw = user_str(path_ptr, path_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        return v12_native_stat(raw.request().ok_or(-abi::EINVAL)?, true, out);
    }
    let path = resolve_path_snapshot(&raw,true,false)?;
    // Nada de prestar el búfer del usuario: se comprueba y se copia DENTRO de
    // `with_current`, que sostiene PROCS. `munmap` también necesita PROCS, así que
    // así no puede desmapear el rango entre la comprobación y la copia — y con
    // `unmap_range` devolviendo los frames al allocator GLOBAL, ese hueco no es
    // autolesión del proceso: el frame puede estar ya en otro.
    if !user_range_ok(out, core::mem::size_of::<abi::Stat>() as u64, true) {
        return Err(-abi::EFAULT);
    }
    let path = resolver_visible(&path)?;
    let (ino, st) = with_vfs(|| {
        let ino = crate::vfs::resolve(&path)?;
        Ok((ino, crate::vfs::stat_inode(ino)?))
    })?;
    let stat = abi::Stat {
        ino,
        size: st.size.get(),
        mtime: st.mtime.get(),
        file_type: st.file_type,
        _pad: [0; 7],
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&stat as *const abi::Stat).cast::<u8>(),
            core::mem::size_of::<abi::Stat>(),
        )
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

fn sys_getdents(fd: u64, buf: u64, len: u64) -> Result<u64, i64> {
    let mut dst = user_slice_mut(buf, len)?;
    if with_fd(fd, |f| Ok(matches!(f, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        let n = with_fd(fd, |f| {
            let Fd::V12Read { lease, pos, .. } = f else { return Err(-abi::EBADF); };
            let max = (dst.len() / abi::DIRENT_SIZE).min(64);
            if max == 0 { return Err(-abi::EINVAL); }
            let mut pos = pos.lock();
            let entries = lease.directory_page(owner, credentials, *pos, max)?;
            let mut written = 0;
            for (name, ino, file_type) in entries {
                let mut d = abi::Dirent { ino, file_type, name_len: name.len() as u8, ..abi::Dirent::default() };
                d.name[..name.len()].copy_from_slice(name.as_bytes());
                let bytes = unsafe { core::slice::from_raw_parts((&d as *const abi::Dirent).cast::<u8>(), abi::DIRENT_SIZE) };
                dst[written..written + abi::DIRENT_SIZE].copy_from_slice(bytes);
                written += abi::DIRENT_SIZE;
                *pos += 1;
            }
            Ok(written as u64)
        })?;
        dst.flush()?;
        return Ok(n);
    }
    let n = with_fd(fd, |f| {
        let Fd::Dir { entries, pos } = f else { return Err(-abi::ENOTDIR) };
        let mut escrito = 0usize;
        while *pos < entries.len() && escrito + abi::DIRENT_SIZE <= dst.len() {
            let d = &entries[*pos];
            let bytes = unsafe {
                core::slice::from_raw_parts(
                    (d as *const abi::Dirent).cast::<u8>(),
                    abi::DIRENT_SIZE,
                )
            };
            dst[escrito..escrito + abi::DIRENT_SIZE].copy_from_slice(bytes);
            escrito += abi::DIRENT_SIZE;
            *pos += 1;
        }
        Ok(escrito as u64)
    })?;
    dst.flush()?;
    Ok(n)
}

fn sys_mkdir(path_ptr: u64, path_len: u64) -> Result<u64, i64> {
    let raw = user_str(path_ptr, path_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        let path = raw.request().ok_or(-abi::EINVAL)?;
        return super::v12_io::mutate_path(path, |path| super::v12_io::PathMutation::Mkdir(path, 0o777));
    }
    mkdir_legacy_snapshot(&raw)
}

fn mkdir_legacy_snapshot(raw: &str) -> Result<u64,i64> {
    let path = resolve_path_snapshot(raw,false,true)?;
    puede_escribir(&path)?;
    let (raiz_c, capas_c) = raiz_y_capas();
    if !capas_c.is_empty() && !raiz_c.is_empty() && super::capas::a_virtual(&raiz_c, &path).is_some() {
        let virtual_ = super::capas::a_virtual(&raiz_c, &path).ok_or(-abi::EINVAL)?;
        if super::capas::existe_visible(&raiz_c, &capas_c, &virtual_) {
            return Err(-abi::EEXIST);
        }
        let (dir, name) = super::capas::padre_escritura(&raiz_c, &capas_c, &virtual_)?;
        let mtime = crate::time::wall_secs();
        with_vfs(|| crate::vfs::mkdir(dir, &name, mtime))?;
        super::capas::quitar_whiteout(&raiz_c, &virtual_);
        return Ok(0);
    }
    let (dir, name) = resolve_parent(&path)?;
    let mtime = crate::time::wall_secs();
    with_vfs(|| crate::vfs::mkdir(dir, &name, mtime))?;
    Ok(0)
}

fn sys_unlink(path_ptr: u64, path_len: u64) -> Result<u64, i64> {
    let raw = user_str(path_ptr, path_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        let path = raw.request().ok_or(-abi::EINVAL)?;
        return super::v12_io::mutate_path(path, |p| super::v12_io::PathMutation::RemoveEntry(p));
    }
    unlink_legacy_snapshot(&raw)
}

fn unlink_legacy_snapshot(raw: &str) -> Result<u64, i64> {
    let path = resolve_path_snapshot(raw,false,false)?;
    puede_escribir(&path)?;
    let (raiz_c, capas_c) = raiz_y_capas();
    if !capas_c.is_empty() && !raiz_c.is_empty() && super::capas::a_virtual(&raiz_c, &path).is_some() {
        let virtual_ = super::capas::a_virtual(&raiz_c, &path).ok_or(-abi::EINVAL)?;
        if !super::capas::existe_visible(&raiz_c, &capas_c, &virtual_) {
            return Err(-abi::ENOENT);
        }
        super::capas::borrar(&raiz_c, &capas_c, &virtual_)?;
        return Ok(0);
    }
    let (dir, name) = resolve_parent(&path)?;
    with_vfs(|| crate::vfs::unlink(dir, &name))?;
    Ok(0)
}

fn sys_chdir(path_ptr: u64, path_len: u64) -> Result<u64, i64> {
    let raw = user_str(path_ptr, path_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        let path = raw.request().ok_or(-abi::EINVAL)?;
        let (ino, canonical) = super::v12_io::directory_path(path)?;
        super::with_current(|p| { p.cwd = canonical; p.cwd_v12 = Some(ino); });
        return Ok(0);
    }
    // El cwd se guarda en forma **virtual** (lo que devuelve `getcwd` dentro
    // de un contenedor); se comprueba en la real.
    let (raiz,capas,montajes,cwd)=super::with_current(|p|(p.raiz.clone(),p.capas.clone(),p.montajes.clone(),p.cwd.clone()));
    let virtual_=super::path::follow_links(&raiz,&capas,&montajes,&cwd,&raw,true,false)?;
    let real=Some(if let Some(r)=super::path::en_volumen(&montajes,&virtual_){r}else{super::path::abs_path_raiz(&raiz,"/",&virtual_)?});
    let real_ref = real.as_deref().unwrap_or(&virtual_);
    let real_ref = resolver_visible(real_ref)?;
    let ino = with_vfs(|| crate::vfs::resolve(&real_ref))?;
    let st = with_vfs(|| crate::vfs::stat_inode(ino))?;
    if st.file_type != sosofs::layout::FT_DIR {
        return Err(-abi::ENOTDIR);
    }
    super::with_current(|p| { p.cwd = virtual_; p.cwd_v12 = None; });
    Ok(0)
}

fn sys_getcwd(buf_ptr: u64, len: u64) -> Result<u64, i64> {
    let (mut cwd, anchor) = super::with_current(|p| (p.cwd.clone(), p.cwd_v12));
    if let Some(ino) = anchor {
        cwd = super::v12_io::cwd_path(ino, super::v12_io::path(&cwd).ok_or(-abi::EINVAL)?)?;
        super::with_current(|p| { if p.cwd_v12 == Some(ino) { p.cwd = cwd.clone(); } });
    }
    let bytes = cwd.as_bytes();
    if len < bytes.len() as u64 + 1 {
        return Err(-abi::EINVAL);
    }
    // Comprobar y copiar bajo PROCS, no prestar el búfer: ver `sys_stat`.
    let total = bytes.len() as u64 + 1;
    if !user_range_ok(buf_ptr, total, true) {
        return Err(-abi::EFAULT);
    }
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(buf_ptr, bytes).ok_or(-abi::EFAULT)?;
        space
            .write_user(buf_ptr + bytes.len() as u64, &[0u8])
            .ok_or(-abi::EFAULT)?;
        Ok(buf_ptr)
    })
}

fn sys_spawn(path_ptr: u64, path_len: u64, args_ptr: u64, args_len: u64) -> Result<u64, i64> {
    let path = user_str(path_ptr, path_len)?;
    let args = if args_len == 0 { "" } else { &user_str(args_ptr, args_len)? };
    // El hijo hereda la consola del padre: si la shell corre por SSH, sus
    // coreutils deben escribir al canal SSH, no al puerto serie.
    let console = super::with_current(|p| p.console);
    let pid_real = super::spawn_console(&path, args, super::current_pid(), console)?;
    Ok(super::pid_para_llamante(pid_real))
}

/// `spawn_io(opts, raiz_ptr, raiz_len, mem_tope_paginas, cpu_pct)`. La raíz
/// del hijo (socker) va en los argumentos 2 y 3 y no en `SpawnIo`: todos los
/// clientes —libsoso, la libstd de rust-soso y el runtime de Sal— pasan ahí
/// ceros explícitos, mientras que alargar la estructura haría leer basura de
/// la pila a los binarios viejos (lo que ya pasó con `log_fd` y `cwd_len`).
/// `raiz_len == 0` = heredar (heredan también los topes del padre). Los
/// argumentos 4 (`r10`) y 5 (`r8`) son los topes C1: 0 = sin tope pedido (se
/// hereda con la raíz, ver `spawn_console_io_cwd`) — igual que la raíz, un
/// cliente viejo que ni los escribe deja 0 y no recibe basura.
fn sys_spawn_io(
    opts_ptr: u64,
    raiz_ptr: u64,
    raiz_len: u64,
    mem_tope_paginas: u64,
    cpu_pct: u64,
) -> Result<u64, i64> {
    // Namespace configuration belongs to the host. A confined child can
    // spawn ordinary descendants, but cannot select new roots, layers,
    // volumes, network identities or budgets.
    if !namespace_configuration_allowed()
        && (raiz_len != 0 || mem_tope_paginas != 0 || cpu_pct != 0) {
        return Err(-abi::EPERM);
    }
    let opts = user_slice(opts_ptr, core::mem::size_of::<abi::SpawnIo>() as u64)?;
    // user_slice returns bytes; its allocation does not promise SpawnIo alignment.
    // SpawnIo consists entirely of integer fields, so every bit pattern is valid.
    let opts = unsafe { core::ptr::read_unaligned(opts.as_ptr().cast::<abi::SpawnIo>()) };
    let path = user_str(opts.path_ptr, opts.path_len)?;
    let args = read_spawn_args(
        &path,
        opts.argv_ptr,
        opts.argv_count,
        opts.args_ptr,
        opts.args_len,
    )?;
    let env = read_spawn_env(opts.envp_ptr, opts.envp_count)?;
    // N-003: directorio de trabajo del hijo. `cwd_len == 0` hereda el del
    // padre. Un sosh anterior a este campo escribe 16 bytes menos: el kernel
    // lee basura de la pila y `user_str` responde ENAMETOOLONG en cada orden
    // (`ls` incluido). Una longitud por encima de PATH_MAX no es un cwd.
    let cwd = if opts.cwd_len == 0 || opts.cwd_len > super::path::PATH_MAX as u64 {
        None
    } else {
        Some(user_str(opts.cwd_ptr, opts.cwd_len)?)
    };
    // Raíz + capas (C2): el bloque de raíz codifica la capa de escritura y,
    // tras un `\n`, las capas de solo lectura de abajo arriba, una por línea,
    // tal y como las trae el manifiesto `capa=`. Un cliente viejo pasa una
    // sola línea sin `\n` y no ve ninguna diferencia. Cada capa se valida
    // como directorio existente **antes** de lanzar: una capa que no está es
    // un error del llamante, no un contenedor a medias.
    // Cuota de disco (C4): la línea `disco=<bytes>` va al final del bloque,
    // tras las capas. Se separa antes de validar: no es una capa. IP propia
    // (C5): `ip=<a.b.c.d>` va a continuación, con el mismo trato. Nombre
    // (C6): `nombre=<nombre>` va a continuación, tras la IP. Red propia
    // (C7): `red=propia` y `publicar=<host>:<dentro>` repetible, al final.
    let mut entrar = None;
    let mut servicio = String::new();
    let mut redes = Vec::new();
    let (raiz, capas_pedidas, disco_tope_bytes, ip_pedida, nombre_pedido, red_propia, publicados, publicados_udp, montajes): (Option<String>, Vec<String>, u64, [u8; 4], String, bool, Vec<(u16, u16)>, Vec<(u16, u16)>, Vec<super::path::Montaje>) = if raiz_len == 0 {
        (None, Vec::new(), 0, [0; 4], String::new(), false, Vec::new(), Vec::new(), Vec::new())
    } else if raiz_len > 4096 {
        return Err(-abi::ENAMETOOLONG);
    } else {
        let bloque = user_str_max(raiz_ptr, raiz_len, 4096)?;
        let mut partes = bloque.split('\n');
        let primera = partes.next().unwrap_or("").to_string();
        let mut caps: Vec<String> = Vec::new();
        let mut disco = 0u64;
        let mut ip = [0u8; 4];
        let mut nombre = String::new();
        let mut red = false;
        let mut publicados: Vec<(u16, u16)> = Vec::new();
        let mut publicados_udp: Vec<(u16, u16)> = Vec::new();
        let mut montajes: Vec<super::path::Montaje> = Vec::new();
        for linea in partes {
            let t = linea.trim();
            if t.is_empty() {
                continue;
            }
            if let Some((tipo @ ("exec" | "sonda"), v)) = t.split_once('=') {
                // C17: sólo el host puede entrar. La raíz identifica a la
                // semilla, no permite sustituir su configuración.
                if super::current_contenedor() != 0 || !env.is_empty()
                    || bloque.lines().count() != 2 || mem_tope_paginas != 0 || cpu_pct != 0 {
                    return Err(-abi::EPERM);
                }
                entrar = Some((v.parse::<u64>().map_err(|_| -abi::EINVAL)?, tipo == "sonda"));
            } else if let Some(v) = t.strip_prefix("servicio=") {
                if !servicio.is_empty() || !nombre_valido_bloque(v) {
                    return Err(-abi::EINVAL);
                }
                servicio = v.to_string();
            } else if let Some(v) = t.strip_prefix("privada=") {
                let (proyecto, red) = v.split_once(':').ok_or(-abi::EINVAL)?;
                if !nombre_valido_bloque(proyecto) || !nombre_valido_bloque(red)
                    || super::current_contenedor() != 0 {
                    return Err(-abi::EINVAL);
                }
                redes.push(v.to_string());
            } else if let Some(v) = t.strip_prefix("disco=") {
                disco = v.parse().map_err(|_| -abi::EINVAL)?;
            } else if let Some(v) = t.strip_prefix("ip=") {
                ip = parsear_ip_bloque(v).ok_or(-abi::EINVAL)?;
            } else if let Some(v) = t.strip_prefix("nombre=") {
                if !nombre_valido_bloque(v) {
                    return Err(-abi::EINVAL);
                }
                nombre = v.to_string();
            } else if let Some(v) = t.strip_prefix("red=") {
                red = match v {
                    "propia" => true,
                    // La red compartida es la de siempre: no hace falta
                    // mandarla, pero aceptarla deja al cliente decirla.
                    "compartida" => false,
                    _ => return Err(-abi::EINVAL),
                };
            } else if let Some(v) = t.strip_prefix("publicar=") {
                let Some((h, c)) = v.split_once(':') else {
                    return Err(-abi::EINVAL);
                };
                let puerto = |x: &str| -> Result<u16, i64> {
                    // 0 no es un puerto: lo rechaza el kernel aunque el
                    // cliente no lo haya validado.
                    match x.parse::<u16>() {
                        Ok(0) | Err(_) => Err(-abi::EINVAL),
                        Ok(p) => Ok(p),
                    }
                };
                let (host, cont) = (puerto(h)?, puerto(c)?);
                if publicados.iter().any(|&(h, c)| h == host || c == cont) {
                    return Err(-abi::EINVAL);
                }
                publicados.push((host, cont));
            } else if let Some(v) = t.strip_prefix("publicar_udp=") {
                let Some((h, c)) = v.split_once(':') else { return Err(-abi::EINVAL) };
                let puerto = |x: &str| match x.parse::<u16>() { Ok(0) | Err(_) => Err(-abi::EINVAL), Ok(p) => Ok(p) };
                let (host, cont) = (puerto(h)?, puerto(c)?);
                if publicados_udp.iter().any(|&(hh, cc)| hh == host || cc == cont) { return Err(-abi::EINVAL); }
                publicados_udp.push((host, cont));
            } else if let Some((ro,spec))=t.strip_prefix("bind_rw=").map(|s|(false,s))
                .or_else(|| if super::v12_io::root_test(){t.strip_prefix("bind_ro=").map(|s|(true,s))}else{None}) {
                if !super::v12_io::containers_enabled() || !super::with_current(|p|p.credentials.uid()==0) {
                    return Err(-abi::EPERM);
                }
                let (dest,source)=spec.split_once('|').ok_or(-abi::EINVAL)?;
                let valid=|p:&str|p.starts_with('/') && p!="/" && p.len()<=4096 &&
                    p[1..].split('/').all(|c|!c.is_empty() && !matches!(c,"."|".."|".socker-ocultos"|"@v12")
                        && !c.contains(['|',':','\0','\r','\n','\t']));
                if !valid(dest) || !valid(source) || super::path::sin_raiz(source) ||
                    dest=="/models" || dest.starts_with("/models/") ||
                    montajes.iter().any(|m|m.destino==dest || m.destino.starts_with(&format!("{dest}/"))
                        || dest.starts_with(&format!("{}/",m.destino))) {return Err(-abi::EINVAL);}
                montajes.push(super::path::Montaje{destino:dest.into(),origen:source.into(),
                    solo_lectura:ro,fichero:false,_export:None});
            } else if let Some((file, spec)) = t.strip_prefix("bind_ro=").map(|s| (false, s))
                .or_else(|| t.strip_prefix("file_ro=").map(|s| (true, s))) {
                // On v12 only `file_ro` gets here: `bind_ro` was taken above.
                let v12 = super::v12_io::root_test();
                if (v12 && !super::v12_io::containers_enabled())
                    || !super::with_current(|p| p.credentials.uid() == 0) {
                    return Err(-abi::EPERM);
                }
                let (dest, source) = spec.split_once('|').ok_or(-abi::EINVAL)?;
                if t != linea || !dest.starts_with('/') || dest.len() > 256
                    || dest.contains(['\0','\r','\t',':']) || dest == "/models" || dest.starts_with("/models/")
                    || dest[1..].split('/').any(|p| matches!(p, "" | "." | ".." | ".socker-ocultos" | "@v12"))
                    || montajes.iter().any(|m| m.destino == dest || m.destino.starts_with(&format!("{dest}/"))
                        || dest.starts_with(&format!("{}/", m.destino))) {
                    return Err(-abi::EINVAL);
                }
                let pin = if v12 {
                    // Same exported tree as v11. Admission resolves the file,
                    // refuses links and pins the v12 inode with its ancestors.
                    if !source.starts_with("/var/socker-projects/") || source.len() > 256
                        || source.contains(['\0','\r','\t','|',':'])
                        || source[1..].split('/').any(|p| matches!(p, "" | "." | ".." | ".socker-ocultos" | "@v12")) {
                        return Err(-abi::EINVAL);
                    }
                    None
                } else {
                    Some(with_vfs(|| crate::vfs::pin_export(source, file))?)
                };
                montajes.push(super::path::Montaje { destino: dest.into(), origen: source.into(),
                    solo_lectura: true, fichero: file, _export: pin });
            } else if let Some((solo_lectura, v)) = t.strip_prefix("vol=")
                .map(|v| (false, v)).or_else(|| t.strip_prefix("vol_ro=").map(|v| (true, v))) {
                let Some((destino, origen)) = v.split_once('|') else { return Err(-abi::EINVAL) };
                let normalizada = |p: &str| p.starts_with('/') && !p.ends_with('/') && !p.contains("//")
                    && !p.as_bytes().contains(&0)
                    && p.split('/').skip(1).all(|c| !c.is_empty() && c != "." && c != ".." && c != ".socker-ocultos");
                let origen_valido = origen.strip_prefix("/var/volumenes/").is_some_and(|resto| {
                    let mut partes = resto.split('/');
                    let nombre = partes.next().unwrap_or("");
                    let datos = partes.next().unwrap_or("");
                    !nombre.is_empty() && nombre.len() <= 64
                        && nombre.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                        && !nombre.starts_with('.') && !nombre.starts_with('-')
                        && datos == "datos" && partes.next().is_none()
                });
                if !normalizada(destino) || !normalizada(origen) || destino == "/" || destino == "/models"
                    || destino.starts_with("/models/") || !origen_valido
                    || montajes.iter().any(|m| m.destino == destino
                        || destino.starts_with(&format!("{}/", m.destino))
                        || m.destino.starts_with(&format!("{destino}/"))
                        || (m.origen == origen && (m.solo_lectura || solo_lectura))) {
                    return Err(-abi::EINVAL);
                }
                if super::v12_io::root_test() {
                    if !super::v12_io::containers_enabled() {return Err(-abi::ENOSYS);}
                    // Admission resolves and pins the real v12 inode.
                } else {
                    let ino = with_vfs(|| crate::vfs::resolve(origen))?;
                    if with_vfs(|| crate::vfs::stat_inode(ino))?.file_type != sosofs::layout::FT_DIR { return Err(-abi::ENOTDIR); }
                }
                montajes.push(super::path::Montaje {
                    destino: destino.to_string(), origen: origen.to_string(), solo_lectura, fichero: false, _export: None,
                });
            } else {
                caps.push(t.to_string());
            }
        }
        if servicio.is_empty() != redes.is_empty()
            || (!redes.is_empty() || !publicados.is_empty() || !publicados_udp.is_empty()) && !red {
            return Err(-abi::EINVAL);
        }
        (Some(primera), caps, disco, ip, nombre, red, publicados, publicados_udp, montajes)
    };
    for capa in &capas_pedidas {
        if capa.starts_with(super::v12_io::STORAGE_SPEC_PREFIX) {
            if !super::v12_io::containers_enabled(){return Err(-abi::ENOSYS);}
            super::v12_io::parse_storage_spec(capa)?;
            continue;
        }
        if capa.starts_with(super::v12_io::MOUNT_SPEC_PREFIX) {
            if !super::v12_io::containers_enabled(){return Err(-abi::ENOSYS);}
            if !super::v12_io::valid_mount_spec(capa){return Err(-abi::EINVAL);}
            continue;
        }
        if super::v12_io::root_test() {
            if !super::v12_io::containers_enabled() {return Err(-abi::ENOSYS);}
            // The prepared v12 topology resolver checks actual inode
            // identities and permissions; never consult the legacy VFS.
            if !capa.starts_with('/') || capa=="/" || capa.len()>4096
                || capa.as_bytes().contains(&0) || super::path::sin_raiz(capa) {
                return Err(-abi::EINVAL);
            }
            continue;
        }
        if !capa.starts_with('/') || capa.contains("..") {
            return Err(-abi::EINVAL);
        }
        if super::path::sin_raiz(capa) {
            return Err(-abi::EINVAL);
        }
        let ino = with_vfs(|| crate::vfs::resolve(capa))?;
        let st = with_vfs(|| crate::vfs::stat_inode(ino))?;
        if st.file_type != sosofs::layout::FT_DIR {
            return Err(-abi::ENOTDIR);
        }
    }
    let stdio = [
        opts.stdin_fd,
        opts.stdout_fd,
        opts.stderr_fd,
        abi::spawn_log_fd(opts.log_fd),
    ];
    // An explicit terminal selector is not a capability. Confined callers
    // may use their own console or a PTY master they actually hold.
    super::with_current(|p| {
        if p.contenedor == 0 { return Ok(()); }
        for &spec in &stdio {
            if spec == abi::FD_SERIAL_TTY && p.console != super::Console::Serial {
                return Err(-abi::EPERM);
            }
            if let Some(slot) = abi::pty_stdio_slot(spec) {
                if p.console != super::Console::Pty(slot)
                    && !p.fds.iter().flatten().any(|f| matches!(f, Fd::PtyMaster(s) if *s == slot)) {
                    return Err(-abi::EPERM);
                }
            }
        }
        Ok(())
    })?;
    // Un centinela `FD_SERIAL_TTY` despega al hijo de la sesión SSH del padre:
    // fd 0/1/2 quedan en `Fd::Tty` atados a la consola serie. Sin esto, el
    // askd heredaba el canal SSH, escribía el diagnóstico de carga ahí, y
    // `take()` del mismo fd de tubo tres veces dejaba stdout/stderr en tty
    // SSH de todos modos (2026-08-31).
    // Una semilla sin terminal (socker -d) sobrevive al cierre del SSH.
    let desligado = raiz.is_some() && entrar.is_none() && stdio[0] == abi::FD_CLOSED
        && !stdio.iter().copied().any(abi::stdio_es_tty);
    let console = if desligado || stdio.iter().any(|&f| f == abi::FD_SERIAL_TTY) {
        super::Console::Serial
    } else if let Some(slot) = stdio.iter().find_map(|&f| abi::pty_stdio_slot(f)) {
        super::Console::Pty(slot)
    } else {
        super::with_current(|p| p.console)
    };
    // Tope de CPU disparatado = ignorar (0 %) antes que imposibilitar el
    // proceso: el kernel recorta a 100 al construir el presupuesto.
    let pid_real = super::spawn_console_io_cwd(
        &path,
        &args,
        super::current_pid(),
        console,
        stdio,
        &env,
        cwd.as_deref(),
        raiz.as_deref(),
        mem_tope_paginas,
        cpu_pct.min(100),
        disco_tope_bytes,
        ip_pedida,
        &nombre_pedido,
        &capas_pedidas,
        red_propia,
        &publicados,
        &publicados_udp,
        &montajes,
        entrar,
        &servicio,
        &redes,
    )?;
    Ok(super::pid_para_llamante(pid_real))
}

/// Nombre de contenedor del bloque de raíz (C6), con el mismo criterio
/// que `socker_core::nombre_valido`: 1–64 caracteres alfanuméricos ASCII,
/// `-`, `_` y `.`, sin empezar por `.` ni `-`, sin saltos de línea.
fn nombre_valido_bloque(texto: &str) -> bool {
    if texto.is_empty() || texto.len() > 64 {
        return false;
    }
    let primero = texto.as_bytes()[0];
    if primero == b'.' || primero == b'-' {
        return false;
    }
    texto
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// IPv4 con puntos del bloque de raíz (C5), con el mismo criterio que
/// `socker_core::parsear_ip`: usable como dirección propia.
fn parsear_ip_bloque(texto: &str) -> Option<[u8; 4]> {
    let mut ip = [0u8; 4];
    let mut partes = texto.split('.');
    for slot in ip.iter_mut() {
        let p = partes.next()?;
        if p.is_empty() || p.len() > 3 || (p.len() > 1 && p.starts_with('0')) {
            return None;
        }
        *slot = p.parse().ok()?;
    }
    if partes.next().is_some() {
        return None;
    }
    if ip == [0; 4] || ip[0] == 127 || ip[0] >= 224 || ip == [255; 4] {
        return None;
    }
    Some(ip)
}

fn read_spawn_env(envp_ptr: u64, envp_count: u64) -> Result<alloc::string::String, i64> {
    // Cargo pasa a un `build.rs` unos cientos de variables (`CARGO_*`, cfg,
    // features): 4 KiB no alcanzaban.
    const MAX_ENVP: u64 = 1024;
    const MAX_ENV_BYTES: u64 = 64 * 1024;
    if envp_ptr == 0 || envp_count == 0 {
        return Ok(alloc::string::String::new());
    }
    if envp_count > MAX_ENVP {
        return Err(-abi::EINVAL);
    }
    envp_ptr
        .checked_add(envp_count.saturating_mul(16))
        .filter(|&end| end <= super::addrspace::USER_MAX)
        .ok_or(-abi::EFAULT)?;
    let mut total = 0u64;
    let mut lines: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();
    for i in 0..envp_count {
        let pair = envp_ptr + i * 16;
        let s_ptr = user_read_u64(pair)?;
        let s_len = user_read_u64(pair + 8)?;
        total = total.checked_add(s_len).ok_or(-abi::EINVAL)?;
        if total > MAX_ENV_BYTES {
            return Err(-abi::EINVAL);
        }
        lines.push(user_str_max(s_ptr, s_len, MAX_ENV_BYTES)?.into());
    }
    Ok(lines.join("\n"))
}

/// Sin tabla argv (cliente antiguo con `args_ptr`), el kernel construye
/// `[path, args]`: el crt0 descarta siempre argv[0], así que sin el path el
/// hijo perdería su único argumento.
fn read_spawn_args(
    path: &str,
    argv_ptr: u64,
    argv_count: u64,
    fallback_ptr: u64,
    fallback_len: u64,
) -> Result<alloc::vec::Vec<alloc::string::String>, i64> {
    // rustc enlaza con líneas de cientos de rlibs (el proc macro de zerocopy
    // pasa de 4 KiB): hasta 128 KiB y 4096 argumentos.
    const MAX_ARGV: u64 = 4096;
    const MAX_ARG_BYTES: u64 = 128 * 1024;
    if argv_ptr != 0 && argv_count > 0 {
        if argv_count > MAX_ARGV {
            return Err(-abi::EINVAL);
        }
        argv_ptr
            .checked_add(argv_count.saturating_mul(16))
            .filter(|&end| end <= super::addrspace::USER_MAX)
            .ok_or(-abi::EFAULT)?;
        let mut total = 0u64;
        let mut parts: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();
        for i in 0..argv_count {
            let pair = argv_ptr + i * 16;
            let s_ptr = user_read_u64(pair)?;
            let s_len = user_read_u64(pair + 8)?;
            total = total.checked_add(s_len).ok_or(-abi::EINVAL)?;
            if total > MAX_ARG_BYTES {
                return Err(-abi::EINVAL);
            }
            parts.push(user_str_max(s_ptr, s_len, MAX_ARG_BYTES)?.into());
        }
        return Ok(parts);
    }
    // Camino antiguo (`spawn_io`): el llamante no tiene un argv, tiene una
    // **línea**. Convertirla en argv es partirla por espacios, que es lo que
    // hacía cada programa por su cuenta hasta T62. Meterla entera como un solo
    // argumento haría que `soso-improve eco-servidor 9460` viera una orden
    // llamada «eco-servidor 9460» — y así estaba: el juntado que `entry!` hacía
    // al otro lado lo tapaba.
    //
    // Quien necesite pasar un argumento con espacios usa `spawn_io_ex`, que
    // lleva argv de verdad y no pasa por aquí.
    let mut argv: alloc::vec::Vec<alloc::string::String> = alloc::vec![path.into()];
    if fallback_len != 0 {
        let linea = user_str(fallback_ptr, fallback_len)?;
        argv.extend(linea.split_whitespace().map(alloc::string::String::from));
    }
    Ok(argv)
}

fn user_read_u64(addr: u64) -> Result<u64, i64> {
    let s = user_slice(addr, 8)?;
    Ok(u64::from_le_bytes((&*s).try_into().unwrap()))
}

fn sys_pipe() -> Result<u64, i64> {
    super::with_current_memoria(|p, available| {
        let before=p.fds.storage_pages();
        p.fds.reserve_free(2)?;
        let growth=p.fds.storage_pages().saturating_sub(before);
        let remaining=if available==u64::MAX{u64::MAX}else{available.saturating_sub(growth)};
        // Resolve both numbers before allocating the object. No fallible
        // FD operation remains after allocation and no partial pipe leaks.
        let read_fd=p.fds.first_free(0)?;
        let write_fd=p.fds.first_free(read_fd.checked_add(1).ok_or(-abi::EMFILE)?)?;
        let id = pipe::alloc_pipe(p.contenedor,remaining)?;
        pipe::add_reader(id);
        pipe::add_writer(id);
        p.fds.replace_reserved(read_fd,Some(Fd::PipeRead(id)));
        p.fds.replace_reserved(write_fd,Some(Fd::PipeWrite(id)));
        Ok(((write_fd as u64) << 32) | read_fd as u64)
    })
}

fn sys_kill(pid: i64, sig: u64) -> Result<u64, i64> {
    super::kill_target(pid, sig).map(|n| n as u64)
}

fn sys_setpgid(pid: u64, pgid: u64) -> Result<u64, i64> {
    super::setpgid(pid, pgid).map(|_| 0)
}

fn sys_setsid() -> Result<u64, i64> {
    super::setsid()
}

fn sys_tcsetpgrp(pgid: u64) -> Result<u64, i64> {
    super::tcsetpgrp(pgid).map(|_| 0)
}

fn sys_wait(f: &mut SyscallFrame) -> Result<u64, i64> {
    esperar_hijo(f, -1, 0, false)
}

fn sys_waitpid(f: &mut SyscallFrame, pid: i64, flags: u64) -> Result<u64, i64> {
    if flags & !(abi::WNOHANG | abi::WUNTRACED | abi::WCONTINUED) != 0 {
        return Err(-abi::EINVAL);
    }
    esperar_hijo(f, pid, flags, true)
}

/// `wait` y `waitpid`. `nuevo` = contestar con `waitpid_pack` (el `wait`
/// viejo sólo informa de muertes, con `wait_pack`).
fn esperar_hijo(f: &mut SyscallFrame, pid: i64, flags: u64, nuevo: bool) -> Result<u64, i64> {
    let me = super::current_pid();
    // `WaitingChild` tiene que armarse con PROCS cogido. Si se suelta el
    // candado, se mira que no hay zombi, y luego se duerme, el hijo puede
    // morir en ese hueco, convertirse en zombi y no despertar a nadie:
    // sosh se queda en wait() para siempre (A7 en TCG, 2026-09-09). Con
    // askd vivo como hermano, ECHILD nunca llega a desbloquear.
    x86_64::instructions::interrupts::disable();
    let mut procs = super::PROCS.lock();
    let mi_cont = procs
        .iter()
        .find(|p| p.pid == me)
        .map(|p| p.contenedor)
        .unwrap_or(0);
    // El filtro llega en la vista del llamante: pid > 0 es pid de vista y
    // < -1 es -pgid de vista (0 = mi propio grupo, que en real ya lo es).
    let filtro = match pid {
        0 => {
            let pgid = procs.iter().find(|p| p.pid == me).map(|p| p.pgid).unwrap_or(0);
            -(pgid as i64)
        }
        p if p > 0 => match super::pid_real_de_vista(&procs, mi_cont, p as u64) {
            Some(real) => real as i64,
            // Vista inexistente en mi contenedor: no hay tal hijo.
            None => i64::MIN,
        },
        p => match super::pid_real_de_vista(&procs, mi_cont, p.unsigned_abs() as u64) {
            Some(real) => -(real as i64),
            None => i64::MIN,
        },
    };
    let es_hijo =
        |p: &super::Process| p.parent == me && !p.is_thread && super::hijo_encaja(filtro, p.pid, p.pgid);
    let resultado = if !procs.iter().any(es_hijo) {
        Some(Err(-abi::ECHILD))
    } else if let Some(i) = procs
        .iter()
        .position(|p| es_hijo(p) && matches!(p.state, State::Zombie(_)))
    {
        // Vista antes de retirar: tras el `remove` el hijo ya no está en
        // la lista y `vista_de_pid` daría 0.
        let (hpid, code) = match procs[i].state {
            State::Zombie(c) => (procs[i].pid, c),
            _ => unreachable!(),
        };
        let vistos = super::vista_de_pid(&procs, mi_cont, hpid);
        procs.remove(i);
        Some(Ok(if nuevo {
            abi::waitpid_pack(vistos, abi::WAIT_EXIT, code)
        } else {
            super::wait_pack(vistos, code)
        }))
    } else if let Some((pid_h, tipo, code)) = procs
        .iter_mut()
        .find(|p| {
            es_hijo(p) && p.senales.aviso_wait.is_some_and(|(t, _)| super::evento_pedido(t, flags))
        })
        .map(|p| {
            let (tipo, code) = p.senales.aviso_wait.take().unwrap();
            (p.pid, tipo, code)
        })
    {
        let vistos = super::vista_de_pid(&procs, mi_cont, pid_h);
        Some(Ok(abi::waitpid_pack(vistos, tipo, code)))
    } else if flags & abi::WNOHANG != 0 {
        Some(Ok(0))
    } else {
        None
    };
    if let Some(r) = resultado {
        drop(procs);
        x86_64::instructions::interrupts::enable();
        return r;
    }
    let idx = procs
        .iter()
        .position(|p| p.pid == me)
        .expect("wait sin proceso");
    if procs[idx].kill_pending {
        let code = procs[idx].kill_code;
        drop(procs);
        super::exit_current(code);
    }
    super::addrspace::activate_kernel();
    procs[idx].ctx = ctx_from_frame(f);
    procs[idx].state = State::WaitingChild { filtro, flags, nuevo, linux_status: None };
    crate::arch::percpu::set_current_pid(0);
    drop(procs);
    super::schedule();
}

fn sys_sigaction(sig: u64, manejador: u64, flags: u64, restaurador: u64) -> Result<u64, i64> {
    if flags != 0
        || !abi::senal_valida(sig)
        || abi::SENALES_INCAPTURABLES & abi::sig_bit(sig) != 0
    {
        return Err(-abi::EINVAL);
    }
    let es_funcion = manejador > abi::SIG_IGN;
    if es_funcion && (manejador >= USER_MAX || restaurador == 0 || restaurador >= USER_MAX) {
        return Err(-abi::EFAULT);
    }
    let me = super::current_pid();
    let mut procs = super::PROCS.lock();
    let yo = procs.iter().position(|p| p.pid == me).ok_or(-abi::ESRCH)?;
    let anterior = procs[yo].senales.acciones[sig as usize];
    let esp = procs[yo].space.as_ref().map(|s| s.id());
    // Ignorarla descarta lo pendiente (POSIX); lo mismo si su defecto es ignorar.
    let descartar = manejador == abi::SIG_IGN
        || (manejador == abi::SIG_DFL
            && matches!(
                super::senal::defecto(sig),
                super::senal::Defecto::Ignorar | super::senal::Defecto::Continuar
            ));
    // Las acciones son del proceso: todos los hilos del mismo espacio.
    for p in procs.iter_mut() {
        if p.pid == me || (esp.is_some() && p.space.as_ref().map(|s| s.id()) == esp) {
            p.senales.acciones[sig as usize] = manejador;
            if es_funcion {
                p.senales.restaurador = restaurador;
            }
            if descartar {
                p.senales.pendientes &= !abi::sig_bit(sig);
            }
        }
    }
    Ok(anterior)
}

fn sys_sigprocmask(how: u64, set: u64) -> Result<u64, i64> {
    let set = set & !abi::SENALES_INCAPTURABLES;
    super::with_current(|p| {
        let anterior = p.senales.mascara;
        p.senales.mascara = match how {
            abi::SIG_BLOCK => anterior | set,
            abi::SIG_UNBLOCK => anterior & !set,
            abi::SIG_SETMASK => set,
            _ => return Err(-abi::EINVAL),
        };
        if p.senales.entregables() != 0 {
            // Al desbloquear, lo pendiente se entrega antes de volver.
            super::senal::marcar();
        }
        Ok(anterior)
    })
}

fn sys_alarm(ms: u64) -> Result<u64, i64> {
    let ahora = crate::arch::pit::uptime_ms();
    super::with_current(|p| {
        let antes = p.senales.alarma_ms;
        let quedaba = if antes == 0 { 0 } else { antes.saturating_sub(ahora).max(1) };
        p.senales.alarma_ms = if ms == 0 { 0 } else { ahora.saturating_add(ms) };
        Ok(quedaba)
    })
}

/// Vuelta de un manejador. El marco viene del usuario: [`senal::leer_marco`]
/// lo valida entero antes de cargar nada en la CPU.
fn sys_sigreturn(f: &SyscallFrame) -> Result<u64, i64> {
    let space = super::current_space().ok_or(-abi::EFAULT)?;
    let Some((ctx, fpu, mascara)) = super::senal::leer_marco(&space, f.user_rsp) else {
        drop(space);
        super::kill_current("sigreturn: marco de señal inválido");
    };
    drop(space);
    x86_64::instructions::interrupts::disable();
    super::with_current(|p| {
        p.fpu = fpu;
        p.senales.mascara = mascara;
    });
    super::block_current(ctx, State::Runnable);
}

fn sys_sbrk(delta: i64) -> Result<u64, i64> {
    mover_brk(|actual| actual.checked_add_signed(delta))
}

/// Mueve el `brk` del espacio actual a lo que diga `destino(actual)` y devuelve
/// el anterior. La lectura y el cambio van bajo el mismo candado: dos hilos que
/// piden a la vez reciben trozos distintos.
fn mover_brk(destino: impl FnOnce(u64) -> Option<u64>) -> Result<u64, i64> {
    super::with_current_memoria(|p, available| {
        let space = p.space.as_ref().ok_or(-abi::ENOMEM)?;
        space.mover_brk(|old, minimo| {
            let nuevo = destino(old)
                .filter(|&b| b >= minimo && b <= BRK_MAX.min(0x4800_0000))
                .ok_or(-abi::ENOMEM)?;
            let old_end=old.checked_next_multiple_of(4096).ok_or(-abi::ENOMEM)?;
            let new_end=nuevo.checked_next_multiple_of(4096).ok_or(-abi::ENOMEM)?;
            if new_end>old_end{
                space.map_fresh_range_budgeted(old_end,new_end-old_end,
                    super::addrspace::UserProt::Rw,available).ok_or(-abi::ENOMEM)?;
            }else if new_end<old_end{
                // BRK owns this range; retain the partial last page. Do
                // not retire pinned frames or leave stale reclaim entries.
                let len=old_end-new_end;
                let _guard=crate::mm::reclaim::guard_unpinned_range(space,new_end,len).ok_or(-abi::EBUSY)?;
                crate::mm::reclaim::forget_range(space,new_end,len);
                space.unmap_range(new_end,len);
            }
            Ok(nuevo)
        })
    })
}

fn sys_mmap(addr: u64, len: u64, fd: u64, offset: u64) -> Result<u64, i64> {
    if len == 0 {
        return Err(-abi::EINVAL);
    }
    let len_aligned = len.checked_next_multiple_of(4096).ok_or(-abi::EINVAL)?;
    if fd != u64::MAX {
        let lease = with_fd(fd, |slot| Ok(match slot {
            Fd::V12Read { lease, .. } => Some(lease.clone()),
            _ => None,
        }))?;
        if let Some(lease) = lease {
            let (owner,credentials)=super::current_file_authority()?;
            if let Some((ino,size))=lease.model_mapping(owner,credentials)? {
                return mmap_model_readonly(addr,len,len_aligned,offset,ino,size,owner,credentials);
            }
            return mmap_v12_snapshot(addr, len, len_aligned, offset, lease);
        }
    }
    let (inode, file_len, writable) = if fd == u64::MAX {
        (0u64, 0u64, true)
    } else {
        let (ino, fsize) = super::with_current(|p| {
            let slot = p
                .fds
                .get(fd as usize)
                .and_then(|s| s.as_ref())
                .ok_or(-abi::EBADF)?;
            match slot {
                Fd::File { inode, .. } => {
                    Ok((*inode, super::fcache::largo(*inode).unwrap_or(0) as u64))
                }
                Fd::LazyFile { inode, size, .. } => Ok((*inode, *size as u64)),
                _ => Err(-abi::EBADF),
            }
        })?;
        let end = offset.checked_add(len).ok_or(-abi::EINVAL)?;
        if offset >= fsize || end > fsize {
            return Err(-abi::EINVAL);
        }
        (ino, fsize, false)
    };
    super::with_current_memoria(|p, available| {
        // Tope C1: la región nace perezosa, pero reservarla ya cuenta (si
        // no, el límite se cobraría en el fault, que mata en vez de dar
        // ENOMEM). El fault-in comprueba además por si la región creció.
        let extra = len_aligned / 4096;
        if extra > available {
            return Err(-abi::ENOMEM);
        }
        let space = p.space.as_ref().ok_or(-abi::ENOMEM)?;
        let virt = space.with_mmap_mut(|book| {
            let virt = super::mmap::next_addr(&book.regions, addr, len_aligned).ok_or(-abi::ENOMEM)?;
            book.reserve_region(available.saturating_sub(extra))?;
            book.regions.push(super::mmap::MmapRegion {
                virt_start: virt,
                len: len_aligned,
                inode,
                file_offset: offset,
                file_len,
                writable,
                exec: false,
                sin_acceso: false,
                shm_id: 0,
                v12_snapshot: false,
            });
            if virt >= book.next {
                book.next = virt + len_aligned;
            }
            Ok::<u64, i64>(virt)
        })?;
        Ok(virt)
    })
}

/// Reserve a lazy, private, immutable mapping. No payload allocation or
/// disk I/O here. v12_snapshot protects the region against mprotect,
/// mremap, fork and legacy file faults; a nonzero synthetic inode selects
/// the separate checked model fault path.
fn mmap_model_readonly(addr:u64,len:u64,aligned:u64,offset:u64,ino:u64,size:u64,
    owner:sosofs::permissions::DescriptorOwner,credentials:super::credentials::Credentials)->Result<u64,i64>{
    if addr!=0 || offset%4096!=0 || ino<crate::fs::MODEL_INODE_BASE{return Err(-abi::EINVAL);}
    let end=offset.checked_add(len).filter(|&n|n<=size).ok_or(-abi::EINVAL)?;
    super::with_current_memoria(|p,available|{
        let space=p.space.as_ref().ok_or(-abi::ENOMEM)?;
        if p.fds.id()!=owner.process || p.contenedor!=0 || owner.namespace!=0
            || p.v12_scope.is_some() || space.id()!=owner.epoch || p.credentials!=credentials{
            return Err(-abi::EACCES);
        }
        if aligned/4096>available{return Err(-abi::ENOMEM);}
        space.with_mmap_mut(|book|{
            let base=super::mmap::next_addr(&book.regions,0,aligned).ok_or(-abi::ENOMEM)?;
            // The allocator owns this window; still reject existing PTEs
            // before inserting a new backing identity.
            if (base..base+aligned).step_by(4096).any(|va|space.is_mapped(va)){
                return Err(-abi::EEXIST);
            }
            book.reserve_region(available.saturating_sub(aligned/4096))?;
            book.regions.push(super::mmap::MmapRegion{
                virt_start:base,len:aligned,inode:ino,file_offset:offset,file_len:end,
                writable:false,exec:false,sin_acceso:false,shm_id:0,v12_snapshot:true,
            });
            book.next=book.next.max(base+aligned);
            Ok(base)
        })
    })
}

/// Map a bounded authorized snapshot, never a legacy inode. The mapping
/// has private resident frames, read-only and NX for its whole lifetime.
fn mmap_v12_snapshot(addr: u64, len: u64, aligned: u64, offset: u64,
    lease: alloc::sync::Arc<super::v12_io::ReadLease>) -> Result<u64, i64> {
    if addr != 0 || offset % 4096 != 0 || len > 16 * 1024 * 1024 {
        return Err(-abi::EINVAL);
    }
    let (owner, credentials) = super::current_file_authority()?;
    let off = usize::try_from(offset).map_err(|_| -abi::EINVAL)?;
    let data = lease.snapshot(owner, credentials, off, len as usize)?;
    super::with_current_memoria(|p, available| {
        let space = p.space.as_ref().ok_or(-abi::ENOMEM)?;
        if p.fds.id() != owner.process || p.contenedor != owner.namespace
            || space.id() != owner.epoch || p.credentials != credentials {
            return Err(-abi::EACCES);
        }
        let scratch=(data.capacity() as u64).div_ceil(4096);
        let available=available.checked_sub(scratch).ok_or(-abi::ENOMEM)?;
        let (base,cost)=space.with_mmap_mut(|book|{
            let base=super::mmap::next_addr(&book.regions,0,aligned).ok_or(-abi::ENOMEM)?;
            if (base..base+aligned).step_by(4096).any(|va|space.is_mapped(va)){
                return Err(-abi::EEXIST);
            }
            let tables=space.range_table_pages(base,aligned).ok_or(-abi::ENOMEM)?;
            let cost=(aligned/4096).checked_add(tables).ok_or(-abi::ENOMEM)?;
            book.reserve_region(available.checked_sub(cost).ok_or(-abi::ENOMEM)?)?;
            Ok::<_,i64>((base,cost))
        })?;
        space.map_fresh_range_budgeted(base,aligned,super::addrspace::UserProt::R,cost)
            .ok_or(-abi::ENOMEM)?;
        // Kernel direct copy; all user PTEs are already read-only + NX.
        if space.write(base, &data).is_none() {
            space.unmap_range(base, aligned);
            return Err(-abi::EFAULT);
        }
        space.with_mmap_mut(|book| {
            book.regions.push(super::mmap::MmapRegion {
                virt_start: base, len: aligned, inode: 0, file_offset: 0, file_len: 0,
                writable: false, exec: false, sin_acceso: false, shm_id: 0,
                v12_snapshot: true,
            });
            book.next = book.next.max(base+aligned);
        });
        Ok(base)
    })
}

fn sys_munmap(addr: u64, len: u64) -> Result<u64, i64> {
    if len == 0 {
        return Err(-abi::EINVAL);
    }
    if len > u64::MAX - 4096 {
        return Err(-abi::EINVAL);
    }
    let len_aligned = len.next_multiple_of(4096);
    super::with_current_memoria(|p,available| {
        let space = p.space.as_ref().ok_or(-abi::ENOMEM)?;
        let end = addr.checked_add(len_aligned).filter(|end| *end <= USER_MAX).ok_or(-abi::EINVAL)?;
        // Cortar una página de 2 MiB de solo lectura la suelta entera: un DMA
        // en curso sobre el resto de esa página también lo impide.
        const HUGE: u64 = 2 * 1024 * 1024;
        let pin_start = if space.corta_huge_ro(addr) { addr & !(HUGE - 1) } else { addr & !0xfff };
        let pin_end = end.checked_next_multiple_of(if space.corta_huge_ro(end) { HUGE } else { 4096 })
            .ok_or(-abi::EINVAL)?;
        let _pin_guard = crate::mm::reclaim::guard_unpinned_range(space, pin_start, pin_end - pin_start)
            .ok_or(-abi::EBUSY)?;
        // The current cross-CPU shootdown is asynchronous. Do not recycle
        // candidate model frames while another task can use this space.
        if space.compartido() && space.with_mmap_mut(|book|book.regions.iter().any(|r|
            r.v12_snapshot && r.inode>=crate::fs::MODEL_INODE_BASE
                && r.virt_start<end && r.virt_start.saturating_add(r.len)>addr)) {
            return Err(-abi::EBUSY);
        }
        if addr % 4096 != 0 && space.with_mmap_mut(|book|
            book.regions.iter().any(|r| r.v12_snapshot && r.virt_start < end
                && r.virt_start.saturating_add(r.len) > (addr & !0xfff))) {
            return Err(-abi::EINVAL);
        }
        let shm_touch=space.with_mmap_mut(|book|{
            let touches=|r:&&super::mmap::MmapRegion|r.shm_id!=0 && r.virt_start<end &&
                r.virt_start.saturating_add(r.len)>addr;
            let count=book.regions.iter().filter(touches).count();
            let cost=super::addrspace::MmapBook::storage_pages_for(count);
            if cost>available{return Err(-abi::ENOMEM);}
            let mut list=alloc::vec::Vec::new();
            list.try_reserve_exact(count).map_err(|_|-abi::ENOMEM)?;
            let room=available.checked_sub(super::addrspace::MmapBook::storage_pages_for(list.capacity()))
                .ok_or(-abi::ENOMEM)?;
            list.extend(book.regions.iter().filter(touches).cloned());
            // Splitting SHM would duplicate a reference; reject before any edit.
            if list.iter().any(|r|r.virt_start<addr || r.virt_start.saturating_add(r.len)>end){
                return Err(-abi::EINVAL);
            }
            let extra=super::mmap::edit_growth(&book.regions,addr,len_aligned,false).ok_or(-abi::ENOMEM)?;
            book.reserve_regions(extra,room)?;
            Ok::<_,i64>(list)
        })?;
        // Splitting shared regions would duplicate their single reference.
        if shm_touch.iter().any(|r| r.virt_start < addr || r.virt_start.saturating_add(r.len) > end) {
            return Err(-abi::EINVAL);
        }
        // PROCS prevents new user faults/registrations during removal.
        // Wait for any selected victim to finish detaching before reuse.
        crate::mm::reclaim::forget_range(space,addr,len_aligned);
        let ok = space.with_mmap_mut(|book| {
            super::mmap::remove_region(&mut book.regions, addr, len_aligned)
        });
        if !ok {
            return Err(-abi::EINVAL);
        }
        // Por tramos enteros, nunca de 4 KiB en 4 KiB: así no se reconocía
        // ninguna página de 2 MiB, y se quedaba mapeada bajo el mmap siguiente.
        let mut va = addr;
        while va < end {
            let shm = shm_touch.iter().find(|r| va >= r.virt_start && va < r.virt_start.saturating_add(r.len));
            let next = match shm {
                Some(r) => r.virt_start.saturating_add(r.len),
                None => shm_touch.iter().map(|r| r.virt_start).filter(|&s| s > va).min().unwrap_or(end),
            }.min(end);
            if shm.is_some() {
                space.unmap_range_keep_frames(va, next - va);
            } else {
                space.unmap_range(va, next - va);
            }
            va = next;
        }
        for r in &shm_touch {
            if r.virt_start >= addr && r.virt_start.saturating_add(r.len) <= end {
                super::shm::drop_ref(r.shm_id);
            }
        }
        // Y darlas de baja en el reclaim: si no, la cola se queda con VAs que ya
        // no existen y que el asignador de mmap puede reutilizar para otra cosa
        // (`mmap::next_addr` es first-fit). Además es lo que mantiene la cola del
        // tamaño del working set en vez de crecer con cada shard que se libera.

        // `unmap_range` sólo invalida el TLB de esta CPU. Otro hilo vivo puede
        // conservar la traducción —el que creó un hilo escribió en su bloque—
        // y, si `mmap` reparte la misma dirección, escribiría en un marco ajeno.
        if space.compartido() {
            crate::arch::apic::tlb_shootdown_all();
        }
        Ok(0)
    })
}

#[cfg(feature = "drv-gpu-nvidia")]
fn sys_gpu_info(out: u64) -> Result<u64, i64> {
    let n = core::mem::size_of::<abi::GpuInfo>() as u64;
    if !user_range_ok(out, n, true) {
        return Err(-abi::EFAULT);
    }
    let info = crate::drivers::gpu::info();
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&info as *const abi::GpuInfo).cast::<u8>(),
            n as usize,
        )
    };
    // Copia bajo PROCS: ver `sys_stat`.
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

fn sys_ping(addr_be: u64, timeout_ms: u64) -> Result<u64, i64> {
    let addr = (addr_be as u32).to_be_bytes();
    // The ICMP implementation uses the host interface directly and holds
    // NET while polling. It has no container routing or rate accounting.
    // Keep self/loopback diagnostics without granting that global primitive.
    let (container, own) = super::with_current(|p| (p.contenedor, p.ip_contenedor));
    if container != 0 {
        if addr == [0; 4] || addr == [255; 4] { return Err(-abi::EINVAL); }
        if addr[0] == 127 || (own != [0; 4] && addr == own) { return Ok(0); }
        return Err(-abi::EPERM);
    }
    crate::net::ping(addr, timeout_ms)
}

fn sys_netinfo(out: u64) -> Result<u64, i64> {
    let n = core::mem::size_of::<abi::NetInfo>() as u64;
    if !user_range_ok(out, n, true) {
        return Err(-abi::EFAULT);
    }
    let info = crate::net::info();
    let bytes = unsafe {
        core::slice::from_raw_parts((&info as *const abi::NetInfo).cast::<u8>(), n as usize)
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

/// `SYS_BATERIA(out, modo)`: batería y cargador por ACPI (`drivers::bateria`).
fn sys_bateria(out: u64, modo: u64) -> Result<u64, i64> {
    let n = core::mem::size_of::<abi::Bateria>() as u64;
    if !user_range_ok(out, n, true) {
        return Err(-abi::EFAULT);
    }
    let b = crate::drivers::bateria::leer(modo & abi::BATERIA_SIN_ESPERAR != 0)?;
    let bytes = unsafe { core::slice::from_raw_parts((&b as *const abi::Bateria).cast::<u8>(), n as usize) };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

/// `SYS_NETCFG(op, ptr, len)`: estado ampliado de la red y su configuración.
fn sys_netcfg(op: u64, ptr: u64, len: u64) -> Result<u64, i64> {
    match op {
        abi::NETCFG_ESTADO => {
            let n = core::mem::size_of::<abi::NetDetalle>() as u64;
            if !user_range_ok(ptr, n, true) {
                return Err(-abi::EFAULT);
            }
            let det = crate::net::detalle();
            let bytes = unsafe {
                core::slice::from_raw_parts((&det as *const abi::NetDetalle).cast::<u8>(), n as usize)
            };
            super::with_current(|p| {
                let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
                space.write_user(ptr, bytes).ok_or(-abi::EFAULT)?;
                Ok(0)
            })
        }
        abi::NETCFG_ESTATICA => {
            let texto = user_str(ptr, len)?;
            crate::net::configurar_estatica(&texto)?;
            Ok(0)
        }
        abi::NETCFG_DHCP => {
            crate::net::configurar_dhcp()?;
            Ok(0)
        }
        abi::NETCFG_MEDIO_AUTO => {
            crate::net::medio_auto()?;
            Ok(0)
        }
        abi::NETCFG_RAFAGA_LEER => {
            let (driver, en_uso) = crate::net::rafaga()?;
            Ok(((driver as u64) << 32) | en_uso as u64)
        }
        abi::NETCFG_RAFAGA => {
            crate::net::fijar_rafaga(ptr as usize)?;
            Ok(0)
        }
        abi::NETCFG_CONTADORES => {
            let n = (len as usize).min(core::mem::size_of::<abi::NetContadores>());
            if !user_range_ok(ptr, n as u64, true) {
                return Err(-abi::EFAULT);
            }
            let c = crate::net::contadores();
            let bytes = unsafe { core::slice::from_raw_parts((&c as *const abi::NetContadores).cast::<u8>(), n) };
            super::with_current(|p| {
                let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
                space.write_user(ptr, bytes).ok_or(-abi::EFAULT)?;
                Ok(0)
            })
        }
        _ => Err(-abi::EINVAL),
    }
}

fn sys_meminfo(out: u64) -> Result<u64, i64> {
    let n = core::mem::size_of::<abi::MemInfo>() as u64;
    if !user_range_ok(out, n, true) {
        return Err(-abi::EFAULT);
    }
    // Report physically available frames, including completed retirement
    // tickets. Pending acknowledgements remain excluded from free_frames.
    crate::mm::reclaim::drain_retired();
    let fa = crate::mm::FRAME_ALLOC.get().ok_or(-abi::ENOMEM)?;
    // RECLAIM can acquire page-table locks; mapping paths can acquire the
    // frame allocator. Never acquire RECLAIM while holding FRAME_ALLOC.
    let (total_frames, free_frames) = {
        let alloc = fa.lock();
        (alloc.total_usable_frames() as u64, alloc.free_frames() as u64)
    };
    let info = abi::MemInfo {
        total_frames,
        free_frames,
        reclaimable_frames: crate::mm::reclaim::reclaimable_frames() as u64,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts((&info as *const abi::MemInfo).cast::<u8>(), n as usize)
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

fn sys_iostat(out: u64) -> Result<u64, i64> {
    let n = core::mem::size_of::<abi::IoStat>() as u64;
    if !user_range_ok(out, n, true) {
        return Err(-abi::EFAULT);
    }
    let (peticiones, bloques, nanos, escrituras) = crate::drivers::blkstat::leer();
    // `try_lock`: el disco de modelos puede estar ocupado sirviendo una falta de
    // página de otro core, y una estadística no merece bloquear a nadie.
    let (cache_aciertos, cache_fallos) = crate::fs::MODELS
        .get()
        .and_then(|m| m.try_lock())
        .map(|m| m.cache.estadisticas())
        .unwrap_or((0, 0));
    let info = abi::IoStat {
        peticiones,
        bloques,
        nanos,
        escrituras,
        cache_aciertos,
        cache_fallos,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts((&info as *const abi::IoStat).cast::<u8>(), n as usize)
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

fn proc_state_abi(s: super::State) -> u8 {
    use super::State;
    use abi::{
        PROC_STATE_RUNNABLE, PROC_STATE_RUNNING, PROC_STATE_SLEEPING, PROC_STATE_WAIT_CHILD,
        PROC_STATE_WAIT_FUTEX, PROC_STATE_WAIT_PIPE, PROC_STATE_WAIT_SOCKET, PROC_STATE_WAIT_TTY,
        PROC_STATE_ZOMBIE,
    };
    match s {
        State::Runnable => PROC_STATE_RUNNABLE,
        State::Running => PROC_STATE_RUNNING,
        State::Sleeping(_) | State::LinuxSleeping { .. } => PROC_STATE_SLEEPING,
        State::WaitingChild { .. } => PROC_STATE_WAIT_CHILD,
        State::WaitingTty { .. } => PROC_STATE_WAIT_TTY,
        State::WaitingPipe { .. } => PROC_STATE_WAIT_PIPE,
        State::WaitingFutex { .. } => PROC_STATE_WAIT_FUTEX,
        State::WaitingSocket { .. } | State::WaitingUdp { .. } => PROC_STATE_WAIT_SOCKET,
        State::WaitingEventos { .. } => abi::PROC_STATE_WAIT_EVENTOS,
        State::WaitingFlock { .. } => abi::PROC_STATE_WAIT_FLOCK,
        // Internal teardown is not a reapable zombie; keep the public ABI unchanged.
        State::Finishing { .. } => PROC_STATE_SLEEPING,
        State::Zombie(_) => PROC_STATE_ZOMBIE,
    }
}

fn fill_proc_name(dst: &mut [u8; 48], src: &str) {
    dst.fill(0);
    let n = src.len().min(47);
    dst[..n].copy_from_slice(&src.as_bytes()[..n]);
}

fn sys_pslist(out: u64, max: u64) -> Result<u64, i64> {
    if max == 0 || max > 128 {
        return Err(-abi::EINVAL);
    }
    let cap = max as usize;
    let n_bytes = cap * core::mem::size_of::<abi::ProcInfo>();
    if !user_range_ok(out, n_bytes as u64, true) {
        return Err(-abi::EFAULT);
    }
    let snapshot: alloc::vec::Vec<abi::ProcInfo> = {
        let procs = super::PROCS.lock();
        // Diagnóstico (T80): a quién espera cada futex y desde dónde. Un `ps`
        // sobre un cuelgue deja en el log serie el rip de cada hilo dormido.
        for p in procs.iter() {
            if let super::State::WaitingFutex { uaddr: addr, .. } = p.state {
                crate::println!("ps: pid={} futex={:#x} rip={:#x} rsp={:#x}", p.pid, addr, p.ctx.rip, p.ctx.rsp);
                // Palabras de la pila que parecen direcciones de código: la pila
                // sin frame pointers todavía deja ver quién llamó.
                if let Some(space) = p.space.as_ref() {
                    let mut buf = [0u8; 8 * 96];
                    if space.read(p.ctx.rsp, &mut buf).is_some() {
                        let mut linea = alloc::string::String::new();
                        for c in buf.chunks_exact(8) {
                            let w = u64::from_le_bytes(c.try_into().unwrap());
                            if (0x40_0000..0x0e00_0000).contains(&w) {
                                use core::fmt::Write;
                                let _ = write!(linea, " {w:#x}");
                            }
                        }
                        crate::println!("ps:   pila:{linea}");
                    }
                }
            }
        }
        // Y dónde estaba cada core en su último tick: un proceso «corriendo»
        // que gira en el kernel no aparece arriba y su `ctx` está viejo.
        {
            use core::sync::atomic::Ordering::Relaxed;
            let ahora = crate::arch::pit::uptime_ms();
            for i in 0..crate::arch::smp::MAX_CPUS {
                let ms = super::MUESTRA_MS[i].load(Relaxed);
                if ms == 0 {
                    continue;
                }
                let cs = super::MUESTRA_CS[i].load(Relaxed);
                crate::println!(
                    "ps: cpu={} pid={} rip={:#x} {} hace {} ms",
                    i,
                    super::MUESTRA_PID[i].load(Relaxed),
                    super::MUESTRA_RIP[i].load(Relaxed),
                    if cs & 3 == 3 { "usuario" } else { "kernel" },
                    ahora.saturating_sub(ms)
                );
            }
            for p in procs.iter() {
                if matches!(p.state, State::Running | State::Runnable) && p.space.is_some() {
                    crate::println!(
                        "ps: pid={} {:?} ctx.rip={:#x} rsp={:#x}",
                        p.pid,
                        p.state,
                        p.ctx.rip,
                        p.ctx.rsp
                    );
                }
            }
        }
        // Vista C1: dentro de un contenedor, `ps` sólo ve a sus procesos
        // (con sus pids de vista); fuera ve el sistema entero con pids reales.
        let mi_cont = {
            let me = super::current_pid();
            procs
                .iter()
                .find(|p| p.pid == me)
                .map(|p| p.contenedor)
                .unwrap_or(0)
        };
        procs
            .iter()
            .filter(|p| mi_cont == 0 || p.contenedor == mi_cont)
            .take(cap)
            .map(|p| {
                let mut info = abi::ProcInfo::default();
                info.pid = super::vista_de_pid(&procs, mi_cont, p.pid);
                info.ppid = super::vista_de_pid(&procs, mi_cont, p.parent);
                info.pgid = super::vista_de_pid(&procs, mi_cont, p.pgid);
                info.state = if p.senales.detenido && !matches!(p.state, State::Zombie(_)) {
                    abi::PROC_STATE_STOPPED
                } else {
                    proc_state_abi(p.state)
                };
                if p.is_thread {
                    info.flags |= abi::PROC_FLAG_THREAD;
                }
                fill_proc_name(&mut info.name, &p.name);
                info
            })
            .collect()
    };
    let count = snapshot.len();
    let bytes = unsafe {
        core::slice::from_raw_parts(snapshot.as_ptr().cast::<u8>(), count * core::mem::size_of::<abi::ProcInfo>())
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(count as u64)
    })
}

fn sys_disk_list(out: u64, max: u64) -> Result<u64, i64> {
    if max == 0 || max > 16 {
        return Err(-abi::EINVAL);
    }
    let n = (max as usize) * core::mem::size_of::<abi::DiskInfo>();
    if !user_range_ok(out, n as u64, true) {
        return Err(-abi::EFAULT);
    }
    let mut buf = alloc::vec![abi::DiskInfo::default(); max as usize];
    let count = crate::drivers::raw_disk::list(&mut buf);
    let bytes = unsafe {
        core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), count * core::mem::size_of::<abi::DiskInfo>())
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(count as u64)
    })
}

fn sys_disk_read(id: u64, lba: u64, buf: u64, len: u64) -> Result<u64, i64> {
    if len == 0 || len > 512 * 1024 || len % 512 != 0 {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(buf, len, true) {
        return Err(-abi::EFAULT);
    }
    let mut kbuf = alloc::vec![0u8; len as usize];
    crate::drivers::raw_disk::read(id as u32, lba, &mut kbuf)?;
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(buf, &kbuf).ok_or(-abi::EFAULT)?;
        Ok(len)
    })
}

fn sys_disk_write(id: u64, lba: u64, buf: u64, len: u64) -> Result<u64, i64> {
    if len == 0 || len > 512 * 1024 || len % 512 != 0 {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(buf, len, false) {
        return Err(-abi::EFAULT);
    }
    let mut kbuf = alloc::vec![0u8; len as usize];
    super::with_current(|p| -> Result<(), i64> {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.read_user(buf, &mut kbuf).ok_or(-abi::EFAULT)?;
        Ok(())
    })?;
    crate::drivers::raw_disk::write(id as u32, lba, &kbuf)?;
    Ok(len)
}

fn sys_disk_retire(id: u64, guid: u64, note: u64, len: u64) -> Result<u64, i64> {
    if len > abi::DISK_RETIRE_NOTE_MAX as u64 {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(guid, 16, false) || len > 0 && !user_range_ok(note, len, false) {
        return Err(-abi::EFAULT);
    }
    let mut expected = [0u8; 16];
    let mut text = alloc::vec![0u8; len as usize];
    super::with_current(|p| {
        let space = p.space.as_ref()?;
        space.read_user(guid, &mut expected)?;
        if len == 0 { Some(()) } else { space.read_user(note, &mut text) }
    }).ok_or(-abi::EFAULT)?;
    crate::drivers::raw_disk::retire(id, &expected, &text).map(|()| 0)
}

/// Convert a buffered native file to streaming without splitting ownership.
/// This VFS operation does not require the live-disk driver.
fn convert_writebuf_to_stream(cuota: &CuotaDisco, f: &mut Fd, data: &[u8]) -> Result<(), i64> {
    let Fd::WriteBuf { inode, pos, protegida, .. } = f else {
        return Err(-abi::EINVAL);
    };
    if alloc::sync::Arc::strong_count(pos) != 1 { return Err(-abi::ENOMEM); }
    let written = *pos.lock();
    let ino_val = *inode;
    let protegida_val = *protegida;
    sigue_pudiendo_publicar(protegida_val)?;
    let st = with_vfs(|| crate::vfs::stat_inode(ino_val))?;
    if st.nlink() != 1 || st._pad[..4] != [0; 4] {
        return Err(-abi::ENOMEM);
    }

    // Keep an exclusive reservation through all fallible operations.
    // If any fails, Drop restores the original buffered descriptor.
    let conversion = super::fcache::reservar_conversion(ino_val, written)?;
    let new_pos = written.checked_add(data.len()).ok_or(-abi::EINVAL)?;
    comprobar_cabe_disco(cuota, (new_pos as u64).saturating_sub(st.size.get()))?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(data.len()).map_err(|_| -abi::ENOMEM)?;
    buf.extend_from_slice(data);
    let name = conversion.name.clone();
    let dir = conversion.dir;
    let mtime = crate::time::wall_secs();
    let published = with_vfs(|| crate::vfs::publish_file_inode(
        ino_val, dir, &name, &conversion.data, mtime
    ))?;

    // No fallible operation between publishing the prefix and transferring
    // ownership. The new input remains buffered (one bounded syscall's
    // payload) and is flushed by subsequent writes, fsync or close.
    *f = Fd::StreamWrite {
        dir, name, inode: Some(published), pos: new_pos, buf,
        protegida: protegida_val,
    };
    conversion.confirmar();
    Ok(())
}

fn sys_version(buf: u64, len: u64) -> Result<u64, i64> {
    if len == 0 {
        return Ok(0);
    }
    let s = crate::version::full();
    let bytes = s.as_bytes();
    let n = bytes.len().min(len as usize);
    if !user_range_ok(buf, n as u64, true) {
        return Err(-abi::EFAULT);
    }
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(buf, &bytes[..n]).ok_or(-abi::EFAULT)?;
        Ok(n as u64)
    })
}

#[cfg(feature = "drv-live-disk")]
fn sys_upd_write(which: u64, offset: u64, buf: u64, len: u64) -> Result<u64, i64> {
    // Reject before copying a user-provided buffer or allocating memory.
    if crate::drivers::updslot::ota_disabled()
        && !crate::drivers::updslot::native_stage_write_allowed(which) {
        return Err(-abi::EROFS);
    }
    if matches!(which,abi::UPD_WHICH_POLICY|abi::UPD_WHICH_CONVERSION) {return Err(-abi::EINVAL);}
    if len == 0 {
        return Ok(0);
    }
    if len % 512 != 0 || offset % 512 != 0 {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(buf, len, false) {
        return Err(-abi::EFAULT);
    }
    let mut kbuf = alloc::vec![0u8; len as usize];
    super::with_current(|p| -> Result<(), i64> {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.read_user(buf, &mut kbuf).ok_or(-abi::EFAULT)?;
        Ok(())
    })?;
    crate::drivers::updslot::write(which, offset, &kbuf)?;
    Ok(len)
}

#[cfg(not(feature = "drv-live-disk"))]
fn sys_upd_write(_which: u64, _offset: u64, _buf: u64, _len: u64) -> Result<u64, i64> {
    Err(-abi::ENOTSUP)
}

#[cfg(feature = "drv-live-disk")]
fn sys_upd_read(which: u64, offset: u64, buf: u64, len: u64) -> Result<u64, i64> {
    if matches!(which,abi::UPD_WHICH_POLICY|abi::UPD_WHICH_CONVERSION) && (offset!=0 || len!=abi::UPD_POLICY_SIZE as u64) {
        return Err(-abi::EINVAL);
    }
    if len == 0 || len % 512 != 0 || offset % 512 != 0 {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(buf, len, true) {
        return Err(-abi::EFAULT);
    }
    let mut kbuf = alloc::vec![0u8; len as usize];
    let n = crate::drivers::updslot::read(which, offset, &mut kbuf)?;
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(buf, &kbuf[..n]).ok_or(-abi::EFAULT)?;
        Ok(n as u64)
    })
}

#[cfg(not(feature = "drv-live-disk"))]
fn sys_upd_read(_which: u64, _offset: u64, _buf: u64, _len: u64) -> Result<u64, i64> {
    Err(-abi::ENOTSUP)
}

/// Deja la petición de entrada de arranque en `SOSOBOOT.TXT` (ESP live).
/// A diferencia de `sys_disk_write`, esta sí puede tocar el disco de arranque:
/// el destino es un único fichero pre-asignado, no un LBA a elección.
#[cfg(feature = "drv-live-disk")]
fn sys_bootreq_write(buf: u64, len: u64) -> Result<u64, i64> {
    if len == 0 || len as usize > abi::BOOTREQ_SIZE {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(buf, len, false) {
        return Err(-abi::EFAULT);
    }
    let mut kbuf = alloc::vec![0u8; len as usize];
    super::with_current(|p| -> Result<(), i64> {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.read_user(buf, &mut kbuf).ok_or(-abi::EFAULT)?;
        Ok(())
    })?;
    crate::drivers::bootreq::write(&kbuf)?;
    Ok(len)
}

#[cfg(feature = "drv-live-disk")]
fn sys_bootreq_read(buf: u64, len: u64) -> Result<u64, i64> {
    if len == 0 || len as usize > abi::BOOTREQ_SIZE || len % 512 != 0 {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(buf, len, true) {
        return Err(-abi::EFAULT);
    }
    let mut kbuf = alloc::vec![0u8; len as usize];
    let n = crate::drivers::bootreq::read(&mut kbuf)?;
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(buf, &kbuf[..n]).ok_or(-abi::EFAULT)?;
        Ok(n as u64)
    })
}

#[cfg(not(feature = "drv-live-disk"))]
fn sys_bootreq_write(_buf: u64, _len: u64) -> Result<u64, i64> {
    Err(-abi::ENOTSUP)
}

#[cfg(not(feature = "drv-live-disk"))]
fn sys_bootreq_read(_buf: u64, _len: u64) -> Result<u64, i64> {
    Err(-abi::ENOTSUP)
}

/// `0` = «persiste mi log ahora»; `1` = pausa el escritor de sosofs tras
/// vaciarlo; `2` = lo reanuda.
///
/// La pausa la usa `soso-install` mientras clona el disco: el argumento va aquí
/// en vez de en una syscall nueva porque es la misma pregunta —qué pasa con el
/// log persistente— y los llamantes antiguos pasan `0`.
fn sys_fatlog_flush(modo: u64) -> Result<u64, i64> {
    match modo {
        abi::LOG_QUIESCE => {
            crate::drivers::logfs::pausar();
            return Ok(0);
        }
        abi::LOG_REANUDAR => {
            crate::drivers::logfs::reanudar();
            return Ok(0);
        }
        _ => {}
    }
    let mut alguno = false;
    if crate::drivers::logfs::activo() {
        crate::drivers::logfs::drenar_todo();
        alguno = true;
    }
    #[cfg(feature = "drv-live-disk")]
    if crate::drivers::fatlog::flush().is_ok() {
        alguno = true;
    }
    if alguno {
        Ok(0)
    } else {
        Err(-abi::EIO)
    }
}

#[cfg(feature = "drv-gpu-nvidia")]
fn sys_gpu_alloc(size: u64, domain: u64) -> Result<u64, i64> {
    crate::drivers::gpu::alloc(size, domain).map_err(|e| -e)
}

#[cfg(feature = "drv-gpu-nvidia")]
fn sys_gpu_map(gpu_handle: u64, user_ptr: u64, len: u64) -> Result<u64, i64> {
    // `false`, y es lo contrario que en `sys_gpu_read`: aquí el kernel LEE del
    // búfer del proceso y lo copia al dispositivo. Pedir permiso de escritura era
    // exigirle al llamante algo que esta syscall no necesita, y tenía una
    // consecuencia concreta: los pesos de un modelo están en un mapeo de fichero
    // de SÓLO LECTURA, así que subirlos directamente daba EFAULT y había que
    // copiarlos antes a memoria escribible — una copia de la matriz entera, más un
    // mmap y un munmap, por cada subida.
    //
    // El tamaño del búfer se comprueba ANTES de materializar: pedir 44 MiB a un
    // búfer de 4 KiB ya es EINVAL, y traerse 44 MiB de disco a golpe de falta de
    // página para luego rechazarlos es trabajo tirado.
    cabe_en_buffer(gpu_handle, len)?;
    if !user_range_ok_bulk(user_ptr, len, false) {
        return Err(-abi::EFAULT);
    }
    crate::drivers::gpu::upload_from_user(gpu_handle, user_ptr, len).map_err(|e| -e)
}

/// `len` no pasa del búfer del dispositivo. El error es EINVAL —del llamante—, y
/// lo vuelve a comprobar el driver con el candado tomado: esto es sólo para no
/// materializar páginas de balde.
#[cfg(feature = "drv-gpu-nvidia")]
fn cabe_en_buffer(handle: u64, len: u64) -> Result<(), i64> {
    let cap = crate::drivers::gpu::buffer_len(handle).map_err(|e| -e)?;
    if len > cap {
        return Err(-abi::EINVAL);
    }
    Ok(())
}

#[cfg(feature = "drv-gpu-nvidia")]
fn sys_gpu_read(gpu_handle: u64, user_ptr: u64, len: u64, off: u64) -> Result<u64, i64> {
    // `true`: aquí el kernel ESCRIBE en el búfer del proceso. Con `false` se
    // aceptaba un destino de sólo lectura y `AddrSpace::write` lo escribía igual
    // por el alias físico, saltándose la protección de la página.
    // `off`: desde dónde del búfer (los binarios de antes pasan 0).
    cabe_en_buffer(gpu_handle, off.checked_add(len).ok_or(-abi::EINVAL)?)?;
    if !user_range_ok_bulk(user_ptr, len, true) {
        return Err(-abi::EFAULT);
    }
    crate::drivers::gpu::map_to_user(gpu_handle, user_ptr, len, off).map_err(|e| -e)
}

#[cfg(feature = "drv-gpu-nvidia")]
fn sys_gpu_submit(cmd_ptr: u64, cmd_len: u64) -> Result<u64, i64> {
    let cmd = user_slice(cmd_ptr, cmd_len)?;
    let t0 = crate::arch::tsc::now_ns();
    let r = crate::drivers::gpu::submit(&cmd);
    gpu_submit_medir(&cmd, t0, &r);
    r.map_err(|e| -e)
}

/// Comandos de la GPU lentos (> 20 ms) o fallidos: una línea con la etiqueta,
/// las 40 primeras. Sin esto, «el escritorio va muy lento» no distingue la GPU
/// de la espera entre el WM y el compositor, y un EIO del present no deja rastro.
#[cfg(feature = "drv-gpu-nvidia")]
fn gpu_submit_medir(cmd: &[u8], t0: u64, r: &Result<u64, i64>) {
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static LENTOS: AtomicU64 = AtomicU64::new(0);
    let us = crate::arch::tsc::now_ns().saturating_sub(t0) / 1000;
    // Un token entero del grafo de decode (`GRAFL`) tarda decenas de ms por diseño: sólo cuentan sus fallos.
    let lento = us > 20_000 && cmd.get(..5) != Some(b"GRAFL".as_slice());
    if (lento || r.is_err()) && LENTOS.fetch_add(1, Relaxed) < 40 {
        let tag = cmd.get(..5).unwrap_or(b"?????");
        crate::klogln!(
            "gpu: {} tardó {} ms (pid {}, {:?})",
            core::str::from_utf8(tag).unwrap_or("?"),
            us / 1000,
            crate::task::current_pid(),
            r
        );
    }
}

fn sys_thread_spawn(entry: u64, arg: u64, stack_top: u64, join_uaddr: u64) -> Result<u64, i64> {
    // La pila suele ser mmap anónimo (fault bajo demanda): no exigir PTE
    // presente, solo región mmap escribible o páginas ya mapeadas.
    let stack_lo = stack_top.saturating_sub(16);
    if stack_lo == 0 || stack_top > USER_MAX || entry == 0 || entry >= USER_MAX {
        return Err(-abi::EFAULT);
    }
    let stack_ok = super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::ENOMEM)?;
        if let Some(r) = space.find_mmap_region(stack_lo) {
            if r.writable
                && stack_lo >= r.virt_start
                && stack_top <= r.virt_start.saturating_add(r.len)
            {
                return Ok(());
            }
            return Err(-abi::EFAULT);
        }
        // Sin región mmap: exigir PTE presente y escribible (sin reentrar
        // en with_current: ya tenemos el space).
        use x86_64::structures::paging::PageTableFlags;
        match space.translate_flags(stack_lo) {
            Some(fl)
                if fl.contains(PageTableFlags::USER_ACCESSIBLE)
                    && fl.contains(PageTableFlags::WRITABLE) =>
            {
                Ok(())
            }
            _ => Err(-abi::EFAULT),
        }
    });
    stack_ok?;
    if !user_range_ok(entry, 1, false) {
        return Err(-abi::EFAULT);
    }
    if join_uaddr != 0 && !user_range_ok(join_uaddr, 4, true) {
        return Err(-abi::EFAULT);
    }
    let tid_real = super::thread_spawn(entry, arg, stack_top, join_uaddr)?;
    Ok(super::pid_para_llamante(tid_real))
}

/// Longitud de una ruta C en memoria de usuario, sin el NUL.
fn user_cstr_len(ptr: u64) -> Result<u64, i64> {
    if ptr < 0x1000 {
        return Err(-abi::EFAULT);
    }
    let mut n = 0u64;
    while n <= 4096 {
        let b = user_slice(ptr + n, 1)?[0];
        if b == 0 {
            return Ok(n);
        }
        n += 1;
    }
    Err(-abi::ENAMETOOLONG)
}

fn linux_v12_open_flags(flags: u64, requested: u64) -> Result<u64,i64> {
    let flags = flags & !(0x8000 | 0x80000 | 0x20000); // LARGEFILE, CLOEXEC, NOFOLLOW handled separately
    if flags == 0x10000 { return Ok(super::v12_io::DIRECTORY_OPEN); }
    if flags & !(3 | 0x40 | 0x80 | 0x200 | 0x400) != 0 { return Err(-abi::ENOSYS); }
    let mut native = match flags & 3 {
        0 if flags == 0 => return Ok(abi::O_RDONLY),
        1 => abi::O_WRONLY,
        2 => abi::O_RDWR,
        _ => return Err(-abi::ENOSYS),
    };
    if flags & 0x40 != 0 {
        if requested > 0o777 { return Err(-abi::EINVAL); }
        native |= abi::O_CREAT;
    }
    if flags & 0x80 != 0 {
        if flags & 0x40 == 0 { return Err(-abi::EINVAL); }
        native |= abi::O_EXCL;
    }
    if flags & 0x200 != 0 { native |= abi::O_TRUNC; }
    if flags & 0x400 != 0 { native |= abi::O_APPEND; }
    Ok(native)
}

fn sys_linux_openat(dirfd: u64, path_ptr: u64, flags: u64, requested: u64) -> Result<u64, i64> {
    // `mov $0xffffff9c, %edi` deja AT_FDCWD en 32 bits, sin extensión de signo.
    const AT_FDCWD32: u64 = 0xffff_ff9c;
    const AT_FDCWD64: u64 = -100i64 as u64;
    let len = user_cstr_len(path_ptr)?;
    if len == 0 { return Err(-abi::EINVAL); }
    let raw = user_str(path_ptr,len)?;
    if dirfd != AT_FDCWD32 && dirfd != AT_FDCWD64 && !raw.starts_with('/') {
        // Only a live v12 directory lease may authorize relative openat.
        // Unsupported legacy dirfds retain their old ENOSYS behavior.
        let lease = v12_dir_lease(dirfd)?;
        let cloexec = flags & 0x80000 != 0;
        let nofollow = flags & 0x20000 != 0;
        let flags = linux_v12_open_flags(flags, requested)?;
        return open_v12_at(super::v12_io::AtPath::DirFd(&lease, &raw), flags,
            (requested & 0o777) as u16, cloexec, nofollow);
    }
    let name = v12_route(&raw);
    // Do not change the legacy native openat compatibility bridge.
    if name.anchor.is_none() && super::with_current(|p|p.space.as_ref().is_some_and(|sp|sp.is_linux_abi())){
        if let Some((kind,data))=linux_virtual_spec(&name){
            let acc=(flags&3) as u8;
            if acc==3 || flags & !(3|0x800|0x8000|0x10000)!=0{return Err(-abi::EINVAL)}
            if flags&0x10000!=0 && kind<8{return Err(-abi::ENOTDIR)}
            if kind>=3 && acc!=0{return Err(-abi::EACCES)}
            return super::with_current(|p|alloc_fd(p,Fd::Virtual{
                kind,acc,data:data.into(),pos:alloc::sync::Arc::new(spin::Mutex::new(0)),
            }))
        }
    }
    // Translate only supported flag combinations, never downgrade
    // a requested mutation to an innocuous read. O_LARGEFILE is harmless.
    if super::v12_io::reserved(&name) {
        let cloexec = flags & 0x80000 != 0;
        let nofollow = flags & 0x20000 != 0;
        let flags = linux_v12_open_flags(flags, requested)?;
        let path = name.request().ok_or(-abi::EINVAL)?;
        return open_v12_at(super::v12_io::AtPath::Request(path), flags,
            (requested & 0o777) as u16, cloexec, nofollow);
    }
    // Linux (asm-generic): WRONLY=1, RDWR=2, CREAT=64, EXCL=128, TRUNC=512, APPEND=1024.
    let acc = flags & 3;
    let mut soso = 0u64;
    if acc == 1 || acc == 2 {
        soso |= abi::O_WRONLY;
    }
    if flags & 64 != 0 {
        soso |= abi::O_CREAT;
    }
    if flags & 128 != 0 {
        soso |= abi::O_EXCL;
    }
    if flags & 512 != 0 {
        soso |= abi::O_TRUNC;
    }
    if flags & 1024 != 0 {
        soso |= abi::O_APPEND;
    }
    open_path_snapshot(&name, soso)
}

/// `FUTEX_WAIT` (0) y `FUTEX_WAKE` (1) de Linux, con o sin
/// `FUTEX_PRIVATE_FLAG`. Un `timespec` no se traduce: `pthread_once` pasa
/// timeout nulo.
fn sys_linux_futex(
    f: &mut SyscallFrame,
    uaddr: u64,
    op: u64,
    val: u64,
    timeout: u64,
) -> Result<u64, i64> {
    match op & 0x7f {
        0 => {
            if timeout != 0 {
                return Err(-abi::EINVAL);
            }
            sys_futex(f, abi::FUTEX_WAIT, uaddr, val, 0)
        }
        1 => sys_futex(f, abi::FUTEX_WAKE, uaddr, 0, val),
        _ => Err(-abi::ENOSYS),
    }
}

fn sys_futex(
    f: &mut SyscallFrame,
    op: u64,
    uaddr: u64,
    val: u64,
    nwake: u64,
) -> Result<u64, i64> {
    if !user_range_ok(uaddr, 4, true) {
        return Err(-abi::EFAULT);
    }
    let pml4 = super::with_current(|p| {
        p.space
            .as_ref()
            .map(|s| s.pml4_phys())
            .ok_or(-abi::ENOMEM)
    })?;
    match op {
        abi::FUTEX_WAIT => {
            // El cuarto argumento sólo lo usaba `FUTEX_WAKE`; en `FUTEX_WAIT`
            // se ignoraba. Ahora es el plazo relativo en ms, con `0` = sin
            // plazo — que es lo que pasaban todos los llamantes existentes,
            // así que su significado no cambia y `ABI_VERSION` no se toca
            // (se compara por igualdad exacta y dejaría fuera a las máquinas
            // ya instaladas). Ver T73.
            // No vuelve: wait_or_resume bloquea o replanifica.
            super::futex::wait_or_resume(pml4, uaddr, val as u32, nwake, ctx_from_frame(f));
        }
        abi::FUTEX_WAKE => Ok(super::futex::wake(pml4, uaddr, nwake)),
        _ => Err(-abi::EINVAL),
    }
}

fn sys_tcp_listen(port: u64, backlog: u64) -> Result<u64, i64> {
    // `port == 0` elige un efímero (`net::tcp_listen`).
    if port > u16::MAX as u64 {
        return Err(-abi::EINVAL);
    }
    let backlog = if backlog == 0 { abi::TCP_BACKLOG_DEFAULT } else { backlog.min(abi::TCP_BACKLOG_MAX) };
    let slot = crate::net::tcp_listen(port as u16, backlog as usize)?;
    super::with_current(|p| alloc_fd(p, Fd::Tcp { slot })).inspect_err(|_| crate::net::tcp_close(slot))
}

/// Un `write` TCP sin un byte encolado en este tiempo devuelve `EAGAIN`.
const TCP_WRITE_DEADLINE_MS: u64 = 30_000;

fn socket_deadline(timeout_ms: u64) -> u64 {
    if timeout_ms == 0 {
        0
    } else {
        crate::arch::pit::uptime_ms().saturating_add(timeout_ms)
    }
}

fn sys_read_timeout(
    f: &mut SyscallFrame,
    fd: u64,
    buf: u64,
    len: u64,
    timeout_ms: u64,
) -> Result<u64, i64> {
    let tcp_slot = with_fd(fd, |slot| {
        Ok(match slot {
            Fd::Tcp { slot } => Some(*slot),
            _ => None,
        })
    })?;
    // Tuberías con plazo (T61). Sin esto, leer una tubería sólo se podía hacer
    // bloqueando, y drenar stdout y stderr a la vez era imposible sin
    // arriesgar un interbloqueo: el hijo llena el canal que no estás leyendo.
    let pipe_id = with_fd(fd, |slot| {
        Ok(match slot {
            Fd::PipeRead(id) => Some(*id),
            _ => None,
        })
    })?;
    if let Some(id) = pipe_id {
        if len == 0 {
            return Ok(0);
        }
        if !user_range_ok(buf, len, true) {
            return Err(-abi::EFAULT);
        }
        let espacio = super::current_space().ok_or(-abi::EFAULT)?;
        let n = pipe::try_read(id, &espacio, buf, len);
        if n > 0 {
            return Ok(n);
        }
        // Cero **sólo** significa EOF, y EOF sólo lo hay si el escritor cerró.
        if pipe::write_closed(id) {
            return Ok(0);
        }
        drop(espacio);
        super::block_current(
            ctx_from_frame(f),
            State::WaitingPipe {
                pipe_id: id,
                buf,
                len,
                write: false,
                deadline_ms: socket_deadline(timeout_ms),
            },
        );
    }
    if let Some(slot) = tcp_slot {
        if len == 0 {
            return Ok(0);
        }
        // `true`: el kernel escribe el dato recibido en el búfer del proceso.
        if !user_range_ok(buf, len, true) {
            return Err(-abi::EFAULT);
        }
        let espacio = super::current_space().ok_or(-abi::EFAULT)?;
        let n = crate::net::tcp_try_read(slot, &espacio, buf, len)?;
        if n > 0 {
            return Ok(n);
        }
        // `tcp_cerrado_seguro`, no `!tcp_is_connected`: devolver 0 aquí es
        // decirle EOF al proceso, y eso no se puede hacer cuando la respuesta
        // real es «no he podido mirar».
        if crate::net::tcp_cerrado_seguro(slot) {
            return Ok(0);
        }
        drop(espacio);
        super::block_current(
            ctx_from_frame(f),
            State::WaitingSocket {
                slot,
                buf,
                len,
                write: false,
                accept: false,
                connect: false,
                result_fd: 0,
                deadline_ms: socket_deadline(timeout_ms),
            },
        );
    }
    // La tty también admite plazo. Lo necesita un lector de teclas que, tras
    // un ESC suelto, espera unos milisegundos por si el resto de la secuencia
    // viene en otra lectura (flechas, Home/End, Supr).
    let tty = with_fd(fd, |f| Ok(matches!(f, Fd::Tty)))?;
    if tty {
        if len == 0 {
            return Ok(0);
        }
        let mut dst = user_slice_mut(buf, len)?;
        let console = super::with_current(|p| p.console);
        match super::tty_tomar(console, dst.as_mut_slice()) {
            super::LecturaTty::Datos(n) => {
                dst.flush()?;
                return Ok(n);
            }
            super::LecturaTty::Eof => return Ok(0),
            super::LecturaTty::Nada => {}
        }
        drop(dst);
        super::block_current(
            ctx_from_frame(f),
            State::WaitingTty {
                buf,
                len,
                deadline_ms: socket_deadline(timeout_ms),
            },
        );
    }
    sys_read(f, fd, buf, len)
}

fn sys_dns_resolve(host_ptr: u64, host_len: u64, out_ptr: u64) -> Result<u64, i64> {
    let host = user_str(host_ptr, host_len)?;
    if out_ptr == 0 {
        return Err(-abi::EFAULT);
    }
    if !user_range_ok(out_ptr, 4, true) {
        return Err(-abi::EFAULT);
    }
    let sa = crate::net::dns::resolver_desde(&host, super::current_contenedor())?;
    let mut out = user_slice_mut(out_ptr, 4)?;
    out.copy_from_slice(&sa.addr);
    out.flush()?;
    Ok(0)
}

fn sys_tcp_connect(f: &mut SyscallFrame, addr_ptr: u64, timeout_ms: u64) -> Result<u64, i64> {
    let remote = leer_sockaddr(addr_ptr)?;
    let slot = crate::net::tcp_connect(remote)?;
    let fd = super::with_current(|p| alloc_fd(p, Fd::Tcp { slot })).inspect_err(|_| crate::net::tcp_close(slot))?;
    if crate::net::tcp_is_connected(slot) {
        return Ok(fd);
    }
    let plazo = socket_deadline(timeout_ms);
    super::block_current(
        ctx_from_frame(f),
        State::WaitingSocket {
            slot,
            buf: 0,
            len: 0,
            write: false,
            accept: false,
            connect: true,
            result_fd: fd,
            deadline_ms: plazo,
        },
    );
}

fn sys_tcp_accept(f: &mut SyscallFrame, listener_fd: u64, timeout_ms: u64, flags: u64) -> Result<u64, i64> {
    if flags & !abi::TCP_ACCEPT_NONBLOCK != 0 { return Err(-abi::EINVAL); }
    let listener_slot = with_fd(listener_fd, |fd| {
        Ok(match fd {
            Fd::Tcp { slot } => *slot,
            _ => return Err(-abi::EBADF),
        })
    })?;
    super::with_current(|p|p.fds.reserve_free(1))?;
    match crate::net::tcp_accept_wake(listener_slot, super::current_pid()) {
        Ok(None) => return Ok(listener_fd),
        Ok(Some(server_slot)) => {
            return super::with_current(|p| alloc_fd(p, Fd::Tcp { slot: server_slot })).inspect_err(|_| crate::net::tcp_close(server_slot));
        }
        Err(e) if e == -abi::EAGAIN => {}
        Err(e) => return Err(e),
    }
    if flags & abi::TCP_ACCEPT_NONBLOCK != 0 { return Err(-abi::EAGAIN); }
    super::block_current(
        ctx_from_frame(f),
        State::WaitingSocket {
            slot: listener_slot,
            buf: 0,
            len: 0,
            write: false,
            accept: true,
            connect: false,
            result_fd: listener_fd,
            deadline_ms: socket_deadline(timeout_ms),
        },
    );
}

fn sys_wifi_scan(out: u64, max: u64) -> Result<u64, i64> {
    #[cfg(not(feature = "lxdde"))]
    {
        let _ = (out, max);
        return Err(-abi::ENOSYS);
    }
    #[cfg(feature = "lxdde")]
    {
        if max == 0 || max > abi::WIFI_SCAN_MAX as u64 {
            return Err(-abi::EINVAL);
        }
        if !crate::lxdde::wifi_present() || !crate::lxdde::wifi_alive() {
            return Err(-abi::ENOTSUP);
        }
        let scan_rc = crate::lxdde::wifi_scan();
        let results = crate::lxdde::wifi_scan_results();
        let count = results.len().min(max as usize);
        if count == 0 {
            // Vacío normal, aborto, timeout y falta de perfil regulatorio se
            // distinguen: un scan que acaba bien sin redes no es un error.
            return match scan_rc {
                0 => Ok(0),
                -2 => Err(-abi::ETIMEDOUT),
                -3 | -4 => Err(-abi::ENOTSUP),
                _ => Err(-abi::EIO),
            };
        }
        let n = count * core::mem::size_of::<abi::WifiBss>();
        if !user_range_ok(out, n as u64, true) {
            return Err(-abi::EFAULT);
        }
        let mut buf = alloc::vec![abi::WifiBss::default(); count];
        for (dst, (ssid, rssi, ch, open)) in buf.iter_mut().zip(results.into_iter()) {
            let b = ssid.as_bytes();
            let nssid = b.len().min(abi::WIFI_SSID_MAX);
            dst.ssid[..nssid].copy_from_slice(&b[..nssid]);
            dst.ssid_len = nssid as u8;
            dst.rssi = rssi;
            dst.channel = ch;
            dst.open = if open { 1 } else { 0 };
        }
        let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        super::with_current(|p| {
            let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
            space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
            Ok(count as u64)
        })
    }
}

fn sys_wifi_status(out: u64) -> Result<u64, i64> {
    #[cfg(not(feature = "lxdde"))]
    {
        let _ = out;
        return Err(-abi::ENOSYS);
    }
    #[cfg(feature = "lxdde")]
    {
        if !user_range_ok(out, core::mem::size_of::<abi::WifiStatus>() as u64, true) {
            return Err(-abi::EFAULT);
        }
        let mut st = abi::WifiStatus::default();
        if crate::lxdde::wifi_present() {
            st.flags |= abi::WIFI_FLAG_PRESENT;
        }
        if crate::lxdde::wifi_alive() {
            st.flags |= abi::WIFI_FLAG_ALIVE;
        }
        if crate::lxdde::wifi_connected() {
            st.flags |= abi::WIFI_FLAG_CONNECTED;
        }
        if crate::lxdde::wifi_authorized() {
            st.flags |= abi::WIFI_FLAG_AUTHORIZED;
        }
        if let Some(mac) = crate::lxdde::wifi_mac() {
            st.mac = mac;
        }
        let phase = crate::lxdde::wifi_phase().as_bytes();
        let n = phase.len().min(abi::WIFI_PHASE_MAX);
        st.phase[..n].copy_from_slice(&phase[..n]);
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&st as *const abi::WifiStatus).cast::<u8>(),
                core::mem::size_of::<abi::WifiStatus>(),
            )
        };
        super::with_current(|p| {
            let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
            space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
            Ok(0)
        })
    }
}

#[cfg(feature = "drv-hda")]
fn sys_audio_open(fmt_ptr: u64) -> Result<u64, i64> {
    if !crate::drivers::hda::present() {
        return Err(-abi::ENOTSUP);
    }
    let fmt = user_slice(fmt_ptr, core::mem::size_of::<abi::AudioFormat>() as u64)?;
    // The byte buffer need not satisfy AudioFormat's alignment.
    let fmt = unsafe { core::ptr::read_unaligned(fmt.as_ptr().cast::<abi::AudioFormat>()) };
    // Quien murió grabando no llegó a cerrar: sin esto, el micrófono quedaría
    // ocupado hasta reiniciar.
    static DUENO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let yo = super::current_space_id().ok_or(-abi::EINVAL)?;
    let dueno = DUENO.load(core::sync::atomic::Ordering::Acquire);
    if dueno != 0 && !super::space_alive(dueno) {
        crate::drivers::hda::close()?;
    }
    crate::drivers::hda::open(fmt.sample_rate, fmt.channels, fmt.bits_per_sample)?;
    DUENO.store(yo, core::sync::atomic::Ordering::Release);
    Ok(0)
}

#[cfg(feature = "drv-hda")]
fn sys_audio_read(buf: u64, len: u64, overrun_ptr: u64) -> Result<u64, i64> {
    if len == 0 || len > 256 * 1024 {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(buf, len, true) {
        return Err(-abi::EFAULT);
    }
    if overrun_ptr != 0 && !user_range_ok(overrun_ptr, 4, true) {
        return Err(-abi::EFAULT);
    }
    let mut kbuf = alloc::vec![0u8; len as usize];
    let (n, ov) = crate::drivers::hda::read(&mut kbuf)?;
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(buf, &kbuf[..n]).ok_or(-abi::EFAULT)?;
        if overrun_ptr != 0 {
            let flag = if ov { 1u32 } else { 0u32 };
            space
                .write_user(overrun_ptr, &flag.to_le_bytes())
                .ok_or(-abi::EFAULT)?;
        }
        Ok(n as u64)
    })
}

#[cfg(feature = "drv-hda")]
fn sys_audio_close() -> Result<u64, i64> {
    crate::drivers::hda::close()?;
    Ok(0)
}

fn sys_wifi_connect(ssid_ptr: u64, ssid_len: u64, psk_ptr: u64, psk_len: u64) -> Result<u64, i64> {
    #[cfg(not(feature = "lxdde"))]
    {
        let _ = (ssid_ptr, ssid_len, psk_ptr, psk_len);
        return Err(-abi::ENOSYS);
    }
    #[cfg(feature = "lxdde")]
    {
        if ssid_len == 0 || ssid_len > abi::WIFI_SSID_MAX as u64 {
            return Err(-abi::EINVAL);
        }
        if psk_len > abi::WIFI_PSK_MAX as u64 {
            return Err(-abi::EINVAL);
        }
        if !crate::lxdde::wifi_present() || !crate::lxdde::wifi_alive() {
            return Err(-abi::ENOTSUP);
        }
        let ssid = user_str(ssid_ptr, ssid_len)?;
        let psk = if psk_len == 0 {
            None
        } else {
            if psk_ptr == 0 {
                return Err(-abi::EFAULT);
            }
            Some(user_str(psk_ptr, psk_len)?)
        };
        let psk = psk.as_deref();
        let rc = match psk {
            None => crate::net::wifi_wpa::connect_open(&ssid),
            Some(pass) => crate::net::wifi_wpa::connect_wpa2(&ssid, pass),
        };
        if rc != 0 {
            return Err(-abi::EIO);
        }
        if let Some(ref pass) = psk {
            crate::drivers::logbuf::tachar(pass.as_bytes());
        }
        crate::net::wifi_wpa::persist_credentials(&ssid, psk);
        crate::net::on_wifi_connected_explicito();
        Ok(0)
    }
}

fn sys_fb_info(out: u64) -> Result<u64, i64> {
    let n = core::mem::size_of::<abi::FbInfo>() as u64;
    if !user_range_ok(out, n, true) {
        return Err(-abi::EFAULT);
    }
    let mut info = abi::FbInfo::default();
    if !crate::drivers::fb::user_info(&mut info) {
        info.present = 0;
    }
    let bytes = unsafe {
        core::slice::from_raw_parts((&info as *const abi::FbInfo).cast::<u8>(), n as usize)
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

fn sys_fb_keepalive(plazo_ms: u64) -> Result<u64, i64> {
    // poll_fb_watchdog observes the owner, timeout and last heartbeat under
    // PROCS, both from the timer and the scheduler. Publish the entire
    // renewal in the same critical section, including disarming it.
    // set_keepalive_for only touches atomics; it does not acquire PROCS or FB.
    super::with_current(|p| {
        crate::drivers::fb::set_keepalive_for(p.pid, plazo_ms).map(|_| 0)
    })
}

fn sys_fb_set_mode(mode: u64) -> Result<u64, i64> {
    let pid = super::current_pid();
    crate::drivers::fb::set_graphics_mode_for(pid, mode == abi::FB_MODE_GRAPHICS)?;
    Ok(0)
}

fn sys_fb_present(buf: u64, len: u64) -> Result<u64, i64> {
    if len == 0 || len > 32 * 1024 * 1024 {
        return Err(-abi::EINVAL);
    }
    if !user_range_ok(buf, len, false) {
        return Err(-abi::EFAULT);
    }
    let mut kbuf = alloc::vec![0u8; len as usize];
    super::with_current(|p| -> Result<(), i64> {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.read_user(buf, &mut kbuf).ok_or(-abi::EFAULT)?;
        Ok(())
    })?;
    crate::drivers::fb::present_from_user(&kbuf).map_err(|_| -abi::EIO)?;
    super::note_v12_desktop_present();
    Ok(0)
}

fn sys_fb_present_rect(buf: u64, len: u64, xy: u64, wh: u64) -> Result<u64, i64> {
    if len == 0 || len > 32 * 1024 * 1024 {
        return Err(-abi::EINVAL);
    }
    let x = (xy & 0xffff) as u32;
    let y = ((xy >> 16) & 0xffff) as u32;
    let w = (wh & 0xffff) as u32;
    let h = ((wh >> 16) & 0xffff) as u32;
    if w == 0 || h == 0 {
        return Ok(0);
    }
    let (log_w, log_h, bpp) = crate::drivers::fb::logical_layout().ok_or(-abi::EIO)?;
    if bpp == 0 || x as usize >= log_w || y as usize >= log_h {
        return Err(-abi::EINVAL);
    }
    let rw = (w as usize).min(log_w - x as usize);
    let rh = (h as usize).min(log_h - y as usize);
    let stride = log_w * bpp;
    let row_bytes = rw * bpp;
    let packed_len = row_bytes.checked_mul(rh).ok_or(-abi::EINVAL)?;
    if packed_len > 32 * 1024 * 1024 {
        return Err(-abi::EINVAL);
    }
    let start = y as usize * stride + x as usize * bpp;
    let span = (rh - 1) * stride + row_bytes;
    if start + span > len as usize || !user_range_ok(buf + start as u64, span as u64, false) {
        return Err(-abi::EFAULT);
    }
    let mut packed = alloc::vec![0u8; packed_len];
    super::with_current(|p| -> Result<(), i64> {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        for row in 0..rh {
            let off = (y as usize + row) * stride + x as usize * bpp;
            space
                .read_user(
                    buf + off as u64,
                    &mut packed[row * row_bytes..row * row_bytes + row_bytes],
                )
                .ok_or(-abi::EFAULT)?;
        }
        Ok(())
    })?;
    crate::drivers::fb::present_from_user_rect(&packed, x, y, rw as u32, rh as u32)
        .map_err(|_| -abi::EIO)?;
    // WM flushes dirty rectangles, including the first full-screen frame.
    if x == 0 && y == 0 && rw == log_w && rh == log_h {
        super::note_v12_desktop_present();
    }
    Ok(0)
}

fn sys_pty_open() -> Result<u64, i64> {
    let slot = super::pty::alloc_slot()?;
    super::with_current(|p| {
        let fd = alloc_fd(p, Fd::PtyMaster(slot))?;
        Ok((fd as u64) << 32 | u64::from(slot))
    }).inspect_err(|_| super::pty::close_master(slot))
}

fn sys_pty_resize(fd: u64, cols: u64, rows: u64) -> Result<u64, i64> {
    let slot = with_fd(fd, |f| match f {
        Fd::PtyMaster(slot) => Ok(super::pty::MasterPin::new(*slot)),
        _ => Err(-abi::EBADF),
    })?;
    super::pty::set_size(slot.slot(), cols as u32, rows as u32)?;
    Ok(0)
}

fn sys_tty_size() -> Result<u64, i64> {
    let console = super::with_current(|p| p.console);
    let (cols, rows) = match console {
        super::Console::Pty(slot) => super::pty::size(slot),
        _ => (80, 24),
    };
    Ok((u64::from(rows) << 32) | u64::from(cols))
}

/// `isatty(3)`: `Fd::Tty` es la consola del proceso y `PtyMaster` el maestro
/// de un pseudo-terminal; un fd cerrado o fuera de rango también da 0, no
/// `EBADF`, que es lo que espera `isatty`.
/// `SYS_ESPERAR` (contrato en `soso_abi::SYS_ESPERAR`). Mira las fuentes una
/// vez; si nada está listo y hay plazo, bloquea en `WaitingEventos` y el
/// planificador las vuelve a mirar en cada pasada (`espera::despertar`).
fn sys_esperar(f: &mut SyscallFrame, lista: u64, n: u64, plazo_ms: u64) -> Result<u64, i64> {
    if n == 0 || n > abi::ESPERAR_MAX {
        return Err(-abi::EINVAL);
    }
    let bytes = n * 4;
    if !user_range_ok(lista, bytes, true) {
        return Err(-abi::EFAULT);
    }
    let mut raw = alloc::vec![0u8; bytes as usize];
    let pid = super::current_pid();
    let (marcada, listos) = {
        let mut procs = super::PROCS.lock();
        let idx = procs.iter().position(|p| p.pid == pid).ok_or(-abi::ESRCH)?;
        procs[idx]
            .space
            .as_ref()
            .ok_or(-abi::EFAULT)?
            .read_user(lista, &mut raw)
            .ok_or(-abi::EFAULT)?;
        let fuentes: Vec<(u32, super::espera::Fuente)> = raw
            .chunks_exact(4)
            .map(|c| {
                let e = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) & !abi::ESPERAR_LISTO;
                (e, super::espera::resolver(&procs[idx], e))
            })
            .collect();
        let (m, k) = super::espera::marcar(&fuentes, &procs);
        if k == 0 && plazo_ms != 0 {
            procs[idx].espera = fuentes;
        }
        (m, k)
    };
    if listos > 0 || plazo_ms == 0 {
        super::with_current(|p| {
            p.space
                .as_ref()
                .ok_or(-abi::EFAULT)?
                .write_user(lista, &marcada)
                .ok_or(-abi::EFAULT)
        })?;
        return Ok(listos);
    }
    let deadline_ms = if plazo_ms == u64::MAX {
        0
    } else {
        crate::arch::pit::uptime_ms().saturating_add(plazo_ms).max(1)
    };
    drop(raw);
    drop(marcada);
    super::block_current(ctx_from_frame(f), State::WaitingEventos { lista, deadline_ms });
}

fn sys_isatty(fd: u64) -> Result<u64, i64> {
    let (consola, maestro) = with_fd(fd, |slot| Ok((matches!(slot, Fd::Tty), matches!(slot, Fd::PtyMaster(_)))))
        .unwrap_or((false, false));
    // Una orden suelta por SSH, sin pty, tiene un tubo por consola: al otro lado
    // puede no haber nadie que conteste una pregunta.
    let es_tty = maestro || consola && !matches!(super::with_current(|p| p.console),
        super::Console::Ssh(slot) if crate::net::ssh::crudo(slot as usize));
    Ok(u64::from(es_tty))
}

fn sys_shm_create(len: u64) -> Result<u64, i64> {
    super::with_current_memoria(|p, available| {
        let as_id = p.space.as_ref().ok_or(-abi::EFAULT)?.id();
        super::shm::create(len, as_id, p.contenedor, available)
    })
}

fn sys_shm_map(id: u64) -> Result<u64, i64> {
    super::with_current_memoria(|p, available| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        super::shm::map(id, space.clone(), p.contenedor, available)
    })
}

fn sys_shm_free(id: u64) -> Result<u64, i64> {
    super::with_current(|p| {
        let as_id = p.space.as_ref().ok_or(-abi::EFAULT)?.id();
        super::shm::free(id, as_id, p.contenedor)?;
        Ok(0)
    })
}

fn sys_shm_grant(id: u64, pid_vista: u64) -> Result<u64, i64> {
    let me = super::current_pid();
    let procs = super::PROCS.lock();
    let p = procs.iter().find(|p| p.pid == me).ok_or(-abi::ESRCH)?;
    let caller = p.space.as_ref().ok_or(-abi::EFAULT)?.id();
    let target_pid = super::pid_real_de_vista(&procs, p.contenedor, pid_vista).ok_or(-abi::ESRCH)?;
    let target = procs.iter().find(|q| q.pid == target_pid && q.contenedor == p.contenedor)
        .ok_or(-abi::ESRCH)?;
    let target_as = target.space.as_ref().ok_or(-abi::ESRCH)?.id();
    let available=super::memoria_disponible(&procs,p.contenedor,p.mem_tope_paginas,None);
    super::shm::grant(id, caller, target_as, p.contenedor,available)?;
    Ok(0)
}

fn sys_tcp_peer_pid(fd: u64) -> Result<u64, i64> {
    let slot = with_fd(fd, |f| match f {
        Fd::Tcp { slot } => Ok(*slot),
        _ => Err(-abi::EBADF),
    })?;
    let real = crate::net::tcp_peer_pid(slot)?;
    // Desde dentro de un contenedor el otro extremo no tiene pid de vista:
    // 0 si no es del mismo contenedor (SWEPROBE a un pid del host no debe
    // revelar nada; y un pid sin traducir colisionaría con la vista).
    if real == 0 {
        return Ok(0);
    }
    Ok(super::pid_para_llamante(real))
}

/// `SYS_TCP_SHUTDOWN(fd)`.
fn sys_tcp_shutdown(fd: u64) -> Result<u64, i64> {
    let slot = with_fd(fd, |f| match f {
        Fd::Tcp { slot } => Ok(*slot),
        _ => Err(-abi::EBADF),
    })?;
    crate::net::tcp_shutdown_write(slot).map(|()| 0)
}

fn udp_slot(fd: u64) -> Result<usize, i64> {
    with_fd(fd, |f| match f {
        Fd::Udp { slot } => Ok(*slot),
        _ => Err(-abi::EBADF),
    })
}

fn leer_sockaddr(ptr: u64) -> Result<abi::SockAddr, i64> {
    let b = user_slice(ptr, core::mem::size_of::<abi::SockAddr>() as u64)?;
    Ok(unsafe { core::ptr::read_unaligned(b.as_ptr() as *const abi::SockAddr) })
}

/// `SYS_UDP_BIND(addr)` → fd.
fn sys_udp_bind(addr: u64) -> Result<u64, i64> {
    let local = leer_sockaddr(addr)?;
    let slot = crate::net::udp_bind(local)?;
    super::with_current(|p| alloc_fd(p, Fd::Udp { slot })).inspect_err(|_| crate::net::udp_close(slot))
}

/// `SYS_UDP_SEND_TO(fd, buf, len, destino)`.
fn sys_udp_send_to(fd: u64, buf: u64, len: u64, destino: u64) -> Result<u64, i64> {
    let slot = udp_slot(fd)?;
    let destino = leer_sockaddr(destino)?;
    if len > 65_536 {
        return Err(-abi::EMSGSIZE);
    }
    let datos = user_slice(buf, len)?;
    crate::net::udp_send_to(slot, &datos, destino)
}

/// `SYS_UDP_RECV_FROM(fd, buf, len, io)`: ver `abi::UdpRecv`.
fn sys_udp_recv_from(f: &mut SyscallFrame, fd: u64, buf: u64, len: u64, io: u64) -> Result<u64, i64> {
    let slot = udp_slot(fd)?;
    let tam = core::mem::size_of::<abi::UdpRecv>() as u64;
    if !user_range_ok(io, tam, true) || !user_range_ok(buf, len, true) {
        return Err(-abi::EFAULT);
    }
    let pedido = {
        let b = user_slice(io, tam)?;
        unsafe { core::ptr::read_unaligned(b.as_ptr() as *const abi::UdpRecv) }
    };
    let espacio = super::current_space().ok_or(-abi::EFAULT)?;
    if let Some(n) = crate::net::udp_try_recv(slot, &espacio, buf, len, io, true)? {
        return Ok(n);
    }
    if pedido.plazo_ms == 0 {
        return Err(-abi::EAGAIN);
    }
    let deadline_ms = if pedido.plazo_ms == u64::MAX { 0 } else { socket_deadline(pedido.plazo_ms) };
    drop(espacio);
    super::block_current(ctx_from_frame(f), State::WaitingUdp { slot, buf, len, io, deadline_ms });
}

/// `SYS_TCP_ADDRS(fd, out)`: `[local, remota]` como dos `SockAddr`. Con un
/// socket UDP, la local y la remota a ceros.
fn sys_tcp_addrs(fd: u64, out: u64) -> Result<u64, i64> {
    let slot = with_fd(fd, |f| match f {
        Fd::Tcp { slot } => Ok(Ok(*slot)),
        Fd::Udp { slot } => Ok(Err(*slot)),
        _ => Err(-abi::EBADF),
    })?;
    let tam = 2 * core::mem::size_of::<abi::SockAddr>() as u64;
    if !user_range_ok(out, tam, true) {
        return Err(-abi::EFAULT);
    }
    // El candado de red se suelta dentro de `tcp_addrs`, antes de tocar
    // `PROCS`: el orden contrario ya colgó la máquina (abrazo red/procesos).
    let dirs = match slot {
        Ok(slot) => crate::net::tcp_addrs(slot)?,
        Err(slot) => [crate::net::udp_local(slot)?, abi::SockAddr::default()],
    };
    let mut dst = user_slice_mut(out, tam)?;
    dst.as_mut_slice().copy_from_slice(unsafe {
        core::slice::from_raw_parts(dirs.as_ptr().cast::<u8>(), tam as usize)
    });
    dst.flush()?;
    Ok(0)
}

fn sys_input_poll(out: u64, max: u64) -> Result<u64, i64> {
    if max == 0 || max > 64 {
        return Err(-abi::EINVAL);
    }
    let n = max as usize;
    let bytes = n * core::mem::size_of::<abi::InputEvent>();
    if !user_range_ok(out, bytes as u64, true) {
        return Err(-abi::EFAULT);
    }
    crate::drivers::diag_entrada::suma(&crate::drivers::diag_entrada::INPUT_POLL);
    crate::drivers::kbd::poll_devices();
    crate::drivers::diag_entrada::quizas_volcar();
    let mut kbuf = alloc::vec![abi::InputEvent::default(); n];
    let got = crate::drivers::input::poll(&mut kbuf);
    let slice = unsafe {
        core::slice::from_raw_parts(
            kbuf.as_ptr().cast::<u8>(),
            got * core::mem::size_of::<abi::InputEvent>(),
        )
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, slice).ok_or(-abi::EFAULT)?;
        Ok(got as u64)
    })
}

fn sys_rename(old_ptr: u64, old_len: u64, new_ptr: u64, new_len: u64) -> Result<u64, i64> {
    let raw_old = user_str(old_ptr, old_len)?;
    let raw_new = user_str(new_ptr, new_len)?;
    let (cwd, anchor) = super::with_current(|p| (p.cwd.clone(), p.cwd_v12));
    let raw_old = v12_route_from(&raw_old, &cwd, anchor);
    let raw_new = v12_route_from(&raw_new, &cwd, anchor);
    if super::v12_io::reserved(&raw_old) || super::v12_io::reserved(&raw_new) {
        let old = super::v12_io::AtPath::Request(raw_old.request().ok_or(-18)?);
        let new = super::v12_io::AtPath::Request(raw_new.request().ok_or(-18)?);
        return super::v12_io::mutate_pair(old,new,false);
    }
    let old_real = resolve_path_snapshot(&raw_old,false,false)?;
    let new_real = resolve_path_snapshot(&raw_new,false,true)?;
    puede_escribir(&old_real)?;
    puede_escribir(&new_real)?;
    if raiz_de_montaje(&old_real) != raiz_de_montaje(&new_real) { return Err(-abi::EINVAL); }
    let (raiz_c, capas_c) = raiz_y_capas();
    if !capas_c.is_empty() && !raiz_c.is_empty() && !super::path::sin_raiz(&old_real) && super::capas::a_virtual(&raiz_c, &old_real).is_some() {
        let old_v = super::capas::a_virtual(&raiz_c, &old_real).unwrap();
        let new_v = super::capas::a_virtual(&raiz_c, &new_real).ok_or(-abi::EINVAL)?;
        if !super::capas::existe_visible(&raiz_c, &capas_c, &old_v) {
            return Err(-abi::ENOENT);
        }
        // Copy-up del origen y del destino si existen: tras el incluso en la
        // capa de escritura se borra el origen y se deja whiteout si también
        // vivía abajo, para que no resucite desde la capa compartida.
        super::capas::copy_up(&raiz_c, &capas_c, &old_v)?;
        if super::capas::existe_visible(&raiz_c, &capas_c, &new_v) {
            super::capas::copy_up(&raiz_c, &capas_c, &new_v)?;
        }
        let (old_dir, old_name) = super::capas::padre_escritura(&raiz_c, &capas_c, &old_v)?;
        let (new_dir, new_name) = super::capas::padre_escritura(&raiz_c, &capas_c, &new_v)?;
        let mtime = crate::time::wall_secs();
        if let Ok(destino) = with_vfs(|| crate::vfs::lookup(new_dir, &new_name)) {
            let st = with_vfs(|| crate::vfs::stat_inode(destino))?;
            if st.file_type == sosofs::layout::FT_FILE && (old_dir, old_name.as_str()) != (new_dir, new_name.as_str()) {
                with_vfs(|| crate::vfs::unlink(new_dir, &new_name))?;
            }
        }
        let movido = with_vfs(|| crate::vfs::lookup(old_dir, &old_name)).ok();
        with_vfs(|| crate::vfs::rename(old_dir, &old_name, new_dir, &new_name, mtime))?;
        if let Some(ino) = movido {
            super::fcache::renombrar(ino, new_dir, &new_name);
        }
        if super::capas::existe_en_alguna_capa(&capas_c, &old_v) {
            super::capas::poner_whiteout(&raiz_c, &old_v)?;
        }
        super::capas::quitar_whiteout(&raiz_c, &new_v);
        return Ok(0);
    }
    let old = old_real;
    let new = new_real;
    let (old_dir, old_name) = resolve_parent(&old)?;
    let (new_dir, new_name) = resolve_parent(&new)?;
    let mtime = crate::time::wall_secs();
    // POSIX: `rename` sobre un fichero existente lo reemplaza. rustc y cargo
    // escriben a un temporal y lo renombran encima del anterior al reconstruir
    // («failed to write ... file exists»). Un directorio de destino no se toca.
    if let Ok(destino) = with_vfs(|| crate::vfs::lookup(new_dir, &new_name)) {
        let st = with_vfs(|| crate::vfs::stat_inode(destino))?;
        if st.file_type == sosofs::layout::FT_FILE && (old_dir, old_name.as_str()) != (new_dir, new_name.as_str()) {
            with_vfs(|| crate::vfs::unlink(new_dir, &new_name))?;
        }
    }
    let movido = with_vfs(|| crate::vfs::lookup(old_dir, &old_name)).ok();
    with_vfs(|| crate::vfs::rename(old_dir, &old_name, new_dir, &new_name, mtime))?;
    if let Some(ino) = movido {
        super::fcache::renombrar(ino, new_dir, &new_name);
    }
    Ok(0)
}

fn sys_truncate(path_ptr: u64, path_len: u64, size: u64) -> Result<u64, i64> {
    let raw = user_str(path_ptr, path_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        let path = raw.request().ok_or(-abi::EINVAL)?;
        return super::v12_io::mutate_path(path, |path| super::v12_io::PathMutation::Truncate(path, size));
    }
    let path = resolve_path_snapshot(&raw,true,false)?;
    puede_escribir(&path)?;
    let (raiz_c, capas_c) = raiz_y_capas();
    if !capas_c.is_empty() && !raiz_c.is_empty() && super::capas::a_virtual(&raiz_c, &path).is_some() {
        let virtual_ = super::capas::a_virtual(&raiz_c, &path).ok_or(-abi::EINVAL)?;
        if !super::capas::existe_visible(&raiz_c, &capas_c, &virtual_) {
            return Err(-abi::ENOENT);
        }
        super::capas::copy_up(&raiz_c, &capas_c, &virtual_)?;
    }
    // Cuota C4: alargar el fichero también publica bytes (ceros). Sólo el
    // crecimiento neto cuenta, igual que en las demás puertas.
    {
        let previo = super::capas::buscar(&raiz_c, &capas_c, &super::capas::a_virtual(&raiz_c, &path).unwrap_or_default())
            .ok()
            .and_then(|(real, _)| crate::vfs::resolve(&real).ok())
            .and_then(|ino| crate::vfs::stat_inode(ino).ok())
            .map(|st| st.size.get())
            .unwrap_or(0);
        let cuota = cuota_syscall();
        comprobar_cabe_disco(&cuota, size.saturating_sub(previo))?;
    }
    let mtime = crate::time::wall_secs();
    with_vfs(|| crate::vfs::truncate_path(&path, size, mtime))?;
    Ok(0)
}

/// Linux x86-64 nanosleep and clock_nanosleep. Copy the signed wire
/// timespec before blocking; never retain an allocation on the abandoned
/// syscall stack. Absolute deadlines do not use the remainder pointer.
fn linux_nanosleep(
    f: &mut SyscallFrame, clock: u64, flags: u64, req: u64, rem: u64,
) -> Result<u64, i64> {
    if !matches!(clock, abi::CLOCK_REALTIME | abi::CLOCK_MONOTONIC) || flags > 1 {
        return Err(-abi::EINVAL);
    }
    let duration = {
        let wire = user_slice(req, 16)?;
        let sec = i64::from_le_bytes(wire[..8].try_into().unwrap());
        let nsec = i64::from_le_bytes(wire[8..].try_into().unwrap());
        if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
            return Err(-abi::EINVAL);
        }
        (sec as u64).checked_mul(1_000_000_000)
            .and_then(|v| v.checked_add(nsec as u64)).ok_or(-abi::EINVAL)?
    };
    let remaining = if flags == 0 { rem } else { 0 };
    if remaining != 0 {
        // Linux only writes rem on interruption. Prefault a valid lazy
        // destination now, but defer EFAULT until a signal actually needs
        // to write it. Signal delivery rechecks the mapping under PROCS.
        let _ = user_range_ok(remaining, 16, true);
    }
    let now = crate::time::monotonic_ns();
    let deadline_ns = if flags == 1 {
        if clock == abi::CLOCK_MONOTONIC {
            duration
        } else {
            // Fixed realtime epoch; relative waits always use monotonic time.
            duration.saturating_sub(crate::arch::rtc::realtime_offset_ns())
        }
    } else {
        now.checked_add(duration).ok_or(-abi::EINVAL)?
    };
    if deadline_ns <= now { return Ok(0); }
    super::block_current(ctx_from_frame(f), State::LinuxSleeping { deadline_ns, remaining })
}

fn sys_clock_gettime(clock_id: u64, out: u64) -> Result<u64, i64> {
    if !user_range_ok(out, core::mem::size_of::<abi::Timespec>() as u64, true) {
        return Err(-abi::EFAULT);
    }
    let (sec, nsec) = match clock_id {
        abi::CLOCK_REALTIME => {
            let ns = crate::arch::rtc::realtime_ns();
            ((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as i64)
        }
        abi::CLOCK_MONOTONIC => {
            let ns = crate::time::monotonic_ns() as i64;
            (ns / 1_000_000_000, ns % 1_000_000_000)
        }
        _ => return Err(-abi::EINVAL),
    };
    let ts = abi::Timespec {
        tv_sec: sec,
        tv_nsec: nsec,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&ts as *const abi::Timespec).cast::<u8>(),
            core::mem::size_of::<abi::Timespec>(),
        )
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

/// `SYS_DUP(oldfd)`: una copia en el descriptor libre más bajo.
fn sys_dup(oldfd: u64) -> Result<u64, i64> {
    super::with_current(|p| {
        let old = p
            .fds
            .get(oldfd as usize)
            .and_then(|s| s.as_ref())
            .ok_or(-abi::EBADF)?;
        if let Fd::V12Read { lease, .. } = old {
            let epoch = p.space.as_ref().ok_or(-abi::ESRCH)?.id();
            let owner = sosofs::permissions::DescriptorOwner { process: p.fds.id(), epoch, namespace: p.contenedor };
            // Same-process dup shares the open-description cursor and
            // registry entry. Never transfer authority to another task.
            lease.sync(owner, p.credentials)?;
        }
        if matches!(old, Fd::Log) && !host_device_allowed(p.credentials, p.contenedor, HostDevice::KernelLog) {
            return Err(-abi::EPERM);
        }
        // Hueco antes de copiar: `clone_fd` sube contadores (tuberías,
        // sockets) que un `EMFILE` posterior dejaría colgando.
        p.fds.reserve_free(1)?;
        let copia=clone_fd(p.fds.get(oldfd as usize).and_then(|s|s.as_ref()).ok_or(-abi::EBADF)?);
        alloc_fd(p, copia)
    })
}

fn sys_dup2(oldfd: u64, newfd: u64) -> Result<u64, i64> {
    if newfd >= FD_NUMBER_BOUND as u64 {return Err(-abi::EBADF);}
    // Cuota C4: conservar el volcado de ficheros bajo PROCS, pero los
    // sockets y el maestro PTY tienen cierres que toman NET/PROCS.
    let cuota = cuota_syscall();
    let (result, close_outside) = super::with_current(|p| -> Result<(u64, Option<Fd>), i64> {
        let old = p
            .fds
            .get(oldfd as usize)
            .and_then(|s| s.as_ref())
            .ok_or(-abi::EBADF)?;
        if let Fd::V12Read { lease, .. } = old {
            let epoch = p.space.as_ref().ok_or(-abi::ESRCH)?.id();
            let owner = sosofs::permissions::DescriptorOwner { process: p.fds.id(), epoch, namespace: p.contenedor };
            // Same-process dup shares the open-description cursor and
            // registry entry. Never transfer authority to another task.
            lease.sync(owner, p.credentials)?;
        }
        if matches!(old, Fd::Log) && !host_device_allowed(p.credentials, p.contenedor, HostDevice::KernelLog) {
            return Err(-abi::EPERM);
        }
        // dup2(fd, fd) must not close, publish or clone the descriptor.
        if oldfd == newfd { return Ok((newfd, None)); }
        if newfd>=p.fds.limit() as u64{return Err(-abi::EBADF);}
        p.fds.reserve_slot(newfd as usize)?;
        let mut close_outside = None;
        if let Some(prev) = p.fds.get_mut(newfd as usize).and_then(|s| s.take()) {
            match prev {
                fd @ (Fd::Tcp { .. } | Fd::Udp { .. } | Fd::PtyMaster(_)) => {
                    close_outside = Some(fd);
                }
                fd => drop_fd_con(p.pid, &cuota, fd)?,
            }
        }
        // Clone only after any fallible publication of the old target.
        // On failure no extra PTY/pipe/socket/cache reference is leaked.
        let cloned = clone_fd(p.fds.get(oldfd as usize).and_then(|s|s.as_ref()).ok_or(-abi::EBADF)?);
        // Keep replacement atomic with respect to the shared FD table.
        p.fds.replace_reserved(newfd as usize,Some(cloned));
        Ok((newfd, close_outside))
    })?;
    // PROCS is released. Preserve synchronous close semantics for dup2.
    if let Some(fd) = close_outside {
        drop_fd_con(super::current_pid(), &cuota, fd)?;
    }
    Ok(result)
}

pub(super) fn clone_fd(f: &Fd) -> Fd {
    match f {
        // Internal copies do not grant rights to another task incarnation.
        Fd::V12Read { lease, pos, .. } => Fd::V12Read { lease: lease.clone(), pos: pos.clone(), cloexec: false },
        Fd::Virtual{kind,acc,data,pos}=>Fd::Virtual{kind:*kind,acc:*acc,data:data.clone(),pos:pos.clone()},
        Fd::File { inode, pos } => {
            // El hijo comparte el contenido con el padre: una referencia más,
            // no una copia. Antes se clonaba el `Vec` entero y los dos
            // descriptores quedaban desconectados.
            super::fcache::retener(*inode);
            Fd::File {
                inode: *inode,
                pos: *pos,
            }
        }
        Fd::LazyFile { inode, size, pos } => Fd::LazyFile {
            inode: *inode,
            size: *size,
            pos: *pos,
        },
        Fd::WriteBuf { inode, dir, name, pos, protegida } => {
            super::fcache::retener(*inode);
            Fd::WriteBuf {
                inode: *inode,
                dir: *dir,
                name: name.clone(),
                pos: pos.clone(),
                protegida: *protegida,
            }
        }
        Fd::StreamWrite {
            dir,
            name,
            inode,
            pos,
            buf,
            protegida,
        } => Fd::StreamWrite {
            dir: *dir,
            name: name.clone(),
            inode: *inode,
            pos: *pos,
            buf: buf.clone(),
            protegida: *protegida,
        },
        Fd::Dir { entries, pos } => Fd::Dir {
            entries: entries.clone(),
            pos: *pos,
        },
        Fd::PipeRead(id) => {
            pipe::add_reader(*id);
            Fd::PipeRead(*id)
        }
        Fd::PipeWrite(id) => {
            pipe::add_writer(*id);
            Fd::PipeWrite(*id)
        }
        Fd::Tcp { slot } => {
            // Sin esto, cerrar una copia cerraba la conexión de las dos.
            crate::net::tcp_ref(*slot);
            Fd::Tcp { slot: *slot }
        }
        Fd::Udp { slot } => {
            crate::net::udp_ref(*slot);
            Fd::Udp { slot: *slot }
        }
        Fd::Tty => Fd::Tty,
        Fd::Log => Fd::Log,
        Fd::PtyMaster(s) => {
            super::pty::retain_master(*s);
            Fd::PtyMaster(*s)
        },
    }
}


/// La exclusión de escritores de la actualización, vista desde userspace.
fn sys_txn_lock(op: u64, reserva: u64) -> Result<u64, i64> {
    if cfg!(feature="storage-pool-ota-offline") && matches!(op,abi::TXN_LOCK_TOMAR|abi::TXN_LOCK_ARMADO){
        return Err(-abi::EROFS);
    }
    use crate::drivers::txnlock as lock;
    let pid = super::current_pid();
    match op {
        abi::TXN_LOCK_TOMAR => lock::tomar(pid, reserva).map(|()| 0),
        abi::TXN_LOCK_ARMADO => lock::armado(pid).map(|()| 0),
        abi::TXN_LOCK_SOLTAR => lock::soltar(pid).map(|()| 0),
        abi::TXN_LOCK_ESTADO => Ok(lock::estado(pid)),
        _ => Err(-abi::EINVAL),
    }
}

/// No kernel mounts an encrypted Primary root yet, so none has an inventory to
/// admit into. `ENOSYS` is what sends the updater down the ordinary path: a
/// kernel built for encrypted roots must never answer it.
fn sys_txn_admit() -> Result<u64, i64> {
    if cfg!(feature = "storage-pool-ota-offline") {return Err(-abi::EROFS);}
    Err(-abi::ENOSYS)
}

/// Confirma la pareja kernel+rootfs tras acreditar el arranque.
#[cfg(feature = "drv-live-disk")]
fn sys_txn_arm_a2()->Result<u64,i64> {
    if cfg!(feature="storage-pool-ota-offline"){return Err(-abi::EROFS);}
    if super::current_pid()<=1 {return Err(-abi::EPERM);}
    if crate::task::v12_io::root_test() {
        #[cfg(feature = "v12-ota")]
        if crate::task::v12_io::installed_root()
            && crate::drivers::nvme::ota_writer_admitted()
            && crate::drivers::txnlock::estado(super::current_pid())==abi::TXN_LOCK_MIA {
            return match crate::drivers::live_disk::arm_a2() {
                Ok(())=>Ok(0),
                Err(e)=>{
                    crate::println!("V12_OTA_A2_ARM_SYSCALL_REJECTED: {e}");
                    Err(-abi::EIO)
                }
            };
        }
        return Err(-abi::EROFS);
    }
    // A classic root is armed through its own boot record.
    Err(-abi::EROFS)
}
#[cfg(not(feature = "drv-live-disk"))]
fn sys_txn_arm_a2()->Result<u64,i64> {Err(-abi::ENOSYS)}

#[cfg(feature = "drv-live-disk")]
fn sys_txn_confirm() -> Result<u64, i64> {
    if cfg!(feature="storage-pool-ota-offline"){return Err(-abi::EROFS);}
    // Only PID 1 may accredit a candidate, after its shell-readiness gate.
    if super::current_pid()!=1 {return Err(-abi::EPERM);}
    if crate::task::v12_io::root_test() {
        // A root converted from v11 is accredited by the same evidence, and
        // first: until then its ESP is not native and has no update on trial.
        #[cfg(feature = "v12-installed-root")]
        if !crate::drivers::conversion::confirm() {return Err(-abi::EIO);}
        #[cfg(feature = "v12-ota")]
        if crate::task::v12_io::installed_root()
            && crate::drivers::updslot::native_layout_detected()
            && crate::drivers::nvme::ota_writer_admitted() {
            return if crate::drivers::txnaplica::confirmar(){Ok(0)}else{Err(-abi::EIO)};
        }
        // Read-only V12 boots have no public confirmation writer.
        return Ok(0);
    }
    if crate::drivers::updslot::ota_disabled() {return Err(-abi::EROFS);}
    if crate::drivers::txnaplica::confirmar() {Ok(0)} else {Err(-abi::EIO)}
}

#[cfg(not(feature = "drv-live-disk"))]
fn sys_txn_confirm() -> Result<u64, i64> {
    Ok(0)
}

/// Espacio del sosofs raíz, para la comprobación previa de una actualización.
fn sys_fsinfo(out: u64) -> Result<u64, i64> {
    // A v12 root is not mounted in the classic `FS`.
    let (total_blocks, free_blocks) = if super::v12_io::root_test() {
        super::v12_io::root_space().ok_or(-abi::EIO)?
    } else {
        let fs = crate::fs::FS.get().ok_or(-abi::EIO)?.lock();
        (fs.block_count(), fs.free_blocks())
    };
    let info = abi::FsInfo { total_blocks, free_blocks, block_size: 4096 };
    if !user_range_ok(out, core::mem::size_of::<abi::FsInfo>() as u64, true) {
        return Err(-abi::EFAULT);
    }
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &info as *const abi::FsInfo as *const u8,
                core::mem::size_of::<abi::FsInfo>(),
            )
        };
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}

fn sys_log_read(offset: u64, buf_ptr: u64, len: u64) -> Result<u64, i64> {
    if len == 0 {
        return Ok(0);
    }
    let mut dst = user_slice_mut(buf_ptr, len)?;
    let n = crate::drivers::applog::copy_from(offset as usize, dst.as_mut_slice());
    dst.flush()?;
    Ok(n as u64)
}

fn sys_fstat(fd: u64, out: u64) -> Result<u64, i64> {
    if !user_range_ok(out, core::mem::size_of::<abi::Stat>() as u64, true) {
        return Err(-abi::EFAULT);
    }
    // El `Stat` se calcula bajo `with_fd` (que sostiene PROCS) y se copia al
    // proceso FUERA de él. Antes la copia iba dentro, con `with_current`
    // anidado: `spin::Mutex` no es reentrante, así que la syscall giraba para
    // siempre en ring 0 con IF=1. Como `net::poll` sólo corre desde ring 3 o el
    // bucle ocioso, eso dejaba la red muerta (eco y SSH nuevos sin respuesta) y
    // el `init test` congelado justo después de «SYS_DUP2», con la cola TX del
    // SSH a medio drenar — parecía una avería de virtio y era un interbloqueo.
    let stat = if with_fd(fd, |slot| Ok(matches!(slot, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        with_fd(fd, |slot| {
            let Fd::V12Read { lease, .. } = slot else { return Err(-abi::EBADF); };
            let (ino, st, _) = lease.metadata(owner, credentials)?;
            Ok(abi::Stat {
                ino, size: st.size.get(), mtime: st.mtime.get(),
                file_type: st.file_type, _pad: [0; 7],
            })
        })?
    } else { with_fd(fd, |slot| {
        let stat = match slot {
            Fd::File { inode, .. } => {
                let size = super::fcache::largo(*inode).unwrap_or(0);
                let st = with_vfs(|| crate::vfs::stat_inode(*inode))?;
                abi::Stat {
                    ino: *inode,
                    size: size as u64,
                    mtime: st.mtime.get(),
                    file_type: st.file_type,
                    _pad: [0; 7],
                }
            }
            Fd::LazyFile { inode, size, .. } => {
                let st = with_vfs(|| crate::vfs::stat_inode(*inode))?;
                abi::Stat {
                    ino: *inode,
                    size: *size as u64,
                    mtime: st.mtime.get(),
                    file_type: st.file_type,
                    _pad: [0; 7],
                }
            }
            Fd::WriteBuf { inode, .. } => {
                let len = super::fcache::largo(*inode).unwrap_or(0);
                abi::Stat {
                    size: len as u64,
                    ..abi::Stat::default()
                }
            }
            Fd::StreamWrite { buf: data, .. } => abi::Stat {
                ino: 0,
                size: data.len() as u64,
                mtime: crate::time::wall_secs(),
                file_type: abi::FT_FILE,
                _pad: [0; 7],
            },
            Fd::Dir { .. } => {
                return Err(-abi::EISDIR);
            }
            _ => return Err(-abi::EBADF),
        };
        Ok(stat)
    })? };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&stat as *const abi::Stat).cast::<u8>(),
            core::mem::size_of::<abi::Stat>(),
        )
    };
    super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
        Ok(0u64)
    })
}

fn sys_utime(path_ptr: u64, path_len: u64, mtime: u64) -> Result<u64, i64> {
    let raw = user_str(path_ptr, path_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        let path = raw.request().ok_or(-abi::EINVAL)?;
        return super::v12_io::mutate_path(path, |path| super::v12_io::PathMutation::Utime(path, mtime));
    }
    let path = resolve_path_snapshot(&raw,true,false)?;
    puede_escribir(&path)?;
    let (raiz_c, capas_c) = raiz_y_capas();
    if !capas_c.is_empty() && !raiz_c.is_empty() && super::capas::a_virtual(&raiz_c, &path).is_some() {
        let virtual_ = super::capas::a_virtual(&raiz_c, &path).ok_or(-abi::EINVAL)?;
        if !super::capas::existe_visible(&raiz_c, &capas_c, &virtual_) {
            return Err(-abi::ENOENT);
        }
        super::capas::copy_up(&raiz_c, &capas_c, &virtual_)?;
    }
    with_vfs(|| crate::vfs::utime_path(&path, mtime))?;
    Ok(0)
}

/// Inodo de un descriptor de fichero, si ya lo tiene. Un `StreamWrite` de un
/// fichero nuevo no lo tiene hasta su primer volcado; un directorio no se
/// puede bloquear (`Fd::Dir` no guarda el suyo).
fn release_last_flock(p: &super::Process, fd: &Fd) {
    if let Some(ino) = inodo_de(fd)
        && !p.fds.iter().flatten().any(|d| inodo_de(d) == Some(ino))
    {
        super::cerrojo::soltar(ino, p.fds.id());
    }
}

fn inodo_de(f: &Fd) -> Option<u64> {
    match f {
        Fd::File { inode, .. } | Fd::LazyFile { inode, .. } | Fd::WriteBuf { inode, .. } => Some(*inode),
        Fd::StreamWrite { inode, .. } => *inode,
        // Sólo el que ha pedido el cerrojo: basta para soltarlo al cerrar.
        Fd::V12Read { lease, .. } => lease.flock_held_key(),
        _ => None,
    }
}

/// `flock(fd, op)`: cerrojo consultivo sobre el fichero entero (ver
/// [`super::cerrojo`]). Consultivo quiere decir que **no impide** leer ni
/// escribir a quien no lo pide: coordina a los que colaboran.
///
/// Sin `LOCK_NB` espera (`State::WaitingFlock`) hasta tenerlo o hasta que una
/// señal lo interrumpa (`EINTR`). Como en Linux, cambiar de modo no es
/// atómico cuando hay que esperar: antes se suelta el que se tenía. Si no, dos
/// lectores que suben a exclusivo a la vez se esperarían para siempre.
fn sys_flock(f: &SyscallFrame, fd: u64, op: u64) -> Result<u64, i64> {
    let (ino, dueno) = super::with_current(|p| {
        let d = p.fds.get(fd as usize).and_then(|s| s.as_ref()).ok_or(-abi::EBADF)?;
        if let Fd::V12Read { lease, .. } = d {
            let owner = sosofs::permissions::DescriptorOwner { process: p.fds.id(),
                epoch: p.space.as_ref().ok_or(-abi::ESRCH)?.id(), namespace: p.contenedor };
            return Ok((lease.flock_key(owner, p.credentials)?, p.fds.id()));
        }
        Ok::<_, i64>((inodo_de(d).ok_or(-abi::EINVAL)?, p.fds.id()))
    })?;
    let modo = op & !abi::LOCK_NB;
    if modo == abi::LOCK_UN {
        super::cerrojo::soltar(ino, dueno);
        return Ok(0);
    }
    if modo != abi::LOCK_SH && modo != abi::LOCK_EX {
        return Err(-abi::EINVAL);
    }
    let exclusivo = modo == abi::LOCK_EX;
    if super::cerrojo::tomar(ino, dueno, exclusivo) {
        return Ok(0);
    }
    if op & abi::LOCK_NB != 0 {
        return Err(-abi::EAGAIN);
    }
    super::cerrojo::soltar(ino, dueno);
    super::block_current(ctx_from_frame(f), State::WaitingFlock { ino, dueno, exclusivo });
}

fn sys_ftruncate(fd: u64, len: u64) -> Result<u64, i64> {
    if with_fd(fd, |slot| Ok(matches!(slot, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        return with_fd(fd, |slot| {
            let Fd::V12Read { lease, .. } = slot else { return Err(-abi::EBADF); };
            lease.truncate(owner, credentials, len, crate::time::wall_secs())?;
            Ok(0)
        });
    }
    let cuota = cuota_syscall();
    let buffer_limit = file_buffer_limit();
    with_fd(fd, |f| match f {
        Fd::WriteBuf { inode, .. } => {
            // Cuota C4: alargar con ftruncate publica ceros al volcar, así
            // que el crecimiento neto se cobra aquí igual que al escribir.
            // `inode` ni siquiera se usa en esta rama: el tamaño previo es
            // el del inodo en disco.
            let previo = with_vfs(|| crate::vfs::stat_inode(*inode))
                .map(|st| st.size.get())
                .unwrap_or(0);
            comprobar_cabe_disco(&cuota, len.saturating_sub(previo))?;
            let len = check_file_buffer(len, buffer_limit)?;
            super::fcache::truncar(*inode, len).ok_or(-abi::EIO)?;
            Ok(0)
        }
        // Bajo `/var` los ficheros nuevos se escriben en streaming: lo que aún
        // no se ha vaciado está en `buf`.
        Fd::StreamWrite { buf, inode, .. } => {
            // Cuota C4: el crecimiento del búfer en RAM se publicará al
            // vaciar; se cobra ya, contra lo que el inodo ocupa en disco.
            let previo = inode
                .and_then(|ino| crate::vfs::stat_inode(ino).ok())
                .map(|st| st.size.get())
                .unwrap_or(0);
            comprobar_cabe_disco(&cuota, len.saturating_sub(previo))?;
            let len = check_file_buffer(len, buffer_limit)?;
            if len > buf.len() { buf.try_reserve_exact(len - buf.len()).map_err(|_| -abi::ENOMEM)?; }
            buf.resize(len, 0);
            Ok(0)
        }
        _ => Err(-abi::EBADF),
    })
}

fn sys_fsync(fd: u64) -> Result<u64, i64> {
    if with_fd(fd, |slot| Ok(matches!(slot, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        return with_fd(fd, |slot| {
            let Fd::V12Read { lease, .. } = slot else { return Err(-abi::EBADF); };
            lease.sync(owner, credentials)?;
            Ok(0)
        });
    }
    let cuota = cuota_syscall();
    with_fd(fd, |slot| {
        match slot {
            Fd::WriteBuf { inode, protegida, .. } => {
                sigue_pudiendo_publicar(*protegida)?;
                // `fsync` publica aunque queden descriptores abiertos: el que
                // lo pide quiere los bytes en disco ahora.
                if let Some((dir, name, datos)) = super::fcache::pendiente(*inode) {
                    // Cuota C4: lo mismo que al cerrar el último descriptor.
                    let previo = with_vfs(|| crate::vfs::stat_inode(*inode))
                        .map(|st| st.size.get())
                        .unwrap_or(0);
                    let extra = (datos.len() as u64).saturating_sub(previo);
                    comprobar_cabe_disco(&cuota, extra)?;
                    let mtime = crate::time::wall_secs();
                    with_vfs(|| crate::vfs::publish_file(*inode,dir,&name,&datos,mtime))?;
                    super::fcache::limpio(*inode);
                }
            }
            Fd::StreamWrite {
                dir,
                name,
                inode,
                buf,
                protegida,
                ..
            } => {
                sigue_pudiendo_publicar(*protegida)?;
                flush_stream_write(&cuota, *dir, name, inode, buf)?;
            }
            _ => {}
        }
        Ok(0)
    })
}

fn sys_sched_yield(f: &SyscallFrame) -> Result<u64, i64> {
    super::block_current(ctx_from_frame(f), State::Runnable);
}

// PID and task counters restart from 1 at boot. An immutable positive
// nonce allows persistent managers to reject stale numeric process IDs.
// A failed entropy source must fail closed rather than use a timestamp.
static BOOT_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn sys_boot_id() -> Result<u64, i64> {
    use core::sync::atomic::Ordering::{Acquire, AcqRel};
    let existente = BOOT_ID.load(Acquire);
    if existente != 0 { return Ok(existente); }
    for _ in 0..16 {
        let mut v = crate::entropy::word().map_err(|_| -abi::EIO)?;
        v &= i64::MAX as u64;
        if v == 0 { continue; }
        return Ok(match BOOT_ID.compare_exchange(0, v, AcqRel, Acquire) {
            Ok(_) => v,
            Err(winner) => winner,
        });
    }
    let existente = BOOT_ID.load(Acquire);
    if existente != 0 { Ok(existente) } else { Err(-abi::EIO) }
}

fn sys_getrandom(buf: u64, len: u64, _flags: u64) -> Result<u64, i64> {
    if len == 0 {
        return Ok(0);
    }
    let mut dst = user_slice_mut(buf, len)?;
    crate::entropy::fill(dst.as_mut_slice()).map_err(|_| -abi::EIO)?;
    dst.flush()?;
    Ok(len)
}

fn sys_set_tls(base: u64) -> Result<u64, i64> {
    if base >= super::addrspace::USER_MAX { return Err(-abi::EINVAL); }
    super::with_current(|p| {
        if p.space.as_ref().is_some_and(|s| s.has_elf_tls()) && base != p.tls_base {
            return Err(-abi::EINVAL);
        }
        p.tls_base = base;
        Ok(())
    })?;
    x86_64::registers::model_specific::FsBase::write(x86_64::VirtAddr::new(base));
    Ok(0)
}

fn sys_mprotect(addr: u64, len: u64, prot: u64) -> Result<u64, i64> {
    if prot & !(abi::PROT_READ | abi::PROT_WRITE | abi::PROT_EXEC) != 0 {
        return Err(-abi::EINVAL);
    }
    if prot & abi::PROT_WRITE != 0 && prot & abi::PROT_EXEC != 0 {
        return Err(-abi::EINVAL);
    }
    if prot != 0 && prot & abi::PROT_READ == 0 {
        return Err(-abi::EINVAL);
    }
    // Validate before the preliminary page-table walk: VirtAddr::new can
    // panic for non-canonical input, before AddrSpace::set_prot checks it.
    if addr == 0 || addr.checked_add(len).is_none_or(|end| end > USER_MAX) {
        return Err(-abi::EINVAL);
    }
    if len == 0 { return Ok(0); }
    let end = addr + len;
    let sin_acceso = prot == 0;
    let writable = prot & abi::PROT_WRITE != 0;
    let exec = prot & abi::PROT_EXEC != 0;
    let user_prot = if sin_acceso {
        super::addrspace::UserProt::R
    } else if exec {
        super::addrspace::UserProt::Rx
    } else if writable {
        super::addrspace::UserProt::Rw
    } else {
        super::addrspace::UserProt::R
    };
    super::with_current_memoria(|p,available| {
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        let pin_start = addr & !0xfff;
        let pin_end = end.checked_next_multiple_of(4096).ok_or(-abi::EINVAL)?;
        let _pin_guard = crate::mm::reclaim::guard_unpinned_range(space, pin_start, pin_end - pin_start)
            .ok_or(-abi::EBUSY)?;
        if exec
            && space.with_mmap_mut(|book| {
                book.regions.iter().any(|r| {
                    (r.shm_id != 0 || r.inode != 0)
                        && r.virt_start < end
                        && r.virt_start.saturating_add(r.len) > addr
                })
            })
        {
            return Err(-abi::EINVAL);
        }
        if space.with_mmap_mut(|book| {
            book.regions.iter().any(|r| {
                r.shm_id != 0 && r.virt_start < end && r.virt_start.saturating_add(r.len) > addr
            })
        }) {
            return Err(-abi::EINVAL);
        }
        // Reject protected snapshots before removing their reclaim records.
        // set_prot also enforces this policy, but calling it after forget_range
        // would silently make a rejected mprotect pin resident model pages.
        if space.with_mmap_mut(|book| book.regions.iter().any(|r|
            r.v12_snapshot && r.virt_start < end
                && r.virt_start.saturating_add(r.len) > pin_start))
        {
            return Err(-abi::EINVAL);
        }
        let mut va = addr & !0xfff;
        while va < end {
            let in_mmap = space.find_mmap_region(va).is_some();
            if !in_mmap && !space.is_mapped(va) {
                return Err(-abi::EINVAL);
            }
            va += 4096;
        }
        space.with_mmap_mut(|book|{
            let extra=super::mmap::edit_growth(&book.regions,addr,len,true).ok_or(-abi::ENOMEM)?;
            book.reserve_regions(extra,available)
        })?;
        crate::mm::reclaim::forget_range(space,addr & !0xfff,end-(addr & !0xfff));
        space
            .set_prot(addr, len, user_prot, sin_acceso)
            .ok_or(-abi::EINVAL)?;
        space.with_mmap_mut(|book| {
            crate::task::mmap::split_prot(
                &mut book.regions,
                addr,
                len,
                writable,
                exec,
                sin_acceso,
            );
        });
        Ok(0)
    })
}

/// mremap sin mover (R9).
///
/// Contrato: `flags` ha de ser 0 (mover, MREMAP_FIXED y compañía siguen sin
/// soportarse), `addr` alineado a página, longitudes distintas de cero y
/// redondeadas al alza a página igual que en `mmap`/`munmap`, y encoger es
/// EINVAL. Una longitud desalineada no se rechaza por sí misma: se normaliza,
/// como hace el resto del ABI de memoria.
fn sys_mremap(addr: u64, old_len: u64, new_len: u64, flags: u64) -> Result<u64, i64> {
    if flags != 0 {
        return Err(-abi::EINVAL);
    }
    if addr == 0 || addr & 0xfff != 0 {
        return Err(-abi::EINVAL);
    }
    if old_len == 0 || new_len == 0 {
        return Err(-abi::EINVAL);
    }
    let old = old_len.checked_next_multiple_of(4096).ok_or(-abi::EINVAL)?;
    let new = new_len.checked_next_multiple_of(4096).ok_or(-abi::EINVAL)?;
    if new < old {
        return Err(-abi::EINVAL);
    }
    if addr.checked_add(new).is_none() {
        return Err(-abi::EINVAL);
    }
    super::with_current_memoria(|p, available| {
        // Tope C1: sólo el crecimiento cuenta.
        if new > old && (new - old) / 4096 > available {
            return Err(-abi::ENOMEM);
        }
        let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
        let end = addr.saturating_add(old);
        if space.with_mmap_mut(|book| {
            book.regions.iter().any(|r| {
                r.shm_id != 0 && r.virt_start < end && r.virt_start.saturating_add(r.len) > addr
            })
        }) {
            return Err(-abi::EINVAL);
        }
        if new>old{
            let Some(tables)=space.range_table_pages(addr.checked_add(old).ok_or(-abi::EINVAL)?,new-old) else {
                crate::klogln!("mremap: {addr:#x}: las tablas no admiten páginas de 4 KiB tras {old:#x}");
                return Err(-abi::ENOMEM);
            };
            if (new-old)/4096>available.saturating_sub(tables) || tables>available{
                crate::klogln!("mremap: {addr:#x}: {tables} tablas de más para {available} páginas");
                return Err(-abi::ENOMEM);
            }
        }
        space.grow_anon(addr, old, new).ok_or_else(|| {
            crate::klogln!("mremap: {addr:#x} de {old:#x} a {new:#x}: rechazado");
            -abi::ENOMEM
        })
    })
}

fn sys_pwrite(fd: u64, buf: u64, len: u64, offset: u64, linux: bool) -> Result<u64, i64> {
    if linux && (offset as i64) < 0 { return Err(-abi::EINVAL); }
    if with_fd(fd, |slot| Ok(matches!(slot, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        let offset = usize::try_from(offset).map_err(|_| -abi::EINVAL)?;
        let data = user_slice(buf, len.min(v12_write_limit()))?;
        return with_fd(fd, |slot| {
            let Fd::V12Read { lease, .. } = slot else { return Err(-abi::EBADF); };
            // Linux pwrite on an O_APPEND file appends regardless of offset,
            // but must not advance the shared open-file-description cursor.
            // Preserve the stricter native ABI and append-only authority.
            if linux && lease.writable() && !lease.positioned() {
                let (n, _) = lease.append(owner, credentials, &data, crate::time::wall_secs())?;
                Ok(n as u64)
            } else {
                Ok(lease.write_at(owner, credentials, offset, &data, crate::time::wall_secs())? as u64)
            }
        });
    }
    if len == 0 {
        return with_fd(fd, |slot| match slot {
            Fd::WriteBuf { .. } | Fd::StreamWrite { .. } => Ok(0),
            _ => Err(-abi::EBADF),
        });
    }
    let data = user_slice(buf, len)?;
    let cuota = cuota_syscall();
    let buffer_limit = file_buffer_limit();
    let end = offset.checked_add(len).ok_or(-abi::EINVAL)?;
    check_file_buffer(end, buffer_limit)?;
    with_fd(fd, |f| match f {
        Fd::WriteBuf { inode, .. } => {
            // Cuota C4: igual que el `write` secuencial (ver `sys_write`).
            let fin = offset.saturating_add(len);
            let previo = with_vfs(|| crate::vfs::stat_inode(*inode))
                .map(|st| st.size.get())
                .unwrap_or(0);
            comprobar_cabe_disco(&cuota, fin.saturating_sub(previo))?;
            super::fcache::escribir(*inode, offset as usize, &data).ok_or(-abi::EIO)?;
            Ok(len)
        }
        Fd::StreamWrite { buf: out, .. } => {
            let end = offset
                .checked_add(len)
                .ok_or(-abi::EINVAL)? as usize;
            if end > out.len() {
                out.try_reserve_exact(end - out.len()).map_err(|_| -abi::ENOMEM)?;
                out.resize(end, 0);
            }
            out[offset as usize..end].copy_from_slice(&data);
            Ok(len)
        }
        _ => Err(-abi::EBADF),
    })
}

fn sys_getenv(key_ptr: u64, key_len: u64, val_ptr: u64, val_len: u64) -> Result<u64, i64> {
    if val_len == 0 {
        return Ok(0);
    }
    if !user_range_ok(val_ptr, val_len, true) {
        return Err(-abi::EFAULT);
    }
    // Clave vacía: el bloque entero (`CLAVE=VALOR` separados por `\n`). Devuelve
    // su longitud real aunque no quepa, para que quien llama reintente con un
    // búfer mayor. std lo usa al arrancar para rellenar `std::env::vars()`.
    if key_len == 0 {
        return super::with_current(|p| {
            let n = p.env.len().min(val_len as usize);
            let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
            space.write_user(val_ptr, &p.env.as_bytes()[..n]).ok_or(-abi::EFAULT)?;
            Ok(p.env.len() as u64)
        });
    }
    let key = user_str(key_ptr, key_len)?;
    super::with_current(|p| {
        for line in p.env.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            if k == key {
                let n = v.len().min(val_len as usize);
                let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
                space.write_user(val_ptr, &v.as_bytes()[..n]).ok_or(-abi::EFAULT)?;
                return Ok(n as u64);
            }
        }
        Ok(0)
    })
}

fn sys_fs_resize(op: u64, arg: u64, out: u64) -> Result<u64, i64> {
    use abi::{FsSpaceInfo, FS_RESIZE_GROW_ROOT, FS_RESIZE_QUERY};
    match op {
        FS_RESIZE_QUERY => {
            let info = crate::fs_resize::space_info()?;
            let n = core::mem::size_of::<FsSpaceInfo>() as u64;
            if !user_range_ok(out, n, true) {
                return Err(-abi::EFAULT);
            }
            let bytes = unsafe {
                core::slice::from_raw_parts((&info as *const FsSpaceInfo).cast::<u8>(), n as usize)
            };
            super::with_current(|p| {
                let space = p.space.as_ref().ok_or(-abi::EFAULT)?;
                space.write_user(out, bytes).ok_or(-abi::EFAULT)?;
                Ok(0)
            })
        }
        FS_RESIZE_GROW_ROOT => crate::fs_resize::grow_root(arg),
        _ => Err(-abi::EINVAL),
    }
}

fn sys_dlopen(ptr: u64, len: u64) -> Result<u64,i64> {
    let name = user_str_max(ptr,len,128)?;
    if name.is_empty() || name=="." || name==".." ||
        !name.bytes().all(|b|b.is_ascii_alphanumeric() || matches!(b,b'.'|b'-'|b'_')) {
        return Err(-abi::EINVAL);
    }
    let abs=alloc::format!("/lib/{name}");
    // Runtime DSOs for a v12 executable must use the same permission-aware
    // volume; never fall back to a same-named legacy library.
    let v12 = super::with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::ENOMEM)?;
        if !space.is_v12_executable() { return Ok(None); }
        if (p.contenedor != 0 && p.v12_scope.is_none()) || p.mem_tope_paginas != 0 || space.brk() > 0x4800_0000 {
            return Err(-abi::EACCES);
        }
        Ok(Some((space.clone(), p.credentials,p.v12_scope)))
    })?;
    if let Some((space, credentials,scope)) = v12 {
        let data = super::v12_io::load_executable(&abs, credentials,scope)?;
        return space.dlopen(&name, data).map_err(|_| -abi::EINVAL);
    }
    let (space,real)=super::with_current(|p| {
        let space=p.space.as_ref().ok_or(-abi::ENOMEM)?.clone();
        // Runtime mapping is not yet charged atomically to a container quota.
        // Reject capped address spaces until that accounting is implemented.
        if p.mem_tope_paginas != 0 {return Err(-abi::ENOMEM)}
        if space.brk() > 0x4800_0000 {return Err(-abi::EINVAL)}
        let real=if let Some(real)=super::path::en_volumen(&p.montajes,&abs) {real}
            else if !p.raiz.is_empty() && !p.capas.is_empty() {
                super::capas::buscar(&p.raiz,&p.capas,&abs)?.0
            } else {super::path::abs_path_raiz(&p.raiz,"/",&abs)?};
        Ok::<_,i64>((space,real))
    })?;
    let ino=crate::vfs::resolve(&real).map_err(fs_errno)?;
    let st=crate::vfs::stat_inode(ino).map_err(fs_errno)?;
    if st.size.get()>16*1024*1024 || st.file_type==sosofs::layout::FT_DIR {return Err(-abi::EINVAL)}
    let data=crate::vfs::read_file(ino).map_err(fs_errno)?;
    space.dlopen(&name,data).map_err(|_|-abi::EINVAL)
}

fn sys_dlsym(handle: u64, ptr: u64, len: u64) -> Result<u64,i64> {
    let name=user_str_max(ptr,len,256)?;
    let space=super::with_current(|p|p.space.as_ref().cloned()).ok_or(-abi::ENOMEM)?;
    space.dlsym(handle,&name).map_err(|_|-abi::ENOENT)
}

fn sys_dlclose(handle: u64) -> Result<u64,i64> {
    let space=super::with_current(|p|p.space.as_ref().cloned()).ok_or(-abi::ENOMEM)?;
    space.dlclose(handle).map(|_|0).map_err(|_|-abi::EINVAL)
}

/// Separate, default-deny Linux syscall policy for confined processes.
/// Keep ENOSYS for unimplemented Linux operations, as expected by libc.
fn container_linux_syscall_allowed(nr: u64) -> bool {
    matches!(nr, 0 | 1 | 2 | 3 | 4 | 5 | 6 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15
        | 20 | 21 | 24 | 32 | 33 | 35 | 39 | 56 | 57 | 59 | 60 | 61 | 62 | 72 | 74 | 77
        | 79 | 80 | 82 | 83 | 86 | 87 | 88 | 89 | 102 | 104 | 107 | 108 | 110
        | 97 | 127 | 158 | 160 | 186 | 202 | 217 | 218 | 228 | 230 | 231 | 257 | 262 | 265 | 266
        | 267 | 302 | 318) || (matches!(nr,17|18|76|81|84|90|92|258|260|263|264|268|269|316|439)
        && super::with_current(|p|p.v12_scope.is_some()))
}

// Explicit Linux x86-64 ABI. Never fall through to native syscall numbers.
// Linux x86-64 RLIMIT_NOFILE. This only changes the calling process's
// shared descriptor table, never another task's resource policy.
fn linux_nofile_limit(resource:u64,new_ptr:u64,old_ptr:u64)->Result<u64,i64>{
    if resource!=7{return Err(-abi::ENOSYS);}
    let proposed=if new_ptr!=0{
        let raw=user_slice(new_ptr,16)?;
        let soft=u64::from_le_bytes(raw[..8].try_into().unwrap());
        let hard=u64::from_le_bytes(raw[8..16].try_into().unwrap());
        if soft>hard{return Err(-abi::EINVAL);}
        Some((usize::try_from(soft).map_err(|_|-abi::EINVAL)?,
            usize::try_from(hard).map_err(|_|-abi::EINVAL)?))
    }else{None};
    if old_ptr!=0 && !user_range_ok(old_ptr,16,true){return Err(-abi::EFAULT);}
    super::with_current(|p|{
        let (soft,hard)=p.fds.limits();
        if let Some((next_soft,next_hard))=proposed{
            if next_soft>next_hard{return Err(-abi::EINVAL);}
            if next_hard>hard{return Err(-abi::EPERM);}
        }
        // Copy out the previous value before changing the limit. The
        // new value was copied in before taking the process table lock.
        if old_ptr!=0{
            let mut raw=[0u8;16];
            raw[..8].copy_from_slice(&(soft as u64).to_le_bytes());
            raw[8..].copy_from_slice(&(hard as u64).to_le_bytes());
            p.space.as_ref().ok_or(-abi::EFAULT)?.write_user(old_ptr,&raw).ok_or(-abi::EFAULT)?;
        }
        if let Some((soft,hard))=proposed{p.fds.set_limits(soft,hard)?;}
        Ok(0)
    })
}

fn dispatch_linux(f:&mut SyscallFrame)->Result<u64,i64> {
    if super::current_contenedor() != 0 && !container_linux_syscall_allowed(f.nr) {
        return Err(-abi::ENOSYS);
    }
    let (a,b,c,d,e)=(f.rdi,f.rsi,f.rdx,f.r10,f.r8);
    match f.nr {
        0 => sys_read(f,a,b,c),
        1 => sys_write(f,a,b,c),
        2 => sys_linux_openat(-100i64 as u64,a,b,c),
        3 => sys_close(a),
        4 => linux_stat_path(a,b),
        5 => linux_fstat(a,b),
        6 => linux_lstat(a,b),
        8 => sys_seek(a,b as i64,c),
        9 => linux_mmap(a,b,c,d,e,f.r9),
        10 => sys_mprotect(a,b,c),
        11 if a%4096==0 => sys_munmap(a,b),
        12 => {
            // Linux: si no se puede mover (o piden menos), el tope actual.
            match mover_brk(|old|(a>=old).then_some(a)) {
                Ok(_)=>Ok(a),
                Err(_)=>super::with_current(|p|Ok(p.space.as_ref().ok_or(-abi::ENOMEM)?.brk())),
            }
        }
        13 => linux_sigaction(a,b,c,d),
        14 => linux_sigprocmask(a,b,c,d),
        15 => linux_rt_sigreturn(f),
        17 => linux_v12_pread(a,b,c,d),
        18 if with_fd(a, |slot| Ok(matches!(slot, Fd::V12Read { .. })))? => sys_pwrite(a,b,c,d,true),
        20 => linux_writev(f,a,b,c),
        21 => linux_access_at(-100i64 as u64,a,b),
        24 => sys_sched_yield(f),
        32 => sys_dup(a),
        33 => sys_dup2(a,b),
        35 => linux_nanosleep(f, abi::CLOCK_MONOTONIC, 0, a, b),
        39 => Ok(super::linux_group_identity().0),
        186 => Ok(super::current_vista()),
        56 if a==17 && b==0 && c==0 && d==0 && e==0 => linux_fork(f),
        56 => linux_clone_thread(f,a,b,c,d,e),
        57 => linux_fork(f),
        59 => linux_execve(a,b,c),
        60 => {
            if super::with_current(|p|p.is_thread){super::exit_current(a as u8)}
            // Keep the leader alive as the group identity until group teardown.
            // Independent leader exit while sibling threads continue is pending.
            super::exit_group(a as u8)
        },
        61 => linux_wait4(f,a as i64,b,c,d),
        62 if (a as i64)>0 && a<=i32::MAX as u64 => sys_kill(a as i64,b).map(|_|0),
        72 => linux_v12_fcntl(a,b,c),
        74 => sys_fsync(a),
        77 => sys_ftruncate(a,b),
        79 => {
            sys_getcwd(a,b)?;
            Ok(super::with_current(|p|p.cwd.len() as u64+1))
        }
        80 => sys_chdir(a,user_cstr_len(a)?),
        81 => linux_v12_fchdir(a),
        82 => sys_rename(a,user_cstr_len(a)?,b,user_cstr_len(b)?),
        83 => linux_mkdir_v12_or_legacy(a,b),
        84 => linux_v12_mutation(a, |path| super::v12_io::PathMutation::Rmdir(path)),
        87 => linux_unlink_v12_or_legacy(a),
        90 if b <= 0o7777 => linux_v12_mutation(a, |path| super::v12_io::PathMutation::Chmod(path,b as u16)),
        92 => linux_v12_chown(a,b,c),
        76 => linux_v12_mutation(a, |path| super::v12_io::PathMutation::Truncate(path,b)),
        86 => linux_link(a,b),
        88 => linux_symlink(a,b),
        89 => linux_readlink(a,b,c),
        97 if b!=0 => linux_nofile_limit(a,0,b),
        97 => Err(-abi::EFAULT),
        160 if b!=0 => linux_nofile_limit(a,b,0),
        160 => Err(-abi::EFAULT),
        302 if a==0 || a==super::linux_group_identity().0 => linux_nofile_limit(b,c,d),
        302 => Err(-abi::EPERM),
        102 | 107 => Ok(u64::from(super::current_credentials().uid())),
        104 | 108 => Ok(u64::from(super::current_credentials().gid())),
        110 => Ok(super::linux_group_identity().1),
        127 if b==8 => {let pending=super::with_current(|p|p.senales.pendientes & p.senales.mascara);linux_copyout(a,&(pending>>1).to_le_bytes())},
        158 if a==0x1002 => sys_set_tls(b),
        158 if a==0x1003 => linux_copyout(b,&super::with_current(|p|p.tls_base).to_le_bytes()),
        202 => sys_linux_futex(f,a,b,c,d),
        217 => linux_getdents64(a,b,c),
        218 => {
            if a!=0 && (a%4!=0 || !user_range_ok(a,4,true)){return Err(-abi::EFAULT)}
            super::with_current(|p|p.join_uaddr=a);
            Ok(super::current_vista())
        },
        228 => sys_clock_gettime(a,b),
        230 => linux_nanosleep(f, a, b, c, d),
        231 => super::exit_group(a as u8),
        257 => sys_linux_openat(a,b,c,d),
        258 if c <= 0o777 => linux_v12_mutation_at(a,b, |path| super::v12_io::PathMutation::Mkdir(path,c as u16)),
        260 if e == 0 => linux_v12_chown_at(a,b,c,d),
        263 if c == 0 => linux_v12_mutation_at(a,b, |path| super::v12_io::PathMutation::Unlink(path)),
        263 if c == 0x200 => linux_v12_mutation_at(a,b, |path| super::v12_io::PathMutation::Rmdir(path)),
        264 => linux_v12_rename_at(a,b,c,d),
        268 if c <= 0o7777 => linux_v12_mutation_at(a,b, |path| super::v12_io::PathMutation::Chmod(path,c as u16)),
        269 => linux_access_at(a,b,c),
        439 if d == 0 => linux_access_at(a,b,c),
        316 if e == 0 => linux_v12_rename_at(a,b,c,d),
        262 if d == 0 || d == 0x100 => linux_stat_at(a,b,c,d == 0),
        265 if e == 0 => linux_link_at(a,b,c,d),
        266 => linux_symlink_at(a,b,c),
        267 => linux_readlink_at(a,b,c,d),
        318 if c==0 => sys_getrandom(a,b,c),
        _ => Err(-abi::ENOSYS),
    }
}

// New Linux mutation handlers are deliberately restricted to the reserved
// experimental v12 volume. Do not silently route them through legacy VFS.
fn linux_v12_fcntl(fd: u64, cmd: u64, arg: u64) -> Result<u64,i64> {
    // F_DUPFD and F_DUPFD_CLOEXEC allocate at or above the requested
    // minimum while holding the shared descriptor-table lock.
    if cmd == 0 || cmd == 1030 {
        return super::with_current(|p| {
            let old = p.fds.get(fd as usize).and_then(|s| s.as_ref()).ok_or(-abi::EBADF)?;
            if arg >= p.fds.limit() as u64 { return Err(-abi::EINVAL); }
            let Fd::V12Read { lease, pos, .. } = old else {
                // Buffered writers share the cursor and cached inode. Other
                // legacy file cursors and stream/PTY ownership are not ready.
                if !matches!(old, Fd::Tty | Fd::PipeRead(_) | Fd::PipeWrite(_)
                    | Fd::Tcp { .. } | Fd::Udp { .. } | Fd::Virtual { .. } | Fd::Log
                    | Fd::WriteBuf { .. }) {
                    return Err(-abi::ENOSYS);
                }
                if matches!(old, Fd::Log) && !host_device_allowed(p.credentials, p.contenedor, HostDevice::KernelLog) {
                    return Err(-abi::EPERM);
                }
                let start = arg as usize;
                let index=p.fds.first_free(start)?;
                // Reserve before cloning: clone_fd bumps pipe/socket counts.
                p.fds.reserve_slot(index)?;
                let copia=clone_fd(p.fds.get(fd as usize).and_then(|s|s.as_ref()).ok_or(-abi::EBADF)?);
                p.fds.replace_reserved(index,Some(copia));
                p.fds.set_legacy_cloexec(index, cmd == 1030);
                return Ok(index as u64);
            };
            let epoch = p.space.as_ref().ok_or(-abi::ESRCH)?.id();
            let owner = sosofs::permissions::DescriptorOwner { process: p.fds.id(), epoch, namespace: p.contenedor };
            lease.sync(owner, p.credentials)?;
            let duplicate=Fd::V12Read{lease:lease.clone(),pos:pos.clone(),cloexec:cmd==1030};
            let index=p.fds.first_free(arg as usize)?;
            p.fds.reserve_slot(index)?;
            p.fds.replace_reserved(index,Some(duplicate));
            p.fds.set_legacy_cloexec(index, false);
            Ok(index as u64)
        });
    }
    if cmd == 1 || cmd == 2 {
        return super::with_current(|p| {
            let slot = p.fds.get_mut(fd as usize).and_then(|s| s.as_mut()).ok_or(-abi::EBADF)?;
            if cmd == 2 && arg & !1 != 0 { return Err(-abi::EINVAL); }
            if let Fd::V12Read { cloexec, .. } = slot {
                if cmd == 2 { *cloexec = arg != 0; return Ok(0); }
                return Ok(u64::from(*cloexec));
            }
            if cmd == 2 { p.fds.set_legacy_cloexec(fd as usize, arg != 0); return Ok(0); }
            Ok(u64::from(p.fds.legacy_cloexec(fd as usize)))
        });
    }
    with_fd(fd, |slot| {
        let Fd::V12Read { lease, cloexec, .. } = slot else { return Err(-abi::ENOSYS); };
        match cmd {
            1 => Ok(u64::from(*cloexec)), // F_GETFD
            2 if arg & !1 == 0 => { *cloexec = arg != 0; Ok(0) }, // F_SETFD
            2 => Err(-abi::EINVAL),
            3 => Ok(if lease.readable() && lease.writable() { 2 } else if lease.writable() { 1 } else { 0 }
                | if lease.writable() && !lease.positioned() { 0x400 } else { 0 }
                | if lease.directory() { 0x10000 } else { 0 }), // F_GETFL: effective supported status flags
            _ => Err(-abi::ENOSYS),
        }
    })
}

fn linux_v12_pread(fd: u64, buf: u64, len: u64, offset: u64) -> Result<u64,i64> {
    if (offset as i64) < 0 { return Err(-abi::EINVAL); }
    let (owner, credentials) = super::current_file_authority()?;
    let offset = usize::try_from(offset).map_err(|_| -abi::EINVAL)?;
    let mut dst = user_slice_mut(buf, len.min(V12_IO_MAX))?;
    let n = with_fd(fd, |slot| {
        let Fd::V12Read { lease, .. } = slot else { return Err(-abi::ENOSYS); };
        lease.read(owner, credentials, offset, dst.as_mut_slice())
    })?;
    dst.flush()?;
    Ok(n as u64)
}

fn linux_v12_mutation(ptr: u64, op: impl for<'a> FnOnce(&'a str) -> super::v12_io::PathMutation<'a>) -> Result<u64,i64> {
    linux_v12_mutation_at(-100i64 as u64, ptr, op)
}

fn linux_at_cwd(fd: u64) -> bool {
    fd == 0xffff_ff9c || fd == (-100i64 as u64)
}

fn v12_dir_lease(fd: u64) -> Result<alloc::sync::Arc<super::v12_io::ReadLease>, i64> {
    with_fd(fd, |slot| match slot {
        Fd::V12Read { lease, .. } if lease.directory() => Ok(lease.clone()),
        Fd::V12Read { .. } => Err(-abi::ENOTDIR),
        _ => Err(-abi::ENOSYS),
    })
}

fn linux_access_at(fd: u64, ptr: u64, mode: u64) -> Result<u64,i64> {
    if mode & !7 != 0 { return Err(-abi::EINVAL); }
    let raw = user_str(ptr, user_cstr_len(ptr)?)?;
    if raw.is_empty() { return Err(-abi::ENOENT); }
    if !linux_at_cwd(fd) && !raw.starts_with('/') {
        let lease = v12_dir_lease(fd)?;
        return super::v12_io::access_at(super::v12_io::AtPath::DirFd(&lease,&raw),mode);
    }
    let name = v12_route(&raw);
    if super::v12_io::reserved(&name) {
        return super::v12_io::access_at(super::v12_io::AtPath::Request(name.request().ok_or(-abi::EINVAL)?),mode);
    }
    // Preserve the legacy existence-only contract; do not pretend DAC
    // mode checks are supported for legacy or virtual files.
    if mode != 0 { return Err(-abi::ENOSYS); }
    if linux_virtual_spec(&name).is_some() { return Ok(0); }
    let path=resolver_visible(&resolve_path_snapshot(&name,true,false)?)?;
    with_vfs(||crate::vfs::resolve(&path))?;
    Ok(0)
}

fn linux_v12_fchdir(fd: u64) -> Result<u64,i64> {
    let lease = v12_dir_lease(fd)?;
    let (owner, credentials) = super::current_file_authority()?;
    let (ino, canonical) = lease.chdir(owner, credentials)?;
    super::with_current(|p| { p.cwd = canonical; p.cwd_v12 = Some(ino); });
    Ok(0)
}

fn linux_v12_mutation_at(fd: u64, ptr: u64,
    op: impl for<'a> FnOnce(&'a str) -> super::v12_io::PathMutation<'a>) -> Result<u64,i64> {
    let raw = user_str(ptr, user_cstr_len(ptr)?)?;
    if !linux_at_cwd(fd) && !raw.starts_with('/') {
        let lease = v12_dir_lease(fd)?;
        return super::v12_io::mutate_relative(&lease, &raw, op);
    }
    let raw = v12_route(&raw);
    if !super::v12_io::reserved(&raw) { return Err(-abi::ENOSYS); }
    let path = raw.request().ok_or(-abi::EINVAL)?;
    super::v12_io::mutate_path(path, op)
}

fn linux_v12_rename_at(oldfd: u64, old: u64, newfd: u64, new: u64) -> Result<u64,i64> {
    linux_v12_pair_at(oldfd, old, newfd, new, false)
}

fn linux_v12_pair_at(oldfd: u64, old: u64, newfd: u64, new: u64, link: bool) -> Result<u64,i64> {
    let old = user_str(old,user_cstr_len(old)?)?;
    let new = user_str(new,user_cstr_len(new)?)?;
    let (cwd, anchor) = super::with_current(|p| (p.cwd.clone(), p.cwd_v12));
    let old_lease = if !linux_at_cwd(oldfd) && !old.starts_with('/') { Some(v12_dir_lease(oldfd)?) } else { None };
    let new_lease = if !linux_at_cwd(newfd) && !new.starts_with('/') { Some(v12_dir_lease(newfd)?) } else { None };
    let old_route = v12_route_from(&old, &cwd, anchor);
    let new_route = v12_route_from(&new, &cwd, anchor);
    if old_lease.is_none() && new_lease.is_none()
        && !super::v12_io::reserved(&old_route) && !super::v12_io::reserved(&new_route) {
        return Err(-abi::ENOSYS);
    }
    let old = if let Some(lease) = old_lease.as_deref() { super::v12_io::AtPath::DirFd(lease, &old) }
        else { super::v12_io::AtPath::Request(old_route.request().ok_or(-18)?) };
    let new = if let Some(lease) = new_lease.as_deref() { super::v12_io::AtPath::DirFd(lease, &new) }
        else { super::v12_io::AtPath::Request(new_route.request().ok_or(-18)?) };
    super::v12_io::mutate_pair(old,new,link)
}

fn linux_stat_at(fd: u64, ptr: u64, out: u64, follow: bool) -> Result<u64,i64> {
    let raw = user_str(ptr, user_cstr_len(ptr)?)?;
    if linux_at_cwd(fd) || raw.starts_with('/') {
        return if follow { linux_stat_path(ptr,out) } else { linux_lstat(ptr,out) };
    }
    let lease = v12_dir_lease(fd)?;
    v12_linux_stat_at(super::v12_io::AtPath::DirFd(&lease,&raw),follow,out)
}

fn linux_link_at(oldfd: u64, old: u64, newfd: u64, new: u64) -> Result<u64,i64> {
    if linux_at_cwd(oldfd) && linux_at_cwd(newfd) { return linux_link(old,new); }
    linux_v12_pair_at(oldfd, old, newfd, new, true)
}

fn linux_symlink_at(target: u64, fd: u64, link: u64) -> Result<u64,i64> {
    let raw = user_str(link,user_cstr_len(link)?)?;
    if linux_at_cwd(fd) || raw.starts_with('/') { return linux_symlink(target,link); }
    let target = user_str(target,user_cstr_len(target)?)?;
    if target.is_empty() { return Err(-abi::ENOENT); }
    let lease = v12_dir_lease(fd)?;
    super::v12_io::symlink_request_at(super::v12_io::AtPath::DirFd(&lease,&raw),&target)
}

fn linux_readlink_at(fd: u64, ptr: u64, out: u64, len: u64) -> Result<u64,i64> {
    let raw = user_str(ptr,user_cstr_len(ptr)?)?;
    if linux_at_cwd(fd) || raw.starts_with('/') { return linux_readlink(ptr,out,len); }
    if len == 0 { return Err(-abi::EINVAL); }
    let lease = v12_dir_lease(fd)?;
    let target = super::v12_io::readlink_at(super::v12_io::AtPath::DirFd(&lease,&raw))?;
    let n = (target.len() as u64).min(len) as usize;
    linux_copyout(out,&target.as_bytes()[..n])?;
    Ok(n as u64)
}

fn linux_unlink_v12_or_legacy(ptr: u64) -> Result<u64,i64> {
    let raw = user_str(ptr,user_cstr_len(ptr)?)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        let path = raw.request().ok_or(-abi::EINVAL)?;
        return super::v12_io::mutate_path(path, |p| super::v12_io::PathMutation::Unlink(p));
    }
    unlink_legacy_snapshot(&raw)
}

fn linux_mkdir_v12_or_legacy(ptr: u64, mode: u64) -> Result<u64,i64> {
    let raw = user_str(ptr,user_cstr_len(ptr)?)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        if mode > 0o777 { return Err(-abi::EINVAL); }
        let path = raw.request().ok_or(-abi::EINVAL)?;
        return super::v12_io::mutate_path(path, |path| super::v12_io::PathMutation::Mkdir(path,mode as u16));
    }
    mkdir_legacy_snapshot(&raw)
}

fn native_v12_mutation(ptr: u64, len: u64,
    op: impl for<'a> FnOnce(&'a str) -> super::v12_io::PathMutation<'a>) -> Result<u64,i64> {
    let raw = v12_route(&user_str(ptr,len)?);
    if !super::v12_io::reserved(&raw) { return Err(-abi::ENOSYS); }
    super::v12_io::mutate_path(raw.request().ok_or(-abi::EINVAL)?, op)
}

fn owner_field(value: u64) -> Result<Option<u32>, i64> {
    if value == u64::MAX || value == u32::MAX as u64 { return Ok(None); }
    Ok(Some(u32::try_from(value).map_err(|_| -abi::EINVAL)?))
}

fn native_v12_chown(ptr: u64, len: u64, uid: u64, gid: u64, admin: bool) -> Result<u64,i64> {
    let uid = owner_field(uid)?;
    let gid = owner_field(gid)?;
    native_v12_mutation(ptr,len, |path| if admin {
        super::v12_io::PathMutation::ChownAdmin(path,uid,gid)
    } else { super::v12_io::PathMutation::Chown(path,uid,gid) })
}

fn linux_v12_chown(ptr: u64, uid: u64, gid: u64) -> Result<u64,i64> {
    linux_v12_chown_at(-100i64 as u64, ptr, uid, gid)
}

fn linux_v12_chown_at(fd: u64, ptr: u64, uid: u64, gid: u64) -> Result<u64,i64> {
    let uid = owner_field(uid)?;
    let gid = owner_field(gid)?;
    linux_v12_mutation_at(fd, ptr, |path| super::v12_io::PathMutation::Chown(path,uid,gid))
}

 // Linux x86-64 stat is a 144-byte wire structure, not Soso's Stat.
fn linux_copyout(ptr:u64,bytes:&[u8])->Result<u64,i64>{
    if !user_range_ok(ptr,bytes.len() as u64,true) {return Err(-abi::EFAULT)}
    super::with_current(|p|{
        p.space.as_ref().ok_or(-abi::EFAULT)?.write_user(ptr,bytes).ok_or(-abi::EFAULT)?;
        Ok(0)
    })
}
fn linux_stat_bytes(ino:u64,size:u64,mtime:u64,kind:u8,nlink:u32)->[u8;144]{
    let mut out=[0u8;144];
    let mode:u32=if kind==abi::FT_DIR {0o040755} else if kind==sosofs::layout::FT_SYMLINK {0o120777} else {0o100755};
    for (offset,value) in [(0,1u64),(8,ino),(16,nlink as u64),(48,size),(56,4096),(64,size.div_ceil(512)),(72,mtime),(88,mtime),(104,mtime)] {
        out[offset..offset+8].copy_from_slice(&value.to_le_bytes());
    }
    out[24..28].copy_from_slice(&mode.to_le_bytes());
    out
}
fn v12_linux_stat(path: super::v12_io::PathRequest<'_>, follow: bool, out: u64) -> Result<u64,i64> {
    v12_linux_stat_at(super::v12_io::AtPath::Request(path), follow, out)
}
fn v12_linux_stat_at(path: super::v12_io::AtPath<'_>, follow: bool, out: u64) -> Result<u64,i64> {
    let (ino, st, perms) = super::v12_io::path_metadata_at(path, follow)?;
    let mut bytes = linux_stat_bytes(ino, st.size.get(), st.mtime.get(), st.file_type, st.nlink());
    let kind = match st.file_type {
        sosofs::layout::FT_DIR => 0o040000u32,
        sosofs::layout::FT_SYMLINK => 0o120000,
        _ => 0o100000,
    };
    bytes[..8].copy_from_slice(&12u64.to_le_bytes());
    bytes[24..28].copy_from_slice(&(kind | u32::from(perms.mode)).to_le_bytes());
    bytes[28..32].copy_from_slice(&perms.uid.to_le_bytes());
    bytes[32..36].copy_from_slice(&perms.gid.to_le_bytes());
    linux_copyout(out,&bytes)
}
fn linux_stat_path(path:u64,out:u64)->Result<u64,i64>{
    let name=user_str(path,user_cstr_len(path)?)?;
    let name = v12_route(&name);
    if super::v12_io::reserved(&name) {
        return v12_linux_stat(name.request().ok_or(-abi::EINVAL)?, true, out);
    }
    if let Some((kind,data))=linux_virtual_spec(&name){return linux_copyout(out,&linux_virtual_stat(kind,data.len()))}
    let real=resolver_visible(&resolve_path_snapshot(&name,true,false)?)?;
    let (ino,st)=with_vfs(||{
        let ino=crate::vfs::resolve(&real)?;
        Ok((ino,crate::vfs::stat_inode(ino)?))
    })?;
    linux_copyout(out,&linux_stat_bytes(ino,st.size.get(),st.mtime.get(),st.file_type,st.nlink()))
}
fn linux_fstat(fd:u64,out:u64)->Result<u64,i64>{
    if with_fd(fd, |f| Ok(matches!(f, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        let bytes = with_fd(fd, |slot| {
            let Fd::V12Read { lease, .. } = slot else { return Err(-abi::EBADF); };
            let (ino, st, perms) = lease.metadata(owner, credentials)?;
            let mut bytes = linux_stat_bytes(ino, st.size.get(), st.mtime.get(), st.file_type, st.nlink());
            bytes[..8].copy_from_slice(&12u64.to_le_bytes()); // separate volume identity
            let kind = if lease.directory() { 0o040000u32 } else { 0o100000u32 };
            bytes[24..28].copy_from_slice(&(kind | u32::from(perms.mode)).to_le_bytes());
            bytes[28..32].copy_from_slice(&perms.uid.to_le_bytes());
            bytes[32..36].copy_from_slice(&perms.gid.to_le_bytes());
            Ok(bytes)
        })?;
        return linux_copyout(out,&bytes);
    }
    let bytes=with_fd(fd,|slot|{
        if let Fd::Virtual{kind,data,..}=slot{return Ok(linux_virtual_stat(*kind,data.len()))}
        let ino=inodo_de(slot).ok_or(-abi::EBADF)?;
        let st=with_vfs(||crate::vfs::stat_inode(ino))?;
        let size=super::fcache::largo(ino).map(|n|n as u64).unwrap_or(st.size.get());
        Ok(linux_stat_bytes(ino,size,st.mtime.get(),st.file_type,st.nlink()))
    })?;
    linux_copyout(out,&bytes)
}

 // Bounded vector writes. Stop at a short write; after partial progress
 // report bytes transferred instead of losing the result to a later error.
fn linux_writev(f:&mut SyscallFrame,fd:u64,iov:u64,count:u64)->Result<u64,i64>{
    if count>1024 {return Err(-abi::EINVAL)}
    let table=user_slice(iov,count*16)?;
    let mut total=0u64;
    for row in table.chunks_exact(16){
        let ptr=u64::from_le_bytes(row[..8].try_into().unwrap());
        let len=u64::from_le_bytes(row[8..].try_into().unwrap());
        if len==0 {continue}
        let n=match sys_write(f,fd,ptr,len.min(MAX_SYSCALL_BUF-total)){
            Ok(n)=>n,
            Err(e)=>if total==0 {return Err(e)} else {return Ok(total)},
        };
        total+=n;
        if n<len || total>=MAX_SYSCALL_BUF {break}
    }
    Ok(total)
}

fn linux_symlink(target:u64,link:u64)->Result<u64,i64>{
    sys_symlink(target,user_cstr_len(target)?,link,user_cstr_len(link)?)
}
fn sys_symlink(target:u64,target_len:u64,link:u64,link_len:u64)->Result<u64,i64>{
    let target=user_str(target,target_len)?;
    if target.is_empty() { return Err(-abi::ENOENT); }
    if target.as_bytes().contains(&0) { return Err(-abi::EINVAL); }
    let raw = user_str(link,link_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        return super::v12_io::symlink_request(raw.request().ok_or(-abi::EINVAL)?, &target);
    }
    let real=resolve_path_snapshot(&raw,false,true)?;
    puede_escribir(&real)?;
    let (raiz,capas)=raiz_y_capas();
    if let Some(v)=super::capas::a_virtual(&raiz,&real){
        if !capas.is_empty() && super::capas::existe_visible(&raiz,&capas,&v){return Err(-abi::EEXIST)}
    }
    let (dir,name)=padre_en_escritura(&real)?;
    with_vfs(||crate::vfs::symlink(dir,&name,&target,crate::time::wall_secs()))?;
    if !raiz.is_empty(){if let Some(v)=super::capas::a_virtual(&raiz,&real){super::capas::quitar_whiteout(&raiz,&v)}}
    Ok(0)
}
fn linux_readlink(path:u64,out:u64,len:u64)->Result<u64,i64>{
    sys_readlink(path,user_cstr_len(path)?,out,len)
}
fn sys_readlink(path:u64,path_len:u64,out:u64,len:u64)->Result<u64,i64>{
    if len==0{return Err(-abi::EINVAL)}
    let raw = user_str(path,path_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        let target = super::v12_io::readlink(raw.request().ok_or(-abi::EINVAL)?)?;
        let n = (target.len() as u64).min(len) as usize;
        linux_copyout(out, &target.as_bytes()[..n])?;
        return Ok(n as u64);
    }
    let real=resolver_visible(&resolve_path_snapshot(&raw,false,false)?)?;
    let ino=with_vfs(||crate::vfs::resolve(&real))?;
    if with_vfs(||crate::vfs::stat_inode(ino))?.file_type!=sosofs::layout::FT_SYMLINK{return Err(-abi::EINVAL)}
    let target=with_vfs(||crate::vfs::readlink(ino))?;
    let n=(target.len() as u64).min(len) as usize;
    linux_copyout(out,&target.as_bytes()[..n])?;
    Ok(n as u64)
}
fn linux_lstat(path:u64,out:u64)->Result<u64,i64>{
    let name=user_str(path,user_cstr_len(path)?)?;
    let name = v12_route(&name);
    if super::v12_io::reserved(&name) {
        return v12_linux_stat(name.request().ok_or(-abi::EINVAL)?, false, out);
    }
    if let Some((kind,data))=linux_virtual_spec(&name){return linux_copyout(out,&linux_virtual_stat(kind,data.len()))}
    let real=resolver_visible(&resolve_path_snapshot(&name,false,false)?)?;
    let ino=with_vfs(||crate::vfs::resolve(&real))?;
    let st=with_vfs(||crate::vfs::stat_inode(ino))?;
    linux_copyout(out,&linux_stat_bytes(ino,st.size.get(),st.mtime.get(),st.file_type,st.nlink()))
}

fn sys_lstat(path:u64,path_len:u64,out:u64)->Result<u64,i64>{
    let raw = user_str(path, path_len)?;
    let raw = v12_route(&raw);
    if super::v12_io::reserved(&raw) {
        return v12_native_stat(raw.request().ok_or(-abi::EINVAL)?, false, out);
    }
    let real=resolver_visible(&resolve_path_snapshot(&raw,false,false)?)?;
    let ino=with_vfs(||crate::vfs::resolve(&real))?;
    let st=with_vfs(||crate::vfs::stat_inode(ino))?;
    let stat=abi::Stat{ino,size:st.size.get(),mtime:st.mtime.get(),file_type:st.file_type,_pad:[0;7]};
    let bytes=unsafe{core::slice::from_raw_parts((&stat as *const abi::Stat).cast::<u8>(),core::mem::size_of::<abi::Stat>())};
    linux_copyout(out,bytes)
}

 // Hard links are restricted to regular files in the same writable namespace.
 // Never link a lower shared layer into the writable layer or across mounts.
fn linux_link(old:u64,new:u64)->Result<u64,i64>{
    sys_link(old,user_cstr_len(old)?,new,user_cstr_len(new)?)
}
fn sys_link(old:u64,old_len:u64,new:u64,new_len:u64)->Result<u64,i64>{
    let raw_old = user_str(old, old_len)?;
    let raw_new = user_str(new, new_len)?;
    let (cwd, anchor) = super::with_current(|p| (p.cwd.clone(), p.cwd_v12));
    let raw_old = v12_route_from(&raw_old, &cwd, anchor);
    let raw_new = v12_route_from(&raw_new, &cwd, anchor);
    if super::v12_io::reserved(&raw_old) || super::v12_io::reserved(&raw_new) {
        let old = super::v12_io::AtPath::Request(raw_old.request().ok_or(-18)?);
        let new = super::v12_io::AtPath::Request(raw_new.request().ok_or(-18)?);
        return super::v12_io::mutate_pair(old,new,true);
    }
    let old=resolve_path_snapshot(&raw_old,false,false)?;
    let new=resolve_path_snapshot(&raw_new,false,true)?;
    puede_escribir(&old)?;puede_escribir(&new)?;
    if raiz_de_montaje(&old)!=raiz_de_montaje(&new){return Err(-18)}
    let (raiz,capas)=raiz_y_capas();
    if !raiz.is_empty() && (super::path::sin_raiz(&old)||super::path::sin_raiz(&new)){return Err(-18)}
    if !capas.is_empty(){
        if resolver_visible(&old)?!=old{return Err(-18)}
        if let Some(v)=super::capas::a_virtual(&raiz,&new){
            if super::capas::existe_visible(&raiz,&capas,&v){return Err(-abi::EEXIST)}
        }
    }
    let ino=with_vfs(||crate::vfs::resolve(&old))?;
    let st=with_vfs(||crate::vfs::stat_inode(ino))?;
    if st.file_type!=sosofs::layout::FT_FILE{return Err(-1)}
    // The stream writer does not yet support shared inode identity.
    if st.size.get()>1024*1024 || super::fcache::refs(ino)!=0{return Err(-16)}
    let (dir,name)=padre_en_escritura(&new)?;
    with_vfs(||crate::vfs::link(ino,dir,&name))?;
    Ok(0)
}

// Bounded private snapshots and exact, non-replacing placement.
fn linux_mmap(addr:u64,len:u64,prot:u64,flags:u64,fd:u64,off:u64)->Result<u64,i64>{
    const FIXED_NOREPLACE:u64=0x100000;
    const ANON:u64=0x20;
    const FIXED:u64=0x10;
    if fd != u64::MAX {
        let lease = with_fd(fd, |slot| Ok(match slot {
            Fd::V12Read { lease, .. } => Some(lease.clone()),
            _ => None,
        }))?;
        if let Some(lease) = lease {
            // Only private RO/NX mappings. Do not interpret a nonfixed
            // model hint as authority to replace any existing region.
            if flags != 2 || prot != 1 { return Err(-abi::EACCES); }
            let (owner, credentials) = super::current_file_authority()?;
            if let Some((ino, size)) = lease.model_mapping(owner, credentials)? {
                let (payload, aligned) = super::mmap::linux_model_extent(off, len, size)
                    .ok_or(-abi::EINVAL)?;
                return mmap_model_readonly(0, payload, aligned, off, ino, size, owner, credentials);
            }
            if addr != 0 { return Err(-abi::EACCES); }
            if len == 0 { return Err(-abi::EINVAL); }
            let aligned = len.checked_next_multiple_of(4096).ok_or(-abi::EINVAL)?;
            // Keep the existing bounded eager snapshot policy, using the
            // captured lease rather than resolving a potentially reused FD.
            return mmap_v12_snapshot(addr, len, aligned, off, lease);
        }
    }
    if flags&FIXED!=0 {
        if flags==2|ANON|FIXED && fd==u64::MAX && off==0 {return linux_fixed_anon(addr,len,prot)}
        if flags==2|FIXED {return linux_mmap(addr,len,prot,2|FIXED_NOREPLACE,fd,off)}
        return Err(-abi::EINVAL)
    }
    if addr==0 && matches!(prot,0|1|3|5) && flags==0x22 && fd==u64::MAX && off==0 && len>0 {
        let base=sys_mmap(0,len,u64::MAX,0)?;
        if prot!=3 {if let Err(e)=sys_mprotect(base,len,prot){let _=sys_munmap(base,len);return Err(e)}}
        return Ok(base)
    }
    if len==0 || len>MAX_SYSCALL_BUF || !matches!(prot,1|3|5) || flags & !(2|ANON|FIXED_NOREPLACE)!=0 || flags&2==0 {
        return Err(-abi::EINVAL)
    }
    let aligned=len.checked_next_multiple_of(4096).ok_or(-abi::EINVAL)?;
    let fixed=flags&FIXED_NOREPLACE!=0;
    if fixed && (addr%4096!=0 || addr<abi::MMAP_BASE || addr.checked_add(aligned).is_none_or(|end|end>abi::MMAP_LIMIT)) {
        return Err(-abi::EINVAL)
    }
    let data=if flags&ANON!=0 {
        if fd!=u64::MAX || off!=0 {return Err(-abi::EINVAL)}
        alloc::vec::Vec::new()
    } else {
        if off%4096!=0 {return Err(-abi::EINVAL)}
        with_fd(fd,|slot|{
            let (ino,size)=match slot {
                Fd::File{inode,..}=>(*inode,super::fcache::largo(*inode).unwrap_or(0) as u64),
                Fd::LazyFile{inode,size,..}=>(*inode,*size as u64),
                _=>return Err(-abi::EBADF),
            };
            // Reject mappings crossing full EOF pages (SIGBUS not implemented).
            if off>=size || off.checked_add(aligned).is_none_or(|end|end>size.next_multiple_of(4096)) {return Err(-abi::EINVAL)}
            let n=aligned.min(size-off) as usize;
            let mut bytes=alloc::vec::Vec::new();
            bytes.try_reserve_exact(n).map_err(|_|-abi::ENOMEM)?;
            bytes.resize(n,0u8);
            if matches!(slot,Fd::File{..}) {
                if super::fcache::leer(ino,off as usize,&mut bytes)!=Some(n){return Err(-abi::EIO)}
            }else{with_vfs(||crate::vfs::read_file_range(ino,off as usize,n,&mut bytes))?;}
            Ok(bytes)
        })?
    };
    super::with_current_memoria(|p, available|{
        let available=available.checked_sub((data.capacity() as u64).div_ceil(4096)).ok_or(-abi::ENOMEM)?;
        let space=p.space.as_ref().ok_or(-abi::ENOMEM)?;
        let (base,cost)=space.with_mmap_mut(|book|{
            let base=if fixed {
                if book.regions.iter().any(|r|addr<r.virt_start.saturating_add(r.len)&&r.virt_start<addr+aligned) {
                    return Err(-abi::EEXIST)
                }
                addr
            } else {
                super::mmap::next_addr(&book.regions,0,aligned).ok_or(-abi::ENOMEM)?
            };
            if (base..base+aligned).step_by(4096).any(|va|space.is_mapped(va)){return Err(-abi::EEXIST);}
            let tables=space.range_table_pages(base,aligned).ok_or(-abi::ENOMEM)?;
            let cost=(aligned/4096).checked_add(tables).ok_or(-abi::ENOMEM)?;
            book.reserve_region(available.checked_sub(cost).ok_or(-abi::ENOMEM)?)?;
            Ok::<_,i64>((base,cost))
        })?;
        let perm=match prot {
            1=>super::addrspace::UserProt::R,
            5=>super::addrspace::UserProt::Rx,
            _=>super::addrspace::UserProt::Rw,
        };
        space.map_fresh_range_budgeted(base,aligned,perm,cost).ok_or(-abi::ENOMEM)?;
        if space.write(base,&data).is_none(){
            space.unmap_range(base,aligned);return Err(-abi::EFAULT)
        }
        space.with_mmap_mut(|book|{
            book.regions.push(super::mmap::MmapRegion{
                virt_start:base,len:aligned,inode:0,file_offset:0,file_len:0,
                writable:prot&2!=0,exec:prot&4!=0,sin_acceso:false,shm_id:0,v12_snapshot:false,
            });
            book.next=book.next.max(base+aligned);
        });
        Ok(base)
    })
}

// Linux execve vectors are arrays of 64-bit user pointers, not Soso's
// serialized spawn argv. Bound both the pointer count and total bytes.
fn linux_exec_vector(ptr:u64,total:&mut usize)->Result<alloc::vec::Vec<String>,i64>{
    let mut out=alloc::vec::Vec::new();
    if ptr==0{return Ok(out)}
    for i in 0..256u64{
        let at=ptr.checked_add(i*8).ok_or(-abi::EFAULT)?;
        let bytes=user_slice(at,8)?;
        let address=u64::from_le_bytes(bytes[..].try_into().unwrap());
        if address==0{return Ok(out)}
        let value=user_str(address,user_cstr_len(address)?)?;
        *total=total.checked_add(value.len()+1).ok_or(-abi::EINVAL)?;
        if *total>48*1024{return Err(-abi::EINVAL)}
        out.push(value);
    }
    Err(-abi::EINVAL)
}

fn linux_execve(path:u64,argv:u64,envp:u64)->Result<u64,i64>{
    let len=user_cstr_len(path)?;
    if len==0{return Err(-abi::ENOENT)}
    let name=user_str(path,len)?;
    let name = v12_route(&name);
    let request = if super::v12_io::reserved(&name) { name.request() } else { None };
    let real=if request.is_some() {
        name.raw.clone()
    } else { resolver_visible(&resolve_path_snapshot(&name,true,false)?)? };
    let mut total=0usize;
    let args=linux_exec_vector(argv,&mut total)?;
    let vars=linux_exec_vector(envp,&mut total)?;
    if vars.iter().any(|v|!v.contains('=') || v.contains('\n')){return Err(-abi::EINVAL)}
    let env=vars.join("\n");
    super::linux_exec_current(&real,&name,&args,env,request)
}

// Linux's sigset has bit (signo-1); Soso internally uses bit signo.
// Only supported signals are retained; user handler frames are not yet
// compatible and must never be passed through to the native signal ABI.
fn linux_sigprocmask(how:u64,set:u64,old:u64,size:u64)->Result<u64,i64>{
    if size!=8 || (set!=0 && how>2){return Err(-abi::EINVAL)}
    if old!=0 && !user_range_ok(old,8,true){return Err(-abi::EFAULT)}
    let previous=if set==0{
        super::with_current(|p|p.senales.mascara)
    }else{
        let bytes=user_slice(set,8)?;
        let mask=u64::from_le_bytes(bytes[..].try_into().unwrap());
        sys_sigprocmask(how,(mask<<1)&abi::SENALES_SOPORTADAS)?
    };
    if old!=0{linux_copyout(old,&(previous>>1).to_le_bytes())?;}
    Ok(0)
}

fn linux_sigaction(sig:u64,act:u64,old:u64,size:u64)->Result<u64,i64>{
    use super::senal::{LinuxAction,SA_RESTORER,SA_NODEFER,SA_RESETHAND};
    if size!=8 || !abi::senal_valida(sig){return Err(-abi::EINVAL)}
    if old!=0 && !user_range_ok(old,32,true){return Err(-abi::EFAULT)}
    let action=if act==0{None}else{
        if abi::SENALES_INCAPTURABLES&abi::sig_bit(sig)!=0{return Err(-abi::EINVAL)}
        let raw=user_slice(act,32)?;
        let word=|off:usize|u64::from_le_bytes(raw[off..off+8].try_into().unwrap());
        let handler=word(0);let flags=word(8);let restorer=word(16);
        if flags&!(SA_RESTORER|SA_NODEFER|SA_RESETHAND)!=0{return Err(-abi::ENOSYS)}
        if handler>abi::SIG_IGN && (handler>=USER_MAX || handler<4096 || flags&SA_RESTORER==0
            || restorer<4096 || restorer>=USER_MAX){return Err(-abi::EINVAL)}
        Some((handler,LinuxAction{flags,restorer,mask:word(24)}))
    };
    let previous={
        let me=super::current_pid();
        let mut procs=super::PROCS.lock();
        let idx=procs.iter().position(|p|p.pid==me).ok_or(-abi::ESRCH)?;
        let prev=(procs[idx].senales.acciones[sig as usize],procs[idx].senales.linux_actions[sig as usize]);
        let id=procs[idx].space.as_ref().map(|s|s.id());
        if let Some((handler,action))=action{
            let discard=handler==abi::SIG_IGN || (handler==abi::SIG_DFL &&
                matches!(super::senal::defecto(sig),super::senal::Defecto::Ignorar|super::senal::Defecto::Continuar));
            for p in procs.iter_mut(){
                if p.pid==me || (id.is_some() && p.space.as_ref().map(|s|s.id())==id){
                    p.senales.acciones[sig as usize]=handler;
                    p.senales.linux_actions[sig as usize]=action;
                    if discard{p.senales.pendientes&=!abi::sig_bit(sig);}
                }
            }
        }
        prev
    };
    if old!=0{
        let mut bytes=[0u8;32];
        for (i,v) in [previous.0,previous.1.flags,previous.1.restorer,previous.1.mask].iter().enumerate(){
            bytes[i*8..i*8+8].copy_from_slice(&v.to_le_bytes());
        }
        linux_copyout(old,&bytes)?;
    }
    Ok(0)
}

fn linux_rt_sigreturn(f:&SyscallFrame)->Result<u64,i64>{
    let Some(ctx)=super::with_current(|p|super::senal::linux_return(p,f.user_rsp)) else{
        super::kill_current("invalid Linux rt_sigreturn frame");
    };
    super::senal::marcar();
    super::block_current(ctx,State::Runnable)
}

// First virtual Linux files. Exact absolute names only; never traverse host
// /proc or /dev and never expose another process's namespace.
fn linux_virtual_spec(path:&str)->Option<(u8,Vec<u8>)>{
    match path{
        "/dev/null"=>Some((1,Vec::new())),
        "/dev/zero"=>Some((2,Vec::new())),
        "/dev/random"=>Some((4,Vec::new())),
        "/dev/urandom"=>Some((5,Vec::new())),
        "/dev"|"/dev/"=>Some((8,Vec::new())),
        "/proc"|"/proc/"=>Some((9,Vec::new())),
        "/proc/self"|"/proc/self/"=>Some((10,Vec::new())),
        "/proc/self/comm"=>{
            let name=super::with_current(|p|p.name.clone());
            let name:String=name.rsplit('/').next().unwrap_or("").chars().filter(|c|!c.is_control()).take(15).collect();
            Some((6,alloc::format!("{name}\n").into_bytes()))
        }
        "/proc/self/environ"=>{
            let env=super::with_current(|p|p.env.clone());
            let mut data=Vec::new();
            for v in env.lines(){data.extend_from_slice(v.as_bytes());data.push(0);}
            Some((7,data))
        }
        "/proc/self/status"=>{
            let (name,parent)=super::with_current(|p|(p.name.clone(),p.parent));
            let name:String=name.rsplit('/').next().unwrap_or("").chars()
                .filter(|c|!c.is_control()).take(15).collect();
            let pid=super::current_vista();
            let ppid=super::pid_para_llamante(parent);
            let credentials = super::current_credentials();
            let (uid, gid) = (credentials.uid(), credentials.gid());
            Some((3,alloc::format!("Name:\t{name}\nPid:\t{pid}\nPPid:\t{ppid}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t{gid}\t{gid}\t{gid}\t{gid}\n").into_bytes()))
        }
        _=>None,
    }
}
fn linux_virtual_stat(kind:u8,_len:usize)->[u8;144]{
    let mut bytes=linux_stat_bytes(0x7000_0000+kind as u64,0,0,abi::FT_FILE,1);
    let mode:u32=if kind>=8{0o040555}else if matches!(kind,3|6|7){0o100444}else if kind<=2{0o020666}else{0o020444};
    bytes[24..28].copy_from_slice(&mode.to_le_bytes());
    if matches!(kind,1|2|4|5){
        let rdev:u64=0x100+match kind{1=>3,2=>5,4=>8,_=>9};
        bytes[40..48].copy_from_slice(&rdev.to_le_bytes());
    }
    bytes
}

 // MAP_FIXED replacement is limited to private anonymous mappings in the
 // mmap arena. Validate the entire range before removing anything.
fn linux_fixed_anon(addr:u64,len:u64,prot:u64)->Result<u64,i64>{
    if len==0 || len>MAX_SYSCALL_BUF || addr%4096!=0 || addr<abi::MMAP_BASE || !matches!(prot,0|1|3|5){
        return Err(-abi::EINVAL)
    }
    let len=len.checked_next_multiple_of(4096).ok_or(-abi::EINVAL)?;
    let end=addr.checked_add(len).filter(|e|*e<=abi::MMAP_LIMIT).ok_or(-abi::EINVAL)?;
    super::with_current_memoria(|p, available|{
        let space=p.space.as_ref().ok_or(-abi::ENOMEM)?;
        let _pin_guard = crate::mm::reclaim::guard_unpinned_range(space, addr, len)
            .ok_or(-abi::EBUSY)?;
        // Reject foreign mappings (including shared memory, huge pages and
        // image pages), rather than freeing frames owned by another mapping.
        let mut reclaimed=0;
        for va in (addr..end).step_by(4096){
            let region=space.find_mmap_region(va);
            if region.as_ref().is_some_and(|r|r.inode!=0 || r.shm_id!=0 || r.v12_snapshot){return Err(-abi::EINVAL)}
            if let Some(flags)=space.translate_flags(va){
                if region.is_none() || flags.contains(x86_64::structures::paging::PageTableFlags::HUGE_PAGE){
                    return Err(-abi::EINVAL)
                }
                reclaimed+=1;
            }
        }
        let growth=(len/4096).saturating_sub(reclaimed);
        if growth>available{return Err(-abi::ENOMEM)}
        space.with_mmap_mut(|book|{
            let extra=super::mmap::edit_growth(&book.regions,addr,len,false).ok_or(-abi::ENOMEM)?
                .checked_add(1).ok_or(-abi::ENOMEM)?;
            book.reserve_regions(extra,available-growth)?;
            super::mmap::remove_region(&mut book.regions,addr,len);
            Ok::<(),i64>(())
        })?;
        crate::mm::reclaim::forget_range(space,addr,len);
        space.unmap_range(addr,len);
        crate::arch::apic::tlb_shootdown_all();
        space.with_mmap_mut(|book|{
            book.regions.push(super::mmap::MmapRegion{
                virt_start:addr,len,inode:0,file_offset:0,file_len:0,
                writable:prot&2!=0,exec:prot&4!=0,sin_acceso:prot==0,shm_id:0,v12_snapshot:false,
            });
            book.next=book.next.max(end);
        });
        Ok(addr)
    })
}

fn linux_fork(f:&SyscallFrame)->Result<u64,i64>{
    let mut ctx=ctx_from_frame(f);
    ctx.rdi=f.rdi;ctx.rsi=f.rsi;ctx.rdx=f.rdx;ctx.r10=f.r10;ctx.r8=f.r8;ctx.r9=f.r9;
    ctx.rcx=f.rip;ctx.r11=f.rflags;ctx.rax=0;
    super::linux_fork_current(ctx)
}

// Initial wait4: ordinary exit codes, exact positive PID or any child,
// WNOHANG and blocking. rusage and signalled-vs-normal exit encoding are
// not yet supported; native waitpid encoding is intentionally unchanged.
fn linux_wait4(f:&mut SyscallFrame,pid:i64,status:u64,flags:u64,rusage:u64)->Result<u64,i64>{
    if pid==0 || pid< -1 || flags&!1!=0 || rusage!=0{return Err(-abi::ENOSYS)}
    if status!=0 && !user_range_ok(status,4,true){return Err(-abi::EFAULT)}
    let me=super::current_pid();
    x86_64::instructions::interrupts::disable();
    let mut procs=super::PROCS.lock();
    let idx=procs.iter().position(|p|p.pid==me).expect("wait4");
    let cont=procs[idx].contenedor;
    let filtro=if pid==-1{-1}else{super::pid_real_de_vista(&procs,cont,pid as u64).map_or(i64::MIN,|p|p as i64)};
    let child=|p:&super::Process|p.parent==me && !p.is_thread && super::hijo_encaja(filtro,p.pid,p.pgid);
    let result=if let Some(i)=procs.iter().position(|p|child(p)&&matches!(p.state,State::Zombie(_))){
        let code=match procs[i].state{State::Zombie(c)=>c,_=>unreachable!()};
        let seen=super::vista_de_pid(&procs,cont,procs[i].pid);
        if status!=0 && !procs[idx].space.as_ref().is_some_and(|s|s.write_user(status,&((code as u32)<<8).to_le_bytes()).is_some()){
            Some(Err(-abi::EFAULT))
        }else{procs.remove(i);Some(Ok(seen))}
    }else if !procs.iter().any(child){Some(Err(-abi::ECHILD))}
    else if flags&1!=0{Some(Ok(0))}else{None};
    if let Some(r)=result{drop(procs);x86_64::instructions::interrupts::enable();return r}
    let mut ctx=ctx_from_frame(f);
    ctx.rdi=f.rdi;ctx.rsi=f.rsi;ctx.rdx=f.rdx;ctx.r10=f.r10;ctx.r8=f.r8;ctx.r9=f.r9;
    ctx.rcx=f.rip;ctx.r11=f.rflags;
    if procs[idx].kill_pending {
        let code=procs[idx].kill_code;
        drop(procs);
        super::exit_current(code);
    }
    super::addrspace::activate_kernel();
    procs[idx].ctx=ctx;
    procs[idx].state=State::WaitingChild{filtro,flags,nuevo:false,linux_status:Some(status)};
    crate::arch::percpu::set_current_pid(0);
    drop(procs);
    super::schedule()
}

fn linux_virtual_dir(kind:u8)->&'static [(&'static str,u8,u8)]{
    // (name, virtual inode kind, Linux DT_*). No host process enumeration.
    match kind{
        8=>&[(".",8,4),("..",8,4),("null",1,2),("zero",2,2),("random",4,2),("urandom",5,2)],
        9=>&[(".",9,4),("..",9,4),("self",10,4)],
        10=>&[(".",10,4),("..",9,4),("status",3,8),("comm",6,8),("environ",7,8)],
        _=>&[],
    }
}
fn linux_dirent(dst:&mut [u8],ino:u64,next:u64,kind:u8,name:&[u8])->Option<usize>{
    let n=(19+name.len()+1).next_multiple_of(8);
    if n>dst.len(){return None}
    dst[..n].fill(0);
    dst[..8].copy_from_slice(&ino.to_le_bytes());
    dst[8..16].copy_from_slice(&next.to_le_bytes());
    dst[16..18].copy_from_slice(&(n as u16).to_le_bytes());
    dst[18]=kind;
    dst[19..19+name.len()].copy_from_slice(name);
    Some(n)
}
fn linux_getdents64(fd:u64,buf:u64,len:u64)->Result<u64,i64>{
    let mut dst=user_slice_mut(buf,len.min(MAX_SYSCALL_BUF))?;
    if with_fd(fd, |f| Ok(matches!(f, Fd::V12Read { .. })))? {
        let (owner, credentials) = super::current_file_authority()?;
        let n = with_fd(fd, |f| {
            let Fd::V12Read { lease, pos, .. } = f else { return Err(-abi::EBADF); };
            let mut pos = pos.lock();
            let entries = lease.directory_page_posix(owner, credentials, *pos, 64)?;
            let mut written = 0usize;
            for (name, ino, kind) in entries {
                let ty = match kind { abi::FT_DIR => 4, 3 => 10, _ => 8 };
                let Some(n) = linux_dirent(&mut dst.as_mut_slice()[written..], ino, *pos as u64 + 1, ty, name.as_bytes()) else {
                    if written == 0 { return Err(-abi::EINVAL); } break;
                };
                *pos += 1;
                written += n;
            }
            Ok(written as u64)
        })?;
        dst.flush()?;
        return Ok(n);
    }
    let n=with_fd(fd,|f|{
        let mut written=0usize;
        match f{
            Fd::Dir{entries,pos}=>{
                while *pos<entries.len(){
                    let e=&entries[*pos];
                    let ty=match e.file_type{abi::FT_DIR=>4,3=>10,_=>8};
                    let name=e.name_bytes();
                    let Some(n)=linux_dirent(&mut dst.as_mut_slice()[written..],e.ino,*pos as u64+1,ty,name) else{
                        if written==0{return Err(-abi::EINVAL)}break
                    };
                    *pos+=1;written+=n;
                }
            },
            Fd::Virtual{kind,pos,..} if *kind>=8=>{
                let entries=linux_virtual_dir(*kind);
                let mut cursor=pos.lock();
                while *cursor<entries.len(){
                    let (name,ino,ty)=entries[*cursor];
                    let Some(n)=linux_dirent(&mut dst.as_mut_slice()[written..],0x7000_0000+ino as u64,*cursor as u64+1,ty,name.as_bytes()) else{
                        if written==0{return Err(-abi::EINVAL)}break
                    };
                    *cursor+=1;written+=n;
                }
            },
            _=>return Err(-abi::ENOTDIR),
        }
        Ok(written as u64)
    })?;
    dst.flush()?;
    Ok(n)
}

fn linux_clone_thread(f:&SyscallFrame,flags:u64,stack:u64,parent_tid:u64,child_tid:u64,tls:u64)->Result<u64,i64>{
    const REQUIRED:u64=0x100|0x400|0x800|0x10000; // VM, FILES, SIGHAND, THREAD
    const SETTLS:u64=0x80000;
    const PARENT_SETTID:u64=0x100000;
    const CHILD_CLEARTID:u64=0x200000;
    const CHILD_SETTID:u64=0x1000000;
    if flags&REQUIRED!=REQUIRED || flags&!(REQUIRED|SETTLS|PARENT_SETTID|CHILD_CLEARTID|CHILD_SETTID)!=0{
        return Err(-abi::ENOSYS)
    }
    if stack<4096 || stack>=USER_MAX || stack%16!=0 || !user_range_ok(stack-16,16,true){
        return Err(-abi::EFAULT)
    }
    if flags&SETTLS!=0 && tls>=USER_MAX{return Err(-abi::EINVAL)}
    let ptid=if flags&PARENT_SETTID!=0{parent_tid}else{0};
    let ctid=if flags&CHILD_SETTID!=0{child_tid}else{0};
    let clear=if flags&CHILD_CLEARTID!=0{child_tid}else{0};
    if flags&PARENT_SETTID!=0 && ptid==0 || flags&(CHILD_SETTID|CHILD_CLEARTID)!=0 && child_tid==0{
        return Err(-abi::EFAULT)
    }
    for ptr in [ptid,ctid,clear]{
        if ptr!=0 && (ptr%4!=0 || !user_range_ok(ptr,4,true)){return Err(-abi::EFAULT)}
    }
    let mut ctx=ctx_from_frame(f);ctx.rsp=stack;ctx.rax=0;
    super::linux_clone_thread(ctx,(flags&SETTLS!=0).then_some(tls),ptid,ctid,clear)
}
