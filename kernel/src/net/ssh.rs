//! Servidor SSH-2 con sunset sobre sockets smoltcp (puerto 22).
//!
//! Hasta `SSH_SESSIONS` sesiones concurrentes (monousuario, misma clave).
//! El flujo replica el prototipo host `tools/ssh-proto`, ya validado con un
//! cliente OpenSSH real:
//!   Hostkeys → FirstAuth → Authenticated → OpenSession → Env/Pty →
//!   SessionShell → (datos del canal) → Defunct.
//!
//! Al recibir la petición de shell se lanza `/bin/sosh` con su consola
//! atada a este canal (`Console::Ssh(slot)`): lo que la shell escribe en
//! stdout va a la cola TX de la ranura (que este módulo drena hacia el
//! canal) y lo que llega por el canal va a la cola RX (que la shell lee
//! por su fd 0).
//!
//! `exec` (`ssh soso 'orden'`) lanza `/bin/sosh -c 'orden'` del mismo modo, y
//! el subsistema `sftp` (`sftp`, `scp`) lanza así `/bin/sftp-server`.
//! Sin pty el canal es un tubo y no un terminal (la ranura queda «cruda»):
//! la salida va tal cual, sin `\r` antes de `\n`; ^C y ^D son bytes; el EOF
//! del cliente es el fin de la entrada, y al acabar se manda `exit-status`
//! con el código de la orden.
//!
//! Reglas de concurrencia: `poll()` solo corre desde `net::poll` (bajo el
//! try_lock de NetStack) y nunca reentra. Las colas RX/TX las tocan además las
//! syscalls del proceso, en ring 0 y con las interrupciones ABIERTAS (el `sti`
//! de `syscall_entry`), así que se toman con `without_interrupts`, igual que el
//! serie con su IRQ.
//!
//! Hasta 2026-08-01 aquí se afirmaba «jamás a la vez» porque el tick del timer
//! no llama a `net::poll` desde ring 0. Cierto — pero el handler MSI-X de
//! virtio-net sí lo hacía, y el interbloqueo monocore resultante mataba la
//! máquina justo después del prompt de una sesión nueva. La regla ahora la
//! comprueba el aserto de `net::poll` en vez de un comentario.

use crate::arch::pit;
use crate::task::{self, Console};
use alloc::collections::VecDeque;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};
use smoltcp::socket::tcp;
use spin::{Mutex, Once};
use x86_64::instructions::interrupts::without_interrupts;
use sunset::event::{Event, ServEvent};
use sunset::{ChanData, ChanHandle, Runner, Server, SignKey};

pub const SSH_PORT: u16 = 22;
pub const SSH_SESSIONS: usize = 4;

/// Host key ed25519: persistente desde /etc/ssh_host_key (semilla de 32
/// bytes) o generada al arranque si el fichero no existe.
static HOST_KEY: Once<SignKey> = Once::new();
/// Host key ML-DSA-65: semilla en /etc/ssh_host_mldsa (32 bytes).
static HOST_KEY_MLDSA: Once<SignKey> = Once::new();
/// Claves ed25519 autorizadas: /etc/authorized_key, 32 bytes cada una.
static AUTHORIZED: Once<alloc::vec::Vec<u8>> = Once::new();
/// Claves ML-DSA-65 autorizadas: /etc/authorized_mldsa, 1952 bytes cada una.
static AUTHORIZED_MLDSA: Once<alloc::vec::Vec<u8>> = Once::new();

const MLDSA65_PUBKEY_BYTES: usize = 1952;

// The v12 candidate reads credentials once at coherent boot, not during
// network polling (which may execute in another process context).
static V12_BOOT_ALLOWED: AtomicBool = AtomicBool::new(false);
static V12_MLDSA_SEED: Mutex<Option<[u8;32]>> = Mutex::new(None);
static V12_MOTD: Once<Option<alloc::vec::Vec<u8>>> = Once::new();

struct V12Credentials {
    host_key: Option<alloc::vec::Vec<u8>>,
    host_mldsa: Option<[u8; 32]>,
    authorized: alloc::vec::Vec<u8>,
    authorized_mldsa: alloc::vec::Vec<u8>,
    motd: Option<alloc::vec::Vec<u8>>,
}
static V12_CREDENTIALS: Once<V12Credentials> = Once::new();

pub(crate) fn set_v12_boot_allowed(allowed:bool) {
    V12_BOOT_ALLOWED.store(allowed,Ordering::Release);
}

/// Rescue builds may authenticate from the installed root even when the
/// kernel/rootfs pair is incoherent; the root stays quarantined and read-only.
fn v12_boot_allowed() -> bool {
    V12_BOOT_ALLOWED.load(Ordering::Acquire) || cfg!(feature = "v12-ssh-rescue")
}

/// Read the SSH material once at coherent boot, on PID 0. If the network
/// attaches later from polling, another process may be current and
/// boot_read_prefix denies the read.
pub(crate) fn load_v12_boot_credentials() {
    if !task::v12_io::root_candidate() { return; }
    if !v12_boot_allowed() { return; }
    V12_CREDENTIALS.call_once(|| {
        #[cfg(feature = "drv-virtio-blk")]
        {
            use soso_abi::SSH_MAX_AUTORIZADAS as MAX;
            let read = |path: &str, max: usize| task::v12_io::boot_read_prefix(path, max).ok();
            let host_key = read("/etc/ssh_host_key", 33).filter(|d| d.len() == 32);
            let host_mldsa = read("/etc/ssh_host_mldsa", 33)
                .and_then(|d| d.as_slice().try_into().ok());
            let authorized = read("/etc/authorized_key", 32 * MAX + 1)
                .filter(|d| d.len() % 32 == 0).unwrap_or_default();
            let authorized_mldsa = read("/etc/authorized_mldsa", MLDSA65_PUBKEY_BYTES * MAX + 1)
                .filter(|d| d.len() % MLDSA65_PUBKEY_BYTES == 0).unwrap_or_default();
            let motd = read("/etc/motd", 4097).filter(|d| d.len() <= 4096);
            V12Credentials { host_key, host_mldsa, authorized, authorized_mldsa, motd }
        }
        #[cfg(not(feature = "drv-virtio-blk"))]
        {
            V12Credentials {
                host_key: None,
                host_mldsa: None,
                authorized: alloc::vec::Vec::new(),
                authorized_mldsa: alloc::vec::Vec::new(),
                motd: None,
            }
        }
    });
}

fn boot_key(path:&str, size:usize)->Option<alloc::vec::Vec<u8>> {
    if !task::v12_io::root_candidate() { return leer_fichero(path); }
    if !v12_boot_allowed() { return None; }
    let creds = V12_CREDENTIALS.get()?;
    match path {
        "/etc/ssh_host_key" => {
            let data = creds.host_key.as_ref()?;
            (data.len() == size).then(|| data.clone())
        }
        "/etc/ssh_host_mldsa" => {
            let seed = creds.host_mldsa?;
            (size <= seed.len()).then(|| seed[..size].to_vec())
        }
        _ => None,
    }
}

/// Las claves de un fichero, una detrás de otra y a lo sumo `SSH_MAX_AUTORIZADAS`.
fn boot_authorized(path: &str, size: usize) -> alloc::vec::Vec<u8> {
    use soso_abi::SSH_MAX_AUTORIZADAS as MAX;
    let mut data = if !task::v12_io::root_candidate() {
        leer_fichero(path).unwrap_or_default()
    } else if !v12_boot_allowed() {
        return alloc::vec::Vec::new();
    } else {
        let Some(creds) = V12_CREDENTIALS.get() else { return alloc::vec::Vec::new(); };
        let data = match path {
            "/etc/authorized_key" => &creds.authorized,
            "/etc/authorized_mldsa" => &creds.authorized_mldsa,
            _ => return alloc::vec::Vec::new(),
        };
        // En v12 un fichero a medias o con basura no autoriza a nadie.
        if data.len() % size != 0 { return alloc::vec::Vec::new(); }
        data.clone()
    };
    data.truncate((data.len() / size).min(MAX) * size);
    data
}

struct Colas {
    rx: Mutex<VecDeque<u8>>,
    tx: Mutex<VecDeque<u8>>,
}

static COLAS: [Colas; SSH_SESSIONS] = [
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
    },
    Colas {
        rx: Mutex::new(VecDeque::new()),
        tx: Mutex::new(VecDeque::new()),
    },
];

/// Ranura cuyo canal es un tubo (`exec` sin pty): ver el doc del módulo.
static CRUDO: [AtomicBool; SSH_SESSIONS] = [const { AtomicBool::new(false) }; SSH_SESSIONS];
/// El cliente cerró su entrada (EOF del canal). Sólo cuenta en ranura cruda;
/// en una interactiva el fin de la entrada es ^D, como en un terminal.
static RX_EOF: [AtomicBool; SSH_SESSIONS] = [const { AtomicBool::new(false) }; SSH_SESSIONS];

pub fn crudo(slot: usize) -> bool {
    CRUDO.get(slot).is_some_and(|c| c.load(Ordering::Acquire))
}

pub fn rx_eof(slot: usize) -> bool {
    RX_EOF.get(slot).is_some_and(|c| c.load(Ordering::Acquire))
}

/// ¿Hay algo que leer? En ranura cruda, el EOF también despierta al lector
/// (para que su `read` devuelva 0).
pub fn rx_has_data(slot: usize) -> bool {
    without_interrupts(|| COLAS.get(slot).is_some_and(|c| !c.rx.lock().is_empty()))
        || (crudo(slot) && rx_eof(slot))
}
pub fn rx_pop(slot: usize) -> Option<u8> {
    without_interrupts(|| COLAS.get(slot)?.rx.lock().pop_front())
}
/// Empujar stdout de la shell hacia el canal. La tty SSH es cruda: sin
/// `\r` antes de `\n` el cursor no vuelve al inicio de línea. En una ranura
/// cruda (`exec` sin pty) los bytes van tal cual: `ssh soso cat f > f` tiene
/// que dar el mismo fichero.
pub fn tx_push(slot: usize, data: &[u8]) {
    let Some(colas) = COLAS.get(slot) else {
        return;
    };
    if crudo(slot) {
        without_interrupts(|| colas.tx.lock().extend(data.iter().copied()));
        return;
    }
    without_interrupts(|| {
        let mut tx = colas.tx.lock();
        let mut prev = tx.back().copied();
        for &b in data {
            if b == b'\n' && prev != Some(b'\r') {
                tx.push_back(b'\r');
            }
            tx.push_back(b);
            prev = Some(b);
        }
    });
}

fn colas_vaciar(slot: usize) {
    if let Some(colas) = COLAS.get(slot) {
        colas.rx.lock().clear();
        colas.tx.lock().clear();
    }
    if let (Some(c), Some(e)) = (CRUDO.get(slot), RX_EOF.get(slot)) {
        c.store(false, Ordering::Release);
        e.store(false, Ordering::Release);
    }
}

fn tx_vacia(slot: usize) -> bool {
    COLAS
        .get(slot)
        .is_none_or(|c| without_interrupts(|| c.tx.lock().is_empty()))
}

/// Lee un fichero pequeño del FS montado (claves). None si no existe.
fn leer_fichero(path: &str) -> Option<alloc::vec::Vec<u8>> {
    let ino = crate::vfs::resolve(path).ok()?;
    crate::vfs::read_file(ino).ok()
}

pub fn init() -> bool {
    // Host key: semilla de 32 bytes de /etc/ssh_host_key; si no, generar.
    let key = match boot_key("/etc/ssh_host_key",32) {
        Some(seed) if seed.len() >= 32 => {
            let mut s = [0u8; 32];
            s.copy_from_slice(&seed[..32]);
            SignKey::Ed25519(ed25519_dalek::SigningKey::from_bytes(&s))
        }
        _ => {
            crate::klogln!("ssh: /etc/ssh_host_key ausente, generando host key efímera");
            match SignKey::generate(sunset::KeyType::Ed25519, None) {
                Ok(key) => key,
                Err(_) => {
                    crate::klogln!("ssh: host key generation failed; refusing to start");
                    return false;
                }
            }
        }
    };
    if let sunset::PubKey::Ed25519(pk) = key.pubkey() {
        let b = pk.key.0;
        crate::klogln!(
            "ssh: host key ed25519 {:02x}{:02x}{:02x}{:02x}…{:02x}{:02x}",
            b[0], b[1], b[2], b[3], b[30], b[31]
        );
    }
    HOST_KEY.call_once(|| key);

    let ed = AUTHORIZED.call_once(|| boot_authorized("/etc/authorized_key", 32));
    let pq = AUTHORIZED_MLDSA.call_once(|| boot_authorized("/etc/authorized_mldsa", MLDSA65_PUBKEY_BYTES));
    if !ed.is_empty() {
        crate::klogln!("ssh: auth por clave pública ed25519 (/etc/authorized_key)");
    }
    if !pq.is_empty() {
        crate::klogln!("ssh: auth por clave pública ssh-mldsa-65 (/etc/authorized_mldsa)");
    }
    if ed.is_empty() && pq.is_empty() {
        crate::klogln!("ssh: sin claves autorizadas en /etc: se rechazarán todos los logins");
    }
        if task::v12_io::root_candidate() {
        *V12_MLDSA_SEED.lock()=V12_CREDENTIALS.get().and_then(|c|c.host_mldsa);
        // Optional banner, bounded and read in the boot context, never
        // through the legacy router or the task interrupted by polling.
        V12_MOTD.call_once(|| V12_CREDENTIALS.get().and_then(|c| c.motd.clone()));
    }
    true
}

/// `MlDsaSigningKey::from_seed` usa mucha pila; en `net::init` aún estamos en
/// la pila de arranque y provoca double fault. Se carga en el primer `poll`,
/// sobre una pila propia (`con_pila_propia`).
fn ensure_mldsa_host_key() {
    HOST_KEY_MLDSA.call_once(|| {
        let mldsa = task::pila::con_pila_propia(|| match if task::v12_io::root_candidate() {
            V12_MLDSA_SEED.lock().take().map(|seed|seed.to_vec())
        } else { leer_fichero("/etc/ssh_host_mldsa") } {
            Some(seed) if seed.len() >= 32 => {
                let mut s = [0u8; 32];
                s.copy_from_slice(&seed[..32]);
                SignKey::mldsa65_from_seed(&s)
            }
            _ => {
                crate::klogln!("ssh: /etc/ssh_host_mldsa ausente, generando host key ML-DSA efímera");
                SignKey::generate(sunset::KeyType::Mldsa65, None)
                    .expect("no se pudo generar la host key ML-DSA-65")
            }
        });
        crate::klogln!("ssh: host key ssh-mldsa-65 cargada");
        mldsa
    });
}

/// Rescue builds accept the packager's test key even when the installed root
/// has no matching authorized_key (or a different one). Only used by the
/// out-of-band rescue image; never in a release.
#[cfg(feature = "v12-ssh-rescue")]
const RESCUE_AUTHORIZED_ED25519: [u8; 32] = [
    0x64, 0x32, 0x8b, 0x39, 0x9a, 0xdf, 0x3b, 0x3a, 0x44, 0x6d, 0x30, 0xde,
    0x5a, 0x1a, 0x28, 0xdc, 0x9b, 0x6d, 0x11, 0x45, 0xd4, 0x43, 0x91, 0x74,
    0x0b, 0xe7, 0x7a, 0xc0, 0xe2, 0x68, 0xf4, 0xf0,
];

/// ¿Coincide `pk` con alguna clave autorizada?
fn pubkey_autorizada(pk: &sunset::PubKey) -> bool {
    #[cfg(feature = "v12-ssh-rescue")]
    if let sunset::PubKey::Ed25519(k) = pk
        && k.key.0 == RESCUE_AUTHORIZED_ED25519
    {
        return true;
    }
    if task::v12_io::root_candidate() && !v12_boot_allowed() { return false; }
    let esta = |claves: &Once<alloc::vec::Vec<u8>>, k: &[u8]|
        claves.get().is_some_and(|c| c.chunks_exact(k.len()).any(|c| c == k));
    match pk {
        sunset::PubKey::Ed25519(k) => esta(&AUTHORIZED, &k.key.0),
        sunset::PubKey::Mldsa65(k) => esta(&AUTHORIZED_MLDSA, k.key.0.as_slice()),
        _ => false,
    }
}

/// Estado de una sesión SSH en una ranura.
pub struct SshSession {
    slot: u8,
    runner: Runner<'static, Server>,
    chan: Option<ChanHandle>,
    shell_pid: Option<u64>,
    authenticated: bool,
    /// La shell llegó a lanzarse (para cerrar el socket cuando muera).
    tuvo_shell: bool,
    /// El cliente pidió pty: la sesión es un terminal, no un tubo.
    pty: bool,
    /// Lanzado por `exec`: al morir se manda `exit-status`.
    es_exec: bool,
    /// Código de salida de la orden de `exec`, pendiente de mandar.
    salida: Option<u8>,
    /// `uptime_ms` de la muerte de la shell: falta vaciar TX antes de cerrar
    /// el canal, pero no indefinidamente (ver `GRACIA_TX_MS`).
    muerte_ms: Option<u64>,
    /// `uptime_ms` del `socket.close()` que iniciamos nosotros. Marca el
    /// comienzo del plazo de gracia del cierre ordenado.
    cierre_ms: Option<u64>,
    /// Buffer de entrada persistente (ver lección del prototipo: `input`
    /// puede aceptar parcialmente y devolver 0).
    netbuf: [u8; 4096],
    pos: usize,
    have: usize,
}

impl SshSession {
    fn new(slot: u8) -> Self {
        Self {
            slot,
            runner: Runner::new_server_owned(),
            chan: None,
            shell_pid: None,
            authenticated: false,
            tuvo_shell: false,
            pty: false,
            es_exec: false,
            salida: None,
            muerte_ms: None,
            cierre_ms: None,
            netbuf: [0; 4096],
            pos: 0,
            have: 0,
        }
    }
}

/// Plazo máximo para vaciar TX hacia el canal tras morir la shell. Si el
/// cliente deja de abrir ventana, se cierra igual y se pierde lo que quede:
/// peor que perder unos bytes es no cerrar la sesión nunca.
const GRACIA_TX_MS: u64 = 2_000;

static SESIONES: [Mutex<Option<SshSession>>; SSH_SESSIONS] = [
    Mutex::new(None),
    Mutex::new(None),
    Mutex::new(None),
    Mutex::new(None),
];

/// Vuelve a LISTEN **sin** RST. `abort()` pone CLOSED y smoltcp manda un RST;
/// en el AX200 del ROG eso tumba la radio (`No route to host`) y el Enter
/// siguiente en consola acaba en panic. `listen` admite Closed y TimeWait
/// (`is_open` es falso); CloseWait se cierra con FIN (`close` → LastAck).
fn reciclar_listen(
    slot: usize,
    socket: &mut tcp::Socket,
    guard: &mut Option<SshSession>,
    motivo: &str,
    escuchar: bool,
) {
    if guard.is_some() {
        teardown(slot, guard);
        crate::klogln!("ssh[{slot}]: sesión cerrada ({motivo})");
    }
    match socket.state() {
        tcp::State::Closed | tcp::State::TimeWait => {
            if escuchar {
                let _ = socket.listen(SSH_PORT);
            }
        }
        tcp::State::CloseWait | tcp::State::Established | tcp::State::SynReceived => {
            socket.close();
        }
        _ => {}
    }
}

/// Ranura que debe tener `listen(22)` activo: la que ya acepta o la primera libre.
pub fn elegir_listener(states: &[(usize, tcp::State)]) -> Option<usize> {
    for &(slot, st) in states {
        if matches!(
            st,
            tcp::State::Listen | tcp::State::SynSent | tcp::State::SynReceived
        ) {
            return Some(slot);
        }
    }
    for &(slot, st) in states {
        if matches!(st, tcp::State::Closed | tcp::State::TimeWait) {
            return Some(slot);
        }
    }
    None
}

/// Firmar el saludo y verificar al cliente con ML-DSA no cabe en la pila del
/// kernel (ver `task::pila`), y lo primero lo elige cualquiera que conecte,
/// antes de identificarse. `net::poll` es de uno en uno: basta con una.
static PILA_SESION: task::pila::Guardada = task::pila::Guardada::new();

/// Avanza la sesión SSH usando `socket` como transporte. Llamada desde
/// `net::poll` con el socket TCP del puerto 22 ya poll-eado por la iface.
pub fn poll(slot: usize, socket: &mut tcp::Socket, escuchar: bool) {
    use tcp::State;
    ensure_mldsa_host_key();
    let Some(mutex) = SESIONES.get(slot) else {
        return;
    };
    let mut guard = mutex.lock();

    match socket.state() {
        State::Closed | State::TimeWait => {
            reciclar_listen(slot, socket, &mut guard, "fin", escuchar);
            return;
        }
        State::Listen | State::SynSent | State::SynReceived => {
            if guard.is_some() {
                teardown(slot, &mut guard);
            }
            return;
        }
        // El cliente cerró (Ctrl-C, hangup): FIN nuestro, no RST.
        State::CloseWait => {
            reciclar_listen(slot, socket, &mut guard, "cliente", escuchar);
            return;
        }
        // Cierre ordenado en curso. Sin sesión no inventar otra.
        State::FinWait1 | State::FinWait2 | State::Closing | State::LastAck => {
            if guard.is_none() {
                return;
            }
        }
        State::Established => {}
    }

    if guard.is_none() {
        if socket.state() != State::Established {
            return;
        }
        colas_vaciar(slot);
        *guard = Some(SshSession::new(slot as u8));
    }
    let drive_err = {
        let sess = guard.as_mut().unwrap();
        PILA_SESION.con(|| drive(sess, socket)).err()
    };
    if let Some(e) = drive_err {
        crate::klogln!("ssh[{slot}]: sesión terminada ({e:?})");
        reciclar_listen(slot, socket, &mut guard, "error", escuchar);
    }
}

/// Cierra la shell y limpia el estado de la sesión.
fn teardown(slot: usize, guard: &mut Option<SshSession>) {
    if let Some(s) = guard.as_ref()
        && s.es_exec
        && let Some(pid) = s.shell_pid
    {
        task::olvidar_salida(pid);
    }
    task::kill_console(Console::Ssh(slot as u8));
    colas_vaciar(slot);
    *guard = None;
}

fn drive(sess: &mut SshSession, socket: &mut tcp::Socket) -> Result<(), sunset::Error> {
    let slot = sess.slot as usize;
    let key_ed = HOST_KEY.get().expect("ssh sin host key ed25519");
    let key_pq = HOST_KEY_MLDSA.get().expect("ssh sin host key ML-DSA");
    let colas = COLAS.get(slot).expect("ranura ssh inválida");

    // 1) Rellenar netbuf desde el socket si está vacío y el runner acepta.
    if sess.pos == sess.have && sess.runner.is_input_ready() && socket.can_recv() {
        sess.pos = 0;
        sess.have = 0;
        let buf = &mut sess.netbuf;
        sess.have = socket.recv(|datos| {
            let n = datos.len().min(buf.len());
            buf[..n].copy_from_slice(&datos[..n]);
            (n, n)
        }).unwrap_or(0);
    }

    // 2) Alimentar lo que el runner acepte ahora.
    if sess.pos < sess.have && sess.runner.is_input_ready() {
        let c = sess.runner.input(&sess.netbuf[sess.pos..sess.have])?;
        sess.pos += c;
    }

    // 3) Drenar TODOS los eventos pendientes de este payload.
    loop {
        let mut mas = true;
        let mut abrir_shell = false;
        let mut orden: Option<String> = None;
        {
            let ev = sess.runner.progress()?;
            match ev {
                Event::Serv(ServEvent::Hostkeys(h)) => {
                    h.hostkeys(&[key_ed, key_pq])?;
                }
                Event::Serv(ServEvent::FirstAuth(mut a)) => {
                    // Solo clave pública: nada de aceptar el primer intento
                    // ni contraseña. Se ofrece 'publickey' y se rechaza.
                    a.set_auth_methods(false, true)?;
                    a.reject()?;
                }
                Event::Serv(ServEvent::PasswordAuth(a)) => {
                    a.reject()?;
                }
                Event::Serv(ServEvent::PubkeyAuth(a)) => {
                    // Aceptar solo si la clave presentada es la autorizada.
                    let ok = a.pubkey().map(|pk| pubkey_autorizada(&pk)).unwrap_or(false);
                    if ok {
                        a.allow()?;
                    } else {
                        a.reject()?;
                    }
                }
                Event::Serv(ServEvent::Authenticated) => { sess.authenticated = true; }
                Event::Serv(ServEvent::OpenSession(o)) => {
                    sess.chan = Some(o.accept()?);
                }
                Event::Serv(ServEvent::SessionPty(p)) => {
                    p.succeed()?;
                    sess.pty = true;
                }
                Event::Serv(ServEvent::SessionEnv(e)) => {
                    // Aceptar e ignorar las variables de entorno.
                    e.succeed()?;
                }
                Event::Serv(ServEvent::SessionShell(r)) => {
                    if sess.tuvo_shell || (task::v12_io::root_candidate()
                        && (!sess.authenticated || !v12_boot_allowed())) {
                        r.fail()?;
                    } else {
                        r.succeed()?;
                        abrir_shell = true;
                    }
                }
                Event::Serv(ServEvent::SessionExec(r)) => {
                    // Una orden por canal, como en OpenSSH.
                    match r.command() {
                        Ok(c) if !sess.tuvo_shell && (!task::v12_io::root_candidate()
                            || (sess.authenticated && v12_boot_allowed())) => {
                            orden = Some(String::from(c));
                            r.succeed()?;
                        }
                        _ => r.fail()?,
                    }
                }
                Event::Serv(ServEvent::SessionSubsystem(r)) => {
                    // `sftp` (y `scp`, que va por SFTP desde OpenSSH 9): un servidor en userspace atado al canal, como un exec.
                    match r.command() {
                        Ok("sftp") if !sess.tuvo_shell && (!task::v12_io::root_candidate()
                            || (sess.authenticated && v12_boot_allowed())) => {
                            orden = Some(String::from("/bin/sftp-server"));
                            r.succeed()?;
                        }
                        _ => r.fail()?,
                    }
                }
                Event::Serv(ServEvent::Defunct) => {
                    return Err(sunset::Error::ChannelEOF);
                }
                Event::Serv(_) => {}
                Event::Cli(_) => {}
                Event::None => mas = false,
                Event::Progressed => {}
            }
        }
        // Fuera del préstamo del evento: ya se puede tocar sess.
        if abrir_shell {
            lanzar_shell(sess);
        }
        if let Some(o) = orden {
            lanzar_exec(sess, &o);
        }
        if !mas {
            break;
        }
    }

    // 4) ¿Terminó la shell? Anotarlo, pero NO cerrar el canal todavía: lo que
    // quede en TX (el "$ " y el eco de `exit`, y a veces la última línea de
    // salida) aún tiene que pasar al canal en el paso 5. El canal se cierra
    // en el paso 5b, cuando TX ya está vacía.
    if let Some(pid) = sess.shell_pid
        && !task::exists(pid)
    {
        if sess.es_exec {
            // Muerto sin código (no debería pasar: todas las muertes pasan
            // por `despertar_padre`): 255, como OpenSSH cuando no lo sabe.
            sess.salida = Some(task::tomar_salida(pid).unwrap_or(255));
            task::olvidar_salida(pid);
        }
        sess.shell_pid = None;
        sess.muerte_ms = Some(pit::uptime_ms());
    }

    // 5) E/S del canal: recibido → RX (stdin de la shell); TX → canal.
    if let Some(ch) = &sess.chan {
        let console = Console::Ssh(sess.slot);
        // Entrada: del canal a la cola RX.
        let mut cbuf = [0u8; 1024];
        match sess.runner.read_channel(ch, ChanData::Normal, &mut cbuf) {
            Ok(n) if n > 0 => {
                let tubo = crudo(slot);
                for &b in &cbuf[..n] {
                    if tubo {
                        colas.rx.lock().push_back(b);
                    } else if let Some(sig) = task::senal_de_tecla(b) {
                        task::signal_console(console, sig as u8);
                    } else {
                        colas.rx.lock().push_back(b);
                    }
                }
            }
            Ok(_) => {}
            // El EOF del cliente NO pierde entrada: medido con sonda, lo que
            // manda llega siempre antes (`read_channel Ok(15)` con el payload
            // completo). Lo que sí rompe es la reacción de sunset a ese EOF:
            // `channel.rs::handle_eof` ESPEJA un ChannelEof de vuelta
            // (`if !self.sent_eof { s.send(ChannelEof) }`, con su propio
            // "//TODO: check existing state?"), o sea que anuncia "no enviaré
            // más datos" solo porque el cliente dejó de enviar. El EOF es por
            // dirección, así que eso es incorrecto: OpenSSH lo recibe, cierra
            // su salida ("output drain -> closed") y TIRA todo lo que la shell
            // imprima después. Efecto práctico: `printf 'cmd\n' | ssh` ejecuta
            // el comando (verificado escribiendo un fichero y leyéndolo en otra
            // sesión) pero no devuelve NADA de su salida.
            // Por eso los arneses (xtask/src/test.rs, scripts/l6-g1-vfio-test.sh)
            // mantienen stdin abierto con un FIFO y nunca cierran la entrada.
            // Arreglarlo de verdad exige parchear sunset.
            Err(sunset::Error::ChannelEOF) => {
                if let Some(e) = RX_EOF.get(slot) {
                    e.store(true, Ordering::Release);
                }
            }
            Err(e) => return Err(e),
        }
        // Salida: de la cola TX al canal, mientras quepa.
        loop {
            let listo = sess.runner.write_channel_ready(ch, ChanData::Normal)?.unwrap_or(0);
            if listo == 0 {
                break;
            }
            let mut chunk = [0u8; 1024];
            let n = {
                let mut tx = colas.tx.lock();
                let n = tx.len().min(chunk.len()).min(listo);
                for c in chunk.iter_mut().take(n) {
                    *c = tx.pop_front().unwrap();
                }
                n
            };
            if n == 0 {
                break;
            }
            let escrito = sess.runner.write_channel(ch, ChanData::Normal, &chunk[..n])?;
            // Si el canal aceptó menos de lo sacado, devolver el resto a TX.
            if escrito < n {
                let mut tx = colas.tx.lock();
                for &b in chunk[escrito..n].iter().rev() {
                    tx.push_front(b);
                }
                break;
            }
        }
    }

    // 5b) La shell murió y TX ya está vacía (o se agotó el plazo): cerrar el
    // canal. El plazo importa porque si el cliente deja de abrir ventana, TX
    // no se vacía nunca y sin él la sesión no terminaría jamás.
    if let Some(t) = sess.muerte_ms
        && (tx_vacia(slot) || pit::uptime_ms().saturating_sub(t) >= GRACIA_TX_MS)
        && let Some(ch) = sess.chan.take()
    {
        if let Some(code) = sess.salida.take() {
            sess.runner.exit_status(&ch, code as u32)?;
        }
        sess.runner.channel_done(ch)?;
    }

    // 6) Volcar la salida del runner al socket.
    while socket.can_send() {
        let out = sess.runner.output_buf();
        if out.is_empty() {
            break;
        }
        let escrito = socket.send_slice(out).unwrap_or(0);
        if escrito == 0 {
            break;
        }
        sess.runner.consume_output(escrito);
    }

    // 7) La shell terminó y ya no queda nada por enviar: cerrar el socket
    // para que el cliente reciba el FIN y salga limpiamente (sunset 0.5 no
    // manda exit-status; el cierre del canal + TCP es la señal de fin).
    if sess.tuvo_shell
        && sess.shell_pid.is_none()
        && sess.chan.is_none()
        && sess.runner.output_buf().is_empty()
    {
        if sess.cierre_ms.is_none() {
            sess.cierre_ms = Some(pit::uptime_ms());
        }
        socket.close();
    }
    Ok(())
}

/// Lanza /bin/sosh con su consola atada a este canal SSH. Antes empuja el
/// motd al canal (aparece antes del banner de la shell).
fn lanzar_shell(sess: &mut SshSession) {
    if sess.shell_pid.is_some() {
        return; // ya hay shell
    }
    let slot = sess.slot as usize;
    let console = Console::Ssh(sess.slot);
    if task::v12_io::root_candidate() {
        if let Some(motd) = V12_MOTD.get().and_then(|m| m.as_ref()) {
            tx_push(slot, motd);
        }
    } else if let Some(motd) = leer_fichero("/etc/motd") {
        tx_push(slot, &motd);
    }
    match task::spawn_console("/bin/sosh", "", 0, console) {
        Ok(pid) => {
            task::session_leader(pid, console);
            crate::klogln!("ssh[{slot}]: sesión abierta, /bin/sosh pid {pid}");
            sess.shell_pid = Some(pid);
            sess.tuvo_shell = true;
        }
        Err(e) => crate::println!("ssh[{slot}]: no pude lanzar sosh (errno {e})"),
    }
}

/// `exec`: lanza `/bin/sosh -c ORDEN` atado al canal. Sin motd: la salida
/// es la de la orden y nada más. Sin pty, la ranura queda cruda.
fn lanzar_exec(sess: &mut SshSession, orden: &str) {
    if sess.shell_pid.is_some() || sess.tuvo_shell {
        return;
    }
    let slot = sess.slot as usize;
    let console = Console::Ssh(sess.slot);
    if !sess.pty
        && let Some(c) = CRUDO.get(slot)
    {
        c.store(true, Ordering::Release);
    }
    let argv = [String::from("/bin/sosh"), String::from("-c"), String::from(orden)];
    let stdio = [
        soso_abi::FD_INHERIT_TTY,
        soso_abi::FD_INHERIT_TTY,
        soso_abi::FD_INHERIT_TTY,
        soso_abi::FD_KERNEL_LOG,
    ];
    sess.es_exec = true;
    sess.tuvo_shell = true;
    match task::spawn_console_io("/bin/sosh", &argv, 0, console, stdio, "") {
        Ok(pid) => {
            task::vigilar_salida(pid);
            // Entre el spawn y esta línea otro core podría ya correrlo, pero
            // sosh tarda milisegundos en arrancar y aquí son nanosegundos; si
            // aun así muriera antes, se mandaría 255.
            task::session_leader(pid, console);
            crate::klogln!("ssh[{slot}]: exec, /bin/sosh -c pid {pid}");
            sess.shell_pid = Some(pid);
        }
        Err(e) => {
            crate::klogln!("ssh[{slot}]: no pude lanzar sosh -c (errno {e})");
            let msg = b"soso: no pude lanzar /bin/sosh\n";
            tx_push(slot, msg);
            sess.salida = Some(127);
            sess.muerte_ms = Some(pit::uptime_ms());
        }
    }
}
