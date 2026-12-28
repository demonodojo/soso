//! TCP loopback userspace: `connect(127.0.0.1:port)` empareja con un
//! `listen(port)` sin pasar por la NIC ni smoltcp.

use alloc::vec::Vec;
use spin::Mutex;

const LOOPBACK_BUF: usize = 65536;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LoopSide {
    Client,
    Server,
}

pub struct LoopPair {
    /// Cliente → servidor.
    c2s: Vec<u8>,
    c2s_read: usize,
    /// Servidor → cliente.
    s2c: Vec<u8>,
    s2c_read: usize,
    closed_client: bool,
    closed_server: bool,
    /// `shutdown(Write)`: ese lado no escribirá más, pero sigue leyendo. El
    /// otro ve fin de flujo al vaciar; escribirle sigue valiendo.
    fin_client: bool,
    fin_server: bool,
    client_pid: u64,
    server_pid: u64,
    _client_buffer:super::memory::Charge,
    _server_buffer:super::memory::Charge,
}

impl LoopPair {
    fn new(client:u64,server:u64)->Result<Self,i64>{
        // Reserve the existing maximum per direction once. The pair
        // owns both allocations until BOTH endpoints close.
        let mut client_buffer=super::memory::Charge::new(client,LOOPBACK_BUF).map_err(|_|-soso_abi::ENOMEM)?;
        let mut server_buffer=super::memory::Charge::new(server,LOOPBACK_BUF).map_err(|_|-soso_abi::ENOMEM)?;
        let mut c2s=Vec::new();let mut s2c=Vec::new();
        c2s.try_reserve_exact(LOOPBACK_BUF).map_err(|_|-soso_abi::ENOMEM)?;
        s2c.try_reserve_exact(LOOPBACK_BUF).map_err(|_|-soso_abi::ENOMEM)?;
        client_buffer.cover(c2s.capacity()).map_err(|_|-soso_abi::ENOMEM)?;
        server_buffer.cover(s2c.capacity()).map_err(|_|-soso_abi::ENOMEM)?;
        Ok(Self {
            c2s,
            c2s_read: 0,
            s2c,
            s2c_read: 0,
            closed_client: false,
            closed_server: false,
            fin_client: false,
            fin_server: false,
            client_pid: 0,
            server_pid: 0,
            _client_buffer:client_buffer,
            _server_buffer:server_buffer,
        })
    }

    pub fn set_client_pid(pair: &mut LoopPair, pid: u64) {
        pair.client_pid = pid;
    }

    pub fn set_server_pid(pair: &mut LoopPair, pid: u64) {
        pair.server_pid = pid;
    }

    /// Suelta lo que **`side` ya ha leído**: el cliente lee `s2c` y el
    /// servidor `c2s`. Estaba al revés: cada lectura compactaba la dirección
    /// contraria, así que lo leído sólo se liberaba cuando leía el otro extremo.
    /// Un emisor cuyo par no le contesta nunca (el WM con un cliente que sólo
    /// recibe ratón, el WM con el compositor) veía el búfer lleno al pasar de
    /// 64 KiB enviados y se quedaba bloqueado en `write`.
    fn compact(side: LoopSide, pair: &mut LoopPair) {
        match side {
            LoopSide::Client => {
                if pair.s2c_read > 0 {
                    pair.s2c.drain(0..pair.s2c_read);
                    pair.s2c_read = 0;
                }
            }
            LoopSide::Server => {
                if pair.c2s_read > 0 {
                    pair.c2s.drain(0..pair.c2s_read);
                    pair.c2s_read = 0;
                }
            }
        }
    }
}

struct LoopState {
    pairs: Vec<Option<LoopPair>>,
}

static LOOP: Mutex<LoopState> = Mutex::new(LoopState {
    pairs: Vec::new(),
});

pub fn is_loopback_addr(addr: &[u8; 4]) -> bool {
    addr[0] == 127
}

pub fn alloc_pair(client:u64,server:u64)->Result<usize,i64>{
    let pair=LoopPair::new(client,server)?;
    let mut st=LOOP.lock();
    if let Some(i)=st.pairs.iter().position(|p|p.is_none()){
        st.pairs[i]=Some(pair);return Ok(i);
    }
    st.pairs.try_reserve(1).map_err(|_|-soso_abi::ENOMEM)?;
    let id=st.pairs.len();st.pairs.push(Some(pair));Ok(id)
}

pub fn bind_client_pid(pair_id: usize, pid: u64) {
    if let Some(pair) = LOOP.lock().pairs.get_mut(pair_id).and_then(|p| p.as_mut()) {
        LoopPair::set_client_pid(pair, pid);
    }
}

pub fn bind_server_pid(pair_id: usize, pid: u64) {
    if let Some(pair) = LOOP.lock().pairs.get_mut(pair_id).and_then(|p| p.as_mut()) {
        LoopPair::set_server_pid(pair, pid);
    }
}

pub fn peer_pid(pair_id: usize, side: LoopSide) -> u64 {
    let st = LOOP.lock();
    let Some(pair) = st.pairs.get(pair_id).and_then(|p| p.as_ref()) else {
        return 0;
    };
    match side {
        LoopSide::Client => pair.server_pid,
        LoopSide::Server => pair.client_pid,
    }
}

pub fn try_read(
    pair_id: usize,
    side: LoopSide,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    let mut st = LOOP.lock();
    let Some(pair) = st.pairs.get_mut(pair_id).and_then(|p| p.as_mut()) else {
        return Err(-soso_abi::EBADF);
    };
    let (data, read_pos) = match side {
        LoopSide::Client => (&pair.s2c, &mut pair.s2c_read),
        LoopSide::Server => (&pair.c2s, &mut pair.c2s_read),
    };
    if data.len() <= *read_pos {
        return Ok(0);
    }
    let avail = data.len() - *read_pos;
    // Todo lo que pida y haya, de una vez: con 4 KiB por llamada cada lectura
    // movía además el búfer entero en `compact`.
    let n = (len as usize).min(avail);
    let slice = &data[*read_pos..*read_pos + n];
    if crate::task::uaccess::copy_to_space(space, buf, slice).is_err() {
        return Err(-soso_abi::EFAULT);
    }
    *read_pos += n;
    LoopPair::compact(side, pair);
    Ok(n as u64)
}

pub fn try_write(
    pair_id: usize,
    side: LoopSide,
    space: &crate::task::addrspace::AddrSpace,
    buf: u64,
    len: u64,
) -> Result<u64, i64> {
    let mut st = LOOP.lock();
    let Some(pair) = st.pairs.get_mut(pair_id).and_then(|p| p.as_mut()) else {
        return Err(-soso_abi::EBADF);
    };
    let closed = match side {
        LoopSide::Client => pair.closed_server || pair.fin_client,
        LoopSide::Server => pair.closed_client || pair.fin_server,
    };
    if closed {
        return Err(-soso_abi::EPIPE);
    }
    let dst = match side {
        LoopSide::Client => &mut pair.c2s,
        LoopSide::Server => &mut pair.s2c,
    };
    if dst.len() >= LOOPBACK_BUF {
        return Ok(0);
    }
    let room = LOOPBACK_BUF - dst.len();
    let n = (len as usize).min(room);
    let antes = dst.len();
    dst.resize(antes + n, 0);
    if crate::task::uaccess::copy_from_space(space, buf, &mut dst[antes..]).is_err() {
        dst.truncate(antes);
        return Err(-soso_abi::EFAULT);
    }
    Ok(n as u64)
}

/// ¿El otro extremo ya no mandará más? (`close` o `shutdown(Write)`).
pub fn peer_closed(pair_id: usize, side: LoopSide) -> bool {
    let st = LOOP.lock();
    let Some(pair) = st.pairs.get(pair_id).and_then(|p| p.as_ref()) else {
        return true;
    };
    match side {
        LoopSide::Client => pair.closed_server || pair.fin_server,
        LoopSide::Server => pair.closed_client || pair.fin_client,
    }
}

/// `shutdown(Write)` de este lado.
pub fn fin_side(pair_id: usize, side: LoopSide) {
    let mut st = LOOP.lock();
    if let Some(pair) = st.pairs.get_mut(pair_id).and_then(|p| p.as_mut()) {
        match side {
            LoopSide::Client => pair.fin_client = true,
            LoopSide::Server => pair.fin_server = true,
        }
    }
}

/// ¿Leer de este lado devolvería algo ya (bytes o fin de flujo)? Con el
/// candado ocupado contesta «no»: el planificador vuelve a mirar en la
/// siguiente pasada.
pub fn legible(pair_id: usize, side: LoopSide) -> bool {
    let Some(st) = LOOP.try_lock() else { return false };
    let Some(pair) = st.pairs.get(pair_id).and_then(|p| p.as_ref()) else {
        return true;
    };
    match side {
        LoopSide::Client => pair.s2c.len() > pair.s2c_read || pair.closed_server || pair.fin_server,
        LoopSide::Server => pair.c2s.len() > pair.c2s_read || pair.closed_client || pair.fin_client,
    }
}

/// ¿Escribir desde este lado volvería sin dormir? (hueco, o el otro cerró y
/// daría `EPIPE`). Como `legible`, no espera al candado.
pub fn escribible(pair_id: usize, side: LoopSide) -> bool {
    let Some(st) = LOOP.try_lock() else { return false };
    let Some(pair) = st.pairs.get(pair_id).and_then(|p| p.as_ref()) else {
        return true;
    };
    match side {
        LoopSide::Client => pair.closed_server || pair.fin_client || pair.c2s.len() < LOOPBACK_BUF,
        LoopSide::Server => pair.closed_client || pair.fin_server || pair.s2c.len() < LOOPBACK_BUF,
    }
}

/// ¿Quedan bytes por leer en este lado?
pub fn has_unread(pair_id: usize, side: LoopSide) -> bool {
    let st = LOOP.lock();
    let Some(pair) = st.pairs.get(pair_id).and_then(|p| p.as_ref()) else {
        return false;
    };
    match side {
        LoopSide::Client => pair.s2c.len() > pair.s2c_read,
        LoopSide::Server => pair.c2s.len() > pair.c2s_read,
    }
}

pub fn close_side(pair_id: usize, side: LoopSide) {
    let mut st = LOOP.lock();
    let Some(pair) = st.pairs.get_mut(pair_id).and_then(|p| p.as_mut()) else {
        return;
    };
    match side {
        LoopSide::Client => pair.closed_client = true,
        LoopSide::Server => pair.closed_server = true,
    }
    if pair.closed_client && pair.closed_server {
        st.pairs[pair_id] = None;
    }
}

#[cfg(feature="v12-test-root")]
pub(crate) fn budget_diagnostic()->Result<(),&'static str>{
    // Kernel-owned pair: no synthetic live container identity.
    let owner=0;
    let before=super::memory::reserved_pages(owner);
    let pair=alloc_pair(owner,owner).map_err(|_|"loopback pair allocation")?;
    let charged=super::memory::reserved_pages(owner);
    close_side(pair,LoopSide::Client);
    let retained=super::memory::reserved_pages(owner)==charged;
    close_side(pair,LoopSide::Server);
    if !retained || charged<before+32 || super::memory::reserved_pages(owner)!=before{
        return Err("loopback memory lifetime");
    }
    Ok(())
}
