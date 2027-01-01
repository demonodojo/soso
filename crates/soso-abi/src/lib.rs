//! ABI kernel ↔ userspace de soso: números de syscall, errnos y structs
//! compartidas. Todo x86_64 little-endian, repr(C).
//!
//! Convención de llamada: `syscall` con nº en rax, argumentos en
//! rdi/rsi/rdx/r10, retorno en rax (i64; negativo = -errno). El kernel
//! preserva rsp y los registros callee-saved (rbx, rbp, r12-r15); el resto
//! se consideran clobber de la instrucción.

#![no_std]

pub mod idmap;

// ---- números de syscall ----

/// Versión de la ABI de syscalls que publica este kernel.
///
/// La declara cada release en su manifiesto (`abi=`) y el cliente la compara
/// antes de bajar nada: un paquete con otra ABI trae binarios que este kernel
/// no sabe atender, y eso sólo se descubriría al reiniciar. Súbela al cambiar
/// o retirar una syscall, no al añadir una.
pub const ABI_VERSION: u32 = 1;

pub const SYS_EXIT: u64 = 0;
pub const SYS_READ: u64 = 1;
pub const SYS_WRITE: u64 = 2;
pub const SYS_OPEN: u64 = 3;
pub const SYS_CLOSE: u64 = 4;
pub const SYS_SEEK: u64 = 5;
pub const SYS_STAT: u64 = 6;
pub const SYS_GETDENTS: u64 = 7;
pub const SYS_MKDIR: u64 = 8;
pub const SYS_UNLINK: u64 = 9;
pub const SYS_SPAWN: u64 = 10;
pub const SYS_WAIT: u64 = 11;
pub const SYS_SBRK: u64 = 12;
pub const SYS_SLEEP_MS: u64 = 13;
/// Apaga (`HALT_APAGAR`) o reinicia (`HALT_REINICIAR`). No vuelve si funciona.
pub const SYS_HALT: u64 = 14;
pub const HALT_APAGAR: u64 = 0;
pub const HALT_REINICIAR: u64 = 1;
pub const SYS_MMAP: u64 = 15;
pub const SYS_MUNMAP: u64 = 16;
pub const SYS_GPU_INFO: u64 = 17;
pub const SYS_GPU_ALLOC: u64 = 18;
pub const SYS_GPU_MAP: u64 = 19;
pub const SYS_GPU_SUBMIT: u64 = 20;
pub const SYS_GPU_READ: u64 = 33;
pub const SYS_GPU_FREE: u64 = 34;
/// Contadores de memoria física (frames de 4 KiB).
pub const SYS_MEMINFO: u64 = 35;
pub const SYS_IOSTAT: u64 = 36;

/// Lista discos raw para instalación (`DiskInfo` en buffer de usuario).
pub const SYS_DISK_LIST: u64 = 37;
/// Lee sectores de 512 B: `(id, lba, buf, len)`.
pub const SYS_DISK_READ: u64 = 38;
/// Escribe sectores de 512 B en NVMe destino: `(id, lba, buf, len)`.
pub const SYS_DISK_WRITE: u64 = 39;
/// Resuelve un nombre DNS a IPv4 (`host_ptr`, `host_len`, `out: *mut u8[4]`).
pub const SYS_DNS_RESOLVE: u64 = 40;
/// Escribe la petición de arranque en `SOSOBOOT.TXT` de la ESP live:
/// `(buf, len)`. Es el único camino por el que userspace toca el disco de
/// arranque, y solo ese fichero pre-creado. Lo lee el shim UEFI en el
/// siguiente arranque para registrar la entrada `Boot####`.
pub const SYS_BOOTREQ_WRITE: u64 = 41;
/// Lee ese mismo fichero: `(buf, len)`. Devuelve los bytes leídos.
pub const SYS_BOOTREQ_READ: u64 = 42;
/// Import atómico de modelos en sosomfs (ver `som_import`).
pub const SYS_SOM_BEGIN: u64 = 43;
pub const SYS_SOM_PUT: u64 = 44;
pub const SYS_SOM_COMMIT: u64 = 45;
pub const SYS_SOM_ABORT: u64 = 46;
pub const SYS_SOM_SCRATCH_ALLOC: u64 = 47;
pub const SYS_SOM_SCRATCH_WRITE: u64 = 48;
pub const SYS_SOM_SCRATCH_READ: u64 = 49;
pub const SYS_SOM_SCRATCH_FREE: u64 = 50;
pub const SYS_GETPID: u64 = 51;
pub const SYS_KILL: u64 = 52;
pub const SYS_SETPGID: u64 = 53;
pub const SYS_SETSID: u64 = 54;
pub const SYS_TCSETPGRP: u64 = 55;
/// Escanea redes WiFi (`out: *mut WifiBss`, `max`). Devuelve el número de BSS.
pub const SYS_WIFI_SCAN: u64 = 56;
/// Estado del adaptador WiFi (`out: *mut WifiStatus`).
pub const SYS_WIFI_STATUS: u64 = 57;
/// Asocia a una red: `(ssid_ptr, ssid_len, psk_ptr, psk_len)`. `psk_len=0` = abierta.
pub const SYS_WIFI_CONNECT: u64 = 58;
/// Abre captura de audio: `(format_ptr)` → fd lógico 0 si ok.
pub const SYS_AUDIO_OPEN: u64 = 59;
/// Lee PCM: `(buf, len, overrun_ptr)` → bytes leídos; `overrun_ptr` recibe 0/1.
pub const SYS_AUDIO_READ: u64 = 60;
/// Cierra captura de audio.
pub const SYS_AUDIO_CLOSE: u64 = 61;
/// Información del framebuffer GOP.
pub const SYS_FB_INFO: u64 = 62;
/// Modo consola (0) o gráfico userspace (1): cede la consola de texto.
pub const SYS_FB_SET_MODE: u64 = 63;
/// Copia un búfer de píxeles al framebuffer físico.
pub const SYS_FB_PRESENT: u64 = 64;
/// Lee eventos de ratón/teclado pendientes.
pub const SYS_INPUT_POLL: u64 = 65;
/// Copia un rectángulo del búfer lógico al GOP. `(buf, len, x|y<<16, w|h<<16)`.
pub const SYS_FB_PRESENT_RECT: u64 = 97;
/// Señal de vida del dueño del modo gráfico: `(plazo_ms)`.
///
/// El dueño promete volver a llamarla dentro de `plazo_ms` (0 desactiva el
/// vigilante). Si no lo hace —se quedó bloqueado con un cliente que no lee, o
/// girando—, el scheduler mata **sólo su grupo de procesos** y recupera la
/// consola de texto, igual que Ctrl+Alt+Retroceso. Así un escritorio colgado
/// no se lleva por delante la shell desde la que se lanzó.
pub const SYS_FB_KEEPALIVE: u64 = 104;
/// Ajusta el tamaño de un PTY a partir de su fd maestro (cols, filas).
pub const SYS_PTY_RESIZE: u64 = 105;
/// Devuelve el tamaño de la consola actual: filas en los 32 bits altos, columnas en los bajos.
pub const SYS_TTY_SIZE: u64 = 106;
/// `(sig, manejador, flags, restaurador)` → manejador anterior.
///
/// `manejador` es [`SIG_DFL`], [`SIG_IGN`] o la dirección de un
/// `extern "C" fn(sig: u64)`. `restaurador` es a donde vuelve el manejador con
/// `ret`: una rutina que llama a [`SYS_SIGRETURN`] (libsoso trae una). `flags`
/// es 0; cualquier otro valor da `EINVAL`, para poder darle uso más adelante.
/// SIGKILL y SIGSTOP no se pueden capturar ni ignorar.
pub const SYS_SIGACTION: u64 = 107;
/// Vuelta de un manejador: el kernel lee el [`SigFrame`] que hay justo
/// debajo de `rsp` y reanuda donde se interrumpió. No vuelve.
pub const SYS_SIGRETURN: u64 = 108;
/// `(how, set)` → máscara anterior. `how` es [`SIG_BLOCK`], [`SIG_UNBLOCK`] o
/// [`SIG_SETMASK`]. SIGKILL y SIGSTOP no se pueden bloquear.
pub const SYS_SIGPROCMASK: u64 = 109;
/// Señales pendientes del hilo (máscara de bits [`sig_bit`]).
pub const SYS_SIGPENDING: u64 = 110;
/// `(ms)` → ms que le quedaban a la alarma anterior. Al vencer llega SIGALRM;
/// `0` la cancela.
pub const SYS_ALARM: u64 = 111;
/// `(pid, flags)`: espera a un hijo concreto (`pid > 0`), a cualquiera (`-1`),
/// a uno del grupo `-pid` (`pid < -1`) o del grupo propio (`0`). Devuelve
/// [`waitpid_pack`]; con [`WNOHANG`] y nada que recoger, `0`.
pub const SYS_WAITPID: u64 = 112;
/// `write(fd, buf, len)` con plazo en ms para un socket TCP: si en ese tiempo
/// no cabe ni un byte devuelve `EAGAIN` sin haber escrito nada; con `0` no
/// duerme. Puede escribir menos de `len`, como `write`. Con otro tipo de fd es
/// un `write` normal. Sirve para que un servidor no se quede colgado con un
/// cliente que no lee (el `write` normal espera hasta 30 s).
pub const SYS_WRITE_TIMEOUT: u64 = 113;
/// `(fd)` → `1` si el descriptor es una terminal (consola del proceso o
/// maestro de PTY), `0` si no. Un fd cerrado o fuera de rango no es error:
/// también devuelve `0`, como `isatty(3)`. Tampoco es terminal la consola de una
/// orden suelta por SSH sin pty: es un tubo.
pub const SYS_ISATTY: u64 = 114;
/// `(lista, n, plazo_ms)`: duerme hasta que alguna de las `n` entradas `u32` de
/// `lista` esté lista o venza el plazo (`0` = sólo mirar; `u64::MAX` = sin
/// plazo). Cada entrada es un fd o [`ESPERAR_ENTRADA`] (la cola de
/// `input_poll`). Listo = leer no se bloquearía: datos, fin de flujo, conexión
/// pendiente en un listener, una tecla en la terminal del proceso, o un PTY sin
/// nadie vivo al otro lado. Al volver,
/// el kernel pone [`ESPERAR_LISTO`] en las entradas listas y devuelve cuántas
/// hay (`0` = venció el plazo). Un fd que no sirve cuenta como listo. Syscall
/// nuevo (no sube `ABI_VERSION`).
pub const SYS_ESPERAR: u64 = 115;
/// Batería y cargador: `(out: *mut Bateria, modo)`. El kernel ejecuta los
/// métodos ACPI de la placa (`_BST`, `_BIF`/`_BIX`, `_PSR`) como mucho cada
/// pocos segundos; entre medias devuelve lo último leído. La primera llamada
/// carga las tablas ACPI y puede tardar. `0` = ok (con `flags == 0` si la
/// máquina no tiene ni batería ni cargador). Con [`BATERIA_SIN_ESPERAR`] en
/// `modo` no carga ni espera: `-EAGAIN` si aún no hay lectura. Syscall nuevo
/// (no sube `ABI_VERSION`): un kernel viejo devuelve `-ENOSYS`.
pub const SYS_BATERIA: u64 = 116;
/// `modo` de `SYS_BATERIA`: devolver lo último sin cargar tablas ni esperar.
pub const BATERIA_SIN_ESPERAR: u64 = 1;
/// Direcciones de un socket TCP: `(fd, out: *mut [SockAddr; 2])` escribe
/// `[local, remota]`. Un listener da la remota a ceros; una conexión loopback,
/// `127.0.0.1` en los dos extremos. Es lo que necesitan `local_addr`,
/// `peer_addr` y el `accept` de `std::net`. Syscall nuevo (no sube
/// `ABI_VERSION`): un kernel viejo devuelve `-ENOSYS`.
pub const SYS_TCP_ADDRS: u64 = 117;
/// `dup(oldfd)`: copia el descriptor en el número libre más bajo y lo
/// devuelve. Un socket TCP lleva cuenta de sus copias: cerrar una no corta la
/// conexión de las demás. Syscall nuevo (no sube `ABI_VERSION`).
pub const SYS_DUP: u64 = 118;
/// `(addr: *const SockAddr)` → fd de un socket UDP ligado a esa dirección.
/// IP `0.0.0.0` o la de la interfaz = red y local; `127.x` = sólo local;
/// puerto `0` = uno efímero libre. `SYS_TCP_ADDRS` da la local (la remota a
/// ceros). Syscall nuevo (no sube `ABI_VERSION`).
pub const SYS_UDP_BIND: u64 = 119;
/// `(fd, buf, len, destino: *const SockAddr)` → bytes enviados. A `127.x` o a
/// la IP propia se entrega sin pasar por la red; si nadie escucha, se pierde
/// (es UDP). `EMSGSIZE` por encima de 1472 bytes hacia la red (no se
/// fragmenta) o de 65507 en local; `EAGAIN` con la cola de envío llena.
pub const SYS_UDP_SEND_TO: u64 = 120;
/// `(fd, buf, len, io: *mut UdpRecv)` → bytes copiados de **un** datagrama (lo
/// que no quepa en `buf` se pierde, como en `recvfrom`). Lee `io.plazo_ms`
/// (`0` = no esperar, `EAGAIN`; `u64::MAX` = sin plazo; vencido = `EAGAIN`) y
/// escribe el remitente en `io.origen`.
pub const SYS_UDP_RECV_FROM: u64 = 121;
/// `(fd)`: `shutdown(Write)` de un socket TCP conectado. El otro extremo lee
/// lo pendiente y luego fin de flujo; este puede seguir leyendo. Escribir
/// después da `EPIPE`. Syscall nuevo (no sube `ABI_VERSION`).
pub const SYS_TCP_SHUTDOWN: u64 = 122;

pub const SYS_DLOPEN: u64 = 123;
pub const SYS_DLSYM: u64 = 124;
pub const SYS_DLCLOSE: u64 = 125;
pub const SYS_SYMLINK: u64 = 126;
pub const SYS_READLINK: u64 = 127;
pub const SYS_LSTAT: u64 = 128;
pub const SYS_LINK: u64 = 129;
/// Irreversibly remove capability bits from the calling process and all
/// tasks sharing its address space. Already admitted syscalls may finish.
pub const SYS_CAP_DROP: u64 = 130;
/// Monotonic syscall restrictions for the current address space and future
/// descendants. Does not revoke already opened descriptors or admitted calls.
pub const SYS_RESTRICT_SYSCALLS: u64 = 131;
pub const RESTRICT_NEW_TASKS: u64 = 1 << 0;
pub const RESTRICT_NETWORK_ADMISSION: u64 = 1 << 1;
pub const RESTRICT_ALL: u64 = RESTRICT_NEW_TASKS | RESTRICT_NETWORK_ADMISSION;
/// Read a recent kernel security denial by index (0 = newest).
/// Requires CAP_SECURITY_ADMIN; returns ENOENT beyond the retained window.
pub const SYS_SECURITY_AUDIT_READ: u64 = 132;
pub const SECURITY_AUDIT_CAPACITY: usize = 64;
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SecurityAuditRecord {
    pub sequence: u64,
    pub monotonic_ns: u64,
    pub pid: u64,
    pub namespace: u64,
    pub uid: u64,
    pub linux_abi: u64,
    pub syscall: u64,
    pub errno: i64,
}
/// Revoke capabilities of a live direct host child and all its threads.
/// Requires SecurityAdmin. PIDs are kernel-issued and never reused in a boot.
pub const SYS_CAP_REVOKE_CHILD: u64 = 133;
/// Nonzero, immutable per-boot identity; negative errno if entropy unavailable.
/// Not a credential or a capability.
pub const SYS_BOOT_ID: u64 = 134;
/// Permission-aware SosoFS v12 metadata operations, no legacy fallback.
pub const SYS_CHMOD: u64 = 135;
pub const SYS_CHOWN: u64 = 136;
/// Explicit host account-admin transfer; requires CAP_USER_ADMIN.
pub const SYS_CHOWN_ADMIN: u64 = 137;
/// Native permission-aware lstat, without legacy fallback.
pub const SYS_STAT_V12: u64 = 138;
/// Read-only measured kernel identity; only disposable A2 guest kernels implement it.
pub const SYS_OTA_KERNEL_IDENTITY: u64 = 139;
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct OtaKernelIdentity { pub size: u64, pub sha256: [u8; 32] }
const _: [();40]=[();core::mem::size_of::<OtaKernelIdentity>()];
pub const CAP_CONTAINER_ADMIN: u64 = 1 << 0;
pub const CAP_GPU: u64 = 1 << 1;
pub const CAP_AUDIO: u64 = 1 << 2;
pub const CAP_DISPLAY_INPUT: u64 = 1 << 3;
pub const CAP_WIFI: u64 = 1 << 4;
pub const CAP_DISK_READ: u64 = 1 << 5;
pub const CAP_DISK_WRITE: u64 = 1 << 6;
pub const CAP_SYSTEM_UPDATE: u64 = 1 << 7;
pub const CAP_SHUTDOWN: u64 = 1 << 8;
pub const CAP_MODEL_STORE: u64 = 1 << 9;
pub const CAP_NET_ADMIN: u64 = 1 << 10;
pub const CAP_LOG_READ: u64 = 1 << 11;
pub const CAP_LOG_WRITE: u64 = 1 << 12;
pub const CAP_TELEMETRY: u64 = 1 << 13;
pub const CAP_USER_ADMIN: u64 = 1 << 14;
pub const CAP_PROCESS_ADMIN: u64 = 1 << 15;
pub const CAP_FS_MOUNT: u64 = 1 << 16;
pub const CAP_SECURITY_ADMIN: u64 = 1 << 17;
pub const CAP_ALL: u64 = (1 << 18) - 1;

/// Nombres de capacidad tal como los escribe `capa` (los del enum del kernel),
/// sin distinguir mayúsculas. Fuente única para userspace y tests.
pub const CAP_NOMBRES: [(&str, u64); 18] = [
    ("ContainerAdmin", CAP_CONTAINER_ADMIN), ("Gpu", CAP_GPU), ("Audio", CAP_AUDIO),
    ("DisplayInput", CAP_DISPLAY_INPUT), ("Wifi", CAP_WIFI), ("DiskRead", CAP_DISK_READ),
    ("DiskWrite", CAP_DISK_WRITE), ("SystemUpdate", CAP_SYSTEM_UPDATE),
    ("Shutdown", CAP_SHUTDOWN), ("ModelStore", CAP_MODEL_STORE), ("NetAdmin", CAP_NET_ADMIN),
    ("LogRead", CAP_LOG_READ), ("LogWrite", CAP_LOG_WRITE), ("Telemetry", CAP_TELEMETRY),
    ("UserAdmin", CAP_USER_ADMIN), ("ProcessAdmin", CAP_PROCESS_ADMIN),
    ("FsMount", CAP_FS_MOUNT), ("SecurityAdmin", CAP_SECURITY_ADMIN),
];

/// Traduce una lista separada por comas (`SystemUpdate,DiskRead`) a máscara.
/// `None` si algún nombre no existe o la lista está vacía.
pub fn cap_mascara(lista: &str) -> Option<u64> {
    let mut mascara = 0;
    for nombre in lista.split(',') {
        let nombre = nombre.trim();
        let bit = CAP_NOMBRES.iter().find(|(n, _)| n.eq_ignore_ascii_case(nombre))?.1;
        mascara |= bit;
    }
    (mascara != 0).then_some(mascara)
}

#[cfg(test)]
mod cap_nombres_tests {
    use super::*;

    #[test]
    fn cubre_todas_las_capacidades_una_vez() {
        let mut todas = 0;
        for (_, bit) in CAP_NOMBRES {
            assert_eq!(todas & bit, 0);
            todas |= bit;
        }
        assert_eq!(todas, CAP_ALL);
    }

    #[test]
    fn traduce_listas() {
        assert_eq!(cap_mascara("SystemUpdate"), Some(CAP_SYSTEM_UPDATE));
        assert_eq!(cap_mascara("systemupdate, diskread"), Some(CAP_SYSTEM_UPDATE | CAP_DISK_READ));
        assert_eq!(cap_mascara("Nope"), None);
        assert_eq!(cap_mascara(""), None);
        assert_eq!(cap_mascara("SystemUpdate,"), None);
    }
}

/// Entrada/salida de [`SYS_UDP_RECV_FROM`].
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct UdpRecv {
    /// Salida: quién mandó el datagrama.
    pub origen: SockAddr,
    /// Entrada: cuánto esperar, en ms.
    pub plazo_ms: u64,
}
/// Cuántas claves de cada tipo lee el servidor SSH de `/etc/authorized_key` y
/// `/etc/authorized_mldsa` (una detrás de otra, al arrancar).
pub const SSH_MAX_AUTORIZADAS: usize = 8;

/// Entrada de `SYS_ESPERAR` que espera a la cola de entrada (teclado/ratón).
pub const ESPERAR_ENTRADA: u32 = 0x7fff_ffff;
/// Marca que el kernel pone en una entrada lista de `SYS_ESPERAR`.
pub const ESPERAR_LISTO: u32 = 0x8000_0000;
/// Marca de entrada de `SYS_ESPERAR`: esperar a que **escribir** no se
/// bloquee (hueco en el búfer, conexión establecida, o el otro extremo cerró y
/// escribir daría error), en vez de a que haya algo que leer. Un kernel
/// anterior la ve como un fd inexistente y la da por lista. Se pone junto al
/// fd; para esperar las dos cosas, dos entradas.
pub const ESPERAR_ESCRITURA: u32 = 0x4000_0000;
/// Máximo de entradas de `SYS_ESPERAR`. Un selector como el de `mio` pone
/// dos por socket (lectura y escritura): con 64 no cabían ni las 64 conexiones
/// TCP del sistema.
pub const ESPERAR_MAX: u64 = 256;
/// Abre un pseudo-terminal: devuelve `(fd_maestro << 32) | ranura`.
pub const SYS_PTY_OPEN: u64 = 98;
/// Reserva memoria compartida (`len` alineado); devuelve `id`.
pub const SYS_SHM_CREATE: u64 = 99;
/// Mapea un segmento compartido; devuelve la dirección virtual.
pub const SYS_SHM_MAP: u64 = 100;
/// Libera la referencia del creador sobre `id`.
pub const SYS_SHM_FREE: u64 = 101;
/// Concede a `pid` el derecho de mapear el segmento `id` (sólo el creador).
pub const SYS_SHM_GRANT: u64 = 102;
/// Devuelve el pid del otro extremo en un socket loopback conectado.
pub const SYS_TCP_PEER_PID: u64 = 103;
/// Espera a que termine un QMD encolado con `GPU_SUBMIT_ASYNC` (arg1 = fence).
pub const SYS_GPU_WAIT: u64 = 66;
/// Copia la versión del kernel a un buffer de usuario (`buf`, `len`). Devuelve bytes escritos.
pub const SYS_VERSION: u64 = 67;
/// Escribe en el hueco de actualización de la ESP: `(which, offset, buf, len)`.
/// `which`: `UPD_WHICH_MAILBOX` o `UPD_WHICH_KERNEL`. Offset múltiplo de 512.
pub const SYS_UPD_WRITE: u64 = 68;
/// Lee del hueco: `(which, offset, buf, len)`. Devuelve bytes leídos.
pub const SYS_UPD_READ: u64 = 69;

/// Renombra o mueve: `(old_ptr, old_len, new_ptr, new_len)`.
pub const SYS_RENAME: u64 = 70;
/// Trunca un fichero: `(path_ptr, path_len, size)`.
pub const SYS_TRUNCATE: u64 = 71;
/// Reloj de pared: `(clock_id, out: *mut Timespec)`.
pub const SYS_CLOCK_GETTIME: u64 = 72;
/// Duplica un descriptor: `(oldfd, newfd)`.
pub const SYS_DUP2: u64 = 73;
/// Stat por fd: `(fd, out: *mut Stat)`.
pub const SYS_FSTAT: u64 = 74;
/// Toca mtime: `(path_ptr, path_len, mtime_secs)`.
pub const SYS_UTIME: u64 = 75;
/// Sincroniza un fd abierto para escritura.
pub const SYS_FSYNC: u64 = 76;
/// Cede la CPU al scheduler.
pub const SYS_SCHED_YIELD: u64 = 77;
/// Rellena bytes aleatorios (`buf`, `len`) vía RDRAND.
pub const SYS_GETRANDOM: u64 = 78;
/// Establece FS_BASE del hilo actual (`tls_base`).
pub const SYS_SET_TLS: u64 = 79;
/// Cambia permisos de un rango mmap: `(addr, len, prot)`.
pub const SYS_MPROTECT: u64 = 80;
/// Redimensiona un mmap: `(addr, old_len, new_len, flags)`.
pub const SYS_MREMAP: u64 = 81;
/// Escribe en fd a offset fijo sin mover el cursor: `(fd, buf, len, offset)`.
pub const SYS_PWRITE: u64 = 82;
/// Lee variable de entorno del proceso: `(key_ptr, key_len, val_ptr, val_len)`.
pub const SYS_GETENV: u64 = 83;
/// Redimensiona sosofs/sosomfs en disco GPT live/instalado.
/// `(op, arg, out_ptr)`: `FS_RESIZE_GROW_ROOT` + bloques 4K, o `FS_RESIZE_QUERY` + `FsSpaceInfo`.
pub const SYS_FS_RESIZE: u64 = 84;
/// Volcado inmediato del log de consola a `SOSOLOG.TXT` en la ESP live.
pub const SYS_FATLOG_FLUSH: u64 = 85;
/// Lee el ring de registros de aplicaciones: `(offset, buf_ptr, len) -> n`.
pub const SYS_LOG_READ: u64 = 86;
/// IPv4 de la NIC activa (`out: *mut NetInfo`).
pub const SYS_NETINFO: u64 = 87;
/// Espacio del sistema de ficheros raíz → `FsInfo`. Lo necesita la
/// comprobación previa de una actualización: quedarse sin sitio a mitad es una
/// de las formas típicas de dejar una pareja kernel/rootfs incoherente.
pub const SYS_FSINFO: u64 = 88;
/// Confirma la pareja kernel+rootfs de una actualización aplicada.
///
/// La llama `init` cuando el arranque se acredita. Sin ella, el arranque
/// siguiente ve el registro en `probando` —la señal de que el anterior no
/// llegó a confirmar— y **deshace la actualización**. La lógica vive en el
/// kernel porque ahí está ya el contrato de la transacción.
pub const SYS_TXN_CONFIRM: u64 = 90;
/// ICMP Echo Request a una IPv4: `(addr_be, timeout_ms) → rtt_ms`.
/// `addr_be` es la dirección en orden de red (`u32`). `timeout_ms == 0`
/// usa 1000 ms. 127.0.0.0/8 y la IPv4 propia contestan en 0 ms sin cable.
pub const SYS_PING: u64 = 89;

/// Exclusión de escritores de la actualización: `(op, reserva_bloques) → …`.
///
/// Entre que se respalda y se reinicia, nadie más puede tocar las rutas que
/// administra la release: si otro programa reescribe `/bin/sosh` después del
/// respaldo, la vuelta atrás restauraría encima de un sistema que ya no es el
/// que se copió. Leer no se toca; los que sólo leen siguen con los ficheros
/// viejos.
pub const SYS_TXN_LOCK: u64 = 91;
/// Lista procesos del scheduler: `(out: *mut ProcInfo, max) → n`.
pub const SYS_PSLIST: u64 = 92;
/// Arm a fully staged native format-4 OTA (disposable guest feature only).
pub const SYS_TXN_ARM_A2: u64 = 140;
// Prevent the dispatch-shadowing regression: SYS_FLOCK is a distinct ABI call.
const _: () = assert!(SYS_TXN_ARM_A2 != SYS_FLOCK);
/// «sudo de capacidades»: `(mask) → 0`. Pide estas capacidades (`CAP_*`)
/// para el **siguiente** spawn del proceso llamante. El kernel sólo las
/// concede si el ELF exacto que se lanza figura en su política compilada; si
/// no, ese spawn falla con `EACCES`. La concesión no es heredable y nunca
/// incluye `CAP_SECURITY_ADMIN` (`EINVAL`). En un contenedor, `EPERM`. Una
/// petición nueva sustituye a la pendiente. Ver docs/PLAN-CAPACIDADES-SSH.md.
pub const SYS_CAP_REQUEST: u64 = 141;
/// Borra un modelo de `/models`: `(nombre, len) → 0`. `EBUSY` si algún proceso
/// lo tiene abierto o mapeado, o si hay una importación en curso. Sólo en
/// raíces v12 (`ENOSYS` en las demás).
pub const SYS_SOM_REMOVE: u64 = 142;
/// Lo escrito con `SYS_DISK_WRITE` en un disco tiene que sobrevivir a un corte
/// de luz: `(id) → 0`.
pub const SYS_DISK_FLUSH: u64 = 143;
/// Da de baja la raíz v12 de un NVMe para poder reinstalar encima:
/// `(id, *guid_del_disco[16], nota, len) → 0`. Sus dos superbloques pasan a
/// «instalación sin terminar», con la nota del instalador (hasta
/// `DISK_RETIRE_NOTE_MAX`) dentro, y el disco deja de estar protegido. Sólo desde un live
/// arrancado por USB (`EPERM`), nunca en el disco de arranque (`EBUSY`), y sólo
/// si el GUID es el del disco que hay ahora (`ESTALE`). `EINVAL` si no tiene
/// una raíz v12 o a medio convertir.
pub const SYS_DISK_RETIRE: u64 = 144;
/// La nota va en el segundo bloque, tras su primer sector.
pub const DISK_RETIRE_NOTE_AT: usize = 4096 + 512;
pub const DISK_RETIRE_NOTE_MAX: usize = 4096 - 512;
/// Registra una actualización en el inventario de la raíz cifrada, con una
/// copia de la raíz actual, antes de preparar nada:
/// `(manifiesto, len, *digest_de_metadata.release[32], *mut TxnAdmission) →
/// bytes escritos`. Repetir la petición continúa la que se quedara a medias.
///
/// `ENOSYS`: esta raíz no lleva inventario cifrado y la actualización sigue
/// por el camino de siempre. Cualquier otro error significa que **no** está
/// admitida: `EBUSY` si hay otra sin cerrar, `EEXIST` si ya es la instalada.
/// Con `len == 0` sólo se pregunta si existe el inventario (`EINVAL` si lo hay).
pub const SYS_TXN_ADMIT: u64 = 145;
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxnAdmission { pub attempt: u64, pub transaction: [u8; 32] }
const _: [(); 40] = [(); core::mem::size_of::<TxnAdmission>()];
/// Tomarla para este proceso. `-EBUSY` si ya la tiene otro.
pub const TXN_LOCK_TOMAR: u64 = 1;
/// La operación quedó **armada**: la exclusión deja de tener dueño y dura
/// hasta el reinicio, que es cuando se aplica. El proceso puede terminar.
pub const TXN_LOCK_ARMADO: u64 = 2;
/// Soltarla (la operación se canceló). Sólo el dueño.
pub const TXN_LOCK_SOLTAR: u64 = 3;
/// Consultar: devuelve `TXN_LOCK_LIBRE`, `TXN_LOCK_MIA`, `TXN_LOCK_AJENA` o
/// `TXN_LOCK_ARMADA`.
pub const TXN_LOCK_ESTADO: u64 = 4;

pub const TXN_LOCK_LIBRE: u64 = 0;
pub const TXN_LOCK_MIA: u64 = 1;
pub const TXN_LOCK_AJENA: u64 = 2;
pub const TXN_LOCK_ARMADA: u64 = 3;

pub const FS_RESIZE_GROW_ROOT: u64 = 0;
pub const FS_RESIZE_QUERY: u64 = 1;

/// Informe de espacio para `FS_RESIZE_QUERY`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct FsSpaceInfo {
    pub root_fs_blocks: u64,
    pub root_free_blocks: u64,
    pub root_part_blocks: u64,
    pub models_fs_blocks: u64,
    pub models_used_blocks: u64,
    pub models_part_blocks: u64,
    /// Cuántos bloques 4K se pueden robar del final de modelos.
    pub max_grow_blocks: u64,
}

pub const UPD_WHICH_MAILBOX: u64 = 0;
pub const UPD_WHICH_KERNEL: u64 = 1;
pub const UPD_WHICH_META: u64 = 2;
/// A2-only separate staging image; SOSOKRN.BIN remains the retained kernel backup.
pub const UPD_WHICH_KERNEL_STAGE: u64 = 7;
/// A2-only descriptor for the separate staged kernel image.
pub const UPD_WHICH_KERNEL_STAGE_META: u64 = 8;
/// Four durable 1 KiB records for A2 kernel-pair recovery.
pub const UPD_KERNEL_STAGE_META_SIZE: usize = 16 * 1024;
/// Registro de arranque de la transacción (`SOSOTXN.BIN`, contrato U0/U5a).
pub const UPD_WHICH_TXN: u64 = 3;
/// Identidad live/instalado (`SOSOMODE.TXT`, U2). El cliente la lee para saber
/// el GUID de **esta** ESP, que es lo que ata un punto de recuperación a su
/// instalación.
pub const UPD_WHICH_MODE: u64 = 4;
/// Read-only runtime OTA policy (one 512-byte sector, offset zero).
/// Older kernels return EINVAL for this selector; the original ABI is
/// otherwise unchanged. A1 clients must not interpret a disabled policy
/// as an absent update journal or as permission to stage an operation.
pub const UPD_WHICH_POLICY: u64 = 5;
/// Read-only native 16 KiB format-4 transaction decision (never writable via upd_write).
pub const UPD_WHICH_TXN_NATIVE: u64 = 6;
/// Read-only: what this kernel can do about converting its root to v12 (one
/// 512-byte sector, offset zero). Older kernels return EINVAL.
pub const UPD_WHICH_CONVERSION: u64 = 9;
/// A v11 root on a disk this kernel can convert when asked.
pub const UPD_CONVERSION_AVAILABLE: &[u8] = b"SOSO-CONVERSION v1\nstate=available\n";
pub const UPD_CONVERSION_UNAVAILABLE: &[u8] = b"SOSO-CONVERSION v1\nstate=unavailable\n";
/// Converted and running, but not accredited: the next boot returns to v11.
pub const UPD_CONVERSION_TRIAL: &[u8] = b"SOSO-CONVERSION v1\nstate=trial\n";
pub const UPD_CONVERSION_NATIVE: &[u8] = b"SOSO-CONVERSION v1\nstate=native\n";
/// Request and outcome of a conversion, on the v11 root. The kernel only acts
/// on the exact request, and replaces it before converting: a conversion that
/// does not work out is never retried on its own.
pub const CONVERSION_PATH: &str = "/var/lib/soso-conversion";
pub const CONVERSION_REQUEST: &[u8] = b"pedida\n";
/// The kernel is moving the root to a 4 KiB boundary first. Found on a root that
/// already is on one, it is a request; anywhere else, a move that was cut.
pub const CONVERSION_REALIGNING: &[u8] = b"alineando\n";
pub const CONVERSION_STARTED: &[u8] = b"en-curso\n";
/// A completed rollback identifies the phase that failed to finish.
pub const CONVERSION_UNDONE_INTERRUPTED: &[u8] = b"revertida: preparacion interrumpida\n";
pub const CONVERSION_UNDONE_TRIAL: &[u8] = b"revertida: arranque de prueba sin acreditar\n";
pub const CONVERSION_UNDONE_INCOHERENT: &[u8] = b"revertida: registro de arranque incoherente\n";
pub const CONVERSION_UNDONE_INCOHERENT_PREFIX: &str = "revertida: registro de arranque incoherente: ";
pub const CONVERSION_UNDONE_NOT_MOUNTED: &[u8] = b"revertida: raiz v12 no montada\n";
pub const CONVERSION_UNDONE_CONFIRMATION: &[u8] = b"revertida: fallo al confirmar v12\n";
pub const CONVERSION_RESULT_PATH: &str = "/var/lib/soso-conversion-result";
pub const CONVERSION_RESULT_INCOHERENT_PREFIX: &str = "rejected:transaction-incoherent:";
pub const CONVERSION_REFUSED: &str = "rechazada: ";
pub const UPD_POLICY_SIZE: usize = 512;
pub const UPD_POLICY_DISABLED: &[u8] = b"SOSO-OTA-POLICY v1\nstate=disabled\n";
pub const UPD_POLICY_LEGACY: &[u8] = b"SOSO-OTA-POLICY v1\nstate=legacy\n";
/// Installed v12 root that takes transactional A2 updates.
pub const UPD_POLICY_NATIVE: &[u8] = b"SOSO-OTA-POLICY v1\nstate=native\n";
/// Dedicated offline Primary maintenance image. Never authorizes OTA.
pub const UPD_POLICY_PRIMARY_OFFLINE: &[u8] = b"SOSO-OTA-POLICY v1\nstate=primary-offline\n";
pub const UPD_MAILBOX_SIZE: usize = 4096;
pub const UPD_KERNEL_META_SIZE: usize = 512;
pub const UPD_KERNEL_SLOT_SIZE: u64 = 64 * 1024 * 1024;
/// Tamaño fijo de `SOSOBOOT.TXT`.
pub const BOOTREQ_SIZE: usize = 4096;

pub const WIFI_SSID_MAX: usize = 32;
pub const WIFI_PSK_MAX: usize = 63;
pub const WIFI_SCAN_MAX: usize = 32;
pub const WIFI_PHASE_MAX: usize = 48;
pub const WIFI_FLAG_PRESENT: u32 = 1;
pub const WIFI_FLAG_ALIVE: u32 = 2;
pub const WIFI_FLAG_CONNECTED: u32 = 4;
/// Enlace autorizado: asociada y, si la red es protegida, con el 4-way WPA2
/// terminado y las claves en el firmware. `CONNECTED` sin esto es una
/// asociación que todavía no transporta nada.
pub const WIFI_FLAG_AUTHORIZED: u32 = 8;

#[derive(Clone, Copy)]
#[repr(C)]
pub struct WifiBss {
    pub ssid: [u8; WIFI_SSID_MAX],
    pub ssid_len: u8,
    pub bssid: [u8; 6],
    pub rssi: i8,
    pub channel: u8,
    pub open: u8,
    pub _pad: u8,
}

impl Default for WifiBss {
    fn default() -> Self {
        Self {
            ssid: [0; WIFI_SSID_MAX],
            ssid_len: 0,
            bssid: [0; 6],
            rssi: 0,
            channel: 0,
            open: 0,
            _pad: 0,
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct WifiStatus {
    pub flags: u32,
    pub mac: [u8; 6],
    pub _pad: u16,
    pub phase: [u8; WIFI_PHASE_MAX],
}

impl Default for WifiStatus {
    fn default() -> Self {
        Self {
            flags: 0,
            mac: [0; 6],
            _pad: 0,
            phase: [0; WIFI_PHASE_MAX],
        }
    }
}

// ---- framebuffer ----

pub const FB_FMT_RGB: u8 = 0;
pub const FB_FMT_BGR: u8 = 1;
pub const FB_FMT_U8: u8 = 2;

pub const FB_MODE_CONSOLE: u64 = 0;
pub const FB_MODE_GRAPHICS: u64 = 1;

/// Bit de `FbInfo::_pad`: algún proceso tiene la pantalla en modo gráfico.
/// Un kernel anterior lo deja siempre a 0.
pub const FB_INFO_GRAFICO: u8 = 1 << 0;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct FbInfo {
    pub present: u8,
    pub pixel_format: u8,
    pub bytes_per_pixel: u8,
    pub _pad: u8,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub byte_len: u64,
}

// ---- entrada (ratón / teclado) ----

pub const INPUT_MOUSE_MOVE: u32 = 0;
pub const INPUT_MOUSE_BTN: u32 = 1;
pub const INPUT_KEY: u32 = 2;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct InputEvent {
    pub kind: u32,
    pub x: i32,
    pub y: i32,
    pub button: u32,
    pub key: u32,
    pub pressed: u8,
    pub _pad: [u8; 3],
}

/// `InputEvent.button` en `INPUT_MOUSE_MOVE` y `INPUT_MOUSE_BTN` es la máscara
/// de botones (bit0 izquierdo, bit1 derecho, bit2 central), también mientras
/// el puntero solo se desplaza. En `INPUT_KEY` son modificadores.
pub const INPUT_MOD_SHIFT: u32 = 1 << 0;
pub const INPUT_MOD_CTRL: u32 = 1 << 1;
pub const INPUT_MOD_ALT: u32 = 1 << 2;
pub const INPUT_MOD_ALTGR: u32 = 1 << 3;
pub const INPUT_MOD_SUPER: u32 = 1 << 4;

const _: () = {
    use core::mem::{offset_of, size_of};
    assert!(size_of::<FbInfo>() == 24);
    assert!(size_of::<InputEvent>() == 24);
    assert!(offset_of!(FbInfo, width) == 4);
    assert!(offset_of!(InputEvent, kind) == 0);
    assert!(offset_of!(InputEvent, key) == 16);
};

/// Formato de captura para `SYS_AUDIO_OPEN`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub _pad: u32,
}

/// Bits del valor que devuelve `SYS_GPU_SUBMIT` para SAXPY/MATVF.
///
/// Son DOS preguntas distintas y hacían falta las dos: `ON_GPU` es "lo calculó
/// el silicio de la GPU" (el criterio GO de L6, y no se pone por cortesía) y
/// `COMPUTED` es "el resultado ya está en el búfer, no lo recalcules". El camino
/// de NVIDIA cae en CPU dentro del kernel cuando el canal no está listo: eso es
/// `COMPUTED=1, ON_GPU=0`, y con un solo bit el userspace lo repetía por su
/// cuenta creyendo que no se había hecho nada.
pub const GPU_SUBMIT_ON_GPU: u64 = 1 << 32;
pub const GPU_SUBMIT_COMPUTED: u64 = 1 << 33;
pub const GPU_SUBMIT_ASYNC: u64 = 1 << 34;
pub const GPU_SUBMIT_FENCE_MASK: u64 = 0xffff;
pub const SYS_PIPE: u64 = 21;
pub const SYS_SPAWN_IO: u64 = 22;
pub const SYS_CHDIR: u64 = 23;
pub const SYS_GETCWD: u64 = 24;
pub const SYS_THREAD_SPAWN: u64 = 25;
pub const SYS_FUTEX: u64 = 26;
pub const SYS_NCPU: u64 = 27;
pub const SYS_UPTIME_MS: u64 = 28;
pub const SYS_TCP_CONNECT: u64 = 29;
/// `listen(port)`: con `port == 0` el kernel elige un puerto efímero libre
/// (consúltalo con [`SYS_TCP_ADDRS`]); un kernel anterior devuelve `-EINVAL`.
/// Second argument: requested backlog; zero preserves the historical default.
/// Values above TCP_BACKLOG_MAX are clamped; global resource limits still apply.
pub const SYS_TCP_LISTEN: u64 = 30;
pub const TCP_BACKLOG_DEFAULT: u64 = 8;
pub const TCP_BACKLOG_MAX: u64 = 128;
/// Third argument: TCP_ACCEPT_NONBLOCK requests an immediate result.
pub const SYS_TCP_ACCEPT: u64 = 31;
pub const TCP_ACCEPT_NONBLOCK: u64 = 1;
/// `read(fd, buf, len)` con límite de espera en ms (0 = bloqueante indefinido).
pub const SYS_READ_TIMEOUT: u64 = 32;

/// Operaciones de `SYS_FUTEX` (arg `op`).
pub const FUTEX_WAIT: u64 = 0;
pub const FUTEX_WAKE: u64 = 1;

/// Cerrojo consultivo sobre un fichero abierto: `(fd, op)` (N-004).
///
/// Es un syscall **nuevo**, no un cambio de uno existente: añadir no obliga a
/// tocar `ABI_VERSION`, que se compara por igualdad exacta y dejaría fuera a
/// todas las máquinas instaladas.
pub const SYS_FLOCK: u64 = 93;

/// `ftruncate(fd, len)`: `File::set_len`. Syscall nuevo (no sube `ABI_VERSION`).
pub const SYS_FTRUNCATE: u64 = 94;

/// `exit_group(code)`: termina todos los hilos del proceso y sale con `code`.
/// `SYS_EXIT` desde un hilo sólo termina ese hilo (es lo que usa `thread_start`);
/// `process::exit` y `abort` desde un hilo tienen que acabar con el proceso, o
/// el resto queda esperando para siempre a quien murió con un candado cogido.
/// Syscall nuevo (no sube `ABI_VERSION`).
pub const SYS_EXIT_GROUP: u64 = 95;

/// Configuración de red: `(op, ptr, len)`. Syscall nuevo (no sube
/// `ABI_VERSION`); `NetInfo` no cambia de tamaño, así que un `ip` viejo del
/// rootfs sigue funcionando con un kernel nuevo.
///
/// - [`NETCFG_ESTADO`]: `ptr` = `*mut NetDetalle`.
/// - [`NETCFG_ESTATICA`]: `ptr`/`len` = texto `<a.b.c.d/p> [gw <ip>] [dns <ip>]`.
/// - [`NETCFG_DHCP`], [`NETCFG_MEDIO_AUTO`]: sin argumentos.
pub const SYS_NETCFG: u64 = 96;
/// Rellena un [`NetDetalle`].
pub const NETCFG_ESTADO: u64 = 0;
/// Fija una IPv4 estática y la guarda en `/etc/red.conf`.
pub const NETCFG_ESTATICA: u64 = 1;
/// Vuelve a DHCP y deja `/etc/red.conf` en `modo=dhcp`.
pub const NETCFG_DHCP: u64 = 2;
/// Suelta la preferencia por WiFi: el cable con enlace vuelve a mandar.
pub const NETCFG_MEDIO_AUTO: u64 = 3;
/// Lee la ráfaga de la tarjeta: devuelve `(del driver << 32) | en uso`
/// (0 = sin límite). smoltcp recorta la ventana TCP que anunciamos a
/// ráfaga × 1460 B. Op nueva (2026-12-03): un kernel anterior da `EINVAL`.
pub const NETCFG_RAFAGA_LEER: u64 = 4;
/// Fija la ráfaga (`ptr` = N; 0 = la del driver) y rehace la interfaz.
pub const NETCFG_RAFAGA: u64 = 5;
/// `ptr` = `*mut NetContadores`, `len` = su tamaño: el kernel escribe como
/// mucho `len` bytes, así que un programa viejo o nuevo no se sale del búfer.
/// Lee y pone a cero los máximos (`hueco_sondeo_max_us`).
pub const NETCFG_CONTADORES: u64 = 6;

/// Respuesta de [`NETCFG_CONTADORES`]: lo que ha pasado por la tarjeta desde
/// el arranque, para medir la red desde dentro (`redmon`, `bajar`).
#[derive(Clone, Copy, Default, Debug)]
#[repr(C)]
pub struct NetContadores {
    pub rx_tramas: u64,
    pub rx_bytes: u64,
    pub tx_tramas: u64,
    pub tx_bytes: u64,
    /// Tramas que la tarjeta tiró en recepción por cola llena; `u64::MAX` si
    /// la tarjeta no lo cuenta.
    pub rx_perdidas: u64,
    /// Vueltas de `net::poll` con la pila disponible.
    pub sondeos: u64,
    /// Mayor hueco entre dos vueltas de `net::poll` desde la lectura anterior.
    pub hueco_sondeo_max_us: u64,
    /// Ráfaga en uso (ventana TCP = ráfaga × 1460 hasta 64 KiB).
    pub rafaga: u32,
    /// 1 si la tarjeta es el WiFi (los campos `wifi_*` valen).
    pub es_wifi: u32,
    pub wifi_rx_ok: u64,
    /// Tramas descartadas por el driver WiFi: cola de recepción llena,
    /// truncadas o malas, y cola de envío llena.
    pub wifi_rxq_llena: u64,
    pub wifi_rx_malas: u64,
    pub wifi_tx_cola_llena: u64,
    /// Mayor hueco entre sondeos del driver WiFi (ms) desde el arranque.
    pub wifi_sondeo_max_ms: u64,
}

/// Cerrojo compartido: varios lectores a la vez, ningún escritor.
pub const LOCK_SH: u64 = 1;
/// Cerrojo exclusivo: un solo titular.
pub const LOCK_EX: u64 = 2;
/// Suelta el cerrojo de este proceso sobre el fichero.
pub const LOCK_UN: u64 = 8;
/// Con `LOCK_SH` o `LOCK_EX`: no esperar; devolver `EAGAIN` si no se puede.
///
/// Sin él, `flock` espera a que el otro dueño lo suelte (desde 2026-12-03; los
/// kernels anteriores contestaban `ENOSYS`). El dueño es el proceso, no el
/// hilo, y el cerrojo se suelta también al cerrar el proceso su último
/// descriptor sobre el fichero y al morir.
pub const LOCK_NB: u64 = 4;

// ---- señales ----
//
// Números de Linux. Acción por defecto: terminar con 128+n (HUP, INT, QUIT,
// USR1, USR2, PIPE, ALRM, TERM), ignorar (CHLD, WINCH, CONT) o parar (STOP,
// TSTP). KILL y STOP no se capturan, ni se ignoran, ni se bloquean.

/// `kill(pid, 0)`: sondeo. El proceso existe y no es zombi; no entrega señal.
pub const SIGPROBE: u64 = 0;
pub const SIGHUP: u64 = 1;
pub const SIGINT: u64 = 2;
pub const SIGQUIT: u64 = 3;
pub const SIGKILL: u64 = 9;
pub const SIGUSR1: u64 = 10;
pub const SIGUSR2: u64 = 12;
/// Escritura en una **tubería** sin lectores (no en sockets: un demonio no
/// debe morir porque un cliente cierre). Además devuelve `EPIPE`.
pub const SIGPIPE: u64 = 13;
pub const SIGALRM: u64 = 14;
pub const SIGTERM: u64 = 15;
/// Un hijo murió, se paró o continuó.
pub const SIGCHLD: u64 = 17;
pub const SIGCONT: u64 = 18;
pub const SIGSTOP: u64 = 19;
/// Ctrl-Z en la tty.
pub const SIGTSTP: u64 = 20;
/// Cambió el tamaño del PTY.
pub const SIGWINCH: u64 = 28;

/// Tamaño de las tablas de señales (números 0..NSIG).
pub const NSIG: usize = 32;

pub const fn sig_bit(sig: u64) -> u64 {
    1u64 << sig
}

/// Señales que este kernel sabe entregar.
pub const SENALES_SOPORTADAS: u64 = sig_bit(SIGHUP)
    | sig_bit(SIGINT)
    | sig_bit(SIGQUIT)
    | sig_bit(SIGKILL)
    | sig_bit(SIGUSR1)
    | sig_bit(SIGUSR2)
    | sig_bit(SIGPIPE)
    | sig_bit(SIGALRM)
    | sig_bit(SIGTERM)
    | sig_bit(SIGCHLD)
    | sig_bit(SIGCONT)
    | sig_bit(SIGSTOP)
    | sig_bit(SIGTSTP)
    | sig_bit(SIGWINCH);

/// Las que nadie puede capturar, ignorar ni bloquear.
pub const SENALES_INCAPTURABLES: u64 = sig_bit(SIGKILL) | sig_bit(SIGSTOP);

pub const fn senal_valida(sig: u64) -> bool {
    sig > 0 && sig < NSIG as u64 && SENALES_SOPORTADAS & sig_bit(sig) != 0
}

/// Disposición por defecto (`sigaction`).
pub const SIG_DFL: u64 = 0;
/// Ignorar la señal (`sigaction`).
pub const SIG_IGN: u64 = 1;

/// `sigprocmask`: añadir `set` a la máscara.
pub const SIG_BLOCK: u64 = 0;
/// `sigprocmask`: quitar `set` de la máscara.
pub const SIG_UNBLOCK: u64 = 1;
/// `sigprocmask`: la máscara pasa a ser `set`.
pub const SIG_SETMASK: u64 = 2;

/// `waitpid`: no bloquear; devuelve 0 si no hay nada que recoger.
pub const WNOHANG: u64 = 1;
/// `waitpid`: informar también de hijos parados.
pub const WUNTRACED: u64 = 2;
/// `waitpid`: informar también de hijos que continuaron.
pub const WCONTINUED: u64 = 8;

/// Tipo de evento de `waitpid`: el hijo terminó; el código es el de salida.
pub const WAIT_EXIT: u8 = 0;
/// El hijo se paró; el código es la señal que lo paró.
pub const WAIT_STOP: u8 = 1;
/// El hijo continuó tras SIGCONT; el código es SIGCONT.
pub const WAIT_CONT: u8 = 2;

/// Retorno de `waitpid`: `(pid << 16) | (tipo << 8) | código`.
pub const fn waitpid_pack(pid: u64, tipo: u8, code: u8) -> u64 {
    (pid << 16) | ((tipo as u64) << 8) | code as u64
}

/// Inverso de [`waitpid_pack`]: `(pid, tipo, código)`.
pub const fn waitpid_decode(v: u64) -> (u64, u8, u8) {
    (v >> 16, (v >> 8) as u8, v as u8)
}

/// Código de salida por señal: 128 + número de señal.
pub const fn exit_by_signal(sig: u8) -> u8 {
    128 + sig
}

/// Nombres de las señales soportadas, sin el prefijo `SIG`.
pub const NOMBRES_SENALES: [(u64, &str); 14] = [
    (SIGHUP, "HUP"),
    (SIGINT, "INT"),
    (SIGQUIT, "QUIT"),
    (SIGKILL, "KILL"),
    (SIGUSR1, "USR1"),
    (SIGUSR2, "USR2"),
    (SIGPIPE, "PIPE"),
    (SIGALRM, "ALRM"),
    (SIGTERM, "TERM"),
    (SIGCHLD, "CHLD"),
    (SIGCONT, "CONT"),
    (SIGSTOP, "STOP"),
    (SIGTSTP, "TSTP"),
    (SIGWINCH, "WINCH"),
];

/// `nombre_senal(SIGINT) == Some("INT")`.
pub fn nombre_senal(sig: u64) -> Option<&'static str> {
    NOMBRES_SENALES.iter().find(|(n, _)| *n == sig).map(|(_, s)| *s)
}

/// Acepta `INT`, `SIGINT`, `int` o el número (`2`).
pub fn senal_por_nombre(s: &str) -> Option<u64> {
    if let Ok(n) = s.parse::<u64>() {
        return (n == SIGPROBE || senal_valida(n)).then_some(n);
    }
    let s = if s.len() > 3 && s[..3].eq_ignore_ascii_case("SIG") { &s[3..] } else { s };
    NOMBRES_SENALES
        .iter()
        .find(|(_, nombre)| nombre.eq_ignore_ascii_case(s))
        .map(|(n, _)| *n)
}

/// Lo que el kernel deja en la pila de usuario al llamar a un manejador.
///
/// El manejador entra con `rsp` apuntando a `restaurador` (como tras un
/// `call`), `rdi = sig`. Al hacer `ret` salta al restaurador con `rsp` 8 bytes
/// por encima del marco, y [`SYS_SIGRETURN`] lo lee desde ahí.
///
/// `regs` sigue el orden de `Context` del kernel: r15, r14, r13, r12, r11,
/// r10, r9, r8, rdi, rsi, rbp, rbx, rdx, rcx, rax, rip, rsp, rflags. `fpu` es la
/// imagen `xsave` (x87|SSE|AVX). El kernel valida ambas al volver: un marco
/// manipulado mata al proceso, no al kernel.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigFrame {
    pub restaurador: u64,
    pub sig: u64,
    /// Máscara a restaurar al volver.
    pub mascara: u64,
    pub _reservado: u64,
    pub regs: [u64; 18],
    pub fpu: [u8; 1024],
}

/// Índices de [`SigFrame::regs`] que interesan fuera del kernel.
pub const SIGFRAME_RAX: usize = 14;
pub const SIGFRAME_RIP: usize = 15;
pub const SIGFRAME_RSP: usize = 16;
pub const SIGFRAME_RFLAGS: usize = 17;

const _: () = assert!(core::mem::size_of::<SigFrame>() == 32 + 18 * 8 + 1024);

// ---- mmap ----

pub const PROT_READ: u64 = 1;
pub const PROT_WRITE: u64 = 2;
pub const PROT_EXEC: u64 = 4;
pub const MAP_PRIVATE: u64 = 1;
pub const MAP_SHARED: u64 = 2;
pub const MAP_ANONYMOUS: u64 = 4;

/// Región reservada para mmap (ficheros y anónimo), por encima de la pila y
/// dentro de la entrada L4[0] del usuario (< 512 GiB): ventana de ~416 GiB
/// para mapear modelos grandes completos.
pub const MMAP_BASE: u64 = 0x10_0000_0000; // 64 GiB
pub const MMAP_LIMIT: u64 = 0x78_0000_0000; // 480 GiB

// ---- GPU ----

/// Dominio de `SYS_GPU_ALLOC` (arg2; arg1 = bytes). Como nouveau: quien crea el
/// búfer elige VRAM (pesos residentes) o sysmem/GART (scratch x/y).
pub const GPU_ALLOC_GART: u64 = 0;
pub const GPU_ALLOC_VRAM: u64 = 1;

/// Contrato de retorno de las syscalls GPU, porque no estaba escrito y las dos
/// mitades del mismo par no coincidían:
///
/// - `SYS_GPU_ALLOC`  → handle (≥ 0). `GPU_ALLOC_VRAM` en la NVIDIA sale del pool
///   del dispositivo o falla (ENOTSUP sin pool, ENOMEM si está lleno): nunca del
///   heap del kernel disfrazado. Ver `GpuInfo::vram_bufs`.
/// - `SYS_GPU_MAP`    → **0**. Subir de más es EINVAL, no un recorte. El único
///   límite de `len` es el tamaño del búfer: estas dos son transferencias
///   masivas y NO comparten el techo de 16 MiB de un búfer de syscall normal
///   (lo compartían, y un tensor de 44 MiB daba EFAULT).
/// - `SYS_GPU_READ`   → **0**. Igual. El cuarto argumento es el desplazamiento
///   dentro del búfer (0 = desde el principio, lo que pasaban los binarios de
///   antes, cuando se ignoraba).
/// - `SYS_GPU_FREE`   → bytes devueltos a la cuenta de VRAM (los usa el llamante
///   para su contabilidad de residentes; ese sí es un número con dueño).
/// - `SYS_GPU_SUBMIT` → bits `GPU_SUBMIT_*`.
///
/// Negativo es siempre `-errno`.

/// Índice en `GpuInfo::_pad` para `gpu_gfx3d_ready` / Sal `gpu_off_gfx3d()`.
pub const GPU_PAD_GFX3D: usize = 0;
/// 1 = backend NVDisplay listo (`GNVD`, auto con HDMI).
pub const GPU_PAD_SCANOUT_NVDISP: usize = 1;
/// 1 = backend GOP (`GPRES`, shadow + `fb_present`).
pub const GPU_PAD_SCANOUT_GOP: usize = 2;
/// Backend tras `SOSO_SCANOUT` + capacidades (`scanout::effective_backend`).
pub const GPU_PAD_SCANOUT_EFFECTIVE: usize = 3;

pub const GPU_SCANOUT_EFFECTIVE_NONE: u8 = 0;
pub const GPU_SCANOUT_EFFECTIVE_NVDISP: u8 = 1;
pub const GPU_SCANOUT_EFFECTIVE_GOP: u8 = 2;

/// Longitud de `GPRES` / `GNVD` en `SYS_GPU_SUBMIT` (tag 5 B + rt u64 + w/h/pitch u32).
pub const GPU_CMD_PRES_LEN: usize = 25;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct GpuInfo {
    pub present: u8,
    pub vendor: u8,
    /// 1 = `SYS_GPU_SUBMIT` **calcula el resultado** en este dispositivo (aunque
    /// sea con el bucle de CPU del kernel); 0 = acepta búferes pero no ejecuta
    /// nada. Sin este bit, un userspace que ve `present=1` sube la matriz entera
    /// por syscalls a una iGPU Intel que no va a lanzar ningún kernel, y luego
    /// la recalcula en CPU: coste doble sin ninguna señal de que algo va mal.
    /// Sale del hueco de `_pad`, así que el layout no cambia.
    pub compute: u8,
    /// 1 = `GPU_ALLOC_VRAM` entrega memoria que **este dispositivo** puede leer;
    /// 0 = el dispositivo existe pero no hay pool (en NVIDIA: GSP arrancado sin
    /// haber llegado a canal ni CE, que es todo lo que hay hoy en Ampere).
    ///
    /// Con 0, el `alloc` de VRAM falla en vez de repartir búferes del heap del
    /// kernel disfrazados: hacerlo pasar por VRAM daba `gpu_map` a OK y un
    /// `MATVF` calculado por la CPU del kernel, o sea «offload» sin GPU y un
    /// heap que se agota tensor a tensor. El de software lleva 1 —su heap ES su
    /// VRAM y su bucle de CPU es lo que promete—; la Intel, 0.
    ///
    /// Sale del hueco de `_pad`, así que el layout no cambia.
    pub vram_bufs: u8,
    /// Capacidades de scanout y 3D (layout fijo; ver [PLAN-NVDISPLAY.md] en el repo).
    ///
    /// - `_pad[0]` (`GPU_PAD_GFX3D`): motor 3D (`CLEAR_SURFACE`) listo (H1).
    /// - `_pad[1]` (`GPU_PAD_SCANOUT_NVDISP`): head HDMI/DP operativo (F8).
    /// - `_pad[2]` (`GPU_PAD_SCANOUT_GOP`): shadow GOP fijado (F1).
    /// - `_pad[3]` (`GPU_PAD_SCANOUT_EFFECTIVE`): `GPU_SCANOUT_EFFECTIVE_*`.
    pub _pad: [u8; 4],
    pub vram_total: u64,
    pub vram_free: u64,
    pub name: [u8; 32],
    /// Hasta dónde llegó el bring-up del dispositivo, en texto y con NUL
    /// (`bar0`, `booted`, `rm_ce`, `rm_compute`, `booted_soft`…). Va como cadena
    /// y no como código numérico a propósito: la tabla de nombres vive en un solo
    /// sitio —el port— y no en dos que divergirían, que es el vicio que ya dio un
    /// `INVALID_CLASS` con nombre inventado.
    ///
    /// Existe porque `on_gpu=0` no dice **dónde** paró, y averiguarlo obligaba a
    /// abrir cientos de líneas del log de serie. Vacía cuando no hay dispositivo
    /// con fases (el de software, o ninguno).
    pub phase: [u8; 16],
    /// Subidas a VRAM que fueron por DMA del CE (sin copia de CPU) y por rebote.
    ///
    /// Existen porque el camino sin copias llevaba desde el 2026-08-17 **sin
    /// dispararse nunca con los pesos del modelo** —el payload de un shard empieza
    /// en el byte 64 y `subir_por_dma` exigía alineación de página— y desde fuera
    /// era indistinguible del camino rápido: el rebote funciona, sólo es lento.
    /// Un `uploads_bounce` distinto de 0 es una regresión, no un detalle.
    pub uploads_dma: u32,
    pub uploads_bounce: u32,
    /// Bytes que pasaron por el rebote (heap del kernel + rebote de 1 MiB del CE).
    pub bounce_bytes: u64,
    /// Pool FB físico libre (`total - used`), sin techo G6/VA/tablas.
    pub vram_pool_free: u64,
    /// Tablas VMM libres (antes del margen de bring-up en G6).
    pub g6_pt_free: u16,
    /// Formatos cuantizados que `MATVQ` ejecuta en el dispositivo, aparte de
    /// Q4_K/Q8_0/MXFP4 (`GPU_QUANT_*`). Sin el bit, `MATVQ` con esos tipos
    /// contesta «hazlo tú» y userspace no debe subirlos. Sale de `_pad_budget`:
    /// el layout no cambia.
    pub quant_caps: u8,
    pub _pad_budget: [u8; 5],
}

/// `GpuInfo::quant_caps`: i-quants (IQ2_XS, IQ2_S, IQ3_XXS, IQ3_S, IQ4_XS) y Q5_K.
pub const GPU_QUANT_IQ: u8 = 1;
/// `GpuInfo::quant_caps`: además, el Q6_K reordenado de soso (`sosomodel::layout::DTYPE_Q6_K`). Bit aparte porque llegó
/// después: un kernel anterior anuncia `GPU_QUANT_IQ` y no lo sabe multiplicar.
pub const GPU_QUANT_Q6K: u8 = 2;

/// Umbral: ficheros mayores se abren en modo lazy (sin cargar todo).
pub const LAZY_FILE_THRESHOLD: u64 = 64 * 1024;

/// Respuesta de `SYS_FSINFO`: bloques del sosofs raíz.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct FsInfo {
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub block_size: u64,
}

/// Respuesta de `SYS_MEMINFO`: frames de 4 KiB (multiplicar ×4096 para bytes).
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct MemInfo {
    pub total_frames: u64,
    pub free_frames: u64,
    /// Páginas mmap RO file-backed registradas y evictables por el kernel.
    pub reclaimable_frames: u64,
}

/// Hay NIC real (ethernet o WiFi), no la pila vacía de loopback.
pub const NET_FLAG_PRESENT: u32 = 1;
/// La iface tiene IPv4 (DHCP o fallback estático).
pub const NET_FLAG_CONFIGURED: u32 = 2;
pub const NET_BACKEND_NONE: u8 = 0;
pub const NET_BACKEND_WIRED: u8 = 1;
pub const NET_BACKEND_WIFI: u8 = 2;

/// Respuesta de `SYS_NETINFO`: IPv4 de la NIC activa.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct NetInfo {
    pub flags: u32,
    pub prefix_len: u8,
    pub backend: u8,
    pub _pad: [u8; 2],
    pub addr: [u8; 4],
    pub gateway: [u8; 4],
    pub mac: [u8; 6],
    pub _pad2: [u8; 2],
}

/// El medio activo tiene enlace: cable con carrier o WiFi autorizada.
pub const NETDET_ENLACE: u32 = 1;
/// La dirección es la de `/etc/red.conf`.
pub const NETDET_ESTATICA: u32 = 2;
/// El usuario eligió WiFi con `wifi connect`: el cable no la sustituye.
pub const NETDET_PREF_WIFI: u32 = 4;
/// `lease_secs` es válido (la dirección viene de un lease DHCP).
pub const NETDET_LEASE: u32 = 8;

/// Por qué la máquina tiene o no dirección (`NetDetalle.motivo`).
pub const NET_MOTIVO_SIN_ADAPTADOR: u8 = 0;
/// Cable sin enlace.
pub const NET_MOTIVO_SIN_ENLACE: u8 = 1;
/// WiFi asociada o caída, sin claves.
pub const NET_MOTIVO_WIFI_SIN_AUTORIZAR: u8 = 2;
/// Enlace arriba, sin lease todavía.
pub const NET_MOTIVO_ESPERANDO_DHCP: u8 = 3;
/// Dirección de un lease DHCP.
pub const NET_MOTIVO_DHCP: u8 = 4;
/// Dirección de `/etc/red.conf`.
pub const NET_MOTIVO_ESTATICA: u8 = 5;
/// Dirección de respaldo de QEMU: no hubo DHCP.
pub const NET_MOTIVO_RESPALDO: u8 = 6;

/// Respuesta de `SYS_NETCFG` / `NETCFG_ESTADO`: lo que `NetInfo` no cuenta.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct NetDetalle {
    pub flags: u32,
    pub motivo: u8,
    /// Servidores de `dns` que valen.
    pub dns_n: u8,
    pub _pad: [u8; 2],
    /// Segundos que quedan de lease (con `NETDET_LEASE`).
    pub lease_secs: u32,
    /// Los servidores a los que de verdad se pregunta, en orden.
    pub dns: [[u8; 4]; 3],
}

/// Hay al menos una batería presente.
pub const BAT_PRESENTE: u32 = 1;
/// Se sabe si está enchufada (hay cargador `ACPI0003` con `_PSR`).
pub const BAT_RED_CONOCIDA: u32 = 2;
/// Enchufada a la red (con [`BAT_RED_CONOCIDA`]).
pub const BAT_EN_RED: u32 = 4;
pub const BAT_CARGANDO: u32 = 8;
pub const BAT_DESCARGANDO: u32 = 16;
/// El firmware la marca como crítica.
pub const BAT_CRITICA: u32 = 32;
/// Campo numérico de [`Bateria`] que no se sabe.
pub const BAT_DESCONOCIDO: u32 = u32::MAX;

/// Respuesta de `SYS_BATERIA`. Todo en mW/mWh/mV aunque la placa cuente en mA
/// (se convierte con el voltaje). Varias baterías van sumadas.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Bateria {
    pub flags: u32,
    /// 0–100 o [`BAT_DESCONOCIDO`].
    pub porcentaje: u32,
    /// Hasta vacía (descargando) o llena (cargando), o [`BAT_DESCONOCIDO`].
    pub minutos: u32,
    pub tasa_mw: u32,
    pub restante_mwh: u32,
    pub llena_mwh: u32,
    pub diseno_mwh: u32,
    pub voltaje_mv: u32,
}

/// Valores de `ProcInfo.state` (syscall `SYS_PSLIST`).
pub const PROC_STATE_RUNNABLE: u8 = 0;
pub const PROC_STATE_RUNNING: u8 = 1;
pub const PROC_STATE_SLEEPING: u8 = 2;
pub const PROC_STATE_WAIT_CHILD: u8 = 3;
pub const PROC_STATE_WAIT_TTY: u8 = 4;
pub const PROC_STATE_WAIT_PIPE: u8 = 5;
pub const PROC_STATE_WAIT_FUTEX: u8 = 6;
pub const PROC_STATE_WAIT_SOCKET: u8 = 7;
pub const PROC_STATE_ZOMBIE: u8 = 8;
/// Parado por SIGSTOP/SIGTSTP (hasta SIGCONT).
pub const PROC_STATE_STOPPED: u8 = 9;
/// Bloqueado en `SYS_ESPERAR`.
pub const PROC_STATE_WAIT_EVENTOS: u8 = 10;
/// Esperando un cerrojo de fichero (`SYS_FLOCK` sin `LOCK_NB`).
pub const PROC_STATE_WAIT_FLOCK: u8 = 11;

pub const PROC_FLAG_THREAD: u8 = 1;

/// Entrada de `SYS_PSLIST`: un proceso (o hilo) del scheduler.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct ProcInfo {
    pub pid: u64,
    pub ppid: u64,
    pub pgid: u64,
    pub state: u8,
    pub flags: u8,
    pub _pad: [u8; 6],
    pub name: [u8; 48],
}

impl Default for ProcInfo {
    fn default() -> Self {
        Self {
            pid: 0,
            ppid: 0,
            pgid: 0,
            state: 0,
            flags: 0,
            _pad: [0; 6],
            name: [0; 48],
        }
    }
}

/// Respuesta de `SYS_IOSTAT`: contadores de E/S de bloque desde el arranque.
///
/// `peticiones` frente a `bloques` es la distinción que importa al agrupar
/// lecturas: bajar bloques es leer menos, bajar peticiones es leer lo mismo en
/// menos viajes al dispositivo.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct IoStat {
    pub peticiones: u64,
    pub bloques: u64,
    pub nanos: u64,
    pub escrituras: u64,
    /// Caché de bloques de sosomfs (0 si no hay disco de modelos montado).
    pub cache_aciertos: u64,
    pub cache_fallos: u64,
}

/// Tipos de disco para `DiskInfo.kind`.
pub const DISK_KIND_USB: u32 = 0;
pub const DISK_KIND_VIRTIO: u32 = 1;
pub const DISK_KIND_NVME: u32 = 2;

/// Flags de `DiskInfo.flags`.
pub const DISK_FLAG_READONLY: u32 = 1;
/// El disco desde el que arrancó el sistema (USB live, virtio o NVMe
/// dual-boot). `soso-install` lo usa como origen de clonación; también marca
/// qué disco protege `sys_disk_write` (nunca deja escribir el propio disco
/// de arranque).
pub const DISK_FLAG_BOOT: u32 = 2;
/// GPT con magic SOSOFS11 o SOSOFS10 en la partición 2: soso previo,
/// reinstalar es seguro (el montaje exige `SOSOFS11`).
pub const DISK_FLAG_SOSO: u32 = 4;
/// Sin tabla de particiones y primer sector a cero.
pub const DISK_FLAG_EMPTY: u32 = 8;

/// Entrada devuelta por `SYS_DISK_LIST`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct DiskInfo {
    pub id: u32,
    pub kind: u32,
    pub slot: u32,
    pub sectors: u64,
    pub flags: u32,
    pub name: [u8; 16],
}

// ---- errnos (el kernel devuelve -errno) ----

pub const EPERM: i64 = 1;
/// Lo que se nombró ya no es lo que hay.
pub const ESTALE: i64 = 116;
pub const ENOENT: i64 = 2;
pub const ESRCH: i64 = 3;
pub const EINTR: i64 = 4;
pub const EIO: i64 = 5;
pub const ETIMEDOUT: i64 = 110;
pub const EBADF: i64 = 9;
pub const ECHILD: i64 = 10;
pub const ENOMEM: i64 = 12;
/// Permission denied (Linux errno 13).
pub const EACCES: i64 = 13;
pub const EFAULT: i64 = 14;
pub const EEXIST: i64 = 17;
pub const ENOTDIR: i64 = 20;
pub const EISDIR: i64 = 21;
pub const EINVAL: i64 = 22;
pub const EMFILE: i64 = 24;
pub const ENOSPC: i64 = 28;
pub const ESPIPE: i64 = 29;
pub const ENAMETOOLONG: i64 = 36;
pub const ENOSYS: i64 = 38;
pub const ENOTEMPTY: i64 = 39;
pub const EPIPE: i64 = 32;
pub const EAGAIN: i64 = 11;
pub const EBUSY: i64 = 16;
pub const EROFS: i64 = 30;
pub const ENOTSUP: i64 = 95;
pub const ECONNREFUSED: i64 = 61;
pub const EADDRINUSE: i64 = 98;
pub const ENOTCONN: i64 = 107;
/// Datagrama demasiado grande (UDP: 1472 bytes hacia la red, 65507 en local).
pub const EMSGSIZE: i64 = 90;
/// La dirección no es de esta máquina (`SYS_UDP_BIND`).
pub const EADDRNOTAVAIL: i64 = 99;
/// Sin ruta: un socket UDP ligado a 127.0.0.1 no envía a la red.
pub const ENETUNREACH: i64 = 101;

/// Dirección IPv4 + puerto para syscalls TCP.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct SockAddr {
    /// IPv4 en orden de bytes de red (p. ej. 10.0.2.15 → [10,0,2,15]).
    pub addr: [u8; 4],
    pub port: u16,
    pub _pad: u16,
}

// ---- open ----

pub const O_RDONLY: u64 = 0;
/// Escritura: crea (o trunca) el fichero; el contenido se publica en close().
pub const O_WRONLY: u64 = 1;
/// Con `O_WRONLY`: conserva el contenido existente y escribe al final.
pub const O_APPEND: u64 = 2;
/// Con `O_WRONLY`: crea el fichero si no existe.
pub const O_CREAT: u64 = 4;
/// Con `O_WRONLY`: trunca el fichero existente al abrir.
pub const O_TRUNC: u64 = 8;
/// Con `O_CREAT`: falla si el fichero ya existe.
pub const O_EXCL: u64 = 16;
/// Explicit read-write access (initially only on the opt-in v12 fixture).
pub const O_RDWR: u64 = 32;

/// Reloj de pared (epoch Unix).
pub const CLOCK_REALTIME: u64 = 0;
/// Reloj monótono desde el arranque.
pub const CLOCK_MONOTONIC: u64 = 1;

/// Valor de stdio en `SpawnIo` para usar la tty del proceso (fd 0/1/2). En
/// `log_fd` (fd 3) deja el canal de registro por defecto, como
/// [`FD_KERNEL_LOG`].
pub const FD_INHERIT_TTY: u64 = u64::MAX;
/// Como `FD_INHERIT_TTY`, pero ata esos fds a la consola serie, no a la del padre.
/// Sirve para demonios (askd) lanzados desde una sesión SSH: un panic en stdout
/// acaba en el puerto serie, no mezclado con la sesión remota. El diagnóstico
/// de askd va por fd 3 (`logln!`), no por estos fds.
pub const FD_SERIAL_TTY: u64 = u64::MAX - 1;
/// Stdio atado a `Console::Pty(slot)`: `FD_PTY_TTY_BASE - slot` (slot 0..7).
pub const FD_PTY_TTY_BASE: u64 = u64::MAX - 3;
/// Canal de registro del kernel (fd 3 por defecto); sólo válido en el slot `log_fd`.
pub const FD_KERNEL_LOG: u64 = u64::MAX - 2;
/// Deja el slot vacío (`write` devuelve `EBADF`). Fuera del rango pty (`MAX-3`..=`MAX-10`).
pub const FD_CLOSED: u64 = u64::MAX - 11;

/// Descriptor estándar de registro de eventos de aplicación.
pub const LOG_FD: u64 = 3;

/// Modos de `SYS_FATLOG_FLUSH`.
pub const LOG_FLUSH: u64 = 0;
/// Vaciar y **pausar** el escritor de `/var/log` (clon de disco en curso).
pub const LOG_QUIESCE: u64 = 1;
pub const LOG_REANUDAR: u64 = 2;
/// Máximo de bytes de mensaje por `write(3, …)` antes de truncar.
pub const LOG_MSG_MAX: usize = 1024;

/// ¿`spec` de stdio es un centinela (no un fd del padre)?
pub fn stdio_es_tty(spec: u64) -> bool {
    spec == FD_INHERIT_TTY || spec == FD_SERIAL_TTY || pty_stdio_slot(spec).is_some()
}

/// Si `spec` es un centinela de pty, devuelve la ranura 0..7.
pub fn pty_stdio_slot(spec: u64) -> Option<u8> {
    if spec > FD_PTY_TTY_BASE || spec < FD_PTY_TTY_BASE - 7 {
        None
    } else {
        Some((FD_PTY_TTY_BASE - spec) as u8)
    }
}

/// ¿`spec` es un centinela de spawn (tty, log del kernel o cerrado)?
pub fn stdio_es_centinela(spec: u64) -> bool {
    stdio_es_tty(spec) || spec == FD_KERNEL_LOG || spec == FD_CLOSED
}

/// `log_fd` del hijo: `0` (layout viejo / sin inicializar) → canal de log.
pub fn spawn_log_fd(spec: u64) -> u64 {
    if spec == 0 {
        FD_KERNEL_LOG
    } else {
        spec
    }
}

// ---- seek ----

pub const SEEK_SET: u64 = 0;
pub const SEEK_CUR: u64 = 1;
pub const SEEK_END: u64 = 2;

// ---- tipos de fichero (coinciden con sosofs) ----

pub const FT_FILE: u8 = 1;
pub const FT_DIR: u8 = 2;

pub const NAME_MAX: usize = 255;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Stat {
    pub ino: u64,
    pub size: u64,
    /// Segundos desde epoch (en soso: uptime al escribir).
    pub mtime: u64,
    pub file_type: u8,
    pub _pad: [u8; 7],
}

/// File type values shared by native stat/getdents consumers.
pub const FILE_TYPE_REGULAR: u8 = 1;
pub const FILE_TYPE_DIRECTORY: u8 = 2;
pub const FILE_TYPE_SYMLINK: u8 = 3;

/// Separate extended stat ABI; the original Stat layout remains unchanged.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct StatV12 {
    pub ino:u64,
    pub size:u64,
    pub mtime:u64,
    pub uid:u32,
    pub gid:u32,
    pub nlink:u32,
    pub mode:u16,
    pub file_type:u8,
    pub _pad:u8,
}
const _: [();40]=[();core::mem::size_of::<StatV12>()];

/// Registro de getdents(): tamaño fijo, `n` completos por llamada.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Dirent {
    pub ino: u64,
    pub file_type: u8,
    pub name_len: u8,
    pub name: [u8; NAME_MAX],
}

impl Dirent {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(NAME_MAX)]
    }
}

impl Default for Dirent {
    fn default() -> Self {
        Self { ino: 0, file_type: 0, name_len: 0, name: [0; NAME_MAX] }
    }
}

pub const DIRENT_SIZE: usize = core::mem::size_of::<Dirent>();

/// Argumentos de `SYS_SPAWN_IO`: igual que spawn, más stdio opcional.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct SpawnIo {
    pub path_ptr: u64,
    pub path_len: u64,
    pub args_ptr: u64,
    pub args_len: u64,
    pub stdin_fd: u64,
    pub stdout_fd: u64,
    pub stderr_fd: u64,
    /// Puntero a tabla `[(*const u8, len); ...]`; 0 = usar `args_ptr`/`args_len`.
    pub argv_ptr: u64,
    pub argv_count: u64,
    /// Puntero a tabla de cadenas `KEY=VAL`; puede ser 0.
    pub envp_ptr: u64,
    pub envp_count: u64,
    /// fd 3 del hijo: `FD_KERNEL_LOG`, `FD_CLOSED`, un fd del padre, etc.
    ///
    /// `0` es el canal de log por defecto (`FD_KERNEL_LOG`), no el fd 0 del
    /// padre. Un cliente anterior a este campo escribe 88 B; el kernel lee 96
    /// y el extra en pila suele ser cero — interpretarlo como stdin vaciaba
    /// la tty de sosh al fallar un spawn.
    pub log_fd: u64,
    /// Directorio de trabajo del hijo (N-003). `cwd_len == 0` **hereda el del
    /// padre**, que es lo que se hacía antes de existir este campo.
    ///
    /// Que el cero signifique «como siempre» no es casualidad: es la lección
    /// que dejó `log_fd` justo aquí arriba. Un cliente anterior a este campo
    /// escribe una estructura más corta, el kernel lee el resto como ceros, y
    /// lo único seguro es que ese cero sea la conducta de antes. Con `log_fd`
    /// hubo que redefinirlo porque el 0 ya significaba otra cosa; aquí sale
    /// gratis.
    pub cwd_ptr: u64,
    pub cwd_len: u64,
}

#[cfg(test)]
mod gpu_info_pad_tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[test]
    fn pad_field_offsets() {
        assert_eq!(offset_of!(GpuInfo, present), 0);
        assert_eq!(offset_of!(GpuInfo, vendor), 1);
        assert_eq!(offset_of!(GpuInfo, compute), 2);
        assert_eq!(offset_of!(GpuInfo, vram_bufs), 3);
        assert_eq!(offset_of!(GpuInfo, _pad), 4);
        assert_eq!(size_of::<GpuInfo>(), 104);
        assert_eq!(GPU_PAD_GFX3D, 0);
        assert_eq!(GPU_PAD_SCANOUT_NVDISP, 1);
        assert_eq!(GPU_PAD_SCANOUT_GOP, 2);
        assert_eq!(GPU_PAD_SCANOUT_EFFECTIVE, 3);
        assert_eq!(GPU_SCANOUT_EFFECTIVE_NVDISP, 1);
        assert_eq!(GPU_CMD_PRES_LEN, 25);
    }
}

#[cfg(test)]
mod spawn_log_fd_tests {
    use super::*;

    #[test]
    fn cero_es_canal_de_log() {
        assert_eq!(spawn_log_fd(0), FD_KERNEL_LOG);
        assert_eq!(spawn_log_fd(FD_CLOSED), FD_CLOSED);
        assert_eq!(spawn_log_fd(FD_KERNEL_LOG), FD_KERNEL_LOG);
        assert_eq!(spawn_log_fd(7), 7);
    }
}

/// wait() devuelve (pid << 8) | (código de salida & 0xff).
pub fn wait_decode(v: i64) -> (u64, u8) {
    ((v as u64) >> 8, v as u8)
}
