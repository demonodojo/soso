//! Procesos de usuario: tabla, contextos y scheduler round-robin
//! preemptivo (solo se desaloja código de usuario; el kernel corre
//! siempre hasta completar).
//!
//! Diseño de pilas: el kernel no guarda estado entre entradas desde
//! usuario — todo vive en los `Process`. Cada entrada (syscall o
//! interrupción desde ring 3) empieza con la pila KSTACK vacía desde
//! arriba, y el scheduler la resetea al tomar el control, así que los
//! marcos abandonados no importan.

pub mod addrspace;
pub mod argv;
pub mod capas;
pub mod cerrojo;
pub mod elf;
pub mod espera;
pub mod fcache;
pub mod futex;
pub mod mmap;
pub mod path;
pub mod pipe;
pub mod pty;
pub mod senal;
pub mod shm;
pub mod syscall;
pub mod uaccess;

use crate::arch::gdt;
use addrspace::{AddrSpace, STACK_MAX, STACK_SIZE, STACK_TOP};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::arch::naked_asm;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use x86_64::structures::paging::{FrameAllocator, FrameDeallocator};

/// Ticks del sistema (`pit::HZ` = 1 kHz) por rodaja de tiempo: 20 ms.
const TIMESLICE_TICKS: u32 = 20;
/// Native ABI shares syscall 3 with old Linux close callers. Keep
/// descriptor numbers below the native executable address range.
pub const FD_NUMBER_BOUND:usize=addrspace::USER_BASE as usize;

// ---- estado ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Runnable,
    /// Elegido y en ejecución en algún core (a diferencia de `Runnable`, no
    /// se puede volver a elegir): con un solo core esto era implícito
    /// (nadie más miraba `PROCS` mientras corría), pero con SMP dos cores
    /// podrían adquirir el lock de `PROCS` en momentos distintos y ver el
    /// mismo proceso como `Runnable` mientras ya se ejecuta en otro core.
    Running,
    /// Hasta uptime_ms >= t.
    Sleeping(u64),
    /// Linux nanosleep: monotonic absolute deadline and optional relative remainder.
    LinuxSleeping { deadline_ns: u64, remaining: u64 },
    /// `wait`/`waitpid`. `filtro`: pid (>0), -1 = cualquiera, -pgid (< -1).
    /// `nuevo` = contestar con `waitpid_pack` (si no, el `wait_pack` viejo).
    WaitingChild { filtro: i64, flags: u64, nuevo: bool, linux_status: Option<u64> },
    /// read() de la tty sin datos: (puntero, longitud) del buffer usuario.
    /// `deadline_ms` es 0 para un `read` normal; con `read_timeout` es el
    /// instante (uptime) en que se contesta EAGAIN si no llegó nada.
    WaitingTty { buf: u64, len: u64, deadline_ms: u64 },
    /// read()/write() de un pipe sin datos o sin espacio.
    WaitingPipe {
        pipe_id: pipe::PipeId,
        buf: u64,
        len: u64,
        write: bool,
        /// Instante límite en ms de `uptime`; `0` = sin plazo (T61).
        ///
        /// Sin esto, leer una tubería sólo se podía hacer bloqueando, y por eso
        /// no había forma de drenar stdout y stderr a la vez sin arriesgar un
        /// interbloqueo.
        deadline_ms: u64,
    },
    /// `futex_wait` sobre (pml4, uaddr).
    WaitingFutex {
        pml4: u64,
        uaddr: u64,
        /// Instante límite en ms de `uptime`; `0` = sin plazo (T73).
        ///
        /// Igual que en `WaitingPipe`. Sin esto, `futex_wait` sólo sabía
        /// esperar para siempre, y la `Condvar::wait_timeout` de la libstd de
        /// soso habría dormido sin vuelta — el defecto de T55 un nivel más
        /// abajo y afectando a todo lo que sincronice.
        deadline_ms: u64,
    },
    /// read/write/accept/connect TCP bloqueante.
    WaitingSocket {
        slot: usize,
        buf: u64,
        len: u64,
        write: bool,
        accept: bool,
        connect: bool,
        result_fd: u64,
        /// 0 = sin límite; si no, uptime_ms al que expira con -EAGAIN.
        deadline_ms: u64,
    },
    /// `SYS_UDP_RECV_FROM` esperando un datagrama. `io` es el `UdpRecv` del
    /// usuario, donde se escribe el remitente.
    WaitingUdp {
        slot: usize,
        buf: u64,
        len: u64,
        io: u64,
        /// 0 = sin límite; si no, uptime_ms al que vence con -EAGAIN.
        deadline_ms: u64,
    },
    /// `SYS_ESPERAR`: las fuentes van en `Process::espera`; `lista` es el
    /// puntero de usuario donde se marcan las listas al despertar.
    /// `deadline_ms` = 0 sin plazo.
    WaitingEventos { lista: u64, deadline_ms: u64 },
    /// `flock` sin `LOCK_NB` esperando a que otro dueño suelte `ino`; `dueno`
    /// es el id de la tabla de descriptores (ver [`cerrojo`]).
    WaitingFlock { ino: u64, dueno: u64, exclusivo: bool },
    /// No longer schedulable, but legacy file publication must finish
    /// before wait can observe a zombie. A single scheduler claims it.
    Finishing { code: u8, claimed: bool },
    Zombie(u8),
}

/// Consola (tty) a la que está atada la E/S estándar de un proceso.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Console {
    /// Puerto serie: la consola física / de emergencia.
    Serial,
    /// Canal de una sesión SSH (sunset). El índice es la ranura del socket.
    Ssh(u8),
    /// Pseudo-terminal (`SYS_PTY_OPEN`).
    Pty(u8),
}

impl Console {
    /// ¿Hay bytes disponibles para leer en esta consola?
    pub fn has_input(self) -> bool {
        match self {
            Console::Serial => crate::drivers::serial::has_input(),
            Console::Ssh(slot) => crate::net::ssh::rx_has_data(slot as usize),
            Console::Pty(slot) => pty::rx_has_data(slot),
        }
    }

    /// Lee un byte sin bloquear.
    pub fn read_byte(self) -> Option<u8> {
        match self {
            Console::Serial => crate::drivers::serial::read_byte(),
            Console::Ssh(slot) => crate::net::ssh::rx_pop(slot as usize),
            Console::Pty(slot) => pty::rx_pop(slot),
        }
    }

    /// Escribe bytes crudos a la consola.
    pub fn write_bytes(self, data: &[u8]) {
        match self {
            Console::Serial => crate::drivers::serial::write_bytes(data),
            Console::Ssh(slot) => crate::net::ssh::tx_push(slot as usize, data),
            Console::Pty(slot) => pty::tx_push(slot, data),
        }
    }

    fn fg_pgid(self) -> u64 {
        match self {
            Console::Serial => FG_SERIAL.load(Ordering::Relaxed),
            Console::Ssh(slot) => {
                FG_SSH
                    .get(slot as usize)
                    .map(|a| a.load(Ordering::Relaxed))
                    .unwrap_or(0)
            }
            Console::Pty(slot) => pty::fg_pgid(slot),
        }
    }

    fn set_fg_pgid(self, pgid: u64) {
        match self {
            Console::Serial => FG_SERIAL.store(pgid, Ordering::Relaxed),
            Console::Ssh(slot) => {
                if let Some(a) = FG_SSH.get(slot as usize) {
                    a.store(pgid, Ordering::Relaxed);
                }
            }
            Console::Pty(slot) => pty::set_fg_pgid(slot, pgid),
        }
    }
}

static FG_SERIAL: AtomicU64 = AtomicU64::new(1);
static FG_SSH: [AtomicU64; crate::net::ssh::SSH_SESSIONS] =
    [const { AtomicU64::new(0) }; crate::net::ssh::SSH_SESSIONS];
/// Señales de teclado de la consola local (Ctrl-C, Ctrl-Z, Ctrl-\) anotadas
/// desde la IRQ: bit `sig_bit(sig)`. Las entrega el scheduler.
static SENALES_TTY: AtomicU64 = AtomicU64::new(0);
/// Ctrl+Alt+Retroceso: el handler de teclado no mata procesos; lo hace el scheduler.
static FB_CAD: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// Ctrl-C con el teclado en exclusiva de la pantalla: va sólo al dueño.
static FB_SIGINT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Contexto de usuario para reanudar con iretq. El orden de los 15
/// registros coincide con los push del timer_isr (memoria ascendente).
#[repr(C)]
#[derive(Clone, Default)]
pub struct Context {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub rip: u64,
    pub rsp: u64,
    pub rflags: u64,
}

const _: () = {
    assert!(core::mem::offset_of!(Context, rdi) == 64);
    assert!(core::mem::offset_of!(Context, rax) == 112);
    assert!(core::mem::offset_of!(Context, rip) == 120);
    assert!(core::mem::offset_of!(Context, rsp) == 128);
    assert!(core::mem::offset_of!(Context, rflags) == 136);
};

/// Descriptores de fichero.
pub enum Fd {
    Tty,
    V12Read { lease: alloc::sync::Arc<v12_io::ReadLease>, pos: alloc::sync::Arc<spin::Mutex<usize>>, cloexec: bool },
    /// Linux-only virtual files. Duplicated descriptors share their cursor.
    Virtual { kind:u8, acc:u8, data:alloc::sync::Arc<[u8]>, pos:alloc::sync::Arc<spin::Mutex<usize>> },
    /// Fichero pequeño. El contenido vive en [`fcache`], no aquí: así dos
    /// descriptores del mismo inodo se ven entre sí (N-001).
    File { inode: u64, pos: usize },
    /// Fichero grande: lectura parcial bajo demanda.
    LazyFile { inode: u64, size: usize, pos: usize },
    WriteBuf {
        /// Inodo del fichero, que es la clave en [`fcache`].
        inode: u64,
        dir: u64,
        name: String,
        // All dup/fork references to this open description share its cursor.
        pos: alloc::sync::Arc<spin::Mutex<usize>>,
        /// La ruta la administra una release (ver `txnlock`). Se decide al
        /// abrir, cuando todavía se tiene la ruta entera, y se comprueba otra
        /// vez al publicar: un fichero abierto **antes** de que empezara la
        /// actualización no puede colarse por la ventana.
        protegida: bool,
    },
    /// Escritura streaming a sosofs (p. ej. `/var/models/`); vacía por bloques.
    StreamWrite {
        dir: u64,
        name: String,
        inode: Option<u64>,
        pos: usize,
        buf: Vec<u8>,
        protegida: bool,
    },
    Dir { entries: Vec<soso_abi::Dirent>, pos: usize },
    PipeRead(pipe::PipeId),
    PipeWrite(pipe::PipeId),
    Tcp { slot: usize },
    /// Socket UDP (`SYS_UDP_BIND`).
    Udp { slot: usize },
    /// Canal de registro del kernel (fd 3 por defecto).
    Log,
    /// Maestro de pseudo-terminal (`SYS_PTY_OPEN`).
    PtyMaster(u8),
}

/// Tabla de descriptores de un proceso, **compartida** por todos sus hilos.
///
/// Antes cada hilo nacía con una copia —sin sus sockets— y lo que abría uno no
/// lo veía ningún otro: el servidor típico de `std::net` (aceptar en un hilo y
/// atender en otro) recibía un descriptor que en su tabla no existía. Ahora es
/// la misma tabla, como en POSIX, y se cierra cuando la suelta el último
/// (ver [`syscall::soltar_fds`]).
///
/// No lleva candado propio: todos los `Process` viven en [`PROCS`] y sólo se
/// llega a su tabla con ese candado cogido, así que el acceso ya es exclusivo y
/// no aparece ningún orden de bloqueo nuevo. Regla: no tener a la vez una
/// referencia a la tabla de dos hilos del mismo proceso.
pub struct TablaFds(alloc::sync::Arc<TablaFdsDentro>);

pub struct TablaFdsDentro(
    core::cell::UnsafeCell<sparse_fds::SparseSlots<Option<Fd>>>,
    core::cell::Cell<(usize,usize)>,
    // Legacy mutable Option access may leave an empty slot. Track only
    // potentially vacant slots; clean tables need no linear pruning.
    core::cell::Cell<FdVacancies>,
    // Maximum backing slots for the current PROCS-locked admission.
    // usize::MAX means no configured container memory limit.
    core::cell::Cell<usize>,
);

#[derive(Clone,Copy)]
enum FdVacancies { Clean, One(usize), Many }

// SAFETY: sólo se accede con `PROCS` cogido (ver `TablaFds`).
unsafe impl Send for TablaFdsDentro {}
unsafe impl Sync for TablaFdsDentro {}

impl TablaFds {
    /// Default soft quota is a share of mapped kernel heap; the hard
    /// quota is bounded by the address/ABI range and the actual heap.
    /// Both are shared by threads and inherited by fork.
    fn default_limits()->(usize,usize){
        let cost=sparse_fds::SparseSlots::<Option<Fd>>::slot_size().max(1);
        let hard=(usize::try_from(crate::mm::heap::heap_mapeado_bytes()).unwrap_or(usize::MAX)/cost)
            .min(FD_NUMBER_BOUND).max(4);
        ((hard/64).max(4),hard)
    }
    pub fn nueva(fds:Vec<Option<Fd>>)->Self{
        assert!(fds.is_empty());
        Self(alloc::sync::Arc::new(TablaFdsDentro(
            core::cell::UnsafeCell::new(sparse_fds::SparseSlots::new()),
            core::cell::Cell::new(Self::default_limits()),
            core::cell::Cell::new(FdVacancies::Clean),
            core::cell::Cell::new(usize::MAX))))
    }
    fn slots(&self)->&sparse_fds::SparseSlots<Option<Fd>>{
        // SAFETY: PROCS serializes all access to a shared table.
        unsafe{&*self.0.0.get()}
    }
    fn slots_mut(&mut self)->&mut sparse_fds::SparseSlots<Option<Fd>>{
        unsafe{&mut *self.0.0.get()}
    }
    pub fn get(&self,fd:usize)->Option<&Option<Fd>>{self.slots().get(fd)}
    pub fn get_mut(&mut self,fd:usize)->Option<&mut Option<Fd>>{
        if self.slots().get(fd).is_none(){return None;}
        self.0.2.set(match self.0.2.get(){
            FdVacancies::Clean=>FdVacancies::One(fd),
            FdVacancies::One(old) if old==fd=>FdVacancies::One(fd),
            _=>FdVacancies::Many,
        });
        self.slots_mut().get_mut(fd)
    }
    pub fn iter(&self)->impl Iterator<Item=&Option<Fd>>{self.slots().values()}
    pub fn iter_mut(&mut self)->impl Iterator<Item=&mut Option<Fd>>{
        self.0.2.set(FdVacancies::Many);
        self.slots_mut().values_mut()
    }
    /// Detach one slot without creating a tombstone. CLOEXEC is removed
    /// along with its value; the caller retains close/lock responsibilities.
    pub(super) fn take(&mut self,fd:usize)->Option<Fd>{
        let value=self.slots_mut().remove(fd).flatten();
        if matches!(self.0.2.get(),FdVacancies::One(n) if n==fd){
            self.0.2.set(FdVacancies::Clean);
        }
        value
    }
    fn indexed(&self)->impl Iterator<Item=(usize,&Option<Fd>)>{
        self.slots().iter().map(|(fd,value,_)|(fd,value))
    }
    pub fn len(&self)->usize{
        match self.0.2.get(){
            FdVacancies::Clean=>self.slots().len(),
            FdVacancies::One(fd)=>self.slots().len()-usize::from(self.get(fd).is_some_and(|s|s.is_none())),
            FdVacancies::Many=>self.iter().filter(|v|v.is_some()).count(),
        }
    }
    /// Charge the allocated backing Vec, not just live descriptor count.
    /// A shared table is charged once; retained capacity stays charged.
    fn storage_pages(&self)->u64{
        u64::try_from(self.slots().allocated_bytes().div_ceil(4096)).unwrap_or(u64::MAX)
    }
    fn set_memory_room(&self,pages:u64){
        if pages==u64::MAX{self.0.3.set(usize::MAX);return;}
        let total=self.storage_pages().saturating_add(pages);
        let bytes=usize::try_from(total.saturating_mul(4096)).unwrap_or(usize::MAX);
        let max=bytes/sparse_fds::SparseSlots::<Option<Fd>>::slot_size().max(1);
        self.0.3.set(max.max(self.slots().capacity()));
    }
    fn reserve_memory(&mut self,count:usize)->Result<(),i64>{
        let maximum=self.0.3.get();
        self.slots_mut().reserve_bounded(count,maximum)
    }
    pub(super) fn limits(&self)->(usize,usize){self.0.1.get()}
    pub(super) fn limit(&self)->usize{self.limits().0}
    pub(super) fn set_limits(&self,soft:usize,hard:usize)->Result<(),i64>{
        if soft>hard{return Err(-soso_abi::EINVAL);}
        if hard>self.limits().1{return Err(-soso_abi::EPERM);}
        self.0.1.set((soft,hard));Ok(())
    }
    pub(super) fn available(&self)->usize{
        let limit=self.limit();
        let occupied=match self.0.2.get(){
            FdVacancies::Clean=>self.slots().count_below(limit),
            FdVacancies::One(fd)=>self.slots().count_below(limit)-
                usize::from(fd<limit && self.get(fd).is_some_and(|s|s.is_none())),
            FdVacancies::Many=>self.indexed().filter(|(fd,v)|*fd<limit && v.is_some()).count(),
        };
        limit.saturating_sub(occupied)
    }
    fn prune(&mut self){
        match self.0.2.replace(FdVacancies::Clean){
            FdVacancies::Clean=>{},
            FdVacancies::One(fd)=>{
                if self.get(fd).is_some_and(|v|v.is_none()){self.slots_mut().remove(fd);}
            },
            FdVacancies::Many=>self.slots_mut().retain(|v|v.is_some()),
        }
    }
    pub(super) fn first_free(&mut self,min:usize)->Result<usize,i64>{
        let limit=self.limit();
        self.prune();
        self.slots().first_free(min,limit)
    }
    // Restoration of a previously transferred descriptor may exceed
    // a subsequently lowered limit; still enforce the ABI range.
    fn reserve_storage(&mut self,fd:usize)->Result<(),i64>{
        if fd>=FD_NUMBER_BOUND{return Err(-soso_abi::EMFILE);}
        self.prune();
        if self.get(fd).is_none(){self.reserve_memory(1)?;}
        Ok(())
    }
    pub(super) fn reserve_slot(&mut self,fd:usize)->Result<(),i64>{
        if fd>=self.limit(){return Err(-soso_abi::EMFILE);}
        self.reserve_storage(fd)
    }
    pub(super) fn reserve_free(&mut self,count:usize)->Result<(),i64>{
        if count>self.available(){return Err(-soso_abi::EMFILE);}
        self.prune();
        self.reserve_memory(count)
    }
    /// Only call after reserving under PROCS or replacing an existing
    /// entry. No allocation can take place here; reset slot CLOEXEC.
    fn replace_reserved(&mut self,fd:usize,value:Option<Fd>)->Option<Fd>{
        if value.is_none(){return self.take(fd);}
        match self.slots_mut().install_reserved(fd,FD_NUMBER_BOUND,value,false){
            Ok(previous)=>previous.flatten(),
            Err(_)=>panic!("descriptor installed without reservation"),
        }
    }
    fn fork_empty(&self,available_pages:u64)->Result<Self,i64>{
        let mut child=Self::nueva(Vec::new());
        child.0.1.set(self.limits());
        child.set_memory_room(available_pages);
        child.reserve_memory(self.len()).map_err(|_|-soso_abi::ENOMEM)?;
        if child.storage_pages()>available_pages{return Err(-soso_abi::ENOMEM);}
        Ok(child)
    }
    pub(super) fn legacy_cloexec(&self,index:usize)->bool{
        self.slots().flags(index).unwrap_or(false)
    }
    pub(super) fn set_legacy_cloexec(&mut self,index:usize,value:bool){
        if self.get(index).is_some_and(|s|s.is_none()){
            self.take(index);
            debug_assert!(!value);
        }else if self.slots_mut().set_cloexec(index,value).is_err(){
            debug_assert!(!value);
        }
    }

    /// La misma tabla para un hilo nuevo del proceso.
    pub fn compartir(&self) -> TablaFds {
        TablaFds(self.0.clone())
    }

    /// Identidad del proceso para lo que es suyo y no de un hilo (los
    /// cerrojos de `flock`): la comparten todos sus hilos y sólo ellos.
    pub fn id(&self) -> u64 {
        alloc::sync::Arc::as_ptr(&self.0) as u64
    }

    /// ¿Nadie más (ningún otro hilo) usa esta tabla?
    pub fn es_la_ultima(&self) -> bool {
        alloc::sync::Arc::strong_count(&self.0) == 1
    }
}

pub mod credentials;
pub(crate) mod elevacion;
pub(crate) mod pila;
pub(crate) mod v12_io;
mod sparse_fds;
// Compile the experimental dispatch contract only with the isolated RAM fixture.
#[cfg(feature = "v12-test-encrypted-ram")]
#[allow(dead_code)]
pub(crate) mod encrypted_io;
pub use credentials::{Capability, Credentials};

pub struct Process {
    pub credentials: Credentials,
    pub pid: u64,
    pub parent: u64,
    pub name: String,
    pub state: State,
    pub ctx: Context,
    /// None solo en zombies (el espacio se libera al morir / al caer el
    /// último Arc si está compartido entre hilos).
    pub space: Option<AddrSpace>,
    pub fds: TablaFds,
    /// Consola a la que van fd 0/1/2 (Fd::Tty).
    pub console: Console,
    /// Directorio de trabajo (ruta absoluta normalizada).
    ///
    /// Es la ruta **virtual**: dentro de un contenedor, relativa a `raiz`.
    pub cwd: String,
    /// Stable v12 directory inode. The string above is only a path hint.
    pub cwd_v12: Option<u64>,
    /// Immutable v12 root capability; no untrusted raw inode admission.
    pub v12_scope: v12_io::Scope,
    /// Raíz del proceso (socker, `docs/PLAN-CONTENEDORES.md`): ruta real,
    /// normalizada y sin `/` final. Vacía = la raíz del sistema (no reserva).
    /// Toda ruta de usuario pasa por `path::abs_path_raiz`, que la antepone.
    /// Se hereda en `spawn` y en los hilos; sólo `spawn_io` con raíz la cambia.
    pub raiz: String,
    /// Capas de solo lectura bajo `raiz` (socker C2), de abajo arriba: rutas
    /// reales normalizadas, sin `/` final. Vacía = sin capas (como en C0/C1,
    /// la raíz es el único árbol). Las comparte quien las hereda; la capa de
    /// escritura sigue siendo `raiz`. Ver `capas.rs`.
    pub capas: Vec<String>,
    /// Montajes persistentes de socker: (ruta virtual, raíz de volumen real).
    pub montajes: Vec<path::Montaje>,
    /// Contenedor al que pertenece el proceso (socker C1): 0 = sistema.
    /// Lo asigna el primer proceso lanzado con raíz nueva (`spawn_io` con
    /// `raiz`): es el pid real de ese proceso, y de ahí se hereda en spawn
    /// e hilos como la raíz. Los hijos dentro del contenedor comparten id;
    /// el sistema (0) no tiene vista propia: ve los pid reales.
    pub contenedor: u64,
    /// PID visto dentro del contenedor (0 fuera de él): el primer proceso
    /// es 1 y los demás van por orden de nacimiento dentro del contenedor.
    /// `getpid`, `pslist`, `kill`, `waitpid` y `tcp_peer_pid` traducen
    /// entre vista y pid real según el contenedor del llamante.
    pub pid_vista: u64,
    /// Tope de memoria del contenedor en páginas de 4 KiB (0 = sin tope):
    /// `mem_mib` del manifiesto. Se aplica contra el contador de páginas
    /// del espacio (`AddrSpace::paginas`); al superarlo, los mapeos nuevos
    /// devuelven `ENOMEM` y no matan a nadie.
    pub mem_tope_paginas: u64,
    /// Cuota de CPU del contenedor como porcentaje (0 = sin cuota):
    /// `cpu_pct`. El planificador deja de elegir a sus procesos cuando
    /// agotan el presupuesto de la ventana (ver `presupuesto_cpu`).
    pub cpu_pct: u64,
    /// Cuota de disco del contenedor en bytes (0 = sin cuota): `disco_mib`
    /// del manifiesto (C4). Se aplica contra lo que ocupa la capa de
    /// escritura en disco; al superarla, las escrituras dentro del
    /// contenedor reciben `ENOSPC` (ver `capas::ocupado` y `syscall.rs`).
    pub disco_tope_bytes: u64,
    /// Dirección IPv4 propia del contenedor (C5, 0.0.0.0 = sin IP propia):
    /// la red es compartida, pero los `listen`/`bind` de dentro van forzados
    /// a esta dirección y `netinfo` la devuelve como suya. Heredable como
    /// los topes: con raíz nueva manda la pedida si viene y si no, la del
    /// padre (un socker dentro de un contenedor hereda la de fuera).
    pub ip_contenedor: [u8; 4],
    /// Nombre del contenedor (C6, vacío = sin nombre conocido): el que
    /// `socker` pasa en el bloque de raíz como línea `nombre=`. Con IP
    /// propia se registra junto a ella en la pila y el resolver del
    /// kernel lo responde (`resolve_hostname`) antes que al DNS externo.
    /// Heredable como la IP: con raíz nueva manda el pedido y si no, el
    /// del padre; sin IP propia no se registra nada.
    pub nombre_contenedor: String,
    /// Mantiene la red registrada hasta que termine el último descendiente
    /// de esta semilla. Se suelta al morir, incluso si queda un zombi.
    vida_red: Option<alloc::sync::Arc<()>>,
    /// Red propia (C7): el contenedor vive en su propia subred virtual
    /// (`10.x.y.z/30`, puerta `.1` en el kernel) en vez de compartir la de
    /// la interfaz. No hay alias en la NIC: la LAN no la ve, y `ip_contenedor`
    /// es la dirección asignada al nacer la semilla. Heredable como la IP.
    pub red_propia: bool,
    /// Puertos publicados (C7): `(puerto del host, puerto de dentro)`.
    /// Sólo con `red_propia`: el host escucha en su IP y entrega al
    /// contenedor. Heredable como la IP (un hijo dentro escucha lo mismo).
    pub publicados: Vec<(u16, u16)>,
    /// Puertos UDP publicados (puerto visible, puerto del contenedor).
    pub publicados_udp: Vec<(u16, u16)>,
    /// Presupuesto de CPU que le queda al contenedor en la ventana
    /// corriente, en ms (ver `VENTANA_CPU_MS`). 0 = agotado.
    /// Lo recarga el planificador al cambiar de ventana, para todos los
    /// contenedores con cuota a la vez.
    pub presupuesto_cpu: u32,
    /// Estado FPU/SSE (xsave) capturado al desalojar por timer; se
    /// restaura en cada reanudación.
    pub fpu: crate::arch::fpu::FpuArea,
    /// `kill_pid` mientras el proceso está `Running` en otro core: no se
    /// marca Zombie todavía (evitar UAF del AddrSpace); el timer del
    /// owner_cpu lo convierte en Zombie al desalojar.
    pub kill_pending: bool,
    /// Código de salida cuando `kill_pending` se materializa.
    pub kill_code: u8,
    /// Si es true, al morir el proceso pasa a huérfano (`parent = 0`).
    /// Solo el teardown SSH lo pide; las señales no.
    pub kill_orphan: bool,
    /// Ctrl-C llegó con la shell en primer plano y en marcha (no bloqueada).
    /// La siguiente syscall devuelve `EINTR` en vez de matarla.
    pub sigint_pendiente: bool,
    /// Manejadores, máscara, pendientes, parada y alarma (`senal.rs`).
    pub senales: senal::Estado,
    /// Grupo de procesos y sesión (job control mínimo).
    pub pgid: u64,
    pub sid: u64,
    /// Base TLS (`FS_BASE`) del hilo/proceso.
    pub tls_base: u64,
    /// Variables de entorno (`KEY=VAL` separadas por `\n`) del spawn.
    pub env: String,
    /// Hilo ligero (comparte AddrSpace con el padre).
    pub is_thread: bool,
    /// Dirección de usuario (futex) para `join`; 0 si no aplica.
    pub join_uaddr: u64,
    /// Fuentes de `SYS_ESPERAR` mientras está en `WaitingEventos`.
    pub espera: Vec<(u32, espera::Fuente)>,
}

pub static PROCS: crate::arch::percpu::TrackedMutex<Vec<Process>> =
    crate::arch::percpu::TrackedMutex::new(Vec::new(), crate::arch::percpu::LOCK_PROCS);
static NEXT_PID: AtomicU64 = AtomicU64::new(1);

/// Allocate an incarnation without ever wrapping or reissuing zero.
/// Reserving MAX also keeps synthetic diagnostic identities separate.
pub(super) fn allocate_identity(counter: &AtomicU64) -> Option<u64> {
    counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
        |n| if n == 0 { None } else { n.checked_add(1) }).ok()
}

fn allocate_pid() -> Result<u64, i64> {
    allocate_identity(&NEXT_PID).ok_or(-soso_abi::EAGAIN)
}
/// Ventana de la cuota de CPU (socker C1), en ms: se recarga el presupuesto
/// de cada contenedor con `cpu_pct` cada vez que el reloj la cruza. 1000 ms
/// mide el «avanza un 30 % menos» del criterio de aceptación sin que la
/// granularidad se note en una interacción.
const VENTANA_CPU_MS: u64 = 1000;
/// Presupuesto de CPU de un contenedor en su ventana, en ms (el temporizador
/// late a 1 kHz: cada tick de [`desalojar_si_toca`] cobra 1 ms). `cpu_pct`
/// por ciento de la ventana.
fn presupuesto_cpu_total(cpu_pct: u64) -> u32 {
    (VENTANA_CPU_MS * cpu_pct.min(100) / 100) as u32
}
/// Última ventana ya recargada (ms de uptime / `VENTANA_CPU_MS`). Protegido
/// por `PROCS`: sólo lo toca el planificador con el candado cogido.
static VENTANA_CPU_ACTUAL: AtomicU64 = AtomicU64::new(0);
/// Protegido por `PROCS` (solo se toca con el lock tomado): el reparto
/// round-robin es global, compartido entre todos los cores.
static RR_NEXT: AtomicUsize = AtomicUsize::new(0);
/// Cuenta atrás del timeslice, una por CPU: cada core desaloja al proceso
/// que él mismo está ejecutando, no el de otro.
static REMAINING: [AtomicU32; crate::arch::smp::MAX_CPUS] =
    [const { AtomicU32::new(0) }; crate::arch::smp::MAX_CPUS];

fn remaining() -> &'static AtomicU32 {
    &REMAINING[crate::arch::percpu::cpu_index()]
}

/// PID que ejecuta la CPU actual (0 = ninguno). Vía GS: cada core tiene su
/// propio valor, no hay un único "proceso actual" del sistema.
/// Ctrl-C u otra señal pidió abortar al proceso **en ejecución en este core**
/// (p. ej. DNS síncrono dentro de una syscall).
pub fn interrupt_requested() -> bool {
    with_current(|p| p.kill_pending)
}

pub fn current_pid() -> u64 {
    crate::arch::percpu::current_pid()
}

pub fn current_space_id() -> Option<u64> {
    with_current(|p| p.space.as_ref().map(|s| s.id()))
}

/// ¿Queda algún proceso con este espacio de direcciones?
pub fn space_alive(id: u64) -> bool {
    PROCS.lock().iter().any(|p| p.space.as_ref().is_some_and(|s| s.id() == id))
}

/// ¿Algún proceso tiene abierto o mapeado un nodo de `/models` que cumpla
/// `es`? Toma `PROCS`: no llamar con el volumen de modelos cogido, que una
/// falta de página los pide en el orden contrario.
#[cfg(feature = "v12-installed-root")]
pub(crate) fn model_in_use(es: impl Fn(u64) -> bool) -> bool {
    PROCS.lock().iter().any(|p| {
        p.fds.iter().flatten().any(|fd| matches!(fd, Fd::V12Read { lease, .. }
            if lease.model_id().is_some_and(&es)))
            || p.space.as_ref().is_some_and(|s| s.with_mmap_mut(|book| book.regions.iter()
                .any(|r| r.v12_snapshot && r.inode >= crate::fs::MODEL_INODE_BASE && es(r.inode))))
    })
}

/// Copia barata (`Arc`) del espacio del proceso actual.
///
/// Existe para poder copiar a memoria de usuario **sin** retener `PROCS`: las
/// syscalls de pipe/socket ya no meten `PROCS` en medio de `PIPES` ni de la
/// red, y el scheduler no puede volver a pedirlo cuando ya lo tiene.
pub fn current_space() -> Option<AddrSpace> {
    with_current(|p| p.space.clone())
}

pub fn space_id_for_pid(pid: u64) -> Option<u64> {
    PROCS
        .lock()
        .iter()
        .find(|p| p.pid == pid)
        .and_then(|p| p.space.as_ref().map(|s| s.id()))
}

/// ¿Existe un proceso vivo (no zombie) con este pid?
pub fn exists(pid: u64) -> bool {
    PROCS.lock().iter().any(|p| p.pid == pid && !matches!(p.state, State::Zombie(_)))
}

/// IRQ teclado: Ctrl-C / Ctrl-Z / Ctrl-\ en la consola local (entrega
/// diferida en el scheduler). Sólo toca un atómico: corre dentro de la IRQ.
pub fn note_serial_signal(sig: u64) {
    SENALES_TTY.fetch_or(soso_abi::sig_bit(sig), Ordering::Relaxed);
}

/// Señal de teclado de un byte de control (ISIG): Ctrl-C, Ctrl-Z y Ctrl-\.
pub fn senal_de_tecla(b: u8) -> Option<u64> {
    match b {
        0x03 => Some(soso_abi::SIGINT),
        0x1A => Some(soso_abi::SIGTSTP),
        0x1C => Some(soso_abi::SIGQUIT),
        _ => None,
    }
}

/// IRQ teclado: Ctrl-C con la pantalla en modo gráfico exclusivo. La señal va
/// **sólo al dueño de la pantalla**, no al grupo en primer plano de la consola:
/// el escritorio la ignora para que Ctrl-C llegue a su terminal como tecla, y
/// mandarla al grupo mataba también al compositor y a las aplicaciones que
/// lanzó. Un programa a pantalla completa que no la ignore sigue saliendo con
/// Ctrl-C. Sólo toca un atómico: corre dentro de la IRQ.
pub fn note_framebuffer_sigint() {
    FB_SIGINT.store(true, core::sync::atomic::Ordering::Relaxed);
}

pub fn note_framebuffer_cad() {
    crate::drivers::diag_entrada::suma(&crate::drivers::diag_entrada::CAD);
    FB_CAD.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Marca un proceso para morir. No libera su espacio aquí. Si está
/// `Running` en un core, solo pone `kill_pending` para que ese core lo
/// convierta en Zombie al desalojar (marcar Zombie mientras sigue en ring 3
/// permitiría liberar el AddrSpace desde otro core → UAF).
#[allow(dead_code)]
pub fn kill_pid(pid: u64) {
    let mut procs = PROCS.lock();
    deliver_death(&mut procs, pid, 255, true);
}

/// Mata todos los procesos vivos atados a esta consola (p. ej. al cerrar SSH).
/// La llama el cierre de una sesión SSH **con el candado de la red cogido**:
/// los descriptores de los muertos se cierran después (`tcp_close` lo volvería
/// a pedir), en `syscall::drenar_fds_aplazados`.
pub fn kill_console(console: Console) {
    let mut procs = PROCS.lock();
    let pids: alloc::vec::Vec<u64> = procs
        .iter()
        .filter(|p| p.console == console && !matches!(p.state, State::Zombie(_)))
        .map(|p| p.pid)
        .collect();
    for pid in pids {
        if let Some(p) = procs.iter_mut().find(|p| p.pid == pid && !matches!(p.state, State::Running | State::Finishing { .. })) {
            syscall::soltar_fds_aplazando(p);
        }
        deliver_death(&mut procs, pid, 255, true);
    }
}

/// Tras `spawn_console` por SSH: nueva sesión y primer plano en esa consola.
pub fn session_leader(pid: u64, console: Console) {
    let mut procs = PROCS.lock();
    if let Some(p) = procs.iter_mut().find(|p| p.pid == pid) {
        p.sid = pid;
        p.pgid = pid;
    }
    console.set_fg_pgid(pid);
}

fn valid_signal(sig: u64) -> Option<u8> {
    if sig == soso_abi::SIGPROBE {
        Some(0)
    } else if soso_abi::senal_valida(sig) {
        Some(sig as u8)
    } else {
        None
    }
}

/// Entrega una señal a un proceso concreto. Devuelve true si tuvo efecto
/// (incluido ignorada).
///
/// Por disposición: KILL mata siempre; CONT reanuda siempre (y además se
/// entrega si tiene manejador); ignorada se descarta; con manejador queda
/// pendiente y, si no está bloqueada, interrumpe una espera con `EINTR`; por
/// defecto termina, para o se ignora según [`senal::defecto`].
fn signal_one(procs: &mut Vec<Process>, pid: u64, sig: u8) -> bool {
    use soso_abi as abi;

    let Some(idx) = procs.iter().position(|p| p.pid == pid) else {
        return false;
    };
    if matches!(procs[idx].state, State::Zombie(_) | State::Finishing { .. }) {
        return false;
    }
    if sig == 0 {
        return true;
    }
    let s = sig as u64;
    let bit = abi::sig_bit(s);
    if s == abi::SIGKILL {
        deliver_death(procs, pid, abi::exit_by_signal(sig), false);
        return true;
    }
    if s == abi::SIGCONT {
        continuar(procs, idx);
    }
    let accion = procs[idx].senales.acciones[s as usize];
    if accion == abi::SIG_IGN {
        return true;
    }
    if accion != abi::SIG_DFL {
        procs[idx].senales.pendientes |= bit;
        if procs[idx].senales.mascara & bit == 0 {
            senal::interrumpir_bloqueo(&mut procs[idx]);
            senal::marcar();
        }
        return true;
    }
    let def = senal::defecto(s);
    // PID 1 no muere ni se para por una señal que no ha pedido.
    if pid == 1 || matches!(def, senal::Defecto::Ignorar | senal::Defecto::Continuar) {
        return true;
    }
    // Linux default dispositions must respect the signal mask. The
    // scheduler already resolves pending default actions on unblock.
    if procs[idx].space.as_ref().is_some_and(|sp|sp.is_linux_abi())
        && procs[idx].senales.mascara & bit != 0
        && abi::SENALES_INCAPTURABLES & bit == 0
    {
        procs[idx].senales.pendientes |= bit;
        return true;
    }
    // Una shell sin manejadores (sosh anterior a los manejadores, tras una OTA
    // de sólo kernel) sigue sobreviviendo al teclado: Ctrl-C la interrumpe con
    // `EINTR` en vez de matarla, y Ctrl-Z y Ctrl-\ no le hacen nada.
    if es_shell_en_primer_plano(&procs[idx]) {
        match s {
            abi::SIGINT => {
                let bloqueado = matches!(
                    procs[idx].state,
                    State::WaitingTty { .. }
                        | State::WaitingSocket { .. }
                        | State::WaitingUdp { .. }
                        | State::WaitingPipe { .. }
                        | State::Sleeping(_)
                        | State::LinuxSleeping { .. }
                );
                if bloqueado {
                    procs[idx].sigint_pendiente = false;
                    procs[idx].ctx.rax = (-abi::EINTR) as u64;
                    procs[idx].state = State::Runnable;
                } else {
                    // `ask`: la shell copia la respuesta en `Running`; la
                    // siguiente syscall devuelve `EINTR` y sosh suelta el socket.
                    procs[idx].sigint_pendiente = true;
                }
                return true;
            }
            abi::SIGTSTP | abi::SIGQUIT => return true,
            _ => {}
        }
    }
    // Bloqueada: espera a que la desbloqueen y entonces se aplica el defecto.
    if s != abi::SIGSTOP && procs[idx].senales.mascara & bit != 0 {
        procs[idx].senales.pendientes |= bit;
        return true;
    }
    match def {
        senal::Defecto::Terminar => deliver_death(procs, pid, abi::exit_by_signal(sig), false),
        senal::Defecto::Parar => parar(procs, idx, sig),
        _ => {}
    }
    true
}

fn mismo_espacio(p: &Process, id: Option<u64>) -> bool {
    id.is_some() && p.space.as_ref().map(|s| s.id()) == id
}

/// SIGSTOP/SIGTSTP: para todos los hilos del proceso y avisa al padre.
fn parar(procs: &mut Vec<Process>, idx: usize, sig: u8) {
    let esp = procs[idx].space.as_ref().map(|s| s.id());
    let mut ya_parado = true;
    for p in procs.iter_mut() {
        if mismo_espacio(p, esp) && !matches!(p.state, State::Zombie(_) | State::Finishing { .. }) {
            ya_parado &= p.senales.detenido;
            p.senales.detenido = true;
        }
    }
    if ya_parado {
        return;
    }
    senal::marcar();
    let lider = procs
        .iter()
        .position(|p| mismo_espacio(p, esp) && !p.is_thread)
        .unwrap_or(idx);
    avisar_padre(procs, lider, soso_abi::WAIT_STOP, sig);
}

/// SIGCONT: reanuda todos los hilos del proceso y avisa al padre.
fn continuar(procs: &mut Vec<Process>, idx: usize) {
    let esp = procs[idx].space.as_ref().map(|s| s.id());
    let mut estaba = false;
    for p in procs.iter_mut() {
        if mismo_espacio(p, esp) && !matches!(p.state, State::Finishing { .. }) {
            estaba |= p.senales.detenido;
            p.senales.detenido = false;
        }
    }
    if !estaba {
        return;
    }
    crate::arch::apic::kick_idle_cpus();
    let lider = procs
        .iter()
        .position(|p| mismo_espacio(p, esp) && !p.is_thread)
        .unwrap_or(idx);
    avisar_padre(procs, lider, soso_abi::WAIT_CONT, soso_abi::SIGCONT as u8);
}

/// Parada o continuación de un hijo: al padre que espera con el flag que toca,
/// o se guarda para el siguiente `waitpid`. Y SIGCHLD en ambos casos.
fn avisar_padre(procs: &mut Vec<Process>, idx: usize, tipo: u8, code: u8) {
    let parent = procs[idx].parent;
    procs[idx].senales.aviso_wait = if despertar_padre(procs, idx, tipo, code) {
        None
    } else {
        Some((tipo, code))
    };
    sigchld_al_padre(procs, parent);
}

pub(crate) fn sigchld_al_padre(procs: &mut Vec<Process>, parent: u64) {
    if parent != 0 {
        signal_one(procs, parent, soso_abi::SIGCHLD as u8);
    }
}

/// ¿Cubre el filtro de `waitpid` a este hijo?
pub(crate) fn hijo_encaja(filtro: i64, pid: u64, pgid: u64) -> bool {
    match filtro {
        -1 => true,
        f if f > 0 => pid == f as u64,
        f => pgid == f.unsigned_abs(),
    }
}

/// ¿Pidió el que espera este tipo de evento?
pub(crate) fn evento_pedido(tipo: u8, flags: u64) -> bool {
    match tipo {
        soso_abi::WAIT_STOP => flags & soso_abi::WUNTRACED != 0,
        soso_abi::WAIT_CONT => flags & soso_abi::WCONTINUED != 0,
        _ => true,
    }
}

/// Despierta al padre del hijo `idx` si está en `wait`/`waitpid` y le vale
/// este evento. `true` = despertado (el evento queda consumido).
/// Códigos de salida de procesos sin padre que alguien del kernel quiere
/// conocer (el `exec` de SSH, para mandar `exit-status`). Sin esto se pierden:
/// un huérfano se borra al morir y nadie puede hacerle `wait`.
///
/// Candado: se toma con `PROCS` cogido (desde [`despertar_padre`]) o con las
/// interrupciones cerradas; dentro no se pide ningún otro.
static SALIDAS_VIGILADAS: spin::Mutex<alloc::collections::BTreeMap<u64, Option<u8>>> =
    spin::Mutex::new(alloc::collections::BTreeMap::new());

/// Empieza a guardar el código de salida de `pid` ([`tomar_salida`]).
pub fn vigilar_salida(pid: u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SALIDAS_VIGILADAS.lock().insert(pid, None);
    });
}

/// El código con que salió `pid`, si se vigilaba y ya murió. Lo consume.
pub fn tomar_salida(pid: u64) -> Option<u8> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut m = SALIDAS_VIGILADAS.lock();
        let code = (*m.get(&pid)?)?;
        m.remove(&pid);
        Some(code)
    })
}

/// Deja de vigilar `pid` (la sesión se cerró antes de que muriera).
pub fn olvidar_salida(pid: u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SALIDAS_VIGILADAS.lock().remove(&pid);
    });
}

// Observe the probe's exit in the kernel; log outside PROCS.
static V12_WM_PID: AtomicU64 = AtomicU64::new(0);
static V12_WM_EXIT: AtomicU64 = AtomicU64::new(0);
static V12_WM_PTY_CHILDREN: AtomicU64 = AtomicU64::new(0);
static V12_WM_CLIENT_CHILDREN: AtomicU64 = AtomicU64::new(0);
// Disposable acceptance probe: retain kernel identities, never PID names
// or a userspace assertion that resources have been released.
#[cfg(feature="v12-test-desktop-apps")]
static V12_WM_CLEANUP_PENDING: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
#[cfg(feature="v12-test-desktop-apps")]
static V12_WM_AS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature="v12-test-desktop-apps")]
static V12_WM_CHILD_PIDS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
#[cfg(feature="v12-test-desktop-apps")]
static V12_WM_CHILD_SPACES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

#[cfg(feature="v12-test-desktop-apps")]
fn v12_desktop_resources_released(procs: &[Process]) -> bool {
    let wm = V12_WM_PID.load(Ordering::Acquire);
    let wm_as = V12_WM_AS.load(Ordering::Acquire);
    let pids = V12_WM_CHILD_PIDS.each_ref().map(|p| p.load(Ordering::Acquire));
    let spaces = V12_WM_CHILD_SPACES.each_ref().map(|p| p.load(Ordering::Acquire));
    if wm == 0 || wm_as == 0 || pids.contains(&0) || spaces.contains(&0) {
        return false;
    }
    // Require reaping, not just kill_pending or Zombie. Session IDs
    // catch children of the two PTY shells, including orphaned tasks.
    if procs.iter().any(|p| p.pid == wm || p.sid == wm
        || pids.contains(&p.pid) || pids.contains(&p.sid)
        || matches!(p.console, Console::Pty(_))) {
        return false;
    }
    if crate::arch::percpu::pid_en_ejecucion(wm)
        || pids.iter().any(|&pid| crate::arch::percpu::pid_en_ejecucion(pid)) {
        return false;
    }
    pty::probe_all_masters_released()
        && !shm::probe_has_creator(wm_as)
        && !spaces.iter().any(|&id| shm::probe_has_creator(id))
        && crate::drivers::fb::framebuffer_owner() == 0
        && !crate::drivers::fb::graphics_mode()
}
/// The compositor the desktop launched: with it, the frames are its own.
static V12_COMP_PID: AtomicU64 = AtomicU64::new(0);
static V12_WM_PRESENTED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

// Called only after a successful framebuffer presentation syscall.
pub(super) fn note_v12_desktop_present() {
    if (cfg!(feature="v12-test-desktop") || cfg!(feature="v12-a1-desktop")) && current_pid() != 0
        && [V12_WM_PID.load(Ordering::Acquire), V12_COMP_PID.load(Ordering::Acquire)].contains(&current_pid())
        && crate::drivers::fb::framebuffer_owner() == V12_WM_PID.load(Ordering::Acquire) {
        if !V12_WM_PRESENTED.swap(true,Ordering::AcqRel) && cfg!(feature="v12-a1-desktop") {
            crate::println!("V12_A1_DESKTOP_FRAME_PRESENTED");
        }
    }
}

fn despertar_padre(procs: &mut [Process], idx: usize, tipo: u8, code: u8) -> bool {
    let (parent, hpid, hpgid) = (procs[idx].parent, procs[idx].pid, procs[idx].pgid);
    if cfg!(feature="v12-test-desktop") && tipo == soso_abi::WAIT_EXIT
        && hpid == V12_WM_PID.load(Ordering::Acquire) {
        V12_WM_EXIT.store(u64::from(code)+1,Ordering::Release);
        #[cfg(feature="v12-test-desktop-apps")]
        if code == 0 {
            V12_WM_CLEANUP_PENDING.store(true, Ordering::Release);
        }
    }
    if tipo == soso_abi::WAIT_EXIT
        && let Some(v) = SALIDAS_VIGILADAS.lock().get_mut(&hpid)
    {
        *v = Some(code);
    }
    if parent == 0 {
        return false;
    }
    let Some(pi) = procs.iter().position(|p| p.pid == parent) else {
        return false;
    };
    let State::WaitingChild { filtro, flags, nuevo, linux_status } = procs[pi].state else {
        return false;
    };
    if !hijo_encaja(filtro, hpid, hpgid) || !evento_pedido(tipo, flags) {
        return false;
    }
    // Dentro de un contenedor el padre ve la vista del hijo, no su pid real.
    let vistos = vista_de_pid(procs, procs[pi].contenedor, hpid);
    procs[pi].state = State::Runnable;
    procs[pi].ctx.rax = if let Some(status)=linux_status {
        if status!=0 && !procs[pi].space.as_ref().is_some_and(|sp|sp.write_user(status,&((code as u32)<<8).to_le_bytes()).is_some()){
            procs[pi].ctx.rax=(-soso_abi::EFAULT) as u64;
            return false;
        }
        vistos
    } else if nuevo {
        soso_abi::waitpid_pack(vistos, tipo, code)
    } else {
        wait_pack(vistos, code)
    };
    true
}

/// La shell: líder de su sesión y grupo en primer plano de su consola.
fn es_shell_en_primer_plano(p: &Process) -> bool {
    p.sid == p.pid && p.pgid != 0 && p.pgid == p.console.fg_pgid()
}

/// La consume la entrada de syscall. `true` = hay que devolver `EINTR`.
pub fn tomar_sigint_pendiente() -> bool {
    let me = current_pid();
    let mut procs = PROCS.lock();
    let Some(p) = procs.iter_mut().find(|p| p.pid == me) else {
        return false;
    };
    let pendiente = p.sigint_pendiente;
    p.sigint_pendiente = false;
    pendiente
}

fn signal_pgid_scoped(procs: &mut Vec<Process>, pgid: u64, sig: u8, cont: u64) -> u32 {
    let pids: Vec<u64> = procs
        .iter()
        .filter(|p| p.pgid == pgid && (cont == 0 || p.contenedor == cont) && !matches!(p.state, State::Zombie(_)))
        .map(|p| p.pid)
        .collect();
    let mut n = 0u32;
    for pid in pids {
        if signal_one(procs, pid, sig) {
            n += 1;
        }
    }
    n
}

fn signal_pgid(procs: &mut Vec<Process>, pgid: u64, sig: u8) -> u32 {
    signal_pgid_scoped(procs, pgid, sig, 0)
}

pub fn signal_console(console: Console, sig: u8) {
    let pgid = console.fg_pgid();
    if pgid == 0 {
        return;
    }
    let mut procs = PROCS.lock();
    signal_pgid(&mut procs, pgid, sig);
}

// Al cancelar un grupo (incluidas las sondas de shell), el padre
// puede morir antes que sus hijos. El planificador recoge a los huérfanos.
fn dejar_huerfanos(procs: &mut [Process], pid: u64) {
    for p in procs.iter_mut().filter(|p| p.parent == pid) {
        p.parent = 0;
    }
}

/// Called under PROCS after a task has become a zombie or been removed.
/// Descendants and threads keep the overlay alive independently of its
/// original seed. The registry retains image guards for outstanding FDs.
fn retire_v12_overlay_if_last(procs:&[Process],namespace:u64) {
    if namespace==0 || !v12_io::root_test() {return;}
    if procs.iter().any(|p|p.contenedor==namespace && p.space.is_some()
        && !matches!(p.state,State::Zombie(_))) {return;}
    // Do not infer an entry from image layers: a container without an image
    // but with a volume has one too, and its root stayed reserved forever.
    // Ordinary single-root namespaces have no registry entry. A failed
    // retirement is fail-closed; old guards remain installed.
    let _=v12_io::retire_overlay_namespace(namespace);
}

fn deliver_death(procs: &mut Vec<Process>, pid: u64, code: u8, orphan: bool) {
    let Some(idx) = procs.iter().position(|p| p.pid == pid) else {
        return;
    };
    if matches!(procs[idx].state, State::Zombie(_)) {
        return;
    }
    if orphan {
        procs[idx].parent = 0;
    }
    if matches!(procs[idx].state, State::Finishing { .. }) {
        // The original exit status and the claimed file close are immutable.
        // SSH teardown may still orphan the pending task.
        return;
    }
    if procs[idx].state == State::Running {
        procs[idx].kill_pending = true;
        procs[idx].kill_code = code;
        procs[idx].kill_orphan = orphan;
        // Si está en una syscall, que muera al salir de ella y no un tick
        // después con el resultado ya en la mano (SIGPIPE: el `EPIPE`).
        senal::marcar();
        return;
    }
    if queue_file_death(&mut procs[idx], code) {
        return;
    }
    finish_death_locked(procs, idx, code);
}

/// Publish a pending death without allocating a queue entry or performing I/O.
/// Call with PROCS held, only after the task is no longer executing in user mode.
fn queue_file_death(p: &mut Process, code: u8) -> bool {
    if !syscall::has_death_files(p) { return false; }
    p.kill_pending = true;
    // A stopped process must also be eligible for scheduler teardown.
    p.senales.detenido = false;
    p.state = State::Finishing { code, claimed: false };
    true
}

/// Scheduler context only, never under NET or in a hardware IRQ.
/// Claim exactly one task; detach individual descriptors under PROCS and
/// perform the close without it. Finalization shares the same PROCS guard
/// as the last check, so a parent cannot reap an incomplete publication.
fn drain_one_file_death() {
    let (pid, code) = {
        let mut procs = PROCS.lock();
        let Some(p) = procs.iter_mut().find(|p|
            matches!(p.state, State::Finishing { claimed: false, .. })) else { return; };
        let State::Finishing { code, .. } = p.state else { unreachable!() };
        p.state = State::Finishing { code, claimed: true };
        (p.pid, code)
    };
    loop {
        let fd = {
            let mut procs = PROCS.lock();
            let idx = procs.iter().position(|p| p.pid == pid)
                .expect("claimed file death disappeared");
            debug_assert_eq!(procs[idx].state, State::Finishing { code, claimed: true });
            match syscall::take_death_file(&mut procs[idx]) {
                Some(fd) => fd,
                None => {
                    finish_death_locked(&mut procs, idx, code);
                    return;
                }
            }
        };
        syscall::close_death_file(pid, fd);
    }
}

fn finish_death_locked(procs: &mut Vec<Process>, idx: usize, code: u8) {
    let pid = procs[idx].pid;
    // Un proceso muerto no puede seguir teniendo descriptores abiertos: un
    // zombi con el extremo de escritura de una tubería impedía el EOF a quien
    // la leía (cargo esperando a un rustc que ya había salido) hasta que
    // alguien lo recogiera con `wait`.
    let overlay_namespace=if procs[idx].v12_scope.is_some() {
        procs[idx].contenedor
    }else{0};
    syscall::soltar_fds(&mut procs[idx].fds, pid);
    crate::drivers::fb::release_owner_if(pid);
    if procs[idx].is_thread {
        // The task is no longer executing. Kernel-owned TLS may now
        // enter deferred retirement, independently of the user's FS base.
        if let Some(space)=procs[idx].space.as_ref(){space.release_thread_tls(pid);}
        procs.remove(idx);
        retire_v12_overlay_if_last(procs,overlay_namespace);
        return;
    }
    dejar_huerfanos(procs, pid);
    let parent = procs[idx].parent;
    if despertar_padre(procs, idx, soso_abi::WAIT_EXIT, code) {
        procs.remove(idx);
    } else {
        procs[idx].vida_red = None;
        procs[idx].state = State::Zombie(code);
        procs[idx].kill_pending = false;
        procs[idx].kill_orphan = false;
    }
    retire_v12_overlay_if_last(procs,overlay_namespace);
    sigchld_al_padre(procs, parent);
}

/// Vigilante del dueño del modo gráfico (ver `fb::set_keepalive_for`).
///
/// El escritorio declara cada cuánto va a dar señales de vida. Si deja de
/// darlas —bloqueado escribiendo a un cliente que no lee, o girando en ring
/// 3— se mata **sólo su grupo de procesos** y vuelve la consola de texto: el
/// resto del sistema, y la shell que lo lanzó, siguen vivos.
fn poll_fb_watchdog(procs: &mut Vec<Process>) {
    let owner = crate::drivers::fb::framebuffer_owner();
    if owner == 0 {
        return;
    }
    let plazo = crate::drivers::fb::keepalive_ms();
    if plazo == 0 || crate::drivers::fb::vigilante_en_pausa() {
        return;
    }
    let ahora = crate::arch::pit::uptime_ms();
    if ahora.saturating_sub(crate::drivers::fb::keepalive_at()) <= plazo {
        return;
    }
    crate::drivers::fb::clear_keepalive();
    crate::drivers::fb::note_vigilante_salto();
    let pgid = procs
        .iter()
        .find(|p| p.pid == owner)
        .map(|p| p.pgid)
        .unwrap_or(owner);
    signal_pgid(procs, pgid, soso_abi::SIGKILL as u8);
}

/// Red de seguridad: si el dueño de la pantalla ya no vive (o es un zombi),
/// vuelve la consola. Cada muerte la suelta por su cuenta; esto cubre un camino
/// que se olvide de hacerlo. Sin ella, Ctrl+Alt+Retroceso y el vigilante
/// buscaban a un dueño que ya no estaba —o mataban al grupo de su zombi, que
/// podía ser el de la shell— y la consola no volvía nunca.
fn soltar_pantalla_sin_dueno(procs: &[Process]) {
    let owner = crate::drivers::fb::framebuffer_owner();
    if owner == 0 {
        return;
    }
    let vivo = procs
        .iter()
        .any(|p| p.pid == owner && !matches!(p.state, State::Zombie(_)));
    if !vivo {
        crate::drivers::fb::release_owner_if(owner);
    }
}

fn poll_pending_tty_signals(procs: &mut Vec<Process>) {
    let mut senales = SENALES_TTY.swap(0, Ordering::Relaxed);
    while senales != 0 {
        let sig = senales.trailing_zeros() as u8;
        senales &= senales - 1;
        let pgid = Console::Serial.fg_pgid();
        if pgid != 0 {
            signal_pgid(procs, pgid, sig);
        }
    }
    soltar_pantalla_sin_dueno(procs);
    if FB_SIGINT.swap(false, core::sync::atomic::Ordering::Relaxed) {
        let owner = crate::drivers::fb::framebuffer_owner();
        if owner != 0 {
            signal_one(procs, owner, soso_abi::SIGINT as u8);
        }
    }
    if FB_CAD.swap(false, core::sync::atomic::Ordering::Relaxed) {
        let owner = crate::drivers::fb::framebuffer_owner();
        if owner != 0 {
            let pgid = procs
                .iter()
                .find(|p| p.pid == owner)
                .map(|p| p.pgid)
                .unwrap_or(owner);
            signal_pgid(procs, pgid, soso_abi::SIGKILL as u8);
        }
    }
    poll_fb_watchdog(procs);
}

/// Una señal del propio kernel a un proceso (SIGPIPE, …), sin pasar por las
/// comprobaciones de `kill`.
pub fn senal_a(pid: u64, sig: u64) {
    let mut procs = PROCS.lock();
    signal_one(&mut procs, pid, sig as u8);
}

/// Authorize a live target using kernel identities, never a caller-supplied
/// UID or namespace. Unprivileged host tasks retain self/thread/child control;
/// arbitrary host process control requires ProcessAdmin. ContainerAdmin
/// covers what `socker` has to stop: processes inside containers and, for the
/// same user, another holder such as the Compose supervisor. Only on a
/// v12 root, where that capability is granted to `socker` alone: on v11 every
/// host process starts with it, and dropping ProcessAdmin must still count.
/// Containers retain
/// their existing namespace-local process-group semantics.
fn may_signal(caller: &Process, target: &Process) -> bool {
    if caller.credentials.allows(caller.contenedor, Capability::ProcessAdmin) {
        return true;
    }
    if v12_io::root_test() && caller.credentials.allows(caller.contenedor, Capability::ContainerAdmin)
        && (target.contenedor != 0
            || (caller.credentials.uid() == target.credentials.uid()
                && target.credentials.allows(0, Capability::ContainerAdmin))) {
        return true;
    }
    if caller.contenedor != target.contenedor { return false; }
    if caller.contenedor != 0 { return caller.credentials.uid() == target.credentials.uid(); }
    caller.pid == target.pid
        || (target.parent == caller.pid && caller.credentials.uid() == target.credentials.uid())
        || caller.space.as_ref().zip(target.space.as_ref()).is_some_and(|(a,b)| a.id() == b.id())
}

pub fn kill_target(pid: i64, sig: u64) -> Result<u32, i64> {
    let Some(sig) = valid_signal(sig) else { return Err(-soso_abi::EINVAL); };
    let me = current_pid();
    let mut procs = PROCS.lock();
    let caller = procs.iter().find(|p| p.pid == me).ok_or(-soso_abi::ESRCH)?;
    let cont = caller.contenedor;
    let (single, group) = if pid > 0 {
        (Some(pid_real_de_vista(&procs, cont, pid as u64).ok_or(-soso_abi::ESRCH)?), None)
    } else if pid == 0 {
        (None, Some(caller.pgid))
    } else {
        (None, Some(pid_real_de_vista(&procs, cont, pid.unsigned_abs()).ok_or(-soso_abi::ESRCH)?))
    };
    let mut denied = false;
    let mut targets = Vec::new();
    for target in &*procs {
        if (cont != 0 && target.contenedor != cont) || matches!(target.state, State::Zombie(_) | State::Finishing { .. }) {
            continue;
        }
        if single != Some(target.pid) && group != Some(target.pgid) { continue; }
        if may_signal(caller, target) {
            targets.push(target.pid);
        } else {
            denied = true;
        }
    }
    let mut n = 0u32;
    for target in targets {
        if signal_one(&mut procs, target, sig) { n += 1; }
    }
    if n != 0 { Ok(n) }
    else if denied { Err(-soso_abi::EPERM) }
    else { Err(-soso_abi::ESRCH) }
}

pub fn setpgid(pid: u64, pgid: u64) -> Result<(), i64> {
    if pgid == 0 {
        return Err(-soso_abi::EINVAL);
    }
    let me = current_pid();
    let mut procs = PROCS.lock();
    let mi_cont = procs.iter().find(|p| p.pid == me).map(|p| p.contenedor).unwrap_or(0);
    // Ambos argumentos llegan en la vista del llamante (0 = yo / mi grupo).
    let target = if pid == 0 {
        Some(me)
    } else {
        pid_real_de_vista(&procs, mi_cont, pid)
    };
    let Some(target) = target else {
        return Err(-soso_abi::ESRCH);
    };
    let pgid_real = if pid == 0 && pgid == 0 {
        target
    } else {
        match pid_real_de_vista(&procs, mi_cont, pgid) {
            Some(r) => r,
            None => return Err(-soso_abi::EINVAL),
        }
    };
    let Some(p) = procs.iter_mut().find(|p| p.pid == target) else {
        return Err(-soso_abi::ESRCH);
    };
    if matches!(p.state, State::Zombie(_) | State::Finishing { .. }) {
        return Err(-soso_abi::ESRCH);
    }
    if mi_cont != 0 && p.contenedor != mi_cont {
        return Err(-soso_abi::ESRCH);
    }
    p.pgid = pgid_real;
    Ok(())
}

pub fn setsid() -> Result<u64, i64> {
    let me = current_pid();
    let mut procs = PROCS.lock();
    let Some(p) = procs.iter_mut().find(|p| p.pid == me) else {
        return Err(-soso_abi::ESRCH);
    };
    if p.sid == me {
        return Ok(if p.contenedor != 0 { p.pid_vista } else { me });
    }
    let vista = if p.contenedor != 0 { p.pid_vista } else { me };
    p.sid = me;
    p.pgid = me;
    Ok(vista)
}

/// `tcsetpgrp` con la vista del llamante: el pgid llega en la vista del
/// contenedor (C1) y se guarda **real** en la consola, que es quien
/// reparte las señales de teclado entre grupos.
pub fn tcsetpgrp(pgid_vista: u64) -> Result<(), i64> {
    if pgid_vista == 0 {
        return Err(-soso_abi::EINVAL);
    }
    let me = current_pid();
    let pgid_real = {
        let procs = PROCS.lock();
        let cont = procs.iter().find(|p| p.pid == me).map(|p| p.contenedor).unwrap_or(0);
        if cont == 0 {
            pgid_vista
        } else {
            match pid_real_de_vista(&procs, cont, pgid_vista) {
                Some(real) => real,
                None => return Err(-soso_abi::EPERM),
            }
        }
    };
    let console = with_current(|p| p.console);
    console.set_fg_pgid(pgid_real);
    Ok(())
}

/// Ejecuta `f` con el proceso actual. Panica si no hay proceso actual.
pub fn with_current<R>(f: impl FnOnce(&mut Process) -> R) -> R {
    let pid = current_pid();
    let mut procs = PROCS.lock();
    let i=procs.iter().position(|p|p.pid==pid).expect("sin proceso actual");
    let available=memoria_disponible(&procs,procs[i].contenedor,procs[i].mem_tope_paginas,None);
    procs[i].fds.set_memory_room(available);
    f(&mut procs[i])
}

// ---- vista de PIDs y topes del contenedor (socker C1) ----

/// Siguiente pid de vista libre dentro de `contenedor`: el menor entero
/// positivo que nadie del contenedor tiene, distinto además de `excluir`.
/// Fuera de un contenedor devuelve 0 (no hay vista).
pub(crate) fn siguiente_vista_en(procs: &[Process], contenedor: u64, excluir: u64) -> u64 {
    if contenedor == 0 {
        return 0;
    }
    let mut v = 1u64;
    loop {
        if v != excluir
            && !procs.iter().any(|p| p.contenedor == contenedor && p.pid_vista == v)
        {
            return v;
        }
        v += 1;
    }
}

/// Traduce un pid **de vista** del llamante a pid real. Sin contenedor
/// (`contenedor == 0`) la vista ES el pid real. `None` si la vista no existe
/// en ese contenedor: es el `ESRCH` que ve quien pide un pid del host desde
/// dentro (nunca debe acertar por casualidad con uno de fuera).
pub(crate) fn pid_real_de_vista(procs: &[Process], contenedor: u64, vista: u64) -> Option<u64> {
    if vista == 0 {
        return None;
    }
    if contenedor == 0 {
        return Some(vista);
    }
    procs
        .iter()
        .find(|p| p.contenedor == contenedor && p.pid_vista == vista)
        .map(|p| p.pid)
}

/// Traduce un pid real a la vista que ve un llamante de `contenedor`.
/// Vale también para `pgid`/`ppid` cuando son el pid real de un proceso: 0 si
/// ese proceso no es de este contenedor.
pub(crate) fn vista_de_pid(procs: &[Process], contenedor: u64, pid_real: u64) -> u64 {
    if contenedor == 0 {
        return pid_real;
    }
    procs
        .iter()
        .find(|p| p.pid == pid_real)
        .filter(|p| p.contenedor == contenedor)
        .map(|p| p.pid_vista)
        .unwrap_or(0)
}

/// El pid que debe ver el proceso actual para un proceso real recién creado
/// (lo que devuelven `spawn`/`spawn_io`/`thread_spawn`): dentro de un
/// contenedor es su vista, fuera el pid real.
pub fn pid_para_llamante(pid_real: u64) -> u64 {
    let me = current_pid();
    let procs = PROCS.lock();
    let cont = procs.iter().find(|p| p.pid == me).map(|p| p.contenedor).unwrap_or(0);
    vista_de_pid(&procs, cont, pid_real)
}

/// Contenedor del proceso actual (0 = el sistema, sin contenedor).
///
/// Existe para la red (socker C3): el bucle local es propio de cada
/// contenedor, así que `listen`/`connect`/`bind`/`send` locales van
/// etiquetados con este id. Hay que leerlo **antes** de coger el candado de
/// red: `with_current` toma `PROCS` y dentro de `net::` eso invertiría el
/// orden de candados (abrazo mortal red/procesos).
/// Snapshot descriptor authority from one live kernel task under PROCS.
/// Never accept a PID, namespace, address-space incarnation or UID from
/// userspace. A new exec address space invalidates the old owner token.
/// Drop PROCS before taking any filesystem lock.
pub(crate) fn current_file_authority() -> Result<(sosofs::permissions::DescriptorOwner, Credentials), i64> {
    let pid = current_pid();
    let procs = PROCS.lock();
    let p = procs.iter().find(|p| p.pid == pid).ok_or(-soso_abi::ESRCH)?;
    let epoch = p.space.as_ref().ok_or(-soso_abi::ESRCH)?.id();
    if p.pid == 0 || epoch == 0 { return Err(-soso_abi::ESRCH); }
    Ok((sosofs::permissions::DescriptorOwner {
        process: p.fds.id(), epoch, namespace: p.contenedor,
    }, p.credentials))
}

pub(crate) fn current_v12_authority() -> Result<(sosofs::permissions::DescriptorOwner,Credentials,v12_io::Scope),i64> {
    with_current(|p| {
        let epoch=p.space.as_ref().ok_or(-soso_abi::ESRCH)?.id();
        if p.v12_scope.is_some()!=(p.contenedor!=0) {return Err(-soso_abi::EACCES);}
        Ok((sosofs::permissions::DescriptorOwner{process:p.fds.id(),epoch,namespace:p.contenedor},p.credentials,p.v12_scope))
    })
}

/// Serialize namespace publication and directory topology changes using
/// PROCS -> VOLUME, the same order used by v12 FD operations. Zombies
/// without an address space cannot use a root; live descendants still can.
fn live_v12_roots(procs: &[Process]) -> Result<Vec<sosofs::permissions::NamespaceRoot>, i64> {
    let mut roots = Vec::new();
    for p in procs.iter().filter(|p| p.space.is_some()) {
        if let Some(scope) = p.v12_scope {
            if !roots.contains(&scope) {
                roots.try_reserve(1).map_err(|_| -soso_abi::ENOMEM)?;
                roots.push(scope);
            }
        }
    }
    Ok(roots)
}

pub(crate) fn with_current_v12_roots<R>(f: impl FnOnce(sosofs::permissions::DescriptorOwner,
    Credentials, v12_io::Scope, &[sosofs::permissions::NamespaceRoot]) -> Result<R, i64>) -> Result<R, i64> {
    let pid = current_pid();
    let procs = PROCS.lock();
    let p = procs.iter().find(|p| p.pid == pid).ok_or(-soso_abi::ESRCH)?;
    let epoch = p.space.as_ref().ok_or(-soso_abi::ESRCH)?.id();
    if p.v12_scope.is_some() != (p.contenedor != 0) { return Err(-soso_abi::EACCES); }
    let roots = live_v12_roots(&procs)?;
    f(sosofs::permissions::DescriptorOwner {process:p.fds.id(),epoch,namespace:p.contenedor},
        p.credentials,p.v12_scope,&roots)
}

pub fn current_credentials() -> Credentials {
    with_current(|p| p.credentials)
}

/// Attenuation is local to the address space, including every native or
/// Linux thread. No caller-supplied PID or namespace is accepted.
pub(super) fn drop_current_capabilities(mask: u64) -> Result<u64, i64> {
    use soso_abi as abi;
    if !Credentials::valid_mask(mask) { return Err(-abi::EINVAL); }
    let pid = current_pid();
    let mut procs = PROCS.lock();
    let id = procs.iter().find(|p| p.pid == pid)
        .and_then(|p| p.space.as_ref()).map(|s| s.id()).ok_or(-abi::ESRCH)?;
    for p in procs.iter_mut() {
        if p.space.as_ref().is_some_and(|s| s.id() == id) {
            p.credentials = p.credentials.revoke(mask);
        }
    }
    Ok(0)
}

/// `SYS_CAP_REQUEST`: register a one-shot capability request for the
/// caller's next spawn. The grant itself is decided at spawn time against the
/// exact ELF snapshot (see `elevacion`).
pub(super) fn request_spawn_capabilities(mask: u64) -> Result<u64, i64> {
    let pid = current_pid();
    let contenedor = {
        let procs = PROCS.lock();
        procs.iter().find(|p| p.pid == pid).map(|p| p.contenedor).ok_or(-soso_abi::ESRCH)?
    };
    let r = elevacion::pedir(pid, contenedor, mask);
    if let Err(e) = r {
        let uid = with_current(|p| p.credentials.uid());
        syscall::audit_capability(pid, contenedor, uid, mask, e);
    }
    r
}

/// Apply an additive restriction to all threads of the current address
/// space. Existing spawn/exec credential revalidation detects races.
pub(super) fn restrict_current_syscalls(mask: u64) -> Result<u64, i64> {
    use soso_abi as abi;
    if mask & !abi::RESTRICT_ALL != 0 { return Err(-abi::EINVAL); }
    let pid = current_pid();
    let mut procs = PROCS.lock();
    let id = procs.iter().find(|p| p.pid == pid)
        .and_then(|p| p.space.as_ref()).map(|s| s.id()).ok_or(-abi::ESRCH)?;
    for p in procs.iter_mut() {
        if p.space.as_ref().is_some_and(|s| s.id() == id) {
            p.credentials = p.credentials.restrict(mask);
        }
    }
    Ok(0)
}

/// Narrow remote attenuation, not delegation. Resolve the live direct
/// child and its address-space identity under the same process lock.
pub(super) fn revoke_child_capabilities(pid: u64, mask: u64) -> Result<u64, i64> {
    use soso_abi as abi;
    let me = current_pid();
    let mut procs = PROCS.lock();
    let caller = procs.iter().find(|p| p.pid == me).ok_or(-abi::ESRCH)?;
    if !caller.credentials.allows(caller.contenedor, Capability::SecurityAdmin) {
        return Err(-abi::EPERM);
    }
    if !Credentials::valid_mask(mask) || mask == 0 { return Err(-abi::EINVAL); }
    let child = procs.iter().find(|p| p.pid == pid && !matches!(p.state, State::Zombie(_)))
        .ok_or(-abi::ESRCH)?;
    if child.parent != me || child.contenedor != 0 || child.is_thread || child.pid == me {
        return Err(-abi::EPERM);
    }
    let id = child.space.as_ref().map(|s| s.id()).ok_or(-abi::ESRCH)?;
    if caller.space.as_ref().is_some_and(|s| s.id() == id) { return Err(-abi::EPERM); }
    for p in procs.iter_mut() {
        if p.space.as_ref().is_some_and(|s| s.id() == id) {
            p.credentials = p.credentials.revoke(mask);
        }
    }
    Ok(0)
}

pub fn current_contenedor() -> u64 {
    with_current(|p| p.contenedor)
}

/// IP propia del proceso actual (C5): [0; 4] = sin IP propia (host o
/// contenedor sin `--ip`). Como [`current_contenedor`], se lee **antes**
/// del candado de red.
pub fn current_ip() -> [u8; 4] {
    with_current(|p| p.ip_contenedor)
}

/// ¿El llamante está en un contenedor con red propia (C7)? Como
/// [`current_ip`], se lee **antes** del candado de red (orden PROCS → red).
pub fn current_red_propia() -> bool {
    with_current(|p| p.red_propia)
}

/// Puertos publicados del llamante (C7), copiados: quien los usa va a coger
/// el candado de red después y no puede retener `PROCS`.
pub fn current_publicados() -> Vec<(u16, u16)> {
    with_current(|p| p.publicados.clone())
}

pub fn current_publicados_udp() -> Vec<(u16, u16)> {
    with_current(|p| p.publicados_udp.clone())
}

/// IP propia de un contenedor por su id (0 = el sistema), si algún proceso
/// suyo sigue existiendo. La usa la entrega UDP local (C5) para etiquetar
/// al remitente. Con `try_lock`: puede llamarse con el candado de red
/// cogido y `with_current` invertiría el orden (red → procesos).
pub fn ip_de_contenedor(cont: u64) -> Option<[u8; 4]> {
    if cont == 0 {
        return None;
    }
    let procs = PROCS.try_lock()?;
    procs
        .iter()
        .find(|p| p.contenedor == cont && p.ip_contenedor != [0; 4])
        .map(|p| p.ip_contenedor)
}

/// `getpid` del proceso actual: vista dentro de un contenedor, real fuera.
pub fn current_vista() -> u64 {
    with_current(|p| if p.contenedor != 0 { p.pid_vista } else { p.pid })
}

/// ¿Cabén `extra` páginas más en el espacio de `p` sin pasar el tope de
/// memoria de su contenedor? Tope 0 = sin límite. El contador es el del
/// espacio (`AddrSpace::paginas`), compartido por los hilos del proceso.
// Limit all tasks, including threads and unreaped zombies, in a container.
const CONTAINER_TASK_MAX: usize = 64;

fn container_task_room(procs: &[Process], cont: u64) -> bool {
    cont == 0 || procs.iter().filter(|p| p.contenedor == cont).count() < CONTAINER_TASK_MAX
}

// Called with PROCS held. Count each shared address space once; reserved
// SHM frames are conservatively charged in addition to mapped user pages.
fn memoria_disponible(procs: &[Process], cont: u64, limit: u64, excluir: Option<u64>) -> u64 {
    if limit == 0 { return u64::MAX; }
    let used = shm::reserved_pages(cont).saturating_add(pipe::reserved_pages(cont))
        .saturating_add(crate::net::reserved_buffer_pages(cont))
        .saturating_add(process_memory_pages(procs,cont,excluir));
    limit.saturating_sub(used)
}

fn process_memory_pages(procs:&[Process],cont:u64,excluir:Option<u64>)->u64{
    let mut used=0u64;
    for (i, p) in procs.iter().enumerate() {
        if p.contenedor != cont { continue; }
        if !procs[..i].iter().any(|q|q.contenedor==cont && q.fds.id()==p.fds.id()){
            used=used.saturating_add(p.fds.storage_pages());
        }
        let Some(space) = p.space.as_ref() else { continue; };
        let id = space.id();
        if Some(id) == excluir || procs[..i].iter().any(|q| q.contenedor == cont
            && q.space.as_ref().is_some_and(|s| s.id() == id)) { continue; }
        used = used.saturating_add(space.accounted_pages());
    }
    used
}

/// Network allocation may already own NET, and PROCS holders may ask
/// NET for readiness/teardown. Never wait for PROCS or SHM/PIPES here.
/// While PROCS is held, other admitted user/FD/SHM/pipe growth cannot
/// race the accounting snapshot and ledger update. Other subsystems
/// still need an audit of every page-growth path outside PROCS.
pub(crate) fn try_network_memory_admission<T>(owner:u64,pages:u64,
    record:impl FnOnce()->Result<T,crate::net::Refusal>)->Result<T,crate::net::Refusal>{
    use crate::net::Refusal;
    if owner==0{return record();}
    let procs=PROCS.try_lock().ok_or(Refusal::Busy)?;
    if !procs.iter().any(|p|p.contenedor==owner && !matches!(p.state,State::Zombie(_))){
        return Err(Refusal::NoMemory);
    }
    let limit=procs.iter().filter(|p|p.contenedor==owner && p.mem_tope_paginas!=0)
        .map(|p|p.mem_tope_paginas).min();
    if let Some(limit)=limit{
        let used=shm::try_reserved_pages(owner).ok_or(Refusal::Busy)?
            .saturating_add(pipe::try_reserved_pages(owner).ok_or(Refusal::Busy)?)
            .saturating_add(crate::net::reserved_buffer_pages(owner))
            .saturating_add(process_memory_pages(&procs,owner,None));
        if pages>limit.saturating_sub(used){return Err(Refusal::NoMemory);}
    }
    // Keep PROCS alive across the actual accounting mutation; no
    // network I/O or allocation of socket buffers in this callback.
    let result=record();drop(procs);result
}

pub(crate) fn with_current_memoria<R>(f: impl FnOnce(&mut Process, u64) -> R) -> R {
    let pid = current_pid();
    let mut procs = PROCS.lock();
    let i = procs.iter().position(|p| p.pid == pid).expect("sin proceso actual");
    let available = memoria_disponible(&procs, procs[i].contenedor, procs[i].mem_tope_paginas, None);
    procs[i].fds.set_memory_room(available);
    f(&mut procs[i], available)
}

/// (cuota, raíz de escritura) del proceso actual para la cuota de disco C4,
/// si se puede fotografiar sin esperar. Tope 0 o raíz vacía = sin cuota.
///
/// Usa `try_lock` a propósito (C4, deadlock así): las puertas de publicación
/// se llaman también desde volcar al cerrar un fd, donde `PROCS` ya está
/// cogido por el que mata el proceso (`soltar_fds` corre con `PROCS` cogido)
/// o puede estarlo por otro core. `PROCS` no es reentrante: volver a pedirlo
/// con `lock()` desde dentro colgaba la máquina entera al primer write con
/// cuota. Aquí, si no se puede coger al momento, se devuelve «sin cuota»:
/// el write pasa, pero el volcado al cerrar (también `try_lock`) recorta al
/// hueco real, así que la cuota dura no se escapa de verdad.
/// Sin proceso actual (pid 0: cierre aplazado tras morir el dueño) tampoco
/// hay cuota que aplicar.
pub fn disco_actual() -> (u64, String) {
    if current_pid() == 0 {
        return (0, String::new());
    }
    let pid = current_pid();
    let Some(procs) = PROCS.try_lock() else {
        return (0, String::new());
    };
    match procs.iter().find(|p| p.pid == pid) {
        Some(p) => (p.disco_tope_bytes, p.raiz.clone()),
        None => (0, String::new()),
    }
}

/// Recarga el presupuesto de CPU de todos los contenedores con cuota al
/// cambiar de ventana. Lo llama el planificador con `PROCS` cogido.
fn recargar_ventana_cpu(procs: &mut Vec<Process>, now: u64) {
    let ventana = now / VENTANA_CPU_MS;
    if VENTANA_CPU_ACTUAL.load(Ordering::Relaxed) == ventana {
        return;
    }
    VENTANA_CPU_ACTUAL.store(ventana, Ordering::Relaxed);
    for p in procs.iter_mut() {
        if p.cpu_pct > 0 {
            p.presupuesto_cpu = presupuesto_cpu_total(p.cpu_pct);
        }
    }
}

/// Cobra 1 ms de CPU al contenedor de `pid` (el que corre ahora mismo). El
/// presupuesto es del contenedor, no del proceso: se descuenta de la copia
/// que guarda cada uno de sus procesos para que ninguna vea crédito extra.
/// Con `PROCS` cogido.
fn cobrar_tick_cpu(procs: &mut Vec<Process>, pid: u64) {
    let Some((cont, pct)) = procs
        .iter()
        .find(|p| p.pid == pid)
        .map(|p| (p.contenedor, p.cpu_pct))
    else {
        return;
    };
    if cont == 0 || pct == 0 {
        return;
    }
    for p in procs.iter_mut() {
        if p.contenedor == cont {
            p.presupuesto_cpu = p.presupuesto_cpu.saturating_sub(1);
        }
    }
}

/// Bytes que trae de golpe una falta de página sobre un mapeo de fichero RO.
///
/// 128 KiB = 32 páginas = el mismo tope que `sosomfs::MAX_REQ_BLOCKS`, así que
/// el racimo entero se sirve con **una sola petición** al dispositivo.
const RACIMO: u64 = 128 * 1024;

// A file fault is admitted under PROCS, but its frame/buffer and disk
// transfer are private to the faulting CPU. Reacquire PROCS only to validate
// the address space, mmap revision and *current* quota and install the PTEs.
// Keep a strong reference to the original space until the plan is discarded.
struct LegacyFileFault {
    space: AddrSpace,
    region: mmap::MmapRegion,
    revision: u64,
    addr: u64,
    error_bits: u64,
    available: u64,
}

// A frame remains owned by this guard until a successful PTE install.
// A stale plan, quota change or I/O error cannot leak an unpublished frame.
struct FaultFrame {
    frame: Option<x86_64::structures::paging::PhysFrame>,
    huge: bool,
}
impl FaultFrame {
    fn allocate(huge: bool) -> Option<Self> {
        let mut fa = crate::mm::FRAME_ALLOC.get()?.lock();
        let frame = if huge { fa.allocate_2m()? } else { fa.allocate_frame()? };
        Some(Self { frame: Some(frame), huge })
    }
    fn frame(&self) -> x86_64::structures::paging::PhysFrame {
        self.frame.expect("fault frame already installed")
    }
    fn installed(&mut self) {
        self.frame = None;
    }
}
impl Drop for FaultFrame {
    fn drop(&mut self) {
        if let Some(frame) = self.frame.take() {
            let mut fa = crate::mm::FRAME_ALLOC.get().unwrap().lock();
            unsafe {
                if self.huge { fa.deallocate_2m(frame); }
                else { fa.deallocate_frame(frame); }
            }
        }
    }
}

impl LegacyFileFault {
    fn page_va(&self) -> u64 { self.addr & !0xfff }

    fn mapped_with_access(&self) -> bool {
        use x86_64::structures::paging::PageTableFlags as Flags;
        self.space.translate_flags(self.page_va()).is_some_and(|f|
            f.contains(Flags::PRESENT | Flags::USER_ACCESSIBLE)
            && (self.error_bits & 2 == 0 || f.contains(Flags::WRITABLE))
            && (self.error_bits & 16 == 0 || !f.contains(Flags::NO_EXECUTE)))
    }

    /// None means the snapshot changed: replan, never publish old bytes.
    /// No filesystem operation or reclaim pressure scan in this callback.
    fn commit(&self, base: u64, bytes: u64, f: impl FnOnce(u64) -> bool) -> Option<bool> {
        with_current_memoria(|p, available| {
            if p.space.as_ref().is_none_or(|sp| sp.id() != self.space.id()) {
                return None;
            }
            self.space.with_mmap_revision(self.revision, |book| {
                if self.mapped_with_access() { return true; }
                // The latest region wins at overlapping ELF boundaries.
                // Do not install a bulk extent across a different region.
                let Some(winner) = mmap::find_region(&book.regions, self.addr) else { return false; };
                let Some(end) = base.checked_add(bytes) else { return false; };
                if base % 4096 != 0 || bytes % 4096 != 0 || self.page_va() < base
                    || self.page_va() >= end || (base..end).step_by(4096).any(|va|
                        !mmap::find_region(&book.regions, va).is_some_and(|r| core::ptr::eq(r, winner)))
                {
                    return false;
                }
                f(available)
            })
        })
    }

    fn try_huge(&self) -> Option<bool> {
        const HUGE: u64 = 2 * 1024 * 1024;
        let r = &self.region;
        let va = self.addr & !(HUGE - 1);
        let Some(delta) = va.checked_sub(r.virt_start) else { return Some(false); };
        let Some(off) = r.file_offset.checked_add(delta) else { return Some(false); };
        if self.available < 512 || delta.checked_add(HUGE).is_none_or(|end| end > r.len)
            || off % HUGE != 0 || off.checked_add(HUGE).is_none_or(|end| end > r.file_len)
            || self.space.is_mapped(va) {
            return Some(false);
        }
        if !r.writable { let _ = crate::mm::reclaim::ensure_free_frames(512); }
        let Some(mut pending) = FaultFrame::allocate(true) else { return Some(false); };
        let phys = pending.frame().start_address().as_u64();
        if !(0..HUGE).step_by(4096).all(|n|
            crate::mm::virt_to_phys(crate::mm::phys_to_virt(phys+n).as_u64()).is_some()) {
            return Some(false);
        }
        let dst = unsafe { core::slice::from_raw_parts_mut(
            crate::mm::phys_to_virt(phys).as_mut_ptr::<u8>(), HUGE as usize) };
        if crate::fs::load_file_range(r.inode, off as usize, dst).is_err() {
            return Some(false);
        }
        self.commit(va, HUGE, |available| {
            if self.space.map_page_2m_budgeted(va,pending.frame(),mmap::region_prot(r),available).is_none() {
                return false;
            }
            pending.installed();
            if !r.writable { crate::mm::reclaim::register(&self.space, va, true); }
            true
        })
    }

    fn try_cluster(&self) -> Option<bool> {
        let r = &self.region;
        if r.writable || self.available < RACIMO / 4096 { return Some(false); }
        let page = self.page_va();
        let Some(off) = page.checked_sub(r.virt_start).and_then(|d|r.file_offset.checked_add(d))
            else { return Some(false); };
        let base_off = off & !(RACIMO-1);
        let Some(base_va) = page.checked_sub(off-base_off) else { return Some(false); };
        let Some(delta) = base_va.checked_sub(r.virt_start) else { return Some(false); };
        let bytes = (RACIMO.min(r.len.saturating_sub(delta))
            .min(r.file_len.saturating_sub(base_off)) / 4096 * 4096) as usize;
        if bytes < 8192 || page-base_va >= bytes as u64 { return Some(false); }
        let pages = bytes / 4096;
        if !crate::mm::reclaim::ensure_free_frames(pages) { return Some(false); }
        // Private heap buffer: never hold a shared transit lock while
        // reacquiring PROCS after the disk transfer.
        let mut buf = Vec::new();
        if buf.try_reserve_exact(bytes).is_err() { return Some(false); }
        buf.resize(bytes, 0u8);
        if crate::fs::load_file_range_racimo(r.inode, base_off as usize, &mut buf).is_err() {
            return Some(false);
        }
        self.commit(base_va, bytes as u64, |available| {
            if available < pages as u64 { return false; }
            let mut served = false;
            let mut room=available;
            for i in 0..pages {
                let va = base_va + (i*4096) as u64;
                if self.space.is_mapped(va) {
                    if va == page { served = self.mapped_with_access(); }
                    continue;
                }
                let Some(mut pending) = FaultFrame::allocate(false) else { break; };
                let dst = unsafe { &mut *crate::mm::phys_to_virt(
                    pending.frame().start_address().as_u64()).as_mut_ptr::<[u8;4096]>() };
                dst.copy_from_slice(&buf[i*4096..(i+1)*4096]);
                let before=self.space.accounted_pages();
                if self.space.map_new_fault_page_budgeted(va,pending.frame(),mmap::region_prot(r),room).is_none(){
                    break;
                }
                room=room.saturating_sub(self.space.accounted_pages().saturating_sub(before));
                pending.installed();
                crate::mm::reclaim::register(&self.space, va, false);
                if va == page { served = true; }
            }
            served
        })
    }

    fn resolve(&self) -> Option<bool> {
        // A missing file leaf may be populated, but a reserved-bit or
        // protection fault cannot be repaired by publishing fresh data.
        if self.error_bits & 9 != 0 || (self.error_bits & 16 != 0 && !self.region.exec) {
            return Some(false);
        }
        match self.try_huge() { Some(false) => {}, result => return result }
        match self.try_cluster() { Some(false) => {}, result => return result }
        let r = &self.region;
        let va = self.page_va();
        let Some(off) = va.checked_sub(r.virt_start).and_then(|d|r.file_offset.checked_add(d))
            else { return Some(false); };
        let bytes = r.file_len.saturating_sub(off).min(4096) as usize;
        if bytes == 0 { return Some(false); }
        if !r.writable && !crate::mm::reclaim::ensure_free_frames(1) { return Some(false); }
        let Some(mut pending) = FaultFrame::allocate(false) else { return Some(false); };
        let dst = unsafe { &mut *crate::mm::phys_to_virt(
            pending.frame().start_address().as_u64()).as_mut_ptr::<[u8;4096]>() };
        dst.fill(0);
        if crate::vfs::read_file_range_mmap(r.inode, off as usize, bytes, &mut dst[..bytes]).is_err() {
            // If another thread changed the book while reading, replan
            // rather than report a failure for an obsolete file mapping.
            return self.commit(va, 4096, |_| false);
        }
        self.commit(va, 4096, |available| {
            if self.space.map_new_fault_page_budgeted(va,pending.frame(),mmap::region_prot(r),available).is_none() {
                return false;
            }
            pending.installed();
            if !r.writable { crate::mm::reclaim::register(&self.space, va, false); }
            true
        })
    }
}

/// Diagnóstico cuando `handle_mmap_fault` no puede servir la falta (el PFH
/// mata al proceso justo después). Sin esto en placa sólo queda la VA.
fn mmap_fault_fail(addr: u64, is_write: bool, reason: &str) {
    let pid = current_pid();
    // Never acquire RECLAIM while holding FRAME_ALLOC: eviction takes
    // RECLAIM -> page tables -> allocator/retirement state.
    let free = crate::mm::FRAME_ALLOC.get().map(|a| a.lock().free_frames()).unwrap_or(0);
    let evict = crate::mm::reclaim::reclaimable_frames();
    let (retired, quarantined) = crate::mm::reclaim::retirement_counts();
    crate::println!(
        "mmap-fault: pid={pid} va={addr:#x} wr={} {reason} (frames={free} evict={evict} retired={retired} quarantined={quarantined})",
        is_write as u8
    );
}

/// Intenta resolver un page fault de usuario en una región mmap.
///
/// Si la región respalda un fichero y el fault cae en un tramo de 2 MiB
/// completo y alineado (VA y offset de fichero), se sirve con una página
/// grande: un bloque físico contiguo rellenado con una lectura directa del
/// FS (sin caché de bloques). Si no, página de 4 KiB.
pub fn handle_mmap_fault(addr: u64, is_write: bool) -> bool {
    // Syscall user-buffer prefaulting has no hardware exception frame.
    // Synthesize the requested access bits instead of using stale ISR state.
    handle_mmap_fault_bits(addr, if is_write { 2 } else { 0 })
}

/// Resolve a real hardware page fault using its own architectural error code.
pub fn handle_mmap_fault_bits(addr: u64, error_bits: u64) -> bool {
    // A changed mmap book invalidates the entire pending read. Retry with
    // fresh admission rather than install stale contents. Bound retries
    // when other threads continuously mutate the same address space.
    for _ in 0..4 {
        if let Some(result) = handle_mmap_fault_once(addr, error_bits) {
            return result;
        }
    }
    // A real user instruction can refault after repeated concurrent
    // invalidation. Do not kill it merely for an unrelated book edit.
    // Synthetic syscall prefaults instead fail so the caller revalidates.
    if error_bits & 4 != 0 { return true; }
    mmap_fault_fail(addr, error_bits & 2 != 0, "mmap changed repeatedly");
    false
}

fn handle_mmap_fault_once(addr: u64, error_bits: u64) -> Option<bool> {
    // Architectural #PF bits, captured from this interrupt frame, never
    // from a mutable shared exception diagnostic slot.
    let is_write = error_bits & 2 != 0;
    if current_pid() == 0 {
        return Some(false);
    }
    // Admit the fault under PROCS. Legacy file reads use a private plan
    // after releasing the process table; anonymous/v12 paths stay here.
    let mut file_plan = None;
    let mut reason = None;
    let mut neighbors: [Option<mmap::MmapRegion>; 2] = [None, None];
    let resolved = with_current_memoria(|p, available| {
        let space = p.space.as_ref().unwrap().clone();
        // Crecimiento de la pila principal: debajo de los 64 KiB iniciales.
        // Tope C1: una página más, o el proceso muere donde está (el fault
        // no tiene errno que devolver); los mapeos explícitos sí dan ENOMEM.
        if addr < STACK_TOP - STACK_SIZE && addr >= STACK_TOP - STACK_MAX {
            if available < 1 {
                reason = Some((is_write, "tope de memoria (pila)"));
                return false;
            }
            return space.ensure_mapped_budgeted(addr & !0xfff,addrspace::UserProt::Rw,available).is_some();
        }
        let (region, revision) = match space.mmap_fault_snapshot(addr) {
            Some(r) => r,
            None => {
                reason = Some((is_write, "sin región mmap"));
                // Las regiones vecinas: sin ellas no se distingue «nunca se
                // mapeó» de «se perdió al partir un munmap/mprotect».
                space.with_mmap_mut(|book| {
                    let mut bajo = None;
                    let mut alto = None;
                    for r in book.regions.iter() {
                        if r.virt_start <= addr && bajo.is_none_or(|b: &mmap::MmapRegion| b.virt_start < r.virt_start) {
                            bajo = Some(r);
                        }
                        if r.virt_start > addr && alto.is_none_or(|a: &mmap::MmapRegion| a.virt_start > r.virt_start) {
                            alto = Some(r);
                        }
                    }
                    neighbors = [bajo.cloned(), alto.cloned()];
                });
                return false;
            }
        };
        // N-002: una región sin acceso **no se mapea nunca**. Es lo que
        // convierte una página en guarda: tocarla mata al proceso en vez de
        // dejarle escribir en lo que haya debajo.
        #[cfg(feature="v12-installed-root")]
        if region.v12_snapshot && region.inode>=crate::fs::MODEL_INODE_BASE {
            // The mapping was admitted into this address space by the
            // authorized model lease. It survives close, not exec or fork.
            // Never hand the synthetic inode to the legacy fault paths.
            if p.contenedor!=0 || p.v12_scope.is_some() || region.writable
                || region.exec || region.sin_acceso || is_write
                || error_bits & (1<<3 | 1<<4) != 0 {return false;}
            let va=addr & !0xfff;
            if space.is_mapped(va) {
                // A protection fault is never satisfied by an existing PTE.
                return error_bits&1==0;
            }
            if available==0 || error_bits&1!=0 {return false;}
            let Some((off, n)) = mmap::model_page_range(&region, va) else {
                return false;
            };
            // Recover frames from the reclaimable cache before allocating
            // payload. Under the explicit test feature this may include
            // previously faulted immutable model pages.
            if !crate::mm::reclaim::ensure_free_frames(1) {
                return false;
            }
            let Some(frame)=crate::mm::FRAME_ALLOC.get().unwrap().lock().allocate_frame()
                else{return false;};
            let dst=unsafe{&mut *crate::mm::phys_to_virt(frame.start_address().as_u64()).as_mut_ptr::<[u8;4096]>()};
            dst.fill(0);
            if v12_io::read_model_mapping(region.inode,off,&mut dst[..n]).is_err()
                || space.map_new_fault_page_budgeted(va,frame,addrspace::UserProt::R,available).is_none(){
                unsafe{crate::mm::FRAME_ALLOC.get().unwrap().lock().deallocate_frame(frame);}
                return false;
            }
            // Register only after the CRC-checked data has been installed
            // as an immutable user leaf. The reclaim queue verifies the
            // physical identity, excludes pinned DMA windows and retires
            // detached frames through the TLB acknowledgement protocol.
            // A failed registration leaves this page resident.
            #[cfg(feature = "v12-test-model-reclaim")]
            {
                crate::mm::reclaim::register_model(&space, va);
                // The disposable fixture touches the last page before the
                // first. Force one real detach so the next last-page read
                // exercises a refill, even when QEMU has ample RAM.
                use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
                static FORCED: AtomicBool = AtomicBool::new(false);
                static EXPECT_SPACE: AtomicU64 = AtomicU64::new(0);
                static EXPECT_VA: AtomicU64 = AtomicU64::new(0);
                #[cfg(feature = "v12-test-model-pressure")]
                static PRESSURE_VICTIM: AtomicU64 = AtomicU64::new(0);
                #[cfg(feature = "v12-test-model-pressure")]
                static PRESSURE_SPACE: AtomicU64 = AtomicU64::new(0);
                #[cfg(feature = "v12-test-model-pressure")]
                if PRESSURE_SPACE.load(Ordering::Relaxed) == space.id()
                    && PRESSURE_VICTIM.load(Ordering::Relaxed) == va
                {
                    PRESSURE_SPACE.store(0, Ordering::Relaxed);
                    crate::println!("V12_MODEL_TEST_PRESSURE_REFILLED");
                }
                // PROCS serializes these fixture transitions. Require a
                // new CRC-checked fault, not merely a read of a stale TLB.
                if EXPECT_SPACE.load(Ordering::Relaxed) == space.id()
                    && EXPECT_VA.load(Ordering::Relaxed) == va
                {
                    EXPECT_SPACE.store(0, Ordering::Relaxed);
                    crate::println!("V12_MODEL_TEST_REFILLED");
                    #[cfg(feature = "v12-test-model-pressure")]
                    {
                        // The guest may have split the mapping since the
                        // forced eviction. Keep the original first VA.
                        let victim = PRESSURE_VICTIM.load(Ordering::Relaxed);
                        if !crate::mm::reclaim::test_model_physical_pressure(&space, victim, va) {
                            return false;
                        }
                        PRESSURE_SPACE.store(space.id(), Ordering::Relaxed);
                    }
                }
                // A synthetic syscall prefault can already hold a pin on
                // the entire input window. Only inject the fixture on a
                // hardware fault from ring 3, not during copyin.
                if error_bits & (1 << 2) != 0
                    && va == region.virt_start && region.len >= 3 * 4096
                    && !FORCED.load(Ordering::Relaxed)
                {
                    if let Some(last) = region.virt_start.checked_add(region.len - 4096) {
                        if space.is_mapped(last) {
                            if !crate::mm::reclaim::test_model_pin_exclusion(&space, last) {
                                return false;
                            }
                            crate::println!("V12_MODEL_TEST_PIN_EXCLUSION_OK");
                        }
                        if crate::mm::reclaim::evict_model_test_page(&space, last) {
                            #[cfg(feature = "v12-test-model-pressure")]
                            PRESSURE_VICTIM.store(va, Ordering::Relaxed);
                            EXPECT_VA.store(last, Ordering::Relaxed);
                            EXPECT_SPACE.store(space.id(), Ordering::Relaxed);
                            FORCED.store(true, Ordering::Relaxed);
                            crate::println!("V12_MODEL_TEST_EVICTED");
                        }
                    }
                }
                // A separate one-shot shared-address-space fixture. Only
                // actual native worker faults trigger this, not prefaults
                // or an Arc count inflated by a temporary kernel reference.
                static SHARED_FORCED: AtomicBool = AtomicBool::new(false);
                static SHARED_SPACE: AtomicU64 = AtomicU64::new(0);
                static SHARED_VA: AtomicU64 = AtomicU64::new(0);
                if SHARED_SPACE.load(Ordering::Relaxed) == space.id()
                    && SHARED_VA.load(Ordering::Relaxed) == va
                {
                    SHARED_SPACE.store(0, Ordering::Relaxed);
                    crate::println!("V12_MODEL_TEST_SHARED_REFILLED");
                }
                if p.is_thread && error_bits & (1 << 2) != 0
                    && region.len == 8192
                    && region.virt_start.checked_add(4096) == Some(va)
                    && !SHARED_FORCED.load(Ordering::Relaxed)
                    && crate::mm::reclaim::evict_model_test_page(&space, region.virt_start)
                {
                    SHARED_SPACE.store(space.id(), Ordering::Relaxed);
                    SHARED_VA.store(region.virt_start, Ordering::Relaxed);
                    SHARED_FORCED.store(true, Ordering::Relaxed);
                    crate::println!("V12_MODEL_TEST_SHARED_EVICTED");
                }
                // Retirement may finish asynchronously on SMP. Report it
                // from this or a later model fault, never under allocator
                // or retirement-queue locks.
                #[cfg(feature = "v12-test-model-pressure")]
                if crate::mm::reclaim::take_pressure_return_observation() {
                    crate::println!("V12_MODEL_TEST_PRESSURE_FRAME_RETURNED");
                }
            }
            return true;
        }
        if region.v12_snapshot {
            // These pages were populated eagerly and are never reclaimable
            // file pages. A fault is not permission to reload or remap them.
            reason = Some((is_write, "v12 snapshot fault"));
            return false;
        }
        if region.sin_acceso {
            reason = Some((is_write, "región sin acceso (PROT_NONE)"));
            return false;
        }
        if is_write && !region.writable {
            reason = Some((true, "escritura en región RO"));
            return false;
        }
        if space.is_mapped(addr & !0xfff) {
            // Tras mprotect la PTE puede ser RO mientras la región sigue
            // marcada writable; devolver true aquí reintentaría la store
            // en bucle (colgaba mprotect-test en init).
            if error_bits & 0x10 != 0 {
                use x86_64::structures::paging::PageTableFlags;
                if space
                    .translate_flags(addr & !0xfff)
                    .is_some_and(|f| f.contains(PageTableFlags::NO_EXECUTE))
                {
                    reason = Some((false, "ejecución en página no ejecutable"));
                    return false;
                }
            }
            if is_write && !space.range_ok(addr, 1, true) {
                reason = Some((true, "mprotect sin permiso de escritura"));
                return false;
            }
            return true;
        }
        // Tope C1 antes de traer nada: el camino huge cuenta 512 (una página
        // de 2 MiB son 512 de 4 KiB en el contador) y el de racimo, las que
        // falten; si no cabe la página de 4 KiB, no cabe ninguno.
        if available < 1 {
            reason = Some((is_write, "tope de memoria (mmap)"));
            return false;
        }
        if region.inode != 0 {
            file_plan = Some(LegacyFileFault { space, region, revision, addr, error_bits, available });
            return true;
        }

        // Anonymous page: no backing I/O, retain serialized quota admission.
        let Some(mut pending) = FaultFrame::allocate(false) else {
            reason = Some((is_write, "allocate_frame vacío"));
            return false;
        };
        let dst = unsafe { &mut *crate::mm::phys_to_virt(
            pending.frame().start_address().as_u64()).as_mut_ptr::<[u8;4096]>() };
        dst.fill(0);
        if space.map_new_fault_page_budgeted(addr & !0xfff,pending.frame(),mmap::region_prot(&region),available).is_none(){
            reason = Some((is_write, "map_page falló"));
            return false;
        }
        pending.installed();
        true
    });
    if let Some(plan) = file_plan {
        let result = plan.resolve();
        if result == Some(false) {
            crate::println!("mmap-fault: legacy file ino={} va={addr:#x} offset={:#x} len={:#x}",
                plan.region.inode, plan.region.file_offset, plan.region.file_len);
            mmap_fault_fail(addr, is_write, "file fault preparation/commit failed");
        }
        return result;
    }
    if let Some((write, reason)) = reason {
        mmap_fault_fail(addr, write, reason);
    }
    for (e, r) in ["anterior", "siguiente"].into_iter().zip(neighbors) {
        if let Some(r) = r {
            crate::println!(
                "mmap-fault:   {e}: {:#x}+{:#x} w={} sin_acceso={} inode={}",
                r.virt_start, r.len, r.writable as u8, r.sin_acceso as u8, r.inode
            );
        }
    }
    Some(resolved)
}

pub fn init() {
    syscall::init_msrs();
}

// ---- creación ----

pub fn spawn(path: &str, args: &str, parent: u64) -> Result<u64, i64> {
    spawn_console(path, args, parent, Console::Serial)
}

/// Como `spawn` pero atando la E/S estándar a la consola indicada
/// (p. ej. el canal SSH para la shell de una sesión remota).
pub fn spawn_console(
    path: &str,
    args: &str,
    parent: u64,
    console: Console,
) -> Result<u64, i64> {
    // Convención del crt0 (`libsoso::args_for_main`): argv[0] es siempre el
    // path del binario y `main()` recibe argv[1..]. Sin el path aquí, un
    // `spawn("/bin/init", "sleep 5000")` llegaba como argv=["sleep 5000"] y el
    // hijo se quedaba sin argumentos.
    //
    // `args` es una **línea**, no un argv, así que se parte por espacios: es
    // lo que la línea significa. Meterla entera como un solo argumento
    // funcionaba sólo mientras `entry!` la volvía a juntar al otro lado; al
    // quitar ese juntado (T62), `spawn("/bin/init", "fpu 3")` pasó a llegar
    // como un único argumento «fpu 3» y el hijo no reconocía la orden.
    // Quien tenga que pasar un argumento con espacios usa `SYS_SPAWN_IO` con
    // `argv_ptr`, que no pasa por aquí.
    let mut argv = vec![String::from(path)];
    argv.extend(args.split_whitespace().map(String::from));
    let env = {
        let procs = PROCS.lock();
        procs
            .iter()
            .find(|p| p.pid == parent)
            .map(|p| p.env.clone())
            .unwrap_or_default()
    };
    spawn_console_io(
        path,
        &argv,
        parent,
        console,
        [
            soso_abi::FD_INHERIT_TTY,
            soso_abi::FD_INHERIT_TTY,
            soso_abi::FD_INHERIT_TTY,
            soso_abi::FD_KERNEL_LOG,
        ],
        &env,
    )
}

/// Como `spawn_console` pero con stdio opcional (`FD_INHERIT_TTY` /
/// `FD_SERIAL_TTY` = tty; el segundo ata al hijo a la consola serie).
pub fn spawn_console_io(
    path: &str,
    argv: &[String],
    parent: u64,
    console: Console,
    stdio: [u64; 4],
    env: &str,
) -> Result<u64, i64> {
    spawn_console_io_cwd(path, argv, parent, console, stdio, env, None, None, 0, 0, 0, [0; 4], "", &[], false, &[], &[], &[], None, "", &[])
}

/// Como [`spawn_console_io`], con directorio de trabajo explícito (N-003).
///
/// `cwd = None` hereda el del padre. Con `Some`, el hijo arranca ahí **sin que
/// el padre tenga que hacer `chdir`** — que es del proceso y no de la llamada,
/// así que dos herramientas en directorios distintos no podían lanzarse a la
/// vez sin serializarlas.
///
/// `raiz_pedida` (socker): `None` hereda la raíz del padre. Con `Some`, la
/// ruta (virtual para el padre) pasa a ser la `/` del hijo; el ejecutable, el
/// `PATH` y el `cwd` se resuelven ya **dentro** de ella, o el contenedor
/// correría binarios de fuera. Sin `cwd` pedido, el hijo arranca en su `/`.
#[allow(clippy::too_many_arguments)]
pub fn spawn_console_io_cwd(
    path: &str,
    argv: &[String],
    parent: u64,
    console: Console,
    stdio: [u64; 4],
    env: &str,
    cwd_pedido: Option<&str>,
    raiz_pedida: Option<&str>,
    mem_tope_paginas: u64,
    cpu_pct: u64,
    disco_tope_bytes: u64,
    ip_pedida: [u8; 4],
    nombre_pedido: &str,
    capas_pedidas: &[String],
    red_propia_pedida: bool,
    publicados_pedidos: &[(u16, u16)],
    publicados_udp_pedidos: &[(u16, u16)],
    montajes_pedidos: &[path::Montaje],
    entrar: Option<(u64, bool)>,
    servicio: &str,
    redes: &[String],
) -> Result<u64, i64> {
    use soso_abi as abi;
    // «sudo de capacidades»: a request is spent by this spawn whether or not
    // it succeeds. Only a user spawn has one.
    let pedidas = if parent != 0 && parent == current_pid() { elevacion::consumir(parent) } else { 0 };
    let total_argv: usize = argv.iter().map(|s| s.len()).sum();
    // Mismo tope que `read_spawn_args` y `argv::MAX_BLOB` (la línea de enlace de
    // un proc macro pasa de 3000 bytes).
    if total_argv > 120 * 1024 || argv.len() > 4096 {
        return Err(-abi::EINVAL);
    }
    // C17: el llamante conserva la paternidad (waitpid y descriptores).
    // Sólo la identidad y los recursos proceden de la semilla viva.
    let contexto = entrar.map_or(parent, |(semilla, _)| semilla);
    // A real master descriptor is required when entering a different PTY.
    // Pin it over the potentially lengthy executable load: otherwise a
    // sibling thread could close and reopen the same numbered slot.
    let _pty_admission = if let Console::Pty(slot) = console {
        let procs = PROCS.lock();
        let caller = procs.iter().find(|p| p.pid == parent).ok_or(-abi::EACCES)?;
        if caller.console == console {
            None
        } else if caller.fds.iter().flatten().any(|fd| matches!(fd, Fd::PtyMaster(s) if *s == slot)) {
            Some(pty::MasterPin::new(slot))
        } else {
            return Err(-abi::EACCES);
        }
    } else { None };
    // Un solo vistazo al padre: entorno (si hace falta), cwd y raíz. Nada de
    // resolver rutas con PROCS tomado.
    let (inherited, cwd_padre, cwd_v12_padre, scope_padre, raiz_padre, capas_padre, montajes_padre, contenedor_padre, pid_vista_padre, mem_tope_padre, cpu_padre, disco_padre, ip_padre, nombre_padre, red_padre, publicados_padre, publicados_udp_padre, vida_red_padre, credentials_padre) = {
        let procs = PROCS.lock();
        let origen = procs.iter().find(|p| p.pid == contexto);
        if entrar.is_some() && !origen.is_some_and(|p| {
            p.contenedor != 0 && p.contenedor == p.pid && !matches!(p.state, State::Zombie(_))
                && !p.kill_pending && Some(p.raiz.as_str()) == raiz_pedida
        }) {
            return Err(-abi::ESRCH);
        }
        origen
            .map(|p| {
                let env = if env.is_empty() { p.env.clone() } else { String::new() };
                (
                    env,
                    p.cwd.clone(),
                    p.cwd_v12,
                    p.v12_scope,
                    p.raiz.clone(),
                    p.capas.clone(),
                    p.montajes.clone(),
                    p.contenedor,
                    p.pid_vista,
                    p.mem_tope_paginas,
                    p.cpu_pct,
                    p.disco_tope_bytes,
                    p.ip_contenedor,
                    p.nombre_contenedor.clone(),
                    p.red_propia,
                    p.publicados.clone(),
                    p.publicados_udp.clone(),
                    p.vida_red.clone(),
                    p.credentials,
                )
            })
            .unwrap_or_else(|| (String::new(), String::from("/"), None, None, String::new(), Vec::new(), Vec::new(), 0, 0, 0, 0, 0, [0; 4], String::new(), false, Vec::new(), Vec::new(), None, if parent == 0 { Credentials::boot() } else { Credentials::boot().confined() }))
    };
    // The test bootstrap is deliberately unprivileged (UID zero alone
    // grants no bypass). Normal production boot credentials are unchanged.
    let root_bootstrap = v12_io::root_test() && parent == 0 && current_pid() == 0 && path == "/bin/init";
    // SSH's authenticated channel handler is kernel-owned, but polling can
    // run in an unrelated task's context. Admit only the fixed shell on an
    // SSH console with kernel sentinels, never descriptors from that task.
    // User spawn always supplies its own nonzero parent PID.
    let candidate_kernel_stdio = v12_io::root_candidate() && parent == 0
        && stdio == [abi::FD_INHERIT_TTY, abi::FD_INHERIT_TTY,
            abi::FD_INHERIT_TTY, abi::FD_KERNEL_LOG]
        && raiz_pedida.is_none() && entrar.is_none() && cwd_pedido.is_none()
        && capas_pedidas.is_empty() && montajes_pedidos.is_empty()
        && env.is_empty() && servicio.is_empty() && redes.is_empty()
        && mem_tope_paginas == 0 && cpu_pct == 0 && disco_tope_bytes == 0
        && !red_propia_pedida && ip_pedida == [0; 4]
        && nombre_pedido.is_empty() && publicados_pedidos.is_empty()
        && publicados_udp_pedidos.is_empty();
    let candidate_ssh = candidate_kernel_stdio
        && matches!(console, Console::Ssh(_)) && path == "/bin/sosh";
    // Disposable boot test only. Verify the loaded ELF snapshot against
    // the trusted build digest, before issuing any device capability.
    let candidate_wm = candidate_kernel_stdio
        && current_pid() == 0 && console == Console::Serial && path == "/bin/soso-wm"
        && argv.first().is_some_and(|arg| arg == path)
        && ((cfg!(feature="v12-test-desktop") && argv.len() == 2
            && argv[1] == if cfg!(feature="v12-test-desktop-apps") { "--prueba-v12" } else { "--fotograma" })
            || (cfg!(feature="v12-a1-desktop") && !cfg!(feature="v12-test-desktop")
                && argv.len() == 1));
    let kernel_v12_entry = root_bootstrap || candidate_ssh || candidate_wm;
    let v12_caller_allowed = if parent == 0 { kernel_v12_entry }
        else { parent == current_pid() };
    // Kernel-originated sessions (including SSH) must not acquire all
    // legacy host capabilities just because their parent is PID 0.
    let credentials_padre = if v12_io::root_candidate() && parent == 0 {
        if raiz_pedida.is_some() || entrar.is_some() { return Err(-abi::EPERM); }
        Credentials::ordinary(0,0,&[]).ok_or(-abi::EINVAL)?
    } else if root_bootstrap {
        if cfg!(feature="v12-test-namespace") {
            Credentials::boot().revoke(!(1u64<<Capability::ContainerAdmin as u8))
        } else {Credentials::ordinary(0, 0, &[]).ok_or(-abi::EINVAL)?}
    } else { credentials_padre };
    // Defense in depth for callers other than SYS_SPAWN_IO.
    if contenedor_padre != 0 && raiz_pedida.is_some() && entrar.is_none() {
        return Err(-abi::EPERM);
    }
    if raiz_pedida.is_some() || entrar.is_some() {
        let authorized = parent == 0 || PROCS.lock().iter().find(|p| p.pid == parent)
            .is_some_and(|p| p.credentials.allows(p.contenedor, Capability::ContainerAdmin));
        if !authorized { return Err(-abi::EPERM); }
    }
    let raiz_pedida = raiz_pedida.filter(|_| entrar.is_none());
    // Capas del hijo (C2): con raíz nueva mandan las pedidas (rutas reales ya
    // validadas por `sys_spawn_io`); sin raíz nueva se heredan las del padre.
    // Sin raíz ni capas, la lista queda vacía y todo sigue como en C0/C1.
    let mount_specs:Vec<&str>=if raiz_pedida.is_some() {
        capas_pedidas.iter().filter(|s|s.starts_with(v12_io::MOUNT_SPEC_PREFIX)).map(|s|s.as_str()).collect()
    }else{Vec::new()};
    let mut storage=None;
    for spec in capas_pedidas.iter().filter(|s|s.starts_with(v12_io::STORAGE_SPEC_PREFIX)) {
        if raiz_pedida.is_none() || !v12_io::containers_enabled() {return Err(-abi::ENOSYS);}
        if storage.is_some(){return Err(-abi::EINVAL);}
        storage=Some(v12_io::parse_storage_spec(spec)?);
    }
    if !mount_specs.is_empty() && !v12_io::containers_enabled() {return Err(-abi::ENOSYS);}
    let capas: Vec<String> = if raiz_pedida.is_some() {
        capas_pedidas.iter().filter(|s|!s.starts_with(v12_io::MOUNT_SPEC_PREFIX) && !s.starts_with(v12_io::STORAGE_SPEC_PREFIX)).cloned().collect()
    } else {
        capas_padre.clone()
    };
    let mut montajes = if raiz_pedida.is_some() { montajes_pedidos.to_vec() } else { montajes_padre.clone() };
    let mut v12_scope=scope_padre;
    let mut prepared_overlay=None;
    let raiz = match raiz_pedida {
        None => raiz_padre.clone(),
        Some(pedida) if v12_io::root_test() => {
            let (read_only,pedida)=pedida.strip_prefix("ro:").map_or((false,pedida),|p|(true,p));
            if contenedor_padre!=0 || !pedida.starts_with('/') {return Err(-abi::ENOSYS);}
            if pedida=="/" {return Err(-abi::EINVAL);}
            // A plain writable root with volumes also needs the mount registry.
            if !capas.is_empty() || !mount_specs.is_empty() || !montajes.is_empty() || storage.is_some() {
                if read_only || !v12_io::containers_enabled() {return Err(-abi::ENOSYS);}
                let lowers:Vec<&str>=capas.iter().map(|s|s.as_str()).collect();
                let candidate=v12_io::prepare_configured_overlay_spawn(pedida,&lowers,&mount_specs,&montajes,credentials_padre,disco_tope_bytes,storage)?;
                // The registry owns v12 mounts. Never pass them to legacy VFS routing.
                montajes.clear();
                let canonical=String::from(candidate.topology().canonical_upper());
                if path::sin_raiz(&canonical) {return Err(-abi::EINVAL);}
                v12_scope=Some(candidate.topology().upper());
                prepared_overlay=Some(candidate);
                canonical
            } else {
                let (scope,canonical)=v12_io::admit_namespace(pedida,credentials_padre,read_only,disco_tope_bytes)?;
                if path::sin_raiz(&canonical) {return Err(-abi::EINVAL);}
                v12_scope=Some(scope);
                canonical
            }
        }
        Some(pedida) => {
            let virtual_ = path::abs_path(&cwd_padre, pedida)?;
            if path::sin_raiz(&virtual_) {
                return Err(-abi::EINVAL);
            }
            if virtual_ == "/" {
                raiz_padre.clone()
            } else {
                let real = path::abs_path_raiz(&raiz_padre, "/", &virtual_)?;
                let ino = crate::vfs::resolve(&real).map_err(|_| -abi::ENOENT)?;
                let st = crate::vfs::stat_inode(ino).map_err(|_| -abi::ENOENT)?;
                if st.file_type != sosofs::layout::FT_DIR {
                    return Err(-abi::ENOTDIR);
                }
                real
            }
        }
    };
    let nueva_raiz = raiz != raiz_padre || v12_scope!=scope_padre;
    let v12_layered=v12_io::containers_enabled() && v12_scope.is_some() && !capas.is_empty();
    let env_block = if env.is_empty() {
        if inherited.is_empty() {
            String::from("HOME=/\nPATH=/bin:/sbin")
        } else {
            inherited
        }
    } else {
        String::from(env)
    };
    let v12_data = if let Some(candidate)=prepared_overlay.as_ref() {
        if parent!=current_pid() || parent==0 {return Err(-abi::EACCES);}
        let credentials=credentials_padre.child();
        if path.contains('/') {
            let abs=if path.starts_with('/') {String::from(path)}else{alloc::format!("/{path}")};
            Some(v12_io::prepared_overlay_executable(candidate,credentials,&abs)?)
        }else{
            Some(v12_io::prepared_overlay_on_path(candidate,credentials,path,&env_block)?)
        }
    } else if v12_io::root_test() && !path.contains('/') {
        if !v12_caller_allowed
            || (v12_scope.is_none() && (contenedor_padre != 0 || raiz_pedida.is_some() || entrar.is_some() || !raiz.is_empty()))
            || (!capas.is_empty() && !v12_layered) || !montajes.is_empty() {
            return Err(-abi::EACCES);
        }
        let path_cwd = if nueva_raiz {
            None
        } else if let Some(ino) = cwd_v12_padre {
            Some((ino, v12_io::path(&cwd_padre).ok_or(-abi::EINVAL)?))
        } else if cwd_padre == "/" {
            None
        } else {
            return Err(-abi::EACCES);
        };
        Some(v12_io::load_executable_on_path(path, &env_block, credentials_padre.child(), v12_scope, path_cwd)?)
    } else if v12_io::mounted() {
        // Relative explicit executable names are resolved against the
        // inherited directory inode under the same VFS lock as the read.
        let joined = if !path.starts_with('/') && v12_io::root_test() && (cwd_v12_padre.is_none() || nueva_raiz) {
            Some(alloc::format!("/{path}"))
        } else {None};
        let request = if !path.starts_with('/') && cwd_v12_padre.is_some() && !nueva_raiz {
            Some(v12_io::PathRequest::Relative {ino:cwd_v12_padre.unwrap(),
                hint:v12_io::path(&cwd_padre).ok_or(-abi::EINVAL)?,tail:path})
        } else {v12_io::path(joined.as_deref().unwrap_or(path)).map(v12_io::PathRequest::Absolute)};
        if let Some(request) = request {
            if !v12_caller_allowed
                || (v12_scope.is_none() && (contenedor_padre != 0 || raiz_pedida.is_some() || entrar.is_some() || !raiz.is_empty()))
                || (!capas.is_empty() && !v12_layered) || !montajes.is_empty() {
                return Err(-abi::EACCES);
            }
            Some(v12_io::load_executable_request(request, credentials_padre.child(),v12_scope)?)
        } else if v12_io::root_test() {
            // No legacy executable lookup on a mounted v12 root, even
            // when the supplied path cannot be represented by its router.
            return Err(-abi::EACCES);
        } else { None }
    } else { None };
    if candidate_wm {
        let data = v12_data.as_ref().ok_or(-abi::EACCES)?;
        let expected = option_env!("SOSO_V12_WM_SHA256").ok_or(-abi::EACCES)?;
        if soso_update_core::hex_sha256(data) != expected {
            crate::println!("V12_DESKTOP_TEST_DIGEST_MISMATCH");
            return Err(-abi::EACCES);
        }
        if elf::linux::marked(data) || elf::has_interp(data) {
            return Err(-abi::EACCES);
        }
    }
    let (ino, file_size) = if let Some(data) = v12_data.as_ref() {
        // No legacy raw inode or lazy ELF mapping is ever created.
        (0, data.len() as u64)
    } else {
    let ejecutable = if path.contains('/') {
        String::from(path)
    } else {
        // rustc pide el enlazador por nombre (`wild-soso`), no por ruta.
        buscar_en_path(path, &env_block, &raiz, &capas, &montajes)?
    };
    // El ejecutable es una ruta virtual del hijo: dentro de un contenedor se
    // busca en su árbol por capas (escritura, luego de arriba abajo), nunca
    // en el del sistema.
    let virtual_ejecutable = path::follow_links(&raiz,&capas,&montajes,"/",&ejecutable,true,false)?;
    let ejecutable=virtual_ejecutable.clone();
    let ejecutable = if let Some(real) = path::en_volumen(&montajes, &virtual_ejecutable) {
        real
    } else if raiz.is_empty() {
        ejecutable
    } else if capas.is_empty() {
        path::abs_path_raiz(&raiz, "/", &ejecutable)?
    } else {
        let (real, _) = capas::buscar(&raiz, &capas, &virtual_ejecutable)?;
        real
    };
    // Resolver el ELF antes de mover fds del padre: un ENOENT no debe
    // vaciar stdin de sosh (Linux copia la tabla; el exec fallido no la toca).
        let ino = crate::vfs::resolve(&ejecutable).map_err(crate::task::syscall::fs_errno)?;
        let st = crate::vfs::stat_inode(ino).map_err(crate::task::syscall::fs_errno)?;
        (ino, st.size.get())
    };
    let needs_parent = !stdio.iter().all(|&f| abi::stdio_es_centinela(f));
    if needs_parent && current_pid() == 0 {
        return Err(-abi::EINVAL);
    }
    // El directorio pedido se resuelve contra el del padre si es relativo, y
    // **tiene que existir**: lanzar al hijo en otro sitio porque el pedido no
    // estaba sería la clase de sorpresa que se paga tarde. Con raíz nueva, el
    // cwd del padre no significa nada dentro: la base es la `/` del hijo.
    let base_cwd = if nueva_raiz { "/" } else { cwd_padre.as_str() };
    let (cwd,cwd_v12) = match cwd_pedido {
        requested if prepared_overlay.is_some()=>{
            let requested=requested.unwrap_or("/");
            let abs=if requested.starts_with('/') {String::from(requested)}else{alloc::format!("/{requested}")};
            let (ino,canonical)=v12_io::prepared_overlay_directory(prepared_overlay.as_ref().unwrap(),
                credentials_padre.child(),&abs)?;
            (canonical,Some(ino))
        },
        None => (String::from(base_cwd),if nueva_raiz {None} else {cwd_v12_padre}),
        Some(p) if (v12_scope.is_some() || (contenedor_padre==0 && !nueva_raiz && raiz.is_empty()))
            && (capas.is_empty() || v12_layered) && montajes.is_empty() && v12_io::mounted()
            && (v12_io::reserved(p) || (!p.starts_with('/') && v12_io::reserved(base_cwd))) => {
            let joined=alloc::format!("{}/{}",base_cwd.trim_end_matches('/'),p);
            let request=if !p.starts_with('/') && cwd_v12_padre.is_some() && !nueva_raiz {
                v12_io::PathRequest::Relative {ino:cwd_v12_padre.unwrap(),
                    hint:v12_io::path(base_cwd).ok_or(-abi::EINVAL)?,tail:p}
            } else {
                v12_io::PathRequest::Absolute(v12_io::path(if p.starts_with('/') {p} else {&joined}).ok_or(-abi::EINVAL)?)
            };
            let (ino,canonical)=v12_io::directory_path_as(request,credentials_padre.child(),v12_scope)?;
            (canonical,Some(ino))
        }
        Some(p) => {
            // `abs_path` es el mismo normalizador que usa `resolve_user_path`:
            // una ruta relativa se resuelve contra el cwd del **padre**, que es
            // lo que espera quien llama.
            let abs = path::abs_path(base_cwd, p)?;
            let real = if let Some(real) = path::en_volumen(&montajes, &abs) {
                real
            } else if capas.is_empty() {
                path::abs_path_raiz(&raiz, "/", &abs)?
            } else if raiz.is_empty() {
                abs.clone()
            } else {
                capas::buscar(&raiz, &capas, &abs).map(|(r, _)| r)?
            };
            let ino = crate::vfs::resolve(&real).map_err(|_| -abi::ENOENT)?;
            let st = crate::vfs::stat_inode(ino).map_err(|_| -abi::ENOENT)?;
            if st.file_type != sosofs::layout::FT_DIR {
                return Err(-abi::ENOTDIR);
            }
            (abs,None)
        }
    };
    let (parent_pgid, parent_sid, parent_console) = {
        let procs = PROCS.lock();
        procs
            .iter()
            .find(|p| p.pid == parent)
            .map(|p| (p.pgid, p.sid, Some(p.console)))
            .unwrap_or((0, 0, None))
    };
    // Inherited TTY sentinels must not reopen an absent descriptor in a
    // confined caller (notably a detached container on the serial console).
    let mut stdio = stdio;
    if contenedor_padre != 0 && entrar.is_none() {
        with_current(|p| {
            for (i, spec) in stdio.iter_mut().enumerate().take(3) {
                if *spec == abi::FD_INHERIT_TTY
                    && !matches!(p.fds.get(i).and_then(|f| f.as_ref()), Some(Fd::Tty)) {
                    *spec = abi::FD_CLOSED;
                }
            }
        });
    }
    let cruce = if nueva_raiz || entrar.is_some() {
        // ContainerAdmin was checked above and is checked again under PROCS.
        syscall::CruceRaiz::Si { ro: inodos_solo_lectura(&montajes),
            v12_output: v12_io::containers_enabled() }
    } else { syscall::CruceRaiz::No };
    let mut stdio_fds = syscall::build_child_fds(stdio, &cruce)?;
    let space = AddrSpace::new().ok_or(-abi::ENOMEM)?;
    // Native shared objects are resolved in the child's root and layer view.
    // The pinned service admits only the exact host-built dependency bytes.
    // The native linker requests transitive dependencies through this same
    // closure before the process receives its display capability.
    let desktop_dso_rejected = core::cell::Cell::new(false);
    let fetch_library = |name: &str| -> Result<Vec<u8>, &'static str> {
        if candidate_wm {
            let checked = (|| -> Result<Vec<u8>, &'static str> {
                if name.is_empty() || name.len() > 128 || matches!(name, "." | "..")
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'.'|b'_'|b'-')) {
                    return Err("invalid desktop DSO basename");
                }
                let manifest = option_env!("SOSO_V12_WM_DSOS").ok_or("missing desktop DSO manifest")?;
                let mut expected = None;
                for line in manifest.lines() {
                    let (key,digest) = line.split_once('=').ok_or("invalid desktop DSO manifest")?;
                    if key == name {
                        if expected.replace(digest).is_some() { return Err("duplicate desktop DSO digest"); }
                    }
                }
                let expected = expected.ok_or("desktop DSO not pinned")?;
                let path = alloc::format!("/lib/{name}");
                let bytes = v12_io::load_executable(&path,credentials_padre.child(),v12_scope)
                    .map_err(|_|"desktop DSO denied or absent")?;
                if bytes.len() > 16*1024*1024
                    || elf::linux::marked(&bytes) || elf::has_interp(&bytes)
                    || !elf::is_pie(&bytes)
                    || soso_update_core::hex_sha256(&bytes) != expected {
                    return Err("desktop DSO digest or format mismatch");
                }
                crate::println!("V12_DESKTOP_TEST_DSO_VERIFIED {name}");
                Ok(bytes)
            })();
            if checked.is_err() {
                desktop_dso_rejected.set(true);
                crate::println!("V12_DESKTOP_TEST_DSO_REJECTED");
            }
            return checked;
        }
        let abs = if name.starts_with('/') { String::from(name) } else { alloc::format!("/lib/{name}") };
        if let Some(candidate)=prepared_overlay.as_ref() {
            return v12_io::prepared_overlay_executable(candidate,credentials_padre.child(),&abs)
                .map_err(|_|"v12 prepared overlay DSO denied or stale");
        }
        if v12_data.is_some() {
            return v12_io::load_executable(&abs, credentials_padre.child(),v12_scope).map_err(|_| "v12 DSO denied or absent");
        }
        let abs=path::follow_links(&raiz,&capas,&montajes,"/",&abs,true,false).map_err(|_|"DSO link resolution")?;
        let real = if let Some(real) = path::en_volumen(&montajes, &abs) {
            real
        } else if capas.is_empty() {
            path::abs_path_raiz(&raiz, "/", &abs).map_err(|_| "ruta DSO inválida")?
        } else if raiz.is_empty() {
            abs
        } else {
            capas::buscar(&raiz, &capas, &abs).map_err(|_| "DSO ausente")?.0
        };
        let ino = crate::vfs::resolve(&real).map_err(|_| "DSO ausente")?;
        let st = crate::vfs::stat_inode(ino).map_err(|_| "stat DSO")?;
        if st.file_type == sosofs::layout::FT_DIR || st.size.get() > 16 * 1024 * 1024 {
            return Err("DSO inválido o demasiado grande");
        }
        crate::vfs::read_file(ino).map_err(|_| "lectura DSO")
    };
    let (ctx, brk, tls_base) = if let Some(data) = v12_data.as_ref() {
        // Linux exec/fork and mmap are separate integration gates.
        space.set_v12_executable();
        if elf::linux::marked(data) {
            // The interpreter comes from the child's own root, with the same
            // execute check as the program.
            elf::linux::spawn(&space,data,argv,&env_block,credentials_padre.child(), &fetch_library).map_err(|_|-abi::EINVAL)?
        } else {
            match spawn_into_linked(&space, data, argv, &fetch_library) {
                Err(_) if candidate_wm && desktop_dso_rejected.get() => return Err(-abi::EACCES),
                result => result?,
            }
        }
    } else if file_size > abi::LAZY_FILE_THRESHOLD {
        let head_len = core::cmp::min(file_size as usize, 65536);
        let mut head = alloc::vec![0u8; head_len];
        crate::vfs::read_file_range(ino, 0, head_len, &mut head)
            .map_err(crate::task::syscall::fs_errno)?;
        if elf::linux::marked(&head) || elf::is_pie(&head) || elf::has_interp(&head) {
            // Límite explícito hasta disponer de relocaciones sobre el mapa lazy.
            if file_size > 16 * 1024 * 1024 {
                return Err(-abi::EINVAL);
            }
            let data = crate::vfs::read_file(ino).map_err(crate::task::syscall::fs_errno)?;
            if elf::linux::marked(&data) {
                elf::linux::spawn(&space,&data,argv,&env_block,if nueva_raiz || contenedor_padre != 0 { credentials_padre.confined() } else { credentials_padre.child() },&fetch_library).map_err(|_|-abi::EINVAL)?
            } else { spawn_into_linked(&space, &data, argv, &fetch_library)? }
        } else {
            let r = elf::load_lazy(&space, &head, ino, file_size).map_err(|e| {
                crate::println!("spawn: elf inválido: {e}");
                -abi::EINVAL
            })?;
            space.retener_elf(ino);
            let (entry, brk, tls) = r;
            for va in (STACK_TOP - STACK_SIZE..STACK_TOP).step_by(4096) {
                space.ensure_mapped(va).ok_or(-abi::ENOMEM)?;
            }
            let args_va = argv::write_stack(&space, argv).ok_or(-abi::ENOMEM)?;
            let ctx = Context {
                rip: entry,
                rsp: args_va.0 - 16,
                rflags: 0x202,
                rdi: args_va.0,
                rsi: args_va.1,
                ..Context::default()
            };
            (ctx, brk, tls)
        }
    } else {
        let data = crate::vfs::read_file(ino).map_err(crate::task::syscall::fs_errno)?;
        if elf::linux::marked(&data) {
            elf::linux::spawn(&space,&data,argv,&env_block,if nueva_raiz || contenedor_padre != 0 { credentials_padre.confined() } else { credentials_padre.child() },&fetch_library).map_err(|_|-abi::EINVAL)?
        } else { spawn_into_linked(&space, &data, argv, &fetch_library)? }
    };
    let pid = allocate_pid()?;
    // Identidad en el contenedor (C1). Sin raíz nueva se hereda entera,
    // topes incluidos, y la vista sigue: el pid de vista es el siguiente
    // libre dentro del contenedor. Con raíz nueva nace contenedor: su id
    // es este pid real y su vista es 1; si el llamante pidió topes
    // (`mem_tope_paginas`/`cpu_pct` no cero) mandan los suyos, y si no, la
    // herencia (un socker dentro de un contenedor que lanza otro hereda
    // los del exterior).
    // Red propia (C7): con raíz nueva manda `red=propia`; sin él, un
    // contenedor anidado hereda la red del padre (como la IP). La dirección
    // de la subred la da el kernel a partir del pid de la semilla: no hay
    // alias en la interfaz, así que la LAN no la ve.
    let (contenedor, pid_vista, mem_tope, cpu, disco_tope, ip_cont, nombre_cont, red_propia, publicados, publicados_udp) = if nueva_raiz {
        let red = red_propia_pedida || (ip_pedida == [0; 4] && red_padre);
        let ip = if red_propia_pedida && ip_pedida != [0; 4] {
            // La dirección la elige el cliente (derivada del nombre, estable
            // entre lanzamientos): tiene que ser 10/8 y el `.2` de un /30.
            if ip_pedida[0] != 10 || ip_pedida[3] & 3 != 2 {
                return Err(-abi::EINVAL);
            }
            ip_pedida
        } else if red_propia_pedida {
            crate::net::ip_de_red(pid)
        } else if ip_pedida != [0; 4] {
            ip_pedida
        } else {
            ip_padre
        };
        (
            pid,
            1,
            if mem_tope_paginas != 0 { mem_tope_paginas } else { mem_tope_padre },
            if cpu_pct != 0 { cpu_pct } else { cpu_padre },
            if disco_tope_bytes != 0 { disco_tope_bytes } else { disco_padre },
            ip,
            if !nombre_pedido.is_empty() { String::from(nombre_pedido) } else { nombre_padre.clone() },
            red,
            publicados_pedidos.to_vec(),
            publicados_udp_pedidos.to_vec(),
        )
    } else if contenedor_padre != 0 {
        let vista = 0; // se asigna al insertar en PROCS
        (
            contenedor_padre,
            vista,
            mem_tope_padre,
            cpu_padre,
            disco_padre,
            ip_padre,
            nombre_padre.clone(),
            red_padre,
            publicados_padre.clone(),
            publicados_udp_padre.clone(),
        )
    } else {
        (0, 0, 0, 0, 0, [0; 4], String::new(), false, Vec::new(), Vec::new())
    };
    let vida_red = if nueva_raiz && ip_cont != [0; 4] {
        let vida = alloc::sync::Arc::new(());
        crate::net::registrar_red_contenedor(ip_cont, pid, &nombre_cont, red_propia, &vida, servicio, redes)?;
        Some(vida)
    } else {
        vida_red_padre
    };
    let presupuesto_cpu = if cpu > 0 {
        // Arranca con el presupuesto de la ventana corriente ya descontado
        // lo transcurrido de ella: si no, un contenedor que nace al final de
        // una ventana correría gratis hasta la siguiente.
        let transcurrido = (crate::arch::pit::uptime_ms() % VENTANA_CPU_MS) as u32;
        presupuesto_cpu_total(cpu)
            .saturating_sub(transcurrido)
            .max(1)
    } else {
        0
    };
    // Con raíz nueva el proceso es la semilla del contenedor: nace como
    // líder de su propio grupo y sesión. Así su árbol comparte un `pgid`
    // propio que `socker parar` puede matar entero (C1) sin tocar al grupo
    // de la shell que lo lanzó, y Ctrl-C sobre su consola no le cae a nadie
    // más. Sin raíz nueva se hereda, como hasta ahora.
    let new_pty_session = matches!(console, Console::Pty(_)) && parent_console != Some(console);
    let (pgid, sid) = if new_pty_session {
        (pid, pid)
    } else if let Some((semilla, sonda)) = entrar {
        // Las sondas forman un grupo cancelable al vencer el
        // plazo, incluidos los hijos de CMD-SHELL.
        let grupo = if sonda { pid } else { semilla };
        (grupo, semilla)
    } else if parent == 0 || nueva_raiz {
        (pid, pid)
    } else {
        (parent_pgid, parent_sid)
    };
    space.fijar_brk(brk);
    let mut fds = TablaFds::nueva(Vec::new());
    // Decide the caller's one-shot request against the exact ELF snapshot. Any
    // failure fails this spawn; it never silently runs without the grant. On
    // a v11 root the child inherits everything already: nothing to decide.
    //
    // Before taking PROCS: hashing the program and checking its signature took
    // seconds on an emulated CPU, and with the table locked every other CPU
    // stopped too, long enough for the desktop to be taken for hung. The caller's
    // credentials it uses are compared again below, under the lock.
    let heredadas = contenedor == 0 && contenedor_padre == 0 && credentials_padre.child_covers(pedidas);
    let decision = (pedidas != 0 && !heredadas).then(|| {
        if candidate_wm || contenedor != 0 || contenedor_padre != 0 {
            Err(-abi::EPERM)
        } else if let Some(data) = v12_data.as_ref() {
            elevacion::decidir(data, pedidas, credentials_padre.uid())
        } else {
            // Only the v12 loader keeps the verified snapshot to hash.
            Err(-abi::EACCES)
        }
    });
    let mut procs = PROCS.lock();
    // Validate the terminal capability again after ELF loading. A
    // concurrently closed/recycled master cannot admit a late slave.
    if let Console::Pty(slot) = console {
        if !pty::accepting_slave(slot) || (new_pty_session
            && !procs.iter().any(|p| p.pid == parent && p.fds.iter().flatten()
                .any(|fd| matches!(fd, Fd::PtyMaster(s) if *s == slot)))) {
            return Err(-abi::EACCES);
        }
    }
    if entrar.is_some() && !procs.iter().any(|p| p.pid == contexto
        && !p.kill_pending && !matches!(p.state, State::Zombie(_))) {
        return Err(-abi::ESRCH);
    }
    // A concurrent capability drop must not resurrect the loader's snapshot.
    if contexto != 0 && !procs.iter().any(|p| p.pid == contexto
        && p.credentials == credentials_padre && !p.kill_pending
        && !matches!(p.state, State::Zombie(_))) {
        return Err(-abi::EPERM);
    }
    if parent != 0 && (raiz_pedida.is_some() || entrar.is_some())
        && !procs.iter().any(|p| p.pid == parent
            && p.credentials.allows(p.contenedor, Capability::ContainerAdmin)) {
        return Err(-abi::EPERM);
    }
    if nueva_raiz && prepared_overlay.is_none() {
        if let Some(scope) = v12_scope {
            // The earlier lookup is only a candidate. Revalidate under
            // PROCS and VOLUME so two concurrent spawns cannot admit
            // equal or nested roots. No stdio transfer before admission.
            let roots = live_v12_roots(&procs)?;
            v12_io::validate_namespace_admission(scope, &raiz, credentials_padre, disco_tope_bytes, &roots)?;
        }
    }
    if !container_task_room(&procs, contenedor) { return Err(-abi::EAGAIN); }
    if space.accounted_pages() > memoria_disponible(&procs, contenedor, mem_tope, None) {
        return Err(-abi::ENOMEM);
    }
    let elevada = if let Some(decision) = decision {
        syscall::audit_capability(parent, contenedor, credentials_padre.uid(), pedidas,
            decision.err().unwrap_or(0));
        let nombre = decision?;
        crate::klogln!("capa: {} ({}) recibe {:#x}", path, nombre, pedidas);
        Some(Credentials::boot().delegate(0, credentials_padre.child(), 0, pedidas)
            .ok_or(-abi::EPERM)?)
    } else { None };
    let child_credentials=if let Some(grant) = elevada {
        grant
    } else if candidate_wm {
        if contenedor != 0 { return Err(-abi::EPERM); }
        Credentials::boot().delegate(0,credentials_padre.child(),0,abi::CAP_DISPLAY_INPUT)
            .ok_or(-abi::EPERM)?
    } else if contenedor!=0 {credentials_padre.confined()} else {credentials_padre.child()};
    let desktop_child = cfg!(feature="v12-test-desktop-apps")
        && parent != 0 && parent == V12_WM_PID.load(Ordering::Acquire);
    if desktop_child && (contenedor != 0 || child_credentials != child_credentials.confined()) {
        return Err(-abi::EPERM);
    }
    if candidate_wm && V12_WM_PID.load(Ordering::Acquire) != 0 { return Err(-abi::EBUSY); }
    let source=procs.iter().find(|p|p.pid==parent).and_then(|p|p.space.as_ref().map(|sp|(p,sp.id())));
    let target=sosofs::permissions::DescriptorOwner {process:fds.id(),epoch:space.id(),namespace:contenedor};
    if let Some((parent,_))=source{
        // A spawn cannot escape the parent's resource policy.
        fds.0.1.set(parent.fds.limits());
    }
    let fd_pages=memoria_disponible(&procs,contenedor,mem_tope,None).saturating_sub(space.accounted_pages());
    fds.set_memory_room(if mem_tope==0{u64::MAX}else{fd_pages});
    fds.reserve_free(stdio_fds.slot_count())?;
    if mem_tope!=0 && fds.storage_pages()>fd_pages{return Err(-abi::ENOMEM);}
    stdio_fds.reissue_v12(source,target,child_credentials)?;
    if let Some(candidate)=prepared_overlay.take() {
        // No fallible work after publication: PROCS remains held until
        // the runnable task is inserted. Reject stale generations and
        // restore staged stdio on failure.
        let roots=live_v12_roots(&procs)?;
        v12_io::publish_overlay_spawn(contenedor,candidate,credentials_padre,&roots)?;
    }
    for (index,fd) in stdio_fds.into_fds().into_iter().enumerate(){
        if fd.is_some(){fds.replace_reserved(index,fd);}
    }
    recargar_ventana_cpu(&mut procs, crate::arch::pit::uptime_ms());
    let presupuesto_cpu = if contenedor != 0 && !nueva_raiz {
        procs.iter().find(|p| p.contenedor == contenedor).map(|p| p.presupuesto_cpu)
            .unwrap_or(presupuesto_cpu)
    } else { presupuesto_cpu };
    // El ELF puede haber tardado en cargarse. Asigna la vista bajo el
    // mismo cerrojo que la inserción para no repetirla entre dos exec.
    let pid_vista = if !nueva_raiz && contenedor != 0 {
        siguiente_vista_en(&procs, contenedor, pid_vista_padre)
    } else { pid_vista };
    if candidate_wm {
        // PROCS serializes publication, so this cannot race another grant.
        V12_WM_PID.store(pid,Ordering::Release);
        #[cfg(feature="v12-test-desktop-apps")]
        V12_WM_AS.store(space.id(), Ordering::Release);
    }
    if elevada.is_some() && pedidas & abi::CAP_DISPLAY_INPUT != 0
        && parent == V12_WM_PID.load(Ordering::Acquire) {
        V12_COMP_PID.store(pid, Ordering::Release);
    }
    // Record the child before publication under PROCS. Never inspect a
    // mutable window slot to identify a previously launched process.
    if desktop_child {
        if path == "/bin/sosh" && matches!(console, Console::Pty(_)) {
            let index = V12_WM_PTY_CHILDREN.fetch_add(1,Ordering::Release);
            #[cfg(feature="v12-test-desktop-apps")]
            if index < 2 {
                V12_WM_CHILD_PIDS[index as usize].store(pid, Ordering::Release);
                V12_WM_CHILD_SPACES[index as usize].store(space.id(), Ordering::Release);
            }
            let _ = index;
        }
        if path == "/bin/demo-cliente" {
            let index = V12_WM_CLIENT_CHILDREN.fetch_add(1,Ordering::Release);
            #[cfg(feature="v12-test-desktop-apps")]
            if index == 0 {
                V12_WM_CHILD_PIDS[2].store(pid, Ordering::Release);
                V12_WM_CHILD_SPACES[2].store(space.id(), Ordering::Release);
            }
            let _ = index;
        }
    }
    procs.push(Process {
        credentials: child_credentials,
        pid,
        parent,
        name: String::from(path),
        state: State::Runnable,
        ctx,
        space: Some(space),
        fds,
        console,
        cwd,
        cwd_v12,
        v12_scope,
        raiz,
        capas,
        montajes,
        contenedor,
        pid_vista,
        mem_tope_paginas: mem_tope,
        cpu_pct: cpu,
        disco_tope_bytes: disco_tope,
        ip_contenedor: ip_cont,
        nombre_contenedor: nombre_cont,
        vida_red,
        red_propia,
        publicados,
        publicados_udp,
        presupuesto_cpu,
        fpu: crate::arch::fpu::FpuArea::inicial(),
        kill_pending: false,
        kill_code: 255,
        kill_orphan: false,
        sigint_pendiente: false,
        senales: senal::Estado::nuevo(),
        pgid,
        sid,
        tls_base,
        env: env_block,
        is_thread: false,
        join_uaddr: 0,
        espera: Vec::new(),
    });
    // Set foreground ownership before releasing PROCS. The child cannot
    // run or the master be killed/reused between publication and setup.
    if new_pty_session {
        console.set_fg_pgid(pid);
    }
    drop(procs);
    crate::arch::apic::kick_idle_cpus();
    Ok(pid)
}

/// Un nombre sin `/` se busca en `PATH` del entorno que heredará el hijo.
///
/// Devuelve la ruta **virtual**; la comprobación se hace en la real (`raiz`).
/// Every inode under the read-only volumes in `montajes`, so an inherited
/// writer into one of them can be refused. `None` if a volume cannot be
/// enumerated within the budget: the caller then refuses every writer.
fn inodos_solo_lectura(montajes: &[path::Montaje]) -> Option<alloc::collections::BTreeSet<u64>> {
    const TOPE: usize = 16_384;
    let mut vistos = alloc::collections::BTreeSet::new();
    for m in montajes.iter().filter(|m| m.solo_lectura) {
        let raiz = crate::vfs::resolve(&m.origen).ok()?;
        if crate::vfs::stat_inode(raiz).ok()?.file_type == sosofs::layout::FT_FILE {
            vistos.insert(raiz);
            continue;
        }
        let mut pendientes = alloc::vec![raiz];
        while let Some(dir) = pendientes.pop() {
            if !vistos.insert(dir) { continue; }
            if vistos.len() > TOPE { return None; }
            for (_, ino) in crate::vfs::read_dir(dir).ok()? {
                let st = crate::vfs::stat_inode(ino).ok()?;
                if st.file_type == sosofs::layout::FT_DIR {
                    pendientes.push(ino);
                } else {
                    vistos.insert(ino);
                    if vistos.len() > TOPE { return None; }
                }
            }
        }
    }
    Some(vistos)
}

fn buscar_en_path(name: &str, env: &str, raiz: &str, capas: &[String], montajes: &[path::Montaje]) -> Result<String, i64> {
    let path_var = env
        .split('\n')
        .find_map(|linea| linea.strip_prefix("PATH="))
        .unwrap_or("/bin:/sbin");
    for dir in path_var.split(':') {
        if dir.is_empty() {
            continue;
        }
        let mut candidato = String::new();
        if dir == "/" {
            candidato.push('/');
        } else {
            candidato.push_str(dir.trim_end_matches('/'));
            candidato.push('/');
        }
        candidato.push_str(name);
        if !montajes.is_empty() {
            if let Some(real) = path::en_volumen(montajes, &path::abs_path("/", &candidato)?) {
                if crate::vfs::resolve(&real).is_ok() { return Ok(candidato); }
                continue;
            }
        }
        let existe = if raiz.is_empty() && capas.is_empty() {
            crate::vfs::resolve(&candidato).is_ok()
        } else if !capas.is_empty() {
            path::abs_path(&"/", &candidato)
                .map(|v| capas::buscar(raiz, capas, &v).is_ok())
                .unwrap_or(false)
        } else {
            path::abs_path_raiz(raiz, "/", &candidato)
                .map(|real| crate::vfs::resolve(&real).is_ok())
                .unwrap_or(false)
        };
        if existe {
            return Ok(candidato);
        }
    }
    Err(-soso_abi::ENOENT)
}

/// Crea un hilo: mismo AddrSpace (Arc), pila y entry proporcionados por
/// el usuario. Devuelve el tid (= pid).
pub fn thread_spawn(entry: u64, arg: u64, stack_top: u64, join_uaddr: u64) -> Result<u64, i64> {
    use soso_abi as abi;
    if entry == 0 || stack_top == 0 || stack_top > addrspace::USER_MAX {
        return Err(-abi::EINVAL);
    }
    let parent = current_pid();
    if parent == 0 {
        return Err(-abi::EINVAL);
    }
    let (space, console, cwd, cwd_v12, v12_scope, raiz, capas, montajes, contenedor, pid_vista, mem_tope, cpu, disco_tope, ip_cont, nombre_cont, red_padre, publicados_padre, publicados_udp_padre, vida_red, presupuesto, name, pgid, sid, env, tls_base, fds, senales, credentials) = with_current(|p| {
        let space = p.space.as_ref().ok_or(-abi::ENOMEM)?.clone();
        Ok::<_, i64>((
            space,
            p.console,
            p.cwd.clone(),
            p.cwd_v12,
            p.v12_scope,
            p.raiz.clone(),
            p.capas.clone(),
            p.montajes.clone(),
            p.contenedor,
            p.pid_vista,
            p.mem_tope_paginas,
            p.cpu_pct,
            p.disco_tope_bytes,
            p.ip_contenedor,
            p.nombre_contenedor.clone(),
            p.red_propia,
            p.publicados.clone(),
            p.publicados_udp.clone(),
            p.vida_red.clone(),
            p.presupuesto_cpu,
            p.name.clone(),
            p.pgid,
            p.sid,
            p.env.clone(),
            // El hilo hereda la base FS del padre. Dejarla a 0 hacía que el
            // canario de `-fstack-protector` (`%fs:0x28`) leyera la dirección
            // lineal 0x28: el hilo moría con page fault en 0x28 en cuanto
            // entrara en cualquier función del C de `ring`, y el hilo principal
            // no, lo que parece cualquier cosa menos un problema de TLS.
            p.tls_base,
            p.fds.compartir(),
            p.senales.para_hilo(),
            p.credentials,
        ))
    })?;
    let tid = allocate_pid()?;
    // ABI SysV: en la entrada de una función (como tras un `call`)
    // `rsp % 16 == 8`. El iretq no hace `call`, así que dejamos la pila
    // 8 bytes por debajo del alineado a 16.
    let rsp = (stack_top & !0xFu64).wrapping_sub(8);
    let ctx = Context {
        rip: entry,
        rsp,
        rflags: 0x202,
        rdi: arg,
        ..Context::default()
    };
    // Un solo candado: la vista se calcula contra la tabla ya cogida.
    {
        let mut procs = PROCS.lock();
        if !container_task_room(&procs, contenedor) { return Err(-abi::EAGAIN); }
        // Charge the actual TLS payload and missing tables instead of
        // requiring the former worst-case 257 pages for every thread.
        let available=memoria_disponible(&procs,contenedor,mem_tope,None);
        let tls_base=space.new_thread_tls_budgeted(tid,tls_base,available).ok_or(-abi::ENOMEM)?;
        recargar_ventana_cpu(&mut procs, crate::arch::pit::uptime_ms());
        let presupuesto = procs.iter().find(|p| p.pid == parent)
            .map(|p| p.presupuesto_cpu).unwrap_or(presupuesto);
        let vista = siguiente_vista_en(&procs, contenedor, pid_vista);
        // Refresh under PROCS so a concurrent drop cannot escape into a new thread.
        let credentials = procs.iter().find(|p| p.pid == parent)
            .map(|p| p.credentials).unwrap_or(credentials.confined());
        procs.push(Process {
            credentials,
            pid: tid,
            parent,
            name,
            state: State::Runnable,
            ctx,
            space: Some(space),
            fds,
            console,
            cwd,
            cwd_v12,
            v12_scope,
            raiz,
            capas,
            montajes,
            contenedor,
            pid_vista: vista,
            mem_tope_paginas: mem_tope,
            cpu_pct: cpu,
            disco_tope_bytes: disco_tope,
            ip_contenedor: ip_cont,
            nombre_contenedor: nombre_cont,
            vida_red,
            red_propia: red_padre,
            publicados: publicados_padre.clone(),
            publicados_udp: publicados_udp_padre.clone(),
            presupuesto_cpu: presupuesto,
            fpu: crate::arch::fpu::FpuArea::inicial(),
            kill_pending: false,
            kill_code: 255,
            kill_orphan: false,
            sigint_pendiente: false,
            senales,
            pgid,
            sid,
            tls_base,
            env,
            is_thread: true,
            join_uaddr,
            espera: Vec::new(),
        });
    }
    crate::arch::apic::kick_idle_cpus();
    Ok(tid)
}

fn spawn_into_linked<F>(space: &AddrSpace, data: &[u8], argv: &[String], fetch: F) -> Result<(Context, u64, u64), i64>
where F: FnMut(&str) -> Result<Vec<u8>, &'static str> {
    use soso_abi as abi;
    let loaded = if elf::has_interp(data) {
        elf::load_interpreted(space, data, fetch).map(|(entry, brk, app, meta)| (entry, brk, 0, app, meta))
    } else {
        elf::load_linked(space, data, fetch)
    };
    let (entry, brk, tls_base, init, fini) = loaded.map_err(|e| {
        crate::println!("spawn: elf inválido: {e}");
        -abi::EINVAL
    })?;
    for va in (STACK_TOP - STACK_SIZE..STACK_TOP).step_by(4096) {
        space.ensure_mapped(va).ok_or(-abi::ENOMEM)?;
    }
    let (args_va, args_len) = argv::write_stack(space, argv).ok_or(-abi::ENOMEM)?;
    let ctx = Context {
        rip: entry,
        rsp: args_va - 16,
        rflags: 0x202, // IF=1: sin ella no habría preempción
        rdi: args_va,
        rsi: args_len,
        rdx: init,
        rcx: fini,
        ..Context::default()
    };
    Ok((ctx, brk, tls_base))
}

// ---- salida y bloqueo ----

/// Empaqueta el retorno de wait(): (pid << 8) | código.
pub(crate) fn wait_pack(pid: u64, code: u8) -> u64 {
    (pid << 8) | code as u64
}

/// Termina todos los hilos del espacio de direcciones del proceso actual y sale
/// con `code` (el del proceso, que es el que ve `wait`). Desde un hilo, mata
/// también al hilo líder.
pub fn exit_group(code: u8) -> ! {
    let me = current_pid();
    {
        let mut procs = PROCS.lock();
        let pml4 = procs
            .iter()
            .find(|p| p.pid == me)
            .and_then(|p| p.space.as_ref().map(|s| s.pml4_phys()));
        if let Some(pml4) = pml4 {
            let otros: Vec<(u64, bool)> = procs
                .iter()
                .filter(|p| {
                    p.pid != me
                        && !matches!(p.state, State::Zombie(_))
                        && p.space.as_ref().map(|s| s.pml4_phys()) == Some(pml4)
                })
                .map(|p| (p.pid, p.is_thread))
                .collect();
            for (pid, es_hilo) in otros {
                // Un hilo muere sin avisar a nadie; el líder lleva el código.
                deliver_death(&mut procs, pid, code, es_hilo);
            }
        }
    }
    exit_current(code)
}

/// Termina el proceso actual y no vuelve.
pub fn exit_current(code: u8) -> ! {
    x86_64::instructions::interrupts::disable();
    addrspace::activate_kernel();
    // Only the current CPU can finish a Running task. Keep its process
    // entry and current_pid alive while publishing detached files, so
    // neither the scheduler nor a remote death request can reap it and
    // wait cannot observe completion before the writeback.
    let exiting_pid = current_pid();
    #[cfg(feature = "v12-test-encrypted-root")]
    if exiting_pid == 1 { crate::drivers::encrypted_root::init_finished(code); }
    let exit_files = {
        let mut procs = PROCS.lock();
        let p = procs.iter_mut().find(|p| p.pid == exiting_pid).expect("exit sin proceso");
        syscall::take_exit_files(p)
    };
    syscall::close_exit_files(exiting_pid, exit_files);
    // Shared FD tables, non-Running tasks and all other descriptor kinds
    // retain the established teardown path below.
    let space;
    {
        let mut procs = PROCS.lock();
        let pid = current_pid();
        // Los hijos zombis mueren con él; los vivos pasan a huérfanos.
        procs.retain(|p| !(p.parent == pid && matches!(p.state, State::Zombie(_))));
        dejar_huerfanos(&mut procs, pid);
        let idx = procs.iter().position(|p| p.pid == pid).expect("exit sin proceso");
        let is_thread = procs[idx].is_thread;
        let overlay_namespace=if procs[idx].v12_scope.is_some() {
            procs[idx].contenedor
        }else{0};
        let join_uaddr = procs[idx].join_uaddr;
        let join_pml4 = procs[idx].space.as_ref().map(|s| s.pml4_phys());
        // La pantalla vuelve a la consola también con un `exit` (normal, por
        // fallo con 255 o por pánico con 101). Sólo se soltaba al morir por
        // señal: un escritorio que fallaba dejaba la consola en modo gráfico y
        // el teclado en exclusiva para un proceso muerto, sin salida posible.
        crate::drivers::fb::release_owner_if(pid);
        if is_thread {
            let linux=procs[idx].space.as_ref().is_some_and(|sp|sp.is_linux_abi());
            // Clear a Linux TID while the page tables are protected by PROCS.
            let cleared=linux && join_uaddr!=0 && procs[idx].space.as_ref().is_some_and(|sp|
                sp.write_user(join_uaddr,&0u32.to_le_bytes()).is_some());
            // Complete the native join store before detaching its TLS.
            let joined=!linux && join_uaddr!=0 && procs[idx].space.as_ref().is_some_and(|sp|
                sp.write_user(join_uaddr,&1u32.to_le_bytes()).is_some());
            if let Some(space)=procs[idx].space.as_ref(){space.release_thread_tls(pid);}
            syscall::soltar_fds(&mut procs[idx].fds, pid);
            space = procs.remove(idx).space;
            retire_v12_overlay_if_last(&procs,overlay_namespace);
            crate::arch::percpu::set_current_pid(0);
            drop(procs);
            if cleared || joined {
                if let Some(pml4)=join_pml4{futex::wake(pml4,join_uaddr,1);}
            }
            drop(space);
            schedule();
        }
        // Los cerrojos de `flock` los suelta `soltar_fds` con el último hilo.
        syscall::soltar_fds(&mut procs[idx].fds, pid);
        let parent = procs[idx].parent;
        if despertar_padre(&mut procs, idx, soso_abi::WAIT_EXIT, code) {
            space = procs.remove(idx).space;
        } else if parent != 0 && procs.iter().any(|p| p.pid == parent) {
            // El padre vive pero no espera: zombie hasta su wait().
            let p = &mut procs[idx];
            p.vida_red = None;
            p.state = State::Zombie(code);
            space = p.space.take();
        } else {
            // Huérfano: nadie lo va a reclamar.
            space = procs.remove(idx).space;
        }
        retire_v12_overlay_if_last(&procs,overlay_namespace);
        sigchld_al_padre(&mut procs, parent);
        crate::arch::percpu::set_current_pid(0);
    }
    pty::drenar_cierres();
    // Las páginas de este espacio que sigan en la cola de reclaim ya no sirven
    // (la cola guarda referencias débiles, pero cada entrada muerta ocupa memoria
    // del kernel hasta que alguien la purgue).
    if let Some(sp) = &space {
        crate::mm::reclaim::forget_space(sp);
    }
    drop(space);
    schedule();
}

// User faults and user panics are ordinary task exits, not fatal kernel
// panics. Never force-unlock another CPU's serial, framebuffer, log or USB
// guard. The normal log poll/flush paths retain and persist the messages.

/// Mata el proceso actual por una falta (page fault, GP...).
pub fn kill_current(reason: &str) -> ! {
    let pid = current_pid();
    let name = with_current(|p| p.name.clone());
    crate::println!("task: [{pid}] {name} matado: {reason}");
    exit_current(255);
}

/// Registra una terminación desde el panic handler de userspace, conserva el
/// contexto de pila y vuelve al padre con el código reservado 101.
pub fn panic_current(rip: u64, rsp: u64) -> ! {
    let pid = current_pid();
    let name = with_current(|p| p.name.clone());
    crate::println!("task: panic de usuario [{pid}] {name} rip={rip:#x} rsp={rsp:#x}");
    dump_user_stack_n(rsp, 48);
    exit_current(101);
}

/// Bloquea el proceso actual con el contexto ya volcado en su `ctx`
/// (rax se rellenará al despertar) y cede el control.
///
/// **No vuelve**: lo que siga vivo en la pila de quien llama no se suelta
/// nunca. Un `Vec`, un `Box` o un `AddrSpace` (`current_space`, un `Arc`)
/// tienen que soltarse con `drop` **antes** de llamar aquí. Hasta 2026-12-05
/// `read`, `write`, `esperar`, `read_timeout`, `tcp_connect` y `udp_recv_from`
/// perdían en cada espera su búfer y una referencia al espacio del proceso
/// (que entonces no se liberaba al morir): unas 6700 reservas por cada
/// descarga de 32 MiB por `soso-tls`, hasta llenar la tabla de centinelas
/// del montón y tumbar el kernel.
pub fn block_current(ctx: Context, state: State) -> ! {
    x86_64::instructions::interrupts::disable();
    // No user memory is accessed after this point. Switch away from the
    // old page tables before publishing a state another CPU may reap or run.
    addrspace::activate_kernel();
    let pending = with_current(|p| {
        if p.kill_pending {
            return Some(p.kill_code);
        }
        p.ctx = ctx;
        p.state = state;
        // A caught signal may have arrived after syscall entry but before
        // publication of the sleep. Resolve that race under PROCS.
        if matches!(state, State::LinuxSleeping { .. }) && p.senales.entregables() != 0 {
            senal::interrumpir_bloqueo(p);
        }
        // State and CPU ownership are published under the same PROCS guard.
        crate::arch::percpu::set_current_pid(0);
        None
    });
    if let Some(code) = pending {
        exit_current(code);
    }
    schedule();
}

/// IRQ teclado: despertar al scheduler si hay lectores tty bloqueados.
///
/// **`try_lock`, nunca `lock`.** Esto corre dentro del handler de la IRQ 1, y
/// `with_current`/`with_fd` toman `PROCS` con las interrupciones ABIERTAS en
/// cualquier syscall. Bloquearse aquí a esperar ese mismo candado, en el mismo
/// core que lo tiene tomado, es un interbloqueo duro: la máquina se queda
/// clavada **en la primera tecla** que se pulse mientras haya una syscall en
/// vuelo. Costó un arranque en placa real (2026-08-16) y no se ve en QEMU
/// porque allí las pruebas entran por SSH y la IRQ 1 no llega a dispararse.
///
/// Si el candado está ocupado se manda el IPI igual: despertar al scheduler de
/// más no cuesta nada (da una vuelta y vuelve a dormirse) y perder el aviso sí
/// dejaría una tecla sin atender.
pub fn kick_if_tty_waiting() {
    let need = match PROCS.try_lock() {
        Some(procs) => procs.iter().any(|p| match p.state {
            State::WaitingTty { .. } => true,
            State::WaitingEventos { .. } =>
                p.espera.iter().any(|(_, f)| matches!(f, espera::Fuente::Consola(_))),
            _ => false,
        }),
        None => true,
    };
    if need {
        crate::arch::apic::send_ipi(crate::arch::apic::id(), crate::arch::apic::RESCHED_VECTOR);
        crate::arch::apic::kick_idle_cpus();
    }
}

/// Despierta al scheduler de este core (Ctrl-C, etc.). El IPI de resched
/// solo saca del `hlt`; con un proceso en ring 3 hace falta el timer LAPIC
/// para desalojarlo y entonces `poll_pending_tty_signals` entrega el SIGINT.
pub fn kick_scheduler() {
    crate::arch::apic::send_ipi(crate::arch::apic::id(), crate::arch::apic::RESCHED_VECTOR);
    crate::arch::apic::kick_idle_cpus();
}

// ---- scheduler ----

/// Punto de entrada del scheduler: resetea la pila (la de ESTE core) y no
/// vuelve jamás. `block_current`/`exit_current`/etc. llaman aquí desde
/// cualquier core (p. ej. un proceso bloqueándose en un AP) — despachar al
/// landing equivocado saltaría a la pila de la BSP mientras esta puede
/// estar en uso a la vez: corrupción garantizada, no solo posible. Este era
/// el bug real detrás de las caídas intermitentes al activar el scheduler
/// multicore: todo lo demás (percpu, TSS, timer/syscall de los APs) estaba
/// bien, pero `schedule()` seguía yendo siempre al landing de la BSP.
pub fn schedule() -> ! {
    if crate::arch::percpu::cpu_index() == 0 {
        unsafe { schedule_landing() }
    } else {
        unsafe { ap_schedule_landing() }
    }
}

#[unsafe(naked)]
unsafe extern "C" fn schedule_landing() -> ! {
    naked_asm!(
        "cli",
        "lea rsp, [rip + {kstack}]",
        "add rsp, {size}",
        // KSTACK top está alineado a 16 (rsp%16==0). schedule_inner se
        // alcanza con `jmp`, no con `call`, así que emulamos el estado
        // post-call (rsp%16==8) restando 8; si no, los spills SSE de la
        // cripto (movaps) fallan con #GP por pila desalineada.
        "sub rsp, 8",
        "jmp {inner}",
        kstack = sym gdt::KSTACK,
        size = const gdt::KSTACK_SIZE,
        inner = sym schedule_inner,
    )
}

/// Punto de entrada del scheduler para un AP: como `schedule_landing` pero
/// con la pila de ESTE core (vía GS, no un símbolo fijo — cada AP tiene la
/// suya, `gdt::kstack_top_for`/`arch::percpu`). Reutiliza `schedule_inner`
/// tal cual: el reparto de procesos ya es multicore-seguro (lock de
/// `PROCS`, `State::Running`, `CURRENT_PID`/timeslice per-CPU).
#[unsafe(naked)]
unsafe extern "C" fn ap_schedule_landing() -> ! {
    naked_asm!(
        "cli",
        "mov rsp, gs:[{kstack}]",
        "sub rsp, 8",
        "jmp {inner}",
        kstack = const crate::arch::percpu::OFF_KSTACK_TOP,
        inner = sym schedule_inner,
    )
}

/// Llamada una vez por un AP tras terminar su arranque: entra en el
/// scheduler multicore y no vuelve jamás.
pub fn ap_enter_scheduler() -> ! {
    unsafe { ap_schedule_landing() }
}

extern "C" fn schedule_inner() -> ! {
    loop {
        // Solo la BSP atiende la red y cae al kernel-shell si no quedan
        // procesos: es la consola local, y net::poll ya usa try_lock (un
        // AP que también llamara aquí solo desperdiciaría ciclos).
        let es_bsp = crate::arch::percpu::cpu_index() == 0;
        crate::drivers::diag_entrada::pasada(crate::arch::percpu::cpu_index());
        if es_bsp {
            if cfg!(feature="v12-test-desktop") {
                let code = V12_WM_EXIT.swap(0,Ordering::AcqRel);
                if code != 0 {
                    if V12_WM_PRESENTED.load(Ordering::Acquire) {
                        crate::println!("V12_DESKTOP_TEST_FRAME_PRESENTED");
                    }
                    if cfg!(feature="v12-test-desktop-apps") {
                        crate::println!("V12_DESKTOP_TEST_CHILDREN pty={} client={}",
                            V12_WM_PTY_CHILDREN.load(Ordering::Acquire),
                            V12_WM_CLIENT_CHILDREN.load(Ordering::Acquire));
                    }
                    crate::println!("V12_DESKTOP_TEST_EXIT code={}",code-1);
                    if crate::drivers::fb::framebuffer_owner() == 0
                        && !crate::drivers::fb::graphics_mode() {
                        crate::println!("V12_DESKTOP_TEST_FB_RELEASED");
                    }
                }
            }
            // Centinela: nadie debería escribir por encima de la cima de
            // KSTACK. Se comprueba aquí porque es el sitio por el que se pasa
            // constantemente y está a profundidad conocida (`schedule_inner`
            // arranca en la cima), así que el aviso sale cerca del culpable.
            // Aviso de DF anotado desde una IRQ (ver `irq::anotar_df`): se
            // saca aquí, fuera del handler, donde imprimir es seguro.
            if let Some((rip, cs)) = crate::arch::irq::df_pendiente() {
                crate::println!(
                    "!!! DF=1 al entrar por IRQ: cs={cs:#x} rip={rip:#x} \
                     ({})",
                    if cs & 3 == 3 { "ring 3" } else { "ring 0" }
                );
            }
            if let Some(off) = crate::arch::gdt::guarda_sobre_kstack_rota() {
                static AVISADO: core::sync::atomic::AtomicBool =
                    core::sync::atomic::AtomicBool::new(false);
                if !AVISADO.swap(true, core::sync::atomic::Ordering::Relaxed) {
                    let rsp: u64;
                    unsafe { core::arch::asm!("mov {}, rsp", out(reg) rsp) };
                    crate::println!(
                        "!!! guarda: escrito {off:#x} B por encima de la cima de KSTACK \
                         (cima={:#x}, rsp ahora={rsp:#x})",
                        crate::arch::gdt::kstack_top().as_u64()
                    );
                }
            }
            crate::net::poll();
            #[cfg(feature = "drv-live-disk")]
            crate::drivers::fatlog::poll();
            crate::drivers::logfs::poll();
            #[cfg(feature = "v12-encrypted-root")]
            crate::drivers::encrypted_root::poll();
            #[cfg(feature = "lxdde")]
            crate::lxdde::poll();
            #[cfg(feature = "lxdde")]
            crate::net::wifi_wpa::mantener();
            // La MSI-X del xHCI entrega el HID. Este sondeo cubre el caso en
            // que el candado del controlador falló y sosh está en WaitingTty.
            // PROCS aún no está cogido: poll_devices despierta con try_lock.
            crate::drivers::kbd::poll_devices();
            // Conexión y desconexión USB en caliente (cada 250 ms; enumerar
            // un dispositivo recién enchufado sí tarda, cientos de ms).
            #[cfg(feature = "drv-usb")]
            crate::drivers::usb_storage::poll_hotplug();
            crate::drivers::diag_entrada::quizas_volcar();
        }
        syscall::drenar_fds_aplazados();
        pty::drenar_cierres();
        crate::mm::reclaim::drain_retired();
        x86_64::instructions::interrupts::disable();
        drain_one_file_death();
        let now = crate::arch::pit::uptime_ms();
        let mut procs = PROCS.lock();

        poll_pending_tty_signals(&mut procs);
        vencer_alarmas(&mut procs, now);
        // El vigilante apunta el disparo desde el temporizador, donde no se
        // puede imprimir; aquí ya estamos en contexto de proceso.
        if crate::drivers::fb::take_vigilante_salto() {
            crate::println!(
                "fb: el dueño de la pantalla no dio señales de vida; se cierra y vuelve la consola"
            );
        }

        // Recoger zombis huérfanos
        // cliente cerró). No liberar el AddrSpace si el pid sigue en
        // ejecución en algún core (race kill_pid → UAF).
        if procs.iter().any(|p| p.parent == 0 && matches!(p.state, State::Zombie(_))) {
            addrspace::activate_kernel();
            let mut i = 0;
            while i < procs.len() {
                if procs[i].parent == 0
                    && matches!(procs[i].state, State::Zombie(_))
                    && !crate::arch::percpu::pid_en_ejecucion(procs[i].pid)
                {
                    let muerto = procs.remove(i).space;
                    if let Some(sp) = &muerto {
                        crate::mm::reclaim::forget_space(sp);
                    }
                    drop(muerto);
                } else {
                    i += 1;
                }
            }
        }

        #[cfg(feature="v12-test-desktop-apps")]
        if es_bsp && V12_WM_CLEANUP_PENDING.load(Ordering::Acquire)
            && v12_desktop_resources_released(&procs) {
            V12_WM_CLEANUP_PENDING.store(false, Ordering::Release);
            // Print outside PROCS: serial diagnostics must not acquire
            // another device lock while holding the process table.
            drop(procs);
            crate::println!("V12_DESKTOP_TEST_CLEANUP_OK");
            continue;
        }

        if procs.is_empty() {
            drop(procs);
            crate::arch::percpu::set_current_pid(0);
            addrspace::activate_kernel();
            if es_bsp {
                x86_64::instructions::interrupts::enable();
                crate::println!("task: no quedan procesos");
                crate::kshell::run();
            }
            // Un AP sin procesos que repartir: igual que "nada listo todavía".
            x86_64::instructions::interrupts::enable_and_hlt();
            continue;
        }

        // Despertares: temporizadores vencidos y lectores de tty con datos.
        for p in procs.iter_mut() {
            let due = match p.state {
                State::Sleeping(t) => now >= t,
                State::LinuxSleeping { deadline_ns, .. } =>
                    now.saturating_mul(1_000_000) >= deadline_ns,
                _ => false,
            };
            if due {
                p.state = State::Runnable;
                p.ctx.rax = 0;
            }
        }
        // Futex con plazo vencido (T73): se despierta con -ETIMEDOUT, que es
        // lo que distingue «expiró» de «me despertaron» (rax = 0).
        //
        // No hay cola auxiliar: cambiar el estado retira la espera.
        for p in procs.iter_mut() {
            if let State::WaitingFutex { deadline_ms, .. } = p.state
                && deadline_ms != 0
                && now >= deadline_ms
            {
                p.state = State::Runnable;
                p.ctx.rax = (-soso_abi::ETIMEDOUT) as u64;
            }
        }
        // Despertar a cada lector de tty cuya consola ya tenga datos, o al que
        // se le venció el plazo de `read_timeout` (EAGAIN, como en pipe/socket).
        for i in 0..procs.len() {
            if let State::WaitingTty { buf, len, .. } = procs[i].state
                && procs[i].console.has_input()
            {
                // The copy uses the explicit AddrSpace via its physical
                // mapping, not the current CR3. Never borrow a task's CR3
                // merely to poll a blocked descriptor.
                // Y revalidar el rango, igual que en pipe y socket: se comprobó al
                // entrar en la syscall, pero otro hilo pudo desmapearlo durante la
                // espera y `tty_read_into` escribe con un puntero pelado.
                if !procs[i].space.as_ref().unwrap().range_ok(buf, len, true) {
                    procs[i].ctx.rax = (-soso_abi::EFAULT) as u64;
                    procs[i].state = State::Runnable;
                    continue;
                }
                let console = procs[i].console;
                // El espacio se presta sólo para la copia: el `match` de abajo
                // vuelve a tocar `procs[i]`. `tty_read_into` copia con
                // `copy_to_space`, no con `copy_to_user`, porque `PROCS` ya
                // está cogido aquí.
                let leido = {
                    let espacio = procs[i].space.as_ref().unwrap();
                    tty_read_into(console, espacio, buf, len)
                };
                match leido {
                    LecturaTty::Datos(n) => {
                        procs[i].ctx.rax = n;
                        procs[i].state = State::Runnable;
                    }
                    LecturaTty::Eof => {
                        procs[i].ctx.rax = 0;
                        procs[i].state = State::Runnable;
                    }
                    LecturaTty::Nada => {}
                }
            } else if let State::WaitingTty { deadline_ms, .. } = procs[i].state
                && deadline_ms != 0
                && now >= deadline_ms
            {
                procs[i].ctx.rax = (-soso_abi::EAGAIN) as u64;
                procs[i].state = State::Runnable;
            }
        }
        // Despertar lectores/escritores de pipe cuando haya datos, espacio o EOF.
        // SIGPIPE se manda al acabar el recorrido: puede retirar procesos.
        let mut sigpipe: Vec<u64> = Vec::new();
        for i in 0..procs.len() {
            if let State::WaitingPipe {
                pipe_id,
                buf,
                len,
                write,
                deadline_ms,
            } = procs[i].state
            {
                // El plazo se mira antes que nada: vencido, se contesta EAGAIN
                // igual que en el camino TCP. «Todavía no hay datos» y «el otro
                // extremo cerró» siguen siendo cosas distintas (0 es EOF).
                if deadline_ms != 0 && crate::arch::pit::uptime_ms() >= deadline_ms {
                    procs[i].ctx.rax = (-soso_abi::EAGAIN) as u64;
                    procs[i].state = State::Runnable;
                    continue;
                }
                // Revalidar el rango del usuario: se comprobó al entrar en la
                // syscall, pero otro hilo del proceso pudo hacer `munmap` mientras
                // este estaba bloqueado, y aquí el kernel copia sin red. Se usa
                // `AddrSpace::range_ok`, que no toma candados (ya tenemos PROCS).
                if !procs[i]
                    .space
                    .as_ref()
                    .unwrap()
                    .range_ok(buf, len, !write)
                {
                    procs[i].ctx.rax = (-soso_abi::EFAULT) as u64;
                    procs[i].state = State::Runnable;
                    continue;
                }
                if write {
                    let escrito = {
                        let espacio = procs[i].space.as_ref().unwrap();
                        pipe_wake_write(pipe_id, espacio, buf, len)
                    };
                    match escrito {
                        Ok(n) if n > 0 => {
                            procs[i].ctx.rax = n;
                            procs[i].state = State::Runnable;
                        }
                        Err(e) => {
                            procs[i].ctx.rax = e as u64;
                            procs[i].state = State::Runnable;
                            if e == -soso_abi::EPIPE {
                                sigpipe.push(procs[i].pid);
                            }
                        }
                        _ => {}
                    }
                } else {
                    let n = {
                        let espacio = procs[i].space.as_ref().unwrap();
                        pipe_wake_read(pipe_id, espacio, buf, len)
                    };
                    if n > 0 || pipe::write_closed(pipe_id) {
                        procs[i].ctx.rax = n;
                        procs[i].state = State::Runnable;
                    }
                }
            }
        }
        for pid in sigpipe {
            signal_one(&mut procs, pid, soso_abi::SIGPIPE as u8);
        }
        espera::despertar(&mut procs, now);
        // `flock` esperando: se reintenta en cada vuelta. Quien suelta un
        // cerrojo despierta a los cores dormidos (`cerrojo::avisar`).
        for p in procs.iter_mut() {
            if let State::WaitingFlock { ino, dueno, exclusivo } = p.state
                && cerrojo::tomar(ino, dueno, exclusivo)
            {
                p.ctx.rax = 0;
                p.state = State::Runnable;
            }
        }
        // Datagramas UDP esperados.
        for i in 0..procs.len() {
            let State::WaitingUdp { slot, buf, len, io, deadline_ms } = procs[i].state else {
                continue;
            };
            if deadline_ms != 0 && now >= deadline_ms {
                procs[i].ctx.rax = (-soso_abi::EAGAIN) as u64;
                procs[i].state = State::Runnable;
                continue;
            }
            let r = {
                let espacio = procs[i].space.as_ref().unwrap();
                crate::net::udp_try_recv(slot, espacio, buf, len, io, false)
            };
            match r {
                Ok(None) => {}
                Ok(Some(n)) => {
                    procs[i].ctx.rax = n;
                    procs[i].state = State::Runnable;
                }
                Err(e) => {
                    procs[i].ctx.rax = e as u64;
                    procs[i].state = State::Runnable;
                }
            }
        }
        // Despertar operaciones TCP bloqueantes.
        for i in 0..procs.len() {
            if let State::WaitingSocket {
                slot,
                buf,
                len,
                write,
                accept,
                connect,
                result_fd,
                deadline_ms,
            } = procs[i].state
            {
                // A shared descriptor table can change while a thread sleeps.
                // Do not return or close a replacement descriptor on wakeup.
                if (connect || accept)
                    && !matches!(procs[i].fds.get(result_fd as usize).and_then(|fd| fd.as_ref()), Some(Fd::Tcp { slot: s }) if *s == slot)
                {
                    procs[i].ctx.rax = (-soso_abi::EBADF) as u64;
                    procs[i].state = State::Runnable;
                    continue;
                }
                let now = crate::arch::pit::uptime_ms();
                if deadline_ms != 0 && now >= deadline_ms {
                    if connect {
                        syscall::defer_close_tcp_fd(&mut procs[i], result_fd, slot);
                    }
                    procs[i].ctx.rax = (-soso_abi::EAGAIN) as u64;
                    procs[i].state = State::Runnable;
                    continue;
                }
                if accept {
                    // Do not dequeue a child if it cannot be installed.
                    let available=memoria_disponible(&procs,procs[i].contenedor,procs[i].mem_tope_paginas,None);
                    procs[i].fds.set_memory_room(available);
                    if procs[i].fds.reserve_free(1).is_err() {
                        procs[i].ctx.rax = (-soso_abi::EMFILE) as u64;
                        procs[i].state = State::Runnable;
                        continue;
                    }
                    match crate::net::tcp_accept_wake(slot, procs[i].pid) {
                        Ok(None) => {
                            procs[i].ctx.rax = result_fd;
                            procs[i].state = State::Runnable;
                        }
                        Ok(Some(server_slot)) => {
                            if let Some(fd) =
                                syscall::alloc_fd_for_process(&mut procs[i], Fd::Tcp { slot: server_slot })
                            {
                                procs[i].ctx.rax = fd;
                                procs[i].state = State::Runnable;
                            } else {
                                syscall::defer_uninstalled_tcp(server_slot,procs[i].pid);
                                procs[i].ctx.rax = (-soso_abi::EMFILE) as u64;
                                procs[i].state = State::Runnable;
                            }
                        }
                        Err(e) if e == -soso_abi::EAGAIN => {}
                        Err(e) => {
                            procs[i].ctx.rax = e as u64;
                            procs[i].state = State::Runnable;
                        }
                    }
                } else if connect {
                    if crate::net::tcp_is_connected(slot) {
                        procs[i].ctx.rax = result_fd;
                        procs[i].state = State::Runnable;
                    } else if crate::net::tcp_connect_failed(slot) {
                        // The syscall returns no FD on failure. Release its
                        // hidden FD without taking NET while PROCS is held.
                        syscall::defer_close_tcp_fd(&mut procs[i], result_fd, slot);
                        procs[i].ctx.rax = (-soso_abi::ECONNREFUSED) as u64;
                        procs[i].state = State::Runnable;
                    }
                } else {
                    // Igual que en el pipe: el rango se validó al entrar en la
                    // syscall, pero otro hilo pudo hacer `munmap` durante el
                    // bloqueo, y estas dos ramas copian del/al búfer del usuario.
                    // `accept`/`connect` no tocan memoria y quedan fuera.
                    if !procs[i].space.as_ref().unwrap().range_ok(buf, len, !write) {
                        procs[i].ctx.rax = (-soso_abi::EFAULT) as u64;
                        procs[i].state = State::Runnable;
                        continue;
                    }
                    if write {
                        let escrito = {
                            let espacio = procs[i].space.as_ref().unwrap();
                            crate::net::tcp_try_write(slot, espacio, buf, len)
                        };
                        match escrito {
                            Ok(n) if n > 0 => {
                                procs[i].ctx.rax = n;
                                procs[i].state = State::Runnable;
                            }
                            _ => {}
                        }
                    } else {
                        let leido = {
                            let espacio = procs[i].space.as_ref().unwrap();
                            crate::net::tcp_try_read(slot, espacio, buf, len)
                        };
                        match leido {
                            Ok(n) if n > 0 => {
                                procs[i].ctx.rax = n;
                                procs[i].state = State::Runnable;
                            }
                            // Igual que en `sys_read_timeout`: sólo se
                            // despierta con EOF si **consta** que está cerrado.
                            Ok(0) if crate::net::tcp_cerrado_seguro(slot) => {
                                procs[i].ctx.rax = 0;
                                procs[i].state = State::Runnable;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        entregar_pendientes(&mut procs);
        recargar_ventana_cpu(&mut procs, now);
        if procs.is_empty() {
            continue;
        }

        // Round-robin desde el último elegido. Un contenedor que agotó su
        // cuota en esta ventana no se elige, aunque no haya otro runnable.
        // El temporizador despierta al scheduler para recargar la ventana.
        let n = procs.len();
        let start = RR_NEXT.load(Ordering::Relaxed) % n;
        let elegible = |p: &Process| {
            p.state == State::Runnable
                && !p.senales.detenido
                && !(p.cpu_pct > 0 && p.presupuesto_cpu == 0)
        };
        let pick = (0..n)
            .map(|i| (start + i) % n)
            .find(|&i| elegible(&procs[i]));
        match pick {
            Some(i) => {
                RR_NEXT.store((i + 1) % n, Ordering::Relaxed);
                // Marca "en ejecución": ningún otro core puede volver a
                // elegir este pid mientras esté así (ver doc de `Running`).
                procs[i].state = State::Running;
                crate::arch::percpu::set_current_pid(procs[i].pid);
                remaining().store(TIMESLICE_TICKS, Ordering::Relaxed);
                let ctx = procs[i].ctx.clone();
                procs[i].space.as_ref().expect("runnable sin espacio").activate();
                // Restaurar el estado FPU del proceso justo antes de saltar
                // a usuario (después de esto, nada de SSE en este camino).
                unsafe { crate::arch::fpu::restore(&procs[i].fpu) };
                x86_64::registers::model_specific::FsBase::write(
                    x86_64::VirtAddr::new(procs[i].tls_base),
                );
                drop(procs);
                unsafe { resume_user(&ctx) }
            }
            None => {
                drop(procs);
                crate::arch::percpu::set_current_pid(0);
                // Nada listo: el ejecutor de entropía (solo fixture legacy)
                // corre fuera de IRQ sin bloquear tareas ejecutables.
                if es_bsp {
                    x86_64::instructions::interrupts::enable();
                    #[cfg(feature = "legacy-jitter-qemu-boot")]
                    crate::entropy::mantener();
                }
                // Dormir hasta la próxima interrupción.
                x86_64::instructions::interrupts::enable_and_hlt();
            }
        }
    }
}

/// Alarmas vencidas (`SYS_ALARM`) → SIGALRM.
fn vencer_alarmas(procs: &mut Vec<Process>, now: u64) {
    if !procs.iter().any(|p| p.senales.alarma_ms != 0 && now >= p.senales.alarma_ms) {
        return;
    }
    let vencidas: Vec<u64> = procs
        .iter_mut()
        .filter(|p| p.senales.alarma_ms != 0 && now >= p.senales.alarma_ms)
        .map(|p| {
            p.senales.alarma_ms = 0;
            p.pid
        })
        .collect();
    for pid in vencidas {
        signal_one(procs, pid, soso_abi::SIGALRM as u8);
    }
}

/// Resuelve las señales entregables de los procesos listos para correr: arma
/// el marco del manejador, o aplica la acción por defecto que quedó aplazada
/// por la máscara. Una señal por proceso y vuelta: el resto, tras `sigreturn`,
/// que vuelve a pasar por aquí.
fn entregar_pendientes(procs: &mut Vec<Process>) {
    let listo = |p: &Process| {
        p.state == State::Runnable && !p.senales.detenido && p.senales.entregables() != 0
    };
    if procs.iter().any(listo) {
        let pids: Vec<u64> = procs.iter().filter(|p| listo(p)).map(|p| p.pid).collect();
        for pid in pids {
            let Some(i) = procs.iter().position(|p| p.pid == pid) else {
                continue;
            };
            match senal::preparar(&mut procs[i]) {
                senal::Entrega::Nada | senal::Entrega::Inyectada => {}
                senal::Entrega::Terminar(code) => deliver_death(procs, pid, code, false),
                senal::Entrega::Parar(sig) => parar(procs, i, sig),
            }
        }
    }
    let quiza = procs.iter().any(|p| {
        // A fatal default action on a running task is represented by
        // kill_pending, not by a bit in senales.pendientes. Another CPU
        // must not clear QUIZA before the target's syscall epilogue sees it
        // (e.g. write on a broken pipe must not return to user before death).
        p.state == State::Running
            && (p.kill_pending || p.senales.detenido || p.senales.entregables() != 0)
    });
    senal::QUIZA.store(quiza, Ordering::Relaxed);
}

fn pipe_wake_read(
    pipe_id: pipe::PipeId,
    space: &addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> u64 {
    if pipe::has_data(pipe_id) || pipe::write_closed(pipe_id) {
        pipe::try_read(pipe_id, space, buf, len)
    } else {
        0
    }
}

fn pipe_wake_write(
    pipe_id: pipe::PipeId,
    space: &addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    if pipe::no_readers(pipe_id) {
        return Err(-soso_abi::EPIPE);
    }
    if pipe::has_space(pipe_id) {
        pipe::try_write(pipe_id, space, buf, len)
    } else {
        Ok(0)
    }
}

/// Copia bytes de la consola al buffer de usuario mediante su AddrSpace,
/// sin cambiar el CR3 del kernel.
///
/// Ctrl-D (`0x04`) es VEOF, como en Unix: no es un byte de datos. Si esta
/// lectura iba vacía, `read` devuelve 0 (EOF). Si ya había bytes, los entrega
/// y consume el VEOF. No es persistente: el siguiente `read` espera más teclas.
const TTY_VEOF: u8 = 0x04;

pub(crate) enum LecturaTty {
    Datos(u64),
    Eof,
    Nada,
}

pub(crate) fn tty_tomar(console: Console, dst: &mut [u8]) -> LecturaTty {
    // El `exec` de SSH sin pty es un tubo, no un terminal: 0x04 es un byte
    // más y el fin de la entrada es el EOF del canal.
    if let Console::Ssh(slot) = console
        && crate::net::ssh::crudo(slot as usize)
    {
        let mut n = 0usize;
        while n < dst.len() {
            match console.read_byte() {
                Some(b) => {
                    dst[n] = b;
                    n += 1;
                }
                None => break,
            }
        }
        return if n > 0 {
            LecturaTty::Datos(n as u64)
        } else if crate::net::ssh::rx_eof(slot as usize) {
            LecturaTty::Eof
        } else {
            LecturaTty::Nada
        };
    }
    let mut n = 0usize;
    let mut eof = false;
    while n < dst.len() {
        match console.read_byte() {
            Some(TTY_VEOF) => {
                eof = true;
                break;
            }
            Some(b) => {
                dst[n] = b;
                n += 1;
            }
            None => break,
        }
    }
    if n > 0 {
        LecturaTty::Datos(n as u64)
    } else if eof {
        LecturaTty::Eof
    } else {
        LecturaTty::Nada
    }
}

fn tty_read_into(console: Console, space: &addrspace::AddrSpace, buf: u64, len: u64) -> LecturaTty {
    let mut tmp = alloc::vec![0u8; len as usize];
    match tty_tomar(console, &mut tmp) {
        LecturaTty::Datos(n) => {
            let n = n as usize;
            if n > 0 && uaccess::copy_to_space(space, buf, &tmp[..n]).is_err() {
                return LecturaTty::Nada;
            }
            LecturaTty::Datos(n as u64)
        }
        other => other,
    }
}

/// Reanuda un contexto de usuario con iretq. Interrupciones deshabilitadas
/// al entrar; el rflags del contexto (IF=1) las rearma ya en ring 3.
#[unsafe(naked)]
unsafe extern "C" fn resume_user(ctx: &Context) -> ! {
    naked_asm!(
        // Marco iretq: ss, rsp, rflags, cs, rip (selectores fijados en gdt).
        "push 0x1b",
        "push [rdi + 128]", // rsp
        "push [rdi + 136]", // rflags
        "push 0x23",
        "push [rdi + 120]", // rip
        "mov r15, [rdi + 0]",
        "mov r14, [rdi + 8]",
        "mov r13, [rdi + 16]",
        "mov r12, [rdi + 24]",
        "mov r11, [rdi + 32]",
        "mov r10, [rdi + 40]",
        "mov r9,  [rdi + 48]",
        "mov r8,  [rdi + 56]",
        "mov rsi, [rdi + 72]",
        "mov rbp, [rdi + 80]",
        "mov rbx, [rdi + 88]",
        "mov rdx, [rdi + 96]",
        "mov rcx, [rdi + 104]",
        "mov rax, [rdi + 112]",
        "mov rdi, [rdi + 64]", // el puntero, al final
        "iretq",
    )
}

// ---- interrupción de timer (IRQ0) ----

/// Marco apilado por timer_isr: 15 registros (mismo orden que `Context`)
/// + el marco de interrupción de la CPU.
#[repr(C)]
struct TrapFrame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rdi: u64,
    rsi: u64,
    rbp: u64,
    rbx: u64,
    rdx: u64,
    rcx: u64,
    rax: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

const _: () = assert!(core::mem::offset_of!(TrapFrame, rip) == 120);

#[unsafe(naked)]
pub extern "C" fn timer_isr() {
    naked_asm!(
        // `cld` **antes de llamar a Rust**. La CPU limpia TF, NT, RF, VM e IF
        // al entrar por una puerta de interrupción, pero **no DF**: si ring 3
        // corría con DF=1, el kernel hereda la bandera y todo `rep movs`/
        // `rep stos` —o sea `memcpy` y `memset`— copia hacia atrás. Linux hace
        // este mismo `cld` en sus rutas de entrada por esta razón exacta.
        "cld",
        "push rax",
        "push rcx",
        "push rdx",
        "push rbx",
        "push rbp",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // Preservar el estado FPU/SSE/AVX del contexto interrumpido ANTES
        // de net::poll (la cripto clobbea XMM). Si timer_tick desaloja,
        // copia TIMER_FPU al Process; si no, se restaura aquí al salir.
        // (rax/rdx ya están salvados en los push de arriba.)
        "cmp byte ptr [rip + {mode}], 1",
        "je 4f",
        "mov eax, 7",
        "xor edx, edx",
        "xsave64 [rip + {fpu}]",
        "jmp 5f",
        "4:",
        "fxsave64 [rip + {fpu}]",
        "5:",
        // rdi = marco para timer_tick. rsp%16 tras los 15 pushes depende
        // del alineamiento del usuario; net::poll (cripto) exige rsp%16==8
        // al entrar en timer_tick (rsp%16==0 justo antes del call).
        "mov rdi, rsp",
        "test rsp, 8",
        "jz 1f",
        "sub rsp, 8",
        "call {rust}",
        "add rsp, 8",
        "jmp 3f",
        "1:",
        "call {rust}",
        "3:",
        "test al, al",
        "jnz 2f",
        "cmp byte ptr [rip + {mode}], 1",
        "je 6f",
        "mov eax, 7",
        "xor edx, edx",
        "xrstor64 [rip + {fpu}]",
        "jmp 7f",
        "6:",
        "fxrstor64 [rip + {fpu}]",
        "7:",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "pop rbp",
        "pop rbx",
        "pop rdx",
        "pop rcx",
        "pop rax",
        "iretq",
        "2:",
        "jmp {sched}",
        rust = sym timer_tick,
        sched = sym schedule_landing,
        fpu = sym crate::arch::fpu::TIMER_FPU,
        mode = sym crate::arch::fpu::FPU_MODE,
    )
}

/// Timer LAPIC de un AP: mismo esquema que `timer_isr`, pero el área xsave
/// y la pila de reentrada al scheduler son las de ESTE core (vía GS, no un
/// símbolo fijo) — dos APs preemptando a la vez no pueden pisarse.
#[unsafe(naked)]
pub extern "C" fn ap_timer_isr() {
    naked_asm!(
        // `cld` **antes de llamar a Rust**. La CPU limpia TF, NT, RF, VM e IF
        // al entrar por una puerta de interrupción, pero **no DF**: si ring 3
        // corría con DF=1, el kernel hereda la bandera y todo `rep movs`/
        // `rep stos` —o sea `memcpy` y `memset`— copia hacia atrás. Linux hace
        // este mismo `cld` en sus rutas de entrada por esta razón exacta.
        "cld",
        "push rax",
        "push rcx",
        "push rdx",
        "push rbx",
        "push rbp",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // r11 libre (ya salvado arriba): puntero al FpuArea de este core.
        "mov r11, gs:[{fpu_off}]",
        "cmp byte ptr [rip + {mode}], 1",
        "je 4f",
        "mov eax, 7",
        "xor edx, edx",
        "xsave64 [r11]",
        "jmp 5f",
        "4:",
        "fxsave64 [r11]",
        "5:",
        "mov rdi, rsp",
        "test rsp, 8",
        "jz 1f",
        "sub rsp, 8",
        "call {rust}",
        "add rsp, 8",
        "jmp 3f",
        "1:",
        "call {rust}",
        "3:",
        "test al, al",
        "jnz 2f",
        "mov r11, gs:[{fpu_off}]",
        "cmp byte ptr [rip + {mode}], 1",
        "je 6f",
        "mov eax, 7",
        "xor edx, edx",
        "xrstor64 [r11]",
        "jmp 7f",
        "6:",
        "fxrstor64 [r11]",
        "7:",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "pop rbp",
        "pop rbx",
        "pop rdx",
        "pop rcx",
        "pop rax",
        "iretq",
        "2:",
        "jmp {sched}",
        rust = sym ap_timer_tick,
        sched = sym ap_schedule_landing,
        fpu_off = const crate::arch::percpu::OFF_FPU_SCRATCH,
        mode = sym crate::arch::fpu::FPU_MODE,
    )
}

/// Última muestra del timer en cada core: (pid, rip, cs, uptime_ms). La lee
/// `ps` para decir dónde está un proceso que figura «corriendo»: su `ctx` sólo
/// se guarda al desalojarlo, y uno que gira dentro del kernel no se desaloja
/// nunca, así que el rip de `ctx` sería el de la última vez que salió.
pub static MUESTRA_PID: [core::sync::atomic::AtomicU64; crate::arch::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::arch::smp::MAX_CPUS];
pub static MUESTRA_RIP: [core::sync::atomic::AtomicU64; crate::arch::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::arch::smp::MAX_CPUS];
pub static MUESTRA_CS: [core::sync::atomic::AtomicU64; crate::arch::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::arch::smp::MAX_CPUS];
pub static MUESTRA_MS: [core::sync::atomic::AtomicU64; crate::arch::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::arch::smp::MAX_CPUS];

fn muestrear(f: &TrapFrame) {
    use core::sync::atomic::Ordering::Relaxed;
    let i = crate::arch::percpu::cpu_index();
    if i >= crate::arch::smp::MAX_CPUS {
        return;
    }
    MUESTRA_PID[i].store(crate::arch::percpu::current_pid(), Relaxed);
    MUESTRA_RIP[i].store(f.rip, Relaxed);
    MUESTRA_CS[i].store(f.cs, Relaxed);
    MUESTRA_MS[i].store(crate::arch::pit::uptime_ms(), Relaxed);
}

/// Devuelve 1 si hay que replanificar (el contexto ya quedó guardado).
extern "C" fn timer_tick(f: &mut TrapFrame) -> u64 {
    crate::arch::cpu_hardening::clac_en_entrada_isr();
    muestrear(f);
    // ¿Quién llega con DF puesto? `f.rflags` es el valor **guardado** por la
    // CPU, así que el `cld` de la entrada no lo tapa. Se avisa una sola vez:
    // con DF=1 todo `rep movs` del kernel copiaría hacia atrás, y el destrozo
    // se paga mucho después y muy lejos.
    if f.rflags & 0x400 != 0 {
        static DF_VISTO: core::sync::atomic::AtomicBool =
            core::sync::atomic::AtomicBool::new(false);
        if !DF_VISTO.swap(true, core::sync::atomic::Ordering::Relaxed) {
            crate::println!(
                "!!! DF=1 al entrar en el kernel: cs={:#x} rip={:#x} rflags={:#x}",
                f.cs,
                f.rip,
                f.rflags
            );
        }
    }
    crate::arch::pit::tick();
    crate::drivers::kbd::repetir_tick();
    unsafe {
        crate::arch::interrupts::PICS
            .lock()
            .notify_end_of_interrupt(crate::arch::interrupts::InterruptIndex::Timer as u8);
    }
    // IRQ0 por IOAPIC (placa x2APIC) exige EOI del LAPIC; el del 8259 no basta.
    crate::arch::apic::eoi();
    // Solo se desaloja al usuario (ring 3); el kernel corre hasta acabar.
    if f.cs & 3 != 3 {
        return 0;
    }
    // Venimos de usuario: el kernel no sostiene ningún lock, se puede
    // atender la red aquí (si no, un proceso cpu-bound la mataría de hambre).
    crate::net::poll();
    #[cfg(feature = "lxdde")]
    crate::lxdde::poll();
    let cur = crate::arch::percpu::current_pid();
    if cur == 0 {
        return 0;
    }
    desalojar_si_toca(f, cur, /*bsp_fpu*/ true)
}

/// Timer LAPIC. En un AP solo desalojia. En la BSP, si IRQ0 está mudo,
/// este mismo vector es el reloj del sistema: avanza `pit::ticks`, atiende
/// la red y puede cortar un `ask` con Ctrl-C.
extern "C" fn ap_timer_tick(f: &mut TrapFrame) -> u64 {
    crate::arch::cpu_hardening::clac_en_entrada_isr();
    muestrear(f);
    if crate::arch::percpu::cpu_index() == 0 {
        crate::arch::pit::tick();
        crate::drivers::kbd::repetir_tick();
        if f.cs & 3 == 3 {
            crate::net::poll();
            #[cfg(feature = "lxdde")]
            crate::lxdde::poll();
        }
    }
    crate::arch::apic::eoi();
    if f.cs & 3 != 3 {
        return 0;
    }
    let cur = crate::arch::percpu::current_pid();
    if cur == 0 {
        return 0;
    }
    desalojar_si_toca(f, cur, /*bsp_fpu*/ false)
}

/// Lógica común de preempción: respeta `kill_pending`/`Zombie` (nunca
/// Zombie→Runnable) y fuerza el desalojo si hay kill aunque no haya otro
/// Runnable.
fn desalojar_si_toca(f: &mut TrapFrame, cur: u64, bsp_fpu: bool) -> u64 {
    let mut procs = PROCS.lock();
    // Cuota CPU (socker C1): recargar ventana si cambió y cobrar este ms al
    // contenedor que corre. El tick del timer late a 1 kHz, así que cada
    // pasada son 1 ms de CPU de `cur`.
    recargar_ventana_cpu(&mut procs, crate::arch::pit::uptime_ms());
    cobrar_tick_cpu(&mut procs, cur);
    poll_pending_tty_signals(&mut procs);
    vencer_alarmas(&mut procs, crate::arch::pit::uptime_ms());
    // Una señal entregable o una parada también desalojan ya: el manejador se
    // arma en el planificador (`entregar_pendientes`), con el contexto guardado.
    let force_kill = procs.iter().any(|p| {
        p.pid == cur
            && (p.kill_pending
                || matches!(p.state, State::Zombie(_))
                || p.senales.detenido
                || p.senales.entregables() != 0)
    });
    #[cfg(feature = "lxdde")]
    let wifi_yield = bsp_fpu
        && crate::arch::percpu::cpu_index() == 0
        && crate::lxdde::wifi_present()
        && crate::lxdde::wifi::mantener_atrasado(100);
    #[cfg(not(feature = "lxdde"))]
    let wifi_yield = false;
    if !force_kill && !wifi_yield && remaining().fetch_sub(1, Ordering::Relaxed) > 1 {
        return 0;
    }
    // «Otro» incluye a quien el planificador despertaría ahora mismo: un
    // dormido o un futex con el plazo vencido. Esos sólo pasan a `Runnable`
    // dentro de `schedule_inner`, así que con un solo core y un proceso en
    // plena CPU no despertaban nunca: un padre que dormía 100 ms para mandarle
    // una señal esperaba a que el hijo acabara. **No mirar aquí la entrada de
    // la tty** (`has_input`): estamos en la IRQ del temporizador con `PROCS`
    // cogido, y toma los candados del teclado, la serie y SSH.
    let ahora = crate::arch::pit::uptime_ms();
    let hay_otro = procs.iter().any(|p| {
        p.pid != cur
            && !p.senales.detenido
            && match p.state {
                State::Runnable | State::Finishing { claimed: false, .. } => true,
                State::Sleeping(t) => ahora >= t,
                State::LinuxSleeping { deadline_ns, .. } =>
                    ahora.saturating_mul(1_000_000) >= deadline_ns,
                State::WaitingFutex { deadline_ms, .. } => deadline_ms != 0 && ahora >= deadline_ms,
                _ => false,
            }
    });
    if !force_kill && !wifi_yield && !hay_otro {
        remaining().store(TIMESLICE_TICKS, Ordering::Relaxed);
        return 0;
    }
    if let Some(idx) = procs.iter().position(|p| p.pid == cur) {
        procs[idx].ctx = Context {
            r15: f.r15,
            r14: f.r14,
            r13: f.r13,
            r12: f.r12,
            r11: f.r11,
            r10: f.r10,
            r9: f.r9,
            r8: f.r8,
            rdi: f.rdi,
            rsi: f.rsi,
            rbp: f.rbp,
            rbx: f.rbx,
            rdx: f.rdx,
            rcx: f.rcx,
            rax: f.rax,
            rip: f.rip,
            rsp: f.rsp,
            rflags: f.rflags,
        };
        if bsp_fpu {
            procs[idx].fpu =
                unsafe { (*(&raw const crate::arch::fpu::TIMER_FPU)).clone() };
        } else {
            procs[idx].fpu = unsafe {
                (*(crate::arch::percpu::fpu_scratch_ptr() as *const crate::arch::fpu::FpuArea))
                    .clone()
            };
        }
        // This interrupt will not return to the outgoing user context.
        // Leave its CR3 before making the task Runnable or releasing its
        // address space in the kill path. PROCS still excludes other CPUs.
        addrspace::activate_kernel();
        if procs[idx].kill_pending || matches!(procs[idx].state, State::Zombie(_)) {
            let code = if procs[idx].kill_pending {
                procs[idx].kill_code
            } else if let State::Zombie(c) = procs[idx].state {
                c
            } else {
                255
            };
            let orphan = procs[idx].kill_orphan;
            let pid = procs[idx].pid;
            // Keep the established thread teardown path. For process
            // exits with legacy file I/O, leave the IRQ and PROCS before
            // publishing data; the scheduler completes the death.
            if !procs[idx].is_thread && queue_file_death(&mut procs[idx], code) {
                if orphan { procs[idx].parent = 0; }
                crate::arch::percpu::set_current_pid(0);
                return 1;
            }
            let parent = procs[idx].parent;
            let overlay_namespace=if procs[idx].v12_scope.is_some() {
                procs[idx].contenedor
            }else{0};
            syscall::soltar_fds(&mut procs[idx].fds, pid);
            crate::drivers::fb::release_owner_if(pid);
            procs[idx].kill_pending = false;
            procs[idx].kill_orphan = false;
            if orphan {
                procs[idx].parent = 0;
            }
            dejar_huerfanos(&mut procs, pid);
            if despertar_padre(&mut procs, idx, soso_abi::WAIT_EXIT, code) {
                procs.remove(idx);
            } else {
                procs[idx].vida_red = None;
                procs[idx].state = State::Zombie(code);
            }
            retire_v12_overlay_if_last(&procs,overlay_namespace);
            if !orphan {
                sigchld_al_padre(&mut procs, parent);
            }
        } else {
            procs[idx].state = State::Runnable;
        }
    }
    crate::arch::percpu::set_current_pid(0);
    1
}

/// Como `dump_user_stack` pero con más palabras: en un `abort()` (`hlt`, #GP) el rsp está
/// varios marcos por debajo de quien lo llamó y tres palabras no llegan a ninguna
/// dirección de retorno.
pub fn dump_user_stack_n(rsp: u64, n: usize) {
    if rsp % 8 != 0 || current_pid() == 0 || n == 0 || n > 64 {
        return;
    }
    let ok = with_current(|p| {
        let space = p.space.as_ref().unwrap();
        let mut buf = [0u8; 64 * 8];
        space.read(rsp, &mut buf[..n * 8]).map(|_| buf)
    });
    if let Some(buf) = ok {
        for (i, c) in buf[..n * 8].chunks_exact(8).enumerate() {
            let v = u64::from_le_bytes(c.try_into().unwrap());
            // Sólo lo que parece código (texto del ejecutable): ahorra ruido.
            if (0x400000..0x4000_0000).contains(&v) {
                crate::println!("task: backtrace candidato [rsp+{:#x}]={v:#x}", i * 8);
            }
        }
    }
}

// Atomic single-threaded Linux exec. Prepare a complete new image before
// changing the current process. Keep identity, fds, namespace and quotas.
pub(crate) fn linux_exec_current(real:&str,name:&str,argv:&[String],env:String,request:Option<v12_io::PathRequest<'_>>)->Result<u64,i64>{
    use soso_abi as abi;
    let (raiz,capas,montajes,limit,old_id,credentials,namespace,v12_scope)=with_current(|p|{
        if p.is_thread{return Err(-abi::EBUSY)}
        Ok((p.raiz.clone(),p.capas.clone(),p.montajes.clone(),
            p.mem_tope_paginas,p.space.as_ref().ok_or(-abi::ENOMEM)?.id(),p.credentials,p.contenedor,p.v12_scope))
    })?;
    if PROCS.lock().iter().filter(|p|p.space.as_ref().is_some_and(|s|s.id()==old_id)).count()!=1{
        return Err(-abi::EBUSY)
    }
    let v12 = request.is_some();
    let data = if v12 {
        let layered=v12_io::containers_enabled() && v12_scope.is_some() && !capas.is_empty();
        if (v12_scope.is_none() && (namespace != 0 || !raiz.is_empty()))
            || (!capas.is_empty() && !layered) || !montajes.is_empty() {
            return Err(-abi::EACCES);
        }
        v12_io::load_executable_request(request.ok_or(-abi::EINVAL)?, credentials,v12_scope)?
    } else {
        let ino=crate::vfs::resolve(real).map_err(syscall::fs_errno)?;
        let st=crate::vfs::stat_inode(ino).map_err(syscall::fs_errno)?;
        if st.file_type!=sosofs::layout::FT_FILE || st.size.get()>16*1024*1024{return Err(-8)}
        crate::vfs::read_file(ino).map_err(syscall::fs_errno)?
    };
    if !elf::linux::marked(&data){return Err(-8)} // ENOEXEC
    let fetch=|path_name:&str|->Result<Vec<u8>, &'static str>{
        if v12 {
            return v12_io::load_executable(path_name,credentials,v12_scope).map_err(|_|"v12 interpreter denied or absent");
        }
        let v=path::follow_links(&raiz,&capas,&montajes,"/",path_name,true,false).map_err(|_|"interpreter path")?;
        let real=if let Some(r)=path::en_volumen(&montajes,&v){r}
            else if !raiz.is_empty() && !capas.is_empty(){capas::buscar(&raiz,&capas,&v).map_err(|_|"interpreter absent")?.0}
            else{path::abs_path_raiz(&raiz,"/",&v).map_err(|_|"interpreter path")?};
        let ino=crate::vfs::resolve(&real).map_err(|_|"interpreter absent")?;
        let st=crate::vfs::stat_inode(ino).map_err(|_|"interpreter stat")?;
        if st.file_type!=sosofs::layout::FT_FILE || st.size.get()>16*1024*1024{return Err("invalid interpreter")}
        crate::vfs::read_file(ino).map_err(|_|"interpreter read")
    };
    let space=AddrSpace::new().ok_or(-abi::ENOMEM)?;
    if v12 { space.set_v12_executable(); }
    // An exec replaces the verified code; a non-inheritable v12
    // service grant must not survive it.
    let next_credentials = if v12_io::root_test() { credentials.child() } else { credentials };
    let (ctx,brk,tls_base)=elf::linux::spawn(&space,&data,argv,&env,next_credentials,fetch).map_err(|_|-8)?;
    space.fijar_brk(brk);
    if limit!=0 && space.accounted_pages()>limit{return Err(-abi::ENOMEM)}
    // No thread may run on this address space while it is being replaced.
    let pid=current_pid();
    x86_64::instructions::interrupts::disable();
    let mut procs=PROCS.lock();
    let idx=procs.iter().position(|p|p.pid==pid).expect("exec sin proceso");
    if procs.iter().filter(|p|p.space.as_ref().is_some_and(|s|s.id()==old_id)).count()!=1
        || procs[idx].kill_pending || procs[idx].credentials != credentials
        || procs[idx].contenedor != namespace {
        drop(procs);
        x86_64::instructions::interrupts::enable();
        return Err(-abi::EBUSY)
    }
    if space.accounted_pages()>memoria_disponible(&procs,procs[idx].contenedor,limit,Some(old_id)){
        drop(procs);
        x86_64::instructions::interrupts::enable();
        return Err(-abi::ENOMEM)
    }
    let p=&mut procs[idx];
    // Prepare all replacement leases before altering the old table or
    // address space. A failed authorization/allocation leaves exec atomic.
    // The old epoch is revoked by dropping its last references after switch.
    let replacements = (|| -> Result<Vec<(usize,Option<Fd>)>,i64> {
        let owner = sosofs::permissions::DescriptorOwner { process:p.fds.id(),epoch:old_id,namespace };
        let target = sosofs::permissions::DescriptorOwner { epoch:space.id(),..owner };
        let mut leases: alloc::collections::BTreeMap<usize,alloc::sync::Arc<v12_io::ReadLease>> =
            alloc::collections::BTreeMap::new();
        let mut out = Vec::new();
        out.try_reserve(p.fds.len()).map_err(|_|-abi::ENOMEM)?;
        for (index,slot) in p.fds.indexed() {
            if let Some(Fd::V12Read{lease,pos,cloexec}) = slot {
                if *cloexec { out.push((index,None)); continue; }
                let key = alloc::sync::Arc::as_ptr(lease) as usize;
                let next = if let Some(existing) = leases.get(&key) { existing.clone() }
                    else {
                        let next = lease.delegate(owner,credentials,target,next_credentials)?;
                        leases.insert(key,next.clone());
                        next
                    };
                out.push((index,Some(Fd::V12Read{lease:next,pos:pos.clone(),cloexec:false})));
            } else if slot.is_some() && p.fds.legacy_cloexec(index) {
                out.push((index,None));
            }
        }
        Ok(out)
    })();
    let replacements = match replacements {
        Ok(replacements) => replacements,
        Err(e) => {
            drop(procs);
            x86_64::instructions::interrupts::enable();
            return Err(e);
        }
    };
    let mut stale_v12 = Vec::new();
    let close_quota = alloc::sync::Arc::new((p.disco_tope_bytes, p.raiz.clone()));
    for (index,fd) in replacements {
        p.fds.set_legacy_cloexec(index, false);
        if let Some(old) = p.fds.replace_reserved(index,fd) {
            if matches!(old, Fd::V12Read { .. }) { stale_v12.push(old); }
            else { syscall::defer_exec_close(p, old, &close_quota); }
        }
    }
    addrspace::activate_kernel();
    let old=p.space.replace(space);
    p.ctx=ctx;
    p.tls_base=tls_base;
    if credentials.allows(namespace,Capability::DisplayInput)
        && !next_credentials.allows(namespace,Capability::DisplayInput) {
        crate::drivers::fb::release_owner_if(pid);
    }
    p.credentials=next_credentials;
    p.name=String::from(name);
    p.env=env;
    p.join_uaddr=0;
    p.fpu=crate::arch::fpu::FpuArea::inicial();
    for handler in &mut p.senales.acciones{
        if *handler!=abi::SIG_IGN{*handler=abi::SIG_DFL}
    }
    p.senales.restaurador=0;
    p.senales.linux_frames.clear();
    p.senales.linux_actions=[senal::LinuxAction::DEFAULT;soso_abi::NSIG];
    p.state=State::Runnable;
    crate::arch::percpu::set_current_pid(0);
    drop(procs);
    if let Some(sp)=old.as_ref(){crate::mm::reclaim::forget_space(sp);}
    drop(stale_v12);
    drop(old);
    schedule()
}

pub(crate) fn linux_fork_current(ctx:Context)->Result<u64,i64>{
    use soso_abi as abi;
    let me=current_pid();
    let mut procs=PROCS.lock();
    let p=procs.iter().find(|p|p.pid==me).ok_or(-abi::ESRCH)?;
    let parent_space=p.space.as_ref().ok_or(-abi::ENOMEM)?;
    if !p.senales.linux_frames.is_empty() || p.is_thread || p.kill_pending || procs.iter().filter(|q|q.space.as_ref().is_some_and(|s|s.id()==parent_space.id())).count()!=1{
        return Err(-abi::EBUSY)
    }
    // Existing native regular-file dup copies offsets, so do not claim
    // Linux open-description sharing for those descriptors yet.
    if p.fds.iter().flatten().any(|f|!matches!(f,Fd::Tty|Fd::Log|Fd::PipeRead(_)|Fd::PipeWrite(_)|Fd::Virtual{..}|Fd::V12Read{..})){
        return Err(-abi::ENOSYS)
    }
    if !container_task_room(&procs,p.contenedor){return Err(-abi::EAGAIN)}
    let available=memoria_disponible(&procs,p.contenedor,p.mem_tope_paginas,None);
    if parent_space.accounted_pages()>available{return Err(-abi::ENOMEM)}
    let space=parent_space.fork_linux_private().ok_or(-abi::ENOMEM)?;
    if space.accounted_pages()>available{return Err(-abi::ENOMEM)}
    let pid=allocate_pid()?;
    let vista=siguiente_vista_en(&procs,p.contenedor,p.pid_vista);
    // Reserve a new table identity before issuing any delegated lease.
    // First admit every distinct v12 open description, then clone legacy
    // pipe references. On error all newly issued leases are dropped.
    let fd_pages=if p.mem_tope_paginas==0{u64::MAX}else{available.saturating_sub(space.accounted_pages())};
    let mut fds=p.fds.fork_empty(fd_pages)?;
    let owner = sosofs::permissions::DescriptorOwner { process: p.fds.id(),
        epoch: parent_space.id(), namespace: p.contenedor };
    let target = sosofs::permissions::DescriptorOwner { process: fds.id(),
        epoch: space.id(), namespace: p.contenedor };
    let credentials = p.credentials.child();
    let mut delegated: alloc::collections::BTreeMap<usize, alloc::sync::Arc<v12_io::ReadLease>> = alloc::collections::BTreeMap::new();
    for (i, slot) in p.fds.indexed() {
        if let Some(Fd::V12Read { lease, pos, cloexec }) = slot {
            let key = alloc::sync::Arc::as_ptr(lease) as usize;
            let child_lease = if let Some(existing) = delegated.get(&key) {
                alloc::sync::Arc::clone(existing)
            } else {
                let child = lease.delegate(owner, p.credentials, target, credentials)?;
                delegated.insert(key, child.clone());
                child
            };
            fds.replace_reserved(i,Some(Fd::V12Read { lease: child_lease, pos: pos.clone(), cloexec: *cloexec }));
        }
    }
    for (i, slot) in p.fds.indexed() {
        if !matches!(slot, Some(Fd::V12Read { .. })) {
            fds.replace_reserved(i,slot.as_ref().map(syscall::clone_fd));
            fds.set_legacy_cloexec(i, p.fds.legacy_cloexec(i));
        }
    }
    let mut fpu=crate::arch::fpu::FpuArea::inicial();
    unsafe{crate::arch::fpu::save(&mut fpu)};
    let child=Process{
        credentials:p.credentials.child(),
        pid,parent:me,name:p.name.clone(),state:State::Runnable,ctx,space:Some(space),fds,
        console:p.console,cwd:p.cwd.clone(),cwd_v12:p.cwd_v12,v12_scope:p.v12_scope,raiz:p.raiz.clone(),
        capas:p.capas.clone(),montajes:p.montajes.clone(),contenedor:p.contenedor,pid_vista:vista,
        mem_tope_paginas:p.mem_tope_paginas,cpu_pct:p.cpu_pct,disco_tope_bytes:p.disco_tope_bytes,
        ip_contenedor:p.ip_contenedor,nombre_contenedor:p.nombre_contenedor.clone(),
        vida_red:p.vida_red.clone(),red_propia:p.red_propia,publicados:p.publicados.clone(),
        publicados_udp:p.publicados_udp.clone(),presupuesto_cpu:p.presupuesto_cpu,fpu,
        kill_pending:false,kill_code:255,kill_orphan:false,sigint_pendiente:false,
        senales:p.senales.para_hilo(),pgid:p.pgid,sid:p.sid,tls_base:p.tls_base,env:p.env.clone(),
        is_thread:false,join_uaddr:0,espera:Vec::new(),
    };
    let result=if p.contenedor==0{pid}else{vista};
    procs.push(child);drop(procs);
    crate::arch::apic::kick_idle_cpus();
    Ok(result)
}

 // Thread group identity is the leader's visible PID, not the current TID.
pub(crate) fn linux_group_identity()->(u64,u64){
    let me=current_pid();
    let procs=PROCS.lock();
    let p=procs.iter().find(|p|p.pid==me).expect("linux group");
    let id=p.space.as_ref().map(|s|s.id());
    let leader=procs.iter().find(|q|!q.is_thread && id.is_some() && q.space.as_ref().map(|s|s.id())==id).unwrap_or(p);
    (vista_de_pid(&procs,p.contenedor,leader.pid),vista_de_pid(&procs,p.contenedor,leader.parent))
}

pub(crate) fn linux_clone_thread(ctx:Context,tls:Option<u64>,ptid:u64,ctid:u64,clear:u64)->Result<u64,i64>{
    use soso_abi as abi;
    let me=current_pid();
    let mut procs=PROCS.lock();
    let p=procs.iter().find(|p|p.pid==me).ok_or(-abi::ESRCH)?;
    let space=p.space.as_ref().ok_or(-abi::ENOMEM)?;
    if !space.is_linux_abi() || space.has_elf_tls() || p.kill_pending || !p.senales.linux_frames.is_empty(){return Err(-abi::EBUSY)}
    if !container_task_room(&procs,p.contenedor){return Err(-abi::EAGAIN)}
    let leader=procs.iter().find(|q|!q.is_thread && q.space.as_ref().is_some_and(|s|s.id()==space.id())).ok_or(-abi::ESRCH)?;
    let tid=allocate_pid()?;
    let vista=siguiente_vista_en(&procs,p.contenedor,p.pid_vista);
    let result=if p.contenedor==0{tid}else{vista};
    if result>i32::MAX as u64{return Err(-abi::EAGAIN)}
    for ptr in [ptid,ctid,clear]{
        if ptr!=0 && !space.range_ok(ptr,4,true){return Err(-abi::EFAULT)}
    }
    let bytes=(result as u32).to_le_bytes();
    if ptid!=0{space.write_user(ptid,&bytes).ok_or(-abi::EFAULT)?;}
    if ctid!=0{space.write_user(ctid,&bytes).ok_or(-abi::EFAULT)?;}
    let mut fpu=crate::arch::fpu::FpuArea::inicial();
    unsafe{crate::arch::fpu::save(&mut fpu)};
    let child=Process{
        credentials:p.credentials,
        pid:tid,parent:leader.pid,name:p.name.clone(),state:State::Runnable,ctx,space:Some(space.clone()),
        fds:p.fds.compartir(),console:p.console,cwd:p.cwd.clone(),cwd_v12:p.cwd_v12,v12_scope:p.v12_scope,raiz:p.raiz.clone(),
        capas:p.capas.clone(),montajes:p.montajes.clone(),contenedor:p.contenedor,pid_vista:vista,
        mem_tope_paginas:p.mem_tope_paginas,cpu_pct:p.cpu_pct,disco_tope_bytes:p.disco_tope_bytes,
        ip_contenedor:p.ip_contenedor,nombre_contenedor:p.nombre_contenedor.clone(),
        vida_red:p.vida_red.clone(),red_propia:p.red_propia,publicados:p.publicados.clone(),
        publicados_udp:p.publicados_udp.clone(),presupuesto_cpu:p.presupuesto_cpu,fpu,
        kill_pending:false,kill_code:255,kill_orphan:false,sigint_pendiente:false,
        senales:p.senales.para_hilo(),pgid:p.pgid,sid:p.sid,tls_base:tls.unwrap_or(p.tls_base),
        env:p.env.clone(),is_thread:true,join_uaddr:clear,espera:Vec::new(),
    };
    procs.push(child);drop(procs);
    crate::arch::apic::kick_idle_cpus();
    Ok(result)
}

/// Boot diagnostic only: authenticate the bootstrap identity internally and
/// check permission and ELF signature without executing anything from v12.
/// Ok(Some(reason)) is a sound tree whose init cannot run: a broken release
/// looks like that, and refusing its root would also refuse to roll it back.
pub(crate) fn inspect_v12_boot<D: block_dev::BlockDevice>(dev: &mut D) -> Result<Option<&'static str>, &'static str> {
    // Exercise the same allocation primitive without mutating live counters.
    // Exercise the real table/flag implementation beyond the former
    // fixed 256-entry ceiling. No real file or socket is acquired.
    #[cfg(feature="v12-test-root")]
    {
        let mut table=TablaFds::nueva(Vec::new());
        let hard=table.limits().1;
        if hard<320{return Err("insufficient heap for FD scalability fixture");}
        table.set_limits(320,hard).map_err(|_|"fd policy")?;
        table.reserve_free(320).map_err(|_|"fd allocation")?;
        for fd in 0..320{table.replace_reserved(fd,Some(Fd::Tty));}
        table.set_legacy_cloexec(319,true);
        let mut shared=table.compartir();
        if !shared.legacy_cloexec(319) || shared.id()!=table.id(){
            return Err("shared high fd flag lost");
        }
        shared.set_legacy_cloexec(319,false);
        if table.legacy_cloexec(319){return Err("shared flag not updated");}
        table.set_legacy_cloexec(319,true);
        table.set_limits(128,hard).map_err(|_|"fd limit lowering")?;
        if table.available()!=0 || table.reserve_free(1).is_ok() || table.get(319).is_none_or(|v|v.is_none()){
            return Err("fd quota invalidated an existing descriptor");
        }
        if table.set_limits(320,hard+1).is_ok(){return Err("fd hard limit escalation");}
        let mut child=table.fork_empty(u64::MAX).map_err(|_|"fd fork reserve")?;
        if child.limits()!=table.limits() || child.len()!=0 || child.id()==table.id(){
            return Err("fd fork quota or identity lost");
        }
        child.replace_reserved(319,Some(Fd::Tty));
        child.set_legacy_cloexec(319,table.legacy_cloexec(319));
        if !child.legacy_cloexec(319){return Err("high fd fork flag lost");}
        child.set_legacy_cloexec(319,false);
        if !table.legacy_cloexec(319){return Err("fork shared flags");}
        sparse_fds::diagnostic()?;
        let mut actual=TablaFds::nueva(Vec::new());
        let high=actual.limits().1-1;
        actual.set_limits(high+1,high+1).map_err(|_|"high quota")?;
        actual.reserve_slot(high).map_err(|_|"high reserve")?;
        actual.replace_reserved(high,Some(Fd::Tty));
        if actual.len()!=1 || actual.slots().len()!=1 || actual.first_free(0)!=Ok(0){
            return Err("real table is not sparse");
        }
        // Legacy mutable Option access can leave tombstones. Exercise
        // both one-slot and many-slot paths through a shared table.
        let mut table=TablaFds::nueva(Vec::new());
        for fd in [0,2,4,6]{
            table.reserve_slot(fd).map_err(|_|"vacancy reserve")?;
            table.replace_reserved(fd,Some(Fd::Tty));
        }
        let mut shared=table.compartir();
        table.get_mut(2).ok_or("vacancy one")?.take();
        if shared.len()!=3 || shared.available()!=shared.limit()-3 ||
            shared.first_free(2)!=Ok(2) || shared.slots().len()!=3{
            return Err("single vacancy");
        }
        shared.get_mut(4).ok_or("vacancy many first")?.take();
        shared.get_mut(6).ok_or("vacancy many second")?.take();
        if table.len()!=1 || table.available()!=table.limit()-1 ||
            table.first_free(0)!=Ok(1) || table.slots().len()!=1{
            return Err("multiple vacancies");
        }
        table.reserve_slot(3).map_err(|_|"vacancy reinstall")?;
        table.replace_reserved(3,Some(Fd::Tty));
        table.set_legacy_cloexec(3,true);
        if shared.take(3).is_none() || table.legacy_cloexec(3) ||
            table.first_free(3)!=Ok(3){
            return Err("direct detach vacancy");
        }
        for slot in table.iter_mut(){slot.take();}
        if shared.len()!=0 || shared.available()!=shared.limit() ||
            shared.first_free(0)!=Ok(0) || shared.slots().len()!=0{
            return Err("bulk vacancy");
        }
        // A capped table can use only its actual remaining page
        // budget. The shared handle observes the same backing storage.
        let mut budget=TablaFds::nueva(Vec::new());
        budget.set_memory_room(0);
        if budget.reserve_free(1)!=Err(-soso_abi::EMFILE){return Err("fd memory zero budget");}
        budget.set_memory_room(1);
        let n=4096/sparse_fds::SparseSlots::<Option<Fd>>::slot_size();
        budget.reserve_free(n).map_err(|_|"fd page budget")?;
        for fd in 0..n{budget.replace_reserved(fd,Some(Fd::Tty));}
        let mut peer=budget.compartir();
        if peer.storage_pages()!=1 || peer.reserve_free(1)!=Err(-soso_abi::EMFILE){
            return Err("fd shared memory budget");
        }
        peer.take(0);
        peer.reserve_free(1).map_err(|_|"fd reuse within page budget")?;
        pipe::budget_diagnostic()?;
        addrspace::mmap_budget_diagnostic()?;
        crate::net::buffer_budget_diagnostic()?;
        crate::println!("V12_NET_BUFFER_MEMORY_OK");
        crate::println!("V12_PIPE_MEMORY_OK");
        crate::println!("V12_SPARSE_FDS_OK");
        crate::println!("V12_DYNAMIC_FDS_OK");
    }
    let probe = AtomicU64::new(u64::MAX - 1);
    if allocate_identity(&probe) != Some(u64::MAX - 1)
        || allocate_identity(&probe).is_some()
        || allocate_identity(&AtomicU64::new(0)).is_some() {
        return Err("descriptor incarnation allocator wrapped");
    }
    let mut fs = sosofs::migration::InspectionV12::open_full(dev)
        .map_err(|_| "invalid or oversized v12 tree")?;
    let credentials = Credentials::boot();
    let id = credentials.filesystem_identity();
    if fs.executable(id, "/bin/init").is_err() { return Ok(Some("init execute permission denied")); }
    let Ok(bytes) = fs.read_prefix(id, "/bin/init", 4) else { return Ok(Some("init read denied")); };
    if bytes.as_slice() != b"\x7fELF" { return Ok(Some("invalid init ELF signature")); }
    // Diagnostic-only owner: no live task exists at this early boot point.
    // MAX is reserved by the task allocator. The table is dropped before
    // normal task initialization and cannot grant a userspace descriptor.
    use sosofs::permissions::{DescriptorOwner, AuthorizationError};
    let owner = DescriptorOwner { process: u64::MAX, epoch: 1, namespace: 0 };
    let stale = DescriptorOwner { epoch: 2, ..owner };
    let other = Credentials::ordinary(1000, 1000, &[]).ok_or("invalid diagnostic identity")?;
    let read = fs.open_read_descriptor(owner, id, "/bin/init", false)
        .map_err(|_| "init descriptor open denied")?;
    let mut prefix = [0u8; 4];
    if fs.read_descriptor(owner, read, id, 0, &mut prefix) != Ok(4)
        || prefix != *b"\x7fELF" {
        return Err("descriptor init read failed");
    }
    if fs.read_descriptor(stale, read, id, 0, &mut prefix) != Err(AuthorizationError::Denied)
        || fs.read_descriptor(owner, read, other.filesystem_identity(), 0, &mut prefix)
            != Err(AuthorizationError::Denied) {
        return Err("descriptor accepted foreign authority");
    }
    let mut page = alloc::boxed::Box::new([0u8; 4096]);
    if fs.read_executable_descriptor(owner, read, id, 0, &mut page) != Err(AuthorizationError::Denied) {
        return Err("read descriptor gained execute rights");
    }
    let exec = fs.open_read_descriptor(owner, id, "/bin/init", true)
        .map_err(|_| "executable descriptor open denied")?;
    let n = fs.read_executable_descriptor(owner, exec, id, 0, &mut page)
        .map_err(|_| "executable page read denied")?;
    if n < 4 || &page[..4] != b"\x7fELF" {
        return Err("invalid executable descriptor page");
    }
    fs.close_descriptor(owner, exec, id).map_err(|_| "descriptor close failed")?;
    if fs.read_descriptor(owner, exec, id, 0, &mut prefix) != Err(AuthorizationError::Denied) {
        return Err("closed descriptor remained usable");
    }
    fs.close_descriptor(owner, read, id).map_err(|_| "descriptor close failed")?;
    crate::println!("V12_DESCRIPTOR_INSPECTION_OK");
    Ok(None)
}
