//! Manejadores de señales: disposición, máscara, pendientes y entrega.
//!
//! **Un solo punto de inyección.** Un manejador se arma siempre en el
//! planificador, justo antes de reanudar al proceso (`entregar_pendientes` en
//! `schedule_inner`): ahí `Process.ctx` y `Process.fpu` tienen el estado
//! completo de ring 3, venga de donde venga el proceso —despertado de un
//! bloqueo con `EINTR`, desalojado por el temporizador o saliendo de una
//! syscall que no bloquea—. Los otros dos caminos sólo se encargan de llevarlo
//! hasta allí: `desalojar_si_toca` fuerza el desalojo si hay una señal
//! entregable, y `al_volver_de_syscall` lo aparca como `Runnable` en vez de
//! volver con `sysret`. Así no hace falta ensamblador nuevo.
//!
//! **`sigreturn` lee datos del usuario y los carga en la CPU.** Todo lo que
//! venga del marco se valida antes: un `rip`/`rsp` no canónico haría saltar
//! `iretq` con #GP en ring 0, y una cabecera XSAVE o un MXCSR con bits
//! reservados harían lo mismo dentro de `xrstor`. Es un fallo del proceso,
//! nunca del kernel.

use super::addrspace::{AddrSpace, STACK_MAX, STACK_TOP, USER_MAX};
use super::{Context, Process, State};
use core::sync::atomic::{AtomicBool, Ordering};
use soso_abi as abi;

/// Estado de señales de un hilo. Las acciones son del proceso (se copian a
/// todos los hilos del mismo espacio en cada `sigaction`); la máscara y las
/// pendientes son de cada hilo.
#[derive(Clone)]
pub struct Estado {
    pub linux_actions: [LinuxAction; abi::NSIG],
    pub linux_frames: alloc::vec::Vec<LinuxFrame>,
    pub acciones: [u64; abi::NSIG],
    /// A dónde vuelve el manejador con `ret` (la rutina que llama a
    /// `SYS_SIGRETURN`).
    pub restaurador: u64,
    pub mascara: u64,
    pub pendientes: u64,
    /// Parado por SIGSTOP/SIGTSTP: el planificador no lo elige hasta SIGCONT.
    pub detenido: bool,
    /// `uptime_ms` en que vence la alarma (`SYS_ALARM`); 0 = sin alarma.
    pub alarma_ms: u64,
    /// Parada o continuación que el padre todavía no ha visto con `waitpid`.
    pub aviso_wait: Option<(u8, u8)>,
}

impl Estado {
    /// Estado de un proceso recién lanzado: todo por defecto, nada bloqueado.
    ///
    /// No se hereda nada del padre, tampoco lo ignorado: sosh ignora SIGTSTP
    /// y SIGQUIT, y si sus hijos lo heredaran Ctrl-Z no pararía a ninguno.
    pub const fn nuevo() -> Self {
        Self {
            linux_actions: [LinuxAction::DEFAULT; abi::NSIG],
            linux_frames: alloc::vec::Vec::new(),
            acciones: [abi::SIG_DFL; abi::NSIG],
            restaurador: 0,
            mascara: 0,
            pendientes: 0,
            detenido: false,
            alarma_ms: 0,
            aviso_wait: None,
        }
    }

    /// Un hilo nuevo: las acciones del proceso y la máscara del hilo que lo
    /// crea; nada pendiente.
    pub fn para_hilo(&self) -> Self {
        Self {
            linux_actions: self.linux_actions,
            linux_frames: alloc::vec::Vec::new(),
            acciones: self.acciones,
            restaurador: self.restaurador,
            mascara: self.mascara,
            pendientes: 0,
            detenido: self.detenido,
            alarma_ms: 0,
            aviso_wait: None,
        }
    }

    /// Pendientes que no están bloqueadas.
    pub fn entregables(&self) -> u64 {
        self.pendientes & !self.mascara
    }
}

/// Qué pasa con una señal cuya disposición es [`abi::SIG_DFL`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Defecto {
    Terminar,
    Ignorar,
    Parar,
    Continuar,
}

pub fn defecto(sig: u64) -> Defecto {
    match sig {
        abi::SIGCHLD | abi::SIGWINCH => Defecto::Ignorar,
        abi::SIGCONT => Defecto::Continuar,
        abi::SIGSTOP | abi::SIGTSTP => Defecto::Parar,
        _ => Defecto::Terminar,
    }
}

/// Puede que algún proceso **en ejecución** tenga una señal entregable o esté
/// parado. Lo mira la salida de cada syscall antes de tomar `PROCS`: si está a
/// `false` no hace falta. Lo pone quien genera la señal y lo recalcula el
/// planificador; si alguien lo lee a destiempo, el temporizador siguiente lo
/// arregla (`desalojar_si_toca` mira el proceso con el candado cogido).
pub static QUIZA: AtomicBool = AtomicBool::new(false);

pub fn marcar() {
    QUIZA.store(true, Ordering::Relaxed);
}

/// Lo que el planificador tiene que hacer con un proceso tras mirar sus
/// pendientes.
pub enum Entrega {
    Nada,
    Inyectada,
    /// Disposición por defecto «terminar» (o pila inservible): código de salida.
    Terminar(u8),
    /// Disposición por defecto «parar»: la señal que lo para.
    Parar(u8),
}

/// Saca la primera señal entregable y la resuelve. Con manejador, deja el
/// marco en la pila del usuario y apunta `ctx` al manejador.
pub fn preparar(p: &mut Process) -> Entrega {
    loop {
        let listas = p.senales.entregables();
        if listas == 0 {
            return Entrega::Nada;
        }
        let sig = listas.trailing_zeros() as u64;
        p.senales.pendientes &= !abi::sig_bit(sig);
        match p.senales.acciones[sig as usize] {
            abi::SIG_IGN => continue,
            abi::SIG_DFL => match defecto(sig) {
                Defecto::Ignorar | Defecto::Continuar => continue,
                Defecto::Terminar => return Entrega::Terminar(abi::exit_by_signal(sig as u8)),
                Defecto::Parar => return Entrega::Parar(sig as u8),
            },
            manejador => return if p.space.as_ref().is_some_and(|s|s.is_linux_abi()) {inyectar_linux(p,sig,manejador)} else {inyectar(p,sig,manejador)},
        }
    }
}

fn ctx_a_regs(ctx: &Context) -> [u64; 18] {
    // `Context` es `repr(C)` con 18 `u64` y nada más (comprobado abajo).
    unsafe { core::mem::transmute::<Context, [u64; 18]>(ctx.clone()) }
}

fn regs_a_ctx(regs: [u64; 18]) -> Context {
    unsafe { core::mem::transmute::<[u64; 18], Context>(regs) }
}

const _: () = assert!(core::mem::size_of::<Context>() == 18 * 8);

fn como_bytes(marco: &abi::SigFrame) -> &[u8] {
    unsafe {
        core::slice::from_raw_parts(
            (marco as *const abi::SigFrame).cast::<u8>(),
            core::mem::size_of::<abi::SigFrame>(),
        )
    }
}

fn inyectar(p: &mut Process, sig: u64, manejador: u64) -> Entrega {
    let Some(space) = p.space.as_ref() else {
        return Entrega::Nada;
    };
    let marco = abi::SigFrame {
        restaurador: p.senales.restaurador,
        sig,
        mascara: p.senales.mascara,
        _reservado: 0,
        regs: ctx_a_regs(&p.ctx),
        fpu: p.fpu.0,
    };
    let tam = core::mem::size_of::<abi::SigFrame>() as u64;
    // Por debajo de la zona roja de 128 bytes de la ABI SysV, alineado a 16 y
    // luego 8 menos: el manejador entra como tras un `call` (`rsp % 16 == 8`),
    // con la dirección de vuelta —el restaurador— en `[rsp]`.
    let dir = p
        .ctx
        .rsp
        .checked_sub(128 + tam)
        .map(|d| (d & !0xF).wrapping_sub(8))
        .filter(|&d| d >= 4096);
    let Some(dir) = dir else {
        crate::println!("task: [{}] {} sin pila para el manejador de la señal {sig}", p.pid, p.name);
        return Entrega::Terminar(255);
    };
    if !preparar_pila(space, dir, tam)
        || super::uaccess::copy_to_space(space, dir, como_bytes(&marco)).is_err()
    {
        crate::println!(
            "task: [{}] {} sin pila para el manejador de la señal {sig} (rsp={:#x})",
            p.pid,
            p.name,
            p.ctx.rsp
        );
        return Entrega::Terminar(255);
    }
    p.ctx.rip = manejador;
    p.ctx.rdi = sig;
    p.ctx.rsp = dir;
    // Fuera DF, TF y AC: el manejador empieza como una función normal.
    p.ctx.rflags = (p.ctx.rflags & !(0x400 | 0x100 | 0x4_0000)) | 0x202;
    // Mientras corre su manejador, la misma señal espera.
    p.senales.mascara |= abi::sig_bit(sig);
    Entrega::Inyectada
}

/// Materializa las páginas del marco igual que lo haría una falta de página:
/// crecimiento de la pila principal o una región anónima escribible (la pila
/// de un hilo). No toma `PROCS` (el planificador ya lo tiene): sólo el candado
/// del mmap del espacio y el del asignador de marcos, en el mismo orden que
/// `handle_mmap_fault`.
fn preparar_pila(space: &AddrSpace, dir: u64, len: u64) -> bool {
    let fin = match dir.checked_add(len) {
        Some(f) if f <= USER_MAX => f,
        _ => return false,
    };
    let mut pagina = dir & !0xfff;
    while pagina < fin {
        if !space.is_mapped(pagina) {
            let pila_principal = pagina < STACK_TOP && pagina >= STACK_TOP - STACK_MAX;
            let anonima = space.find_mmap_region(pagina).is_some_and(|r| {
                r.inode == 0 && r.shm_id == 0 && r.writable && !r.sin_acceso
            });
            if !(pila_principal || anonima) || space.ensure_mapped(pagina).is_none() {
                return false;
            }
        }
        pagina += 4096;
    }
    space.range_ok(dir, len, true)
}

/// Lee y valida el marco de `sigreturn`. `None` = marco manipulado o ilegible.
pub fn leer_marco(space: &AddrSpace, user_rsp: u64) -> Option<(Context, crate::arch::fpu::FpuArea, u64)> {
    let dir = user_rsp.checked_sub(8)?;
    let mut marco = abi::SigFrame {
        restaurador: 0,
        sig: 0,
        mascara: 0,
        _reservado: 0,
        regs: [0; 18],
        fpu: [0; 1024],
    };
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            (&mut marco as *mut abi::SigFrame).cast::<u8>(),
            core::mem::size_of::<abi::SigFrame>(),
        )
    };
    super::uaccess::copy_from_space(space, dir, bytes).ok()?;
    let mut ctx = regs_a_ctx(marco.regs);
    if ctx.rip >= USER_MAX || ctx.rsp >= USER_MAX || ctx.rsp == 0 {
        return None;
    }
    if !crate::arch::fpu::imagen_valida(&marco.fpu) {
        return None;
    }
    // Sólo las banderas aritméticas (CF PF AF ZF SF OF) son del usuario; IF
    // siempre a 1 y el bit 1 reservado a 1. IOPL, NT, TF, DF, AC: fuera.
    ctx.rflags = (ctx.rflags & 0x8D5) | 0x202;
    let mut fpu = crate::arch::fpu::FpuArea::empty();
    fpu.0 = marco.fpu;
    Some((ctx, fpu, marco.mascara & !abi::SENALES_INCAPTURABLES))
}

/// ¿Está este proceso bloqueado en algo que una señal deba interrumpir?
/// Si lo está, lo despierta con `EINTR`.
pub fn interrumpir_bloqueo(p: &mut Process) {
    // Linux relative sleep returns the remaining time on interruption.
    // Revalidate the user buffer (a sibling may have unmapped it) without
    // faulting or taking PROCS recursively during signal delivery.
    if let State::LinuxSleeping { deadline_ns, remaining } = p.state {
        let ns = deadline_ns.saturating_sub(crate::time::monotonic_ns());
        let mut result = -abi::EINTR;
        if remaining != 0 {
            let mut wire = [0u8; 16];
            wire[..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
            wire[8..].copy_from_slice(&((ns % 1_000_000_000) as i64).to_le_bytes());
            if !p.space.as_ref().is_some_and(|sp| sp.write_user(remaining, &wire).is_some()) {
                result = -abi::EFAULT;
            }
        }
        p.ctx.rax = result as u64;
        p.state = State::Runnable;
        return;
    }
    let interrumpible = match p.state {
        State::Sleeping(_)
        | State::WaitingTty { .. }
        | State::WaitingPipe { .. }
        | State::WaitingFutex { .. }
        | State::WaitingEventos { .. }
        | State::WaitingUdp { .. }
        | State::WaitingFlock { .. }
        | State::WaitingChild { .. } => true,
        State::WaitingSocket {
            connect, result_fd, slot, ..
        } => {
            if connect {
                // Signal delivery can run under PROCS and even under NET
                // (SSH). Detach only the pending connect's own descriptor.
                super::syscall::defer_close_tcp_fd(p, result_fd, slot);
            }
            true
        }
        _ => false,
    };
    if interrumpible {
        p.ctx.rax = (-abi::EINTR) as u64;
        p.state = State::Runnable;
    }
}

 // Linux x86-64 kernel sigaction wire: handler, flags, restorer, 64-bit mask.
#[derive(Clone,Copy)]
pub struct LinuxAction {
    pub flags:u64,
    pub restorer:u64,
    pub mask:u64,
}
impl LinuxAction {
    pub const DEFAULT:Self=Self{flags:0,restorer:0,mask:0};
}
#[derive(Clone)]
pub struct LinuxFrame {
    address:u64,
    fpu:crate::arch::fpu::FpuArea,
}
pub const SA_RESTORER:u64=0x04000000;
pub const SA_NODEFER:u64=0x40000000;
pub const SA_RESETHAND:u64=0x80000000;
const LINUX_FRAME_LEN:usize=440;
const GREGS:usize=48;
const MASK:usize=304;
fn put64(buf:&mut [u8],off:usize,value:u64){buf[off..off+8].copy_from_slice(&value.to_le_bytes());}
fn get64(buf:&[u8],off:usize)->u64{u64::from_le_bytes(buf[off..off+8].try_into().unwrap())}

fn inyectar_linux(p:&mut Process,sig:u64,handler:u64)->Entrega{
    let Some(space)=p.space.as_ref() else{return Entrega::Nada};
    let action=p.senales.linux_actions[sig as usize];
    if p.senales.linux_frames.len()>=8 || action.restorer==0{return Entrega::Terminar(255)}
    let Some(dir)=p.ctx.rsp.checked_sub(128+LINUX_FRAME_LEN as u64)
        .map(|v|(v&!15).wrapping_sub(8)).filter(|&v|v>=4096) else{return Entrega::Terminar(255)};
    let mut frame=[0u8;LINUX_FRAME_LEN];
    put64(&mut frame,0,action.restorer);
    // ucontext_t: stack disabled, then the x86-64 gregset in kernel order.
    put64(&mut frame,32,2);
    let c=&p.ctx;
    let regs=[c.r8,c.r9,c.r10,c.r11,c.r12,c.r13,c.r14,c.r15,c.rdi,c.rsi,c.rbp,c.rbx,c.rdx,c.rax,c.rcx,c.rsp,c.rip,c.rflags];
    for (i,v) in regs.iter().enumerate(){put64(&mut frame,GREGS+i*8,*v);}
    put64(&mut frame,GREGS+18*8,0x002b_0000_0000_0033);
    put64(&mut frame,GREGS+21*8,p.senales.mascara>>1);
    put64(&mut frame,MASK,p.senales.mascara>>1);
    // FPU state remains in a trusted per-thread stack until full Linux
    // XSAVE signal-frame support exists. Plain one-argument handlers only.
    if !preparar_pila(space,dir,LINUX_FRAME_LEN as u64)
        || super::uaccess::copy_to_space(space,dir,&frame).is_err(){return Entrega::Terminar(255)}
    p.senales.linux_frames.push(LinuxFrame{address:dir,fpu:p.fpu.clone()});
    p.ctx.rip=handler;p.ctx.rsp=dir;p.ctx.rdi=sig;
    p.ctx.rflags=(p.ctx.rflags&!(0x400|0x100|0x4_0000))|0x202;
    p.senales.mascara|=(action.mask<<1)&abi::SENALES_SOPORTADAS&!abi::SENALES_INCAPTURABLES;
    if action.flags&SA_NODEFER==0{p.senales.mascara|=abi::sig_bit(sig);}
    if action.flags&SA_RESETHAND!=0{
        p.senales.acciones[sig as usize]=abi::SIG_DFL;
        p.senales.linux_actions[sig as usize]=LinuxAction::DEFAULT;
    }
    Entrega::Inyectada
}

pub(crate) fn linux_return(p:&mut Process,rsp:u64)->Option<Context>{
    let saved=p.senales.linux_frames.last()?;
    let dir=rsp.checked_sub(8)?;
    if saved.address!=dir{return None}
    let space=p.space.as_ref()?;
    let mut frame=[0u8;LINUX_FRAME_LEN];
    super::uaccess::copy_from_space(space,dir,&mut frame).ok()?;
    let g=|i:usize|get64(&frame,GREGS+i*8);
    let rip=g(16);let rsp=g(15);
    if rip<4096 || rip>=USER_MAX || rsp<4096 || rsp>=USER_MAX{return None}
    let ctx=Context{r8:g(0),r9:g(1),r10:g(2),r11:g(3),r12:g(4),r13:g(5),r14:g(6),r15:g(7),
        rdi:g(8),rsi:g(9),rbp:g(10),rbx:g(11),rdx:g(12),rax:g(13),rcx:g(14),rsp,rip,
        rflags:(g(17)&0x8d5)|0x202};
    p.senales.mascara=(get64(&frame,MASK)<<1)&abi::SENALES_SOPORTADAS&!abi::SENALES_INCAPTURABLES;
    p.fpu=p.senales.linux_frames.pop()?.fpu;
    Some(ctx)
}
