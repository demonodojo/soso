//! Teclado PS/2 (i8042) y USB HID — scancode set 1 → UTF-8 vía [`keymap`].
//!
//! IRQ1 vía IOAPIC en placa; respaldo por polling en `read_byte` (QEMU/edge).

use crate::arch::{apic, ioapic, irq};
use crate::drivers::keymap::{self, KeymapState, Layout};
use crate::println;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;
use x86_64::instructions::port::Port;

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const CMD: u16 = 0x64;

const ST_OUT_FULL: u8 = 1;
const ST_IN_FULL: u8 = 2;
const ST_AUX_DATA: u8 = 1 << 5;

const CTR_KBD_INT: u8 = 1 << 0;
const CTR_AUX_INT: u8 = 1 << 1;
const CTR_KBD_DIS: u8 = 1 << 4;
const CTR_AUX_DIS: u8 = 1 << 5;
const CTR_XLATE: u8 = 1 << 6;

const PS2_ACK: u8 = 0xFA;
const PS2_RESEND: u8 = 0xFE;

const PS2_IO_TIMEOUT_US: u64 = 200_000;
const IO_WAIT_US: u64 = 10_000;

struct RxQueue {
    buf: [u8; 256],
    head: usize,
    tail: usize,
}

impl RxQueue {
    const fn new() -> Self {
        Self {
            buf: [0; 256],
            head: 0,
            tail: 0,
        }
    }

    fn push(&mut self, byte: u8) {
        let next = (self.head + 1) % self.buf.len();
        if next != self.tail {
            self.buf[self.head] = byte;
            self.head = next;
        }
    }

    fn pop(&mut self) -> Option<u8> {
        if self.head == self.tail {
            return None;
        }
        // It may have been part of a secret.
        let byte = core::mem::take(&mut self.buf[self.tail]);
        self.tail = (self.tail + 1) % self.buf.len();
        Some(byte)
    }

    fn has_data(&self) -> bool {
        self.head != self.tail
    }
}

static RX: Mutex<RxQueue> = Mutex::new(RxQueue::new());
static KM: Mutex<KeymapState> = Mutex::new(KeymapState::new());
static I8042_OK: AtomicBool = AtomicBool::new(false);
static EXTENDED: AtomicBool = AtomicBool::new(false);
static SC_LOG: AtomicU8 = AtomicU8::new(0);
static SC_HIST: [AtomicU8; 8] = [const { AtomicU8::new(0) }; 8];

static SC_TOTAL: AtomicU32 = AtomicU32::new(0);
static SC_ULTIMO: AtomicU8 = AtomicU8::new(0);
static CH_ENCOLADOS: AtomicU32 = AtomicU32::new(0);
static CH_ENTREGADOS: AtomicU32 = AtomicU32::new(0);

fn status() -> u8 {
    unsafe { Port::<u8>::new(STATUS).read() }
}

fn read_data() -> u8 {
    unsafe { Port::<u8>::new(DATA).read() }
}

fn write_cmd(b: u8) {
    wait_input_empty();
    unsafe {
        Port::<u8>::new(CMD).write(b);
    }
}

fn write_data(b: u8) {
    wait_input_empty();
    unsafe {
        Port::<u8>::new(DATA).write(b);
    }
}

fn i8042_present() -> bool {
    status() != 0xFF
}

fn deadline_us(us: u64) -> u64 {
    crate::arch::tsc::now_ns().saturating_add(us.saturating_mul(1000))
}

fn wait_input_empty() {
    wait_input_empty_timeout(IO_WAIT_US);
}

fn wait_input_empty_timeout(us: u64) {
    if !i8042_present() {
        return;
    }
    let fin = deadline_us(us);
    loop {
        if status() & ST_IN_FULL == 0 {
            return;
        }
        if crate::arch::tsc::now_ns() >= fin {
            return;
        }
        core::hint::spin_loop();
    }
}

fn wait_output_full_timeout(us: u64) -> bool {
    if !i8042_present() {
        return false;
    }
    let fin = deadline_us(us);
    loop {
        if status() & ST_OUT_FULL != 0 {
            return true;
        }
        if crate::arch::tsc::now_ns() >= fin {
            return false;
        }
        core::hint::spin_loop();
    }
}

fn flush_output() {
    for _ in 0..64 {
        if !i8042_present() || status() & ST_OUT_FULL == 0 {
            break;
        }
        let _ = read_data();
    }
}

fn read_config() -> Option<u8> {
    flush_output();
    wait_input_empty();
    write_cmd(0x20);
    if wait_output_full_timeout(PS2_IO_TIMEOUT_US) {
        Some(read_data())
    } else {
        None
    }
}

fn write_config(b: u8) {
    wait_input_empty();
    write_cmd(0x60);
    wait_input_empty();
    write_data(b);
}

fn ps2_send(b: u8, want_ack: bool) -> bool {
    for _ in 0..3 {
        flush_output();
        wait_input_empty_timeout(IO_WAIT_US);
        write_data(b);
        if !want_ack {
            return true;
        }
        if !wait_output_full_timeout(PS2_IO_TIMEOUT_US) {
            continue;
        }
        match read_data() {
            PS2_ACK => return true,
            PS2_RESEND => continue,
            _ => continue,
        }
    }
    false
}

fn atkbd_probe() {
    flush_output();
    if !ps2_send(0xF2, true) {
        println!("kbd: GETID sin ACK (ok)");
        return;
    }
    if wait_output_full_timeout(PS2_IO_TIMEOUT_US) {
        let id0 = read_data();
        println!("kbd: id0={id0:#04x}");
        if wait_output_full_timeout(PS2_IO_TIMEOUT_US) {
            let id1 = read_data();
            println!("kbd: id1={id1:#04x}");
        }
    } else {
        println!("kbd: GETID sin datos (ok)");
    }
    flush_output();
}

fn atkbd_enable() {
    for attempt in 0..3 {
        if ps2_send(0xF4, true) {
            println!("kbd: enable scan OK");
            return;
        }
        println!("kbd: enable scan intento {} sin ACK", attempt + 1);
    }
    println!("kbd: enable scan sin ACK (ok en muchos portátiles)");
}

fn log_scancode_raw(sc: u8) {
    SC_TOTAL.fetch_add(1, Ordering::Relaxed);
    SC_ULTIMO.store(sc, Ordering::Relaxed);
    let n = SC_LOG.load(Ordering::Relaxed) as usize;
    if n < SC_HIST.len() {
        SC_HIST[n].store(sc, Ordering::Relaxed);
        SC_LOG.store(n as u8 + 1, Ordering::Relaxed);
    }
}

pub fn latido() -> (u32, u8, u32, u32) {
    (
        SC_TOTAL.load(Ordering::Relaxed),
        SC_ULTIMO.load(Ordering::Relaxed),
        CH_ENCOLADOS.load(Ordering::Relaxed),
        CH_ENTREGADOS.load(Ordering::Relaxed),
    )
}

pub fn scancodes_iniciales(out: &mut [u8]) -> usize {
    let n = (SC_LOG.load(Ordering::Relaxed) as usize)
        .min(out.len())
        .min(SC_HIST.len());
    for (i, o) in out.iter_mut().take(n).enumerate() {
        *o = SC_HIST[i].load(Ordering::Relaxed);
    }
    n
}

/// After typing a secret: nothing of it stays in what the diagnosis shows.
#[cfg(feature = "v12-encrypted-root")]
pub fn forget() {
    #[cfg(feature = "drv-usb")]
    repeticion::parar();
    SC_ULTIMO.store(0, Ordering::Relaxed);
    for sc in &SC_HIST {
        sc.store(0, Ordering::Relaxed);
    }
}

pub fn layout_name() -> &'static str {
    keymap::layout().name()
}

pub fn set_layout(name: &str) -> bool {
    if let Some(l) = Layout::parse(name) {
        keymap::set_layout(l);
        true
    } else {
        false
    }
}

fn ctrl_byte(out: keymap::KeyOutput) -> keymap::KeyOutput {
    use keymap::KeyOutput;
    match out {
        KeyOutput::Byte(b @ b'a'..=b'z') | KeyOutput::Byte(b @ b'A'..=b'Z') => {
            KeyOutput::Byte(b & 0x1F)
        }
        KeyOutput::Byte(b' ') => KeyOutput::Byte(0),
        KeyOutput::Char(c) if c.is_ascii_alphabetic() => {
            KeyOutput::Byte((c.to_ascii_lowercase() as u8) & 0x1F)
        }
        other => other,
    }
}

/// Ctrl-C con el teclado en exclusiva de la pantalla: SIGINT sólo al dueño
/// (ver `task::note_framebuffer_sigint`). La tecla le llega además como evento.
fn anotar_ctrl_c() {
    crate::task::note_framebuffer_sigint();
    crate::task::kick_scheduler();
}

/// Ctrl-C, Ctrl-Z y Ctrl-\ en modo texto: señal al grupo en primer plano en
/// vez de byte. Con el teclado en exclusiva del escritorio sólo Ctrl-C lo es
/// (las otras dos pararían o matarían al propio escritorio).
fn anotar_senal_tecla(b: u8) -> bool {
    let Some(sig) = crate::task::senal_de_tecla(b) else {
        return false;
    };
    crate::task::note_serial_signal(sig);
    crate::task::kick_scheduler();
    true
}

fn emit_tty_byte(b: u8) {
    if anotar_senal_tecla(b) {
        return;
    }
    let mut rx = RX.lock();
    rx.push(b);
    CH_ENCOLADOS.fetch_add(1, Ordering::Relaxed);
}

/// Variante IRQ-safe: nunca bloquea en `RX` ni en el scheduler.
fn emit_tty_byte_try(b: u8) -> bool {
    if anotar_senal_tecla(b) {
        return true;
    }
    let Some(mut rx) = RX.try_lock() else {
        return false;
    };
    rx.push(b);
    CH_ENCOLADOS.fetch_add(1, Ordering::Relaxed);
    true
}

fn emit_key_bytes(km: &KeymapState, buf: &[u8]) {
    let mods = km.input_mod_mask();
    let exclusive = crate::drivers::fb::fb_input_exclusive();
    for &b in buf {
        if exclusive {
            if b == 0x03 {
                anotar_ctrl_c();
            }
            crate::drivers::input::push_key(b as u32, true, mods);
        } else {
            emit_tty_byte(b);
            if crate::drivers::fb::graphics_mode() {
                crate::drivers::input::push_key(b as u32, true, mods);
            }
        }
    }
}

fn enqueue_output(km: &mut KeymapState, out: keymap::KeyOutput) {
    let out = if km.ctrl() { ctrl_byte(out) } else { out };
    let mut buf = [0u8; 4];
    let n = keymap::output_bytes(out, &mut buf);
    if n == 0 {
        return;
    }
    emit_key_bytes(km, &buf[..n]);
    while let Some(pending) = km.take_pending() {
        let pending = if km.ctrl() {
            ctrl_byte(pending)
        } else {
            pending
        };
        let n2 = keymap::output_bytes(pending, &mut buf);
        emit_key_bytes(km, &buf[..n2]);
    }
    if !crate::drivers::fb::fb_input_exclusive() {
        crate::task::kick_if_tty_waiting();
    }
}

fn enqueue_output_try(km: &mut KeymapState, out: keymap::KeyOutput) {
    let out = if km.ctrl() { ctrl_byte(out) } else { out };
    let mut buf = [0u8; 4];
    let n = keymap::output_bytes(out, &mut buf);
    if n == 0 {
        return;
    }
    let mods = km.input_mod_mask();
    let exclusive = crate::drivers::fb::fb_input_exclusive();
    for &b in &buf[..n] {
        if exclusive {
            if b == 0x03 {
                anotar_ctrl_c();
            }
            crate::drivers::input::push_key(b as u32, true, mods);
        } else if !emit_tty_byte_try(b) {
            return;
        } else if crate::drivers::fb::graphics_mode() {
            crate::drivers::input::push_key(b as u32, true, mods);
        }
    }
    while let Some(pending) = km.take_pending() {
        let pending = if km.ctrl() {
            ctrl_byte(pending)
        } else {
            pending
        };
        let n2 = keymap::output_bytes(pending, &mut buf);
        for &b in &buf[..n2] {
            if exclusive {
                if b == 0x03 {
                    anotar_ctrl_c();
                }
                crate::drivers::input::push_key(b as u32, true, mods);
            } else if !emit_tty_byte_try(b) {
                return;
            } else if crate::drivers::fb::graphics_mode() {
                crate::drivers::input::push_key(b as u32, true, mods);
            }
        }
    }
    if !exclusive {
        crate::task::kick_if_tty_waiting();
    }
}

fn handle_make_scancode(sc: u8) {
    let mut km = KM.lock();
    let out = km.translate(sc);
    enqueue_output(&mut km, out);
}

fn handle_make_scancode_try(sc: u8) {
    let Some(mut km) = KM.try_lock() else {
        super::diag_entrada::suma(&super::diag_entrada::KM_OCUPADO);
        return;
    };
    let out = km.translate(sc);
    enqueue_output_try(&mut km, out);
}

fn handle_scancode(sc: u8) {
    log_scancode_raw(sc);

    if sc == 0xE0 {
        EXTENDED.store(true, Ordering::Relaxed);
        return;
    }

    let extended = EXTENDED.swap(false, Ordering::Relaxed);

    // Break (bit 7) en set 1 traducido por i8042.
    if sc & 0x80 != 0 {
        let code = sc & 0x7F;
        let mut km = KM.lock();
        match code {
            0x2A | 0x36 => km.shift_press(false),
            0x1D => km.ctrl_press(false),
            0x38 if extended => km.altgr_press(false),
            0x38 => km.alt_left_press(false),
            0x5B if extended => km.super_left_press(false),
            _ => {}
        }
        return;
    }

    let mut km = KM.lock();
    match sc {
        0x2A | 0x36 => {
            km.shift_press(true);
            return;
        }
        0x1D => {
            km.ctrl_press(true);
            return;
        }
        0x38 if extended => {
            km.altgr_press(true);
            return;
        }
        0x38 => {
            km.alt_left_press(true);
            return;
        }
        0x5B if extended => {
            km.super_left_press(true);
            return;
        }
        // Ctrl+Alt+Retroceso, y Ctrl+Alt+Supr como alias.
        0x0E | 0x53 if km.ctrl() && km.alt_left() => {
            crate::task::note_framebuffer_cad();
            crate::task::kick_scheduler();
            return;
        }
        0x3A => {
            km.caps_toggle();
            return;
        }
        _ => {}
    }
    drop(km);

    handle_make_scancode(sc);
}

/// Igual que [`handle_scancode`] pero con `try_lock` (IRQ 1 / IOAPIC).
fn handle_scancode_try(sc: u8) {
    log_scancode_raw(sc);

    if sc == 0xE0 {
        EXTENDED.store(true, Ordering::Relaxed);
        return;
    }

    let extended = EXTENDED.swap(false, Ordering::Relaxed);

    if sc & 0x80 != 0 {
        let code = sc & 0x7F;
        let Some(mut km) = KM.try_lock() else {
            super::diag_entrada::suma(&super::diag_entrada::KM_OCUPADO);
            return;
        };
        match code {
            0x2A | 0x36 => km.shift_press(false),
            0x1D => km.ctrl_press(false),
            0x38 if extended => km.altgr_press(false),
            0x38 => km.alt_left_press(false),
            0x5B if extended => km.super_left_press(false),
            _ => {}
        }
        return;
    }

    let Some(mut km) = KM.try_lock() else {
        super::diag_entrada::suma(&super::diag_entrada::KM_OCUPADO);
        return;
    };
    match sc {
        0x2A | 0x36 => {
            km.shift_press(true);
            return;
        }
        0x1D => {
            km.ctrl_press(true);
            return;
        }
        0x38 if extended => {
            km.altgr_press(true);
            return;
        }
        0x38 => {
            km.alt_left_press(true);
            return;
        }
        0x5B if extended => {
            km.super_left_press(true);
            return;
        }
        // Ctrl+Alt+Retroceso, y Ctrl+Alt+Supr como alias.
        0x0E | 0x53 if km.ctrl() && km.alt_left() => {
            crate::task::note_framebuffer_cad();
            crate::task::kick_scheduler();
            return;
        }
        0x3A => {
            km.caps_toggle();
            return;
        }
        _ => {}
    }
    drop(km);

    handle_make_scancode_try(sc);
}

#[cfg(feature = "drv-usb")]
fn usb_cad(evt: &crate::drivers::usb_storage::UsbKbdEvent) -> bool {
    use xhci_nostd::hid::{MOD_LEFT_ALT, MOD_LEFT_CTRL, MOD_RIGHT_CTRL};
    // Retroceso (uso HID 0x2A) y, como alias, Supr (0x4C). Se mira el uso
    // HID, no `scancode`: ese ya va traducido a PS/2 set 1, donde 0x2A es la
    // Mayús izquierda, y con un teclado USB Ctrl+Alt+Retroceso no hacía nada.
    if !evt.pressed || (evt.usage_id != 0x2A && evt.usage_id != 0x4C) {
        return false;
    }
    // Cualquiera de los dos Ctrl, como en PS/2 (`km.ctrl()`); el Alt derecho
    // es AltGr y no cuenta.
    evt.modifiers & (MOD_LEFT_CTRL | MOD_RIGHT_CTRL) != 0 && evt.modifiers & MOD_LEFT_ALT != 0
}

#[cfg(feature = "drv-usb")]
fn handle_usb_event(evt: crate::drivers::usb_storage::UsbKbdEvent) {
    if evt.scancode == 0 && evt.usage_id < 0xE0 {
        return;
    }
    super::diag_entrada::suma(&super::diag_entrada::USB_TECLA);
    log_scancode_raw(evt.scancode);
    let mut km = KM.lock();

    if evt.usage_id >= 0xE0 && evt.usage_id <= 0xE7 {
        match evt.usage_id {
            0xE1 | 0xE5 => km.shift_press(evt.pressed),
            0xE0 | 0xE4 => km.ctrl_press(evt.pressed),
            0xE2 => km.alt_left_press(evt.pressed),
            0xE6 => km.altgr_press(evt.pressed),
            _ => {}
        }
        repeticion::modificadores(evt.modifiers);
        return;
    }

    if usb_cad(&evt) {
        repeticion::parar();
        crate::task::note_framebuffer_cad();
        crate::task::kick_scheduler();
        return;
    }

    repeticion::anotar(&evt);
    if !evt.pressed || evt.scancode == 0 {
        return;
    }

    let out = km.translate_scancode(evt.scancode, evt.shift, evt.altgr);
    enqueue_output(&mut km, out);
}

#[cfg(feature = "drv-usb")]
fn handle_usb_event_try(evt: crate::drivers::usb_storage::UsbKbdEvent) -> bool {
    if evt.scancode == 0 && evt.usage_id < 0xE0 {
        return true;
    }
    let Some(mut km) = KM.try_lock() else {
        super::diag_entrada::suma(&super::diag_entrada::KM_OCUPADO);
        return false;
    };
    super::diag_entrada::suma(&super::diag_entrada::USB_TECLA);
    log_scancode_raw(evt.scancode);

    if evt.usage_id >= 0xE0 && evt.usage_id <= 0xE7 {
        match evt.usage_id {
            0xE1 | 0xE5 => km.shift_press(evt.pressed),
            0xE0 | 0xE4 => km.ctrl_press(evt.pressed),
            0xE2 => km.alt_left_press(evt.pressed),
            0xE6 => km.altgr_press(evt.pressed),
            _ => {}
        }
        repeticion::modificadores(evt.modifiers);
        return true;
    }

    if usb_cad(&evt) {
        repeticion::parar();
        crate::task::note_framebuffer_cad();
        crate::task::kick_scheduler();
        return true;
    }

    repeticion::anotar(&evt);
    if !evt.pressed || evt.scancode == 0 {
        return true;
    }

    let out = km.translate_scancode(evt.scancode, evt.shift, evt.altgr);
    enqueue_output_try(&mut km, out);
    true
}

/// Autorrepetición de los teclados USB.
///
/// Un teclado PS/2 repite solo: mientras la tecla sigue abajo reenvía el make
/// code (typematic) y [`handle_scancode`] lo traduce otra vez. Uno USB no: el
/// informe HID dice qué teclas están pulsadas y `xhci-nostd` sólo genera un
/// evento cuando eso **cambia**, así que mantener una letra la escribía una
/// vez. Como Linux (`input_repeat_key`), la repetición la hace el software:
/// la última tecla pulsada se repite desde el tick del reloj hasta que llega
/// su suelta u otra tecla.
///
/// Todo es atómico y el tick sólo usa `try_lock`: corre dentro de la IRQ del
/// temporizador (ver `soso-candados-en-irq`).
#[cfg(feature = "drv-usb")]
mod repeticion {
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    /// Espera antes de la primera repetición y periodo entre repeticiones,
    /// los valores por defecto de GNOME (500 ms, ~30/s).
    const RETARDO_MS: u64 = 500;
    const PERIODO_MS: u64 = 33;

    /// `usage | scancode << 8 | modificadores << 16`; 0 = nada que repetir.
    static TECLA: AtomicU32 = AtomicU32::new(0);
    static SIGUIENTE_MS: AtomicU64 = AtomicU64::new(0);

    fn empaquetar(usage: u8, sc: u8, mods: u8) -> u32 {
        usage as u32 | (sc as u32) << 8 | (mods as u32) << 16
    }

    /// Bloq Mayús, Bloq Num y Bloq Despl alternan: repetirlas las apagaría y
    /// encendería sin fin.
    fn repetible(usage: u8) -> bool {
        !matches!(usage, 0x39 | 0x47 | 0x53)
    }

    pub fn anotar(evt: &crate::drivers::usb_storage::UsbKbdEvent) {
        if evt.pressed {
            if evt.scancode == 0 || !repetible(evt.usage_id) {
                return;
            }
            SIGUIENTE_MS.store(
                crate::arch::pit::uptime_ms() + RETARDO_MS,
                Ordering::Relaxed,
            );
            TECLA.store(
                empaquetar(evt.usage_id, evt.scancode, evt.modifiers),
                Ordering::Release,
            );
        } else {
            let t = TECLA.load(Ordering::Acquire);
            if t != 0 && (t & 0xFF) as u8 == evt.usage_id {
                let _ = TECLA.compare_exchange(t, 0, Ordering::AcqRel, Ordering::Relaxed);
            }
        }
    }

    /// Mayúsculas o AltGr cambian mientras se mantiene la tecla: lo que se
    /// repite sigue al estado nuevo, como en Linux.
    pub fn modificadores(mods: u8) {
        let t = TECLA.load(Ordering::Acquire);
        if t != 0 {
            let _ = TECLA.compare_exchange(
                t,
                (t & 0xFFFF) | (mods as u32) << 16,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
    }

    pub fn parar() {
        TECLA.store(0, Ordering::Release);
    }

    pub fn tick() {
        let t = TECLA.load(Ordering::Acquire);
        if t == 0 {
            return;
        }
        let ahora = crate::arch::pit::uptime_ms();
        if ahora < SIGUIENTE_MS.load(Ordering::Relaxed) {
            return;
        }
        // Con el mapa ocupado se prueba en el tick siguiente.
        let Some(mut km) = super::KM.try_lock() else {
            return;
        };
        if TECLA.load(Ordering::Acquire) != t {
            return;
        }
        use xhci_nostd::hid::{MOD_LEFT_SHIFT, MOD_RIGHT_ALT, MOD_RIGHT_SHIFT};
        let sc = (t >> 8) as u8;
        let mods = (t >> 16) as u8;
        let shift = mods & (MOD_LEFT_SHIFT | MOD_RIGHT_SHIFT) != 0;
        let altgr = mods & MOD_RIGHT_ALT != 0;
        let out = km.translate_scancode(sc, shift, altgr);
        super::enqueue_output_try(&mut km, out);
        SIGUIENTE_MS.store(ahora + PERIODO_MS, Ordering::Relaxed);
    }
}

/// Desde el tick del reloj: repite la tecla USB mantenida, si toca.
pub fn repetir_tick() {
    #[cfg(feature = "drv-usb")]
    repeticion::tick();
}

/// La IRQ del xHCI ya sacó el informe. `false`: el candado no estaba libre
/// y el llamador tiene que devolver la tecla a la cola.
#[cfg(feature = "drv-usb")]
pub fn deliver_usb_from_irq(evt: crate::drivers::usb_storage::UsbKbdEvent) -> bool {
    handle_usb_event_try(evt)
}

fn poll_i8042(from_irq: bool) {
    if !I8042_OK.load(Ordering::Relaxed) {
        return;
    }
    // Linux `i8042_interrupt` siempre vacía OBF aunque el dueño esté en ring 0.
    while i8042_present() && status() & ST_OUT_FULL != 0 {
        let st = status();
        if st & ST_AUX_DATA != 0 {
            let b = read_data();
            super::diag_entrada::suma(&super::diag_entrada::I8042_AUX);
            crate::drivers::mouse::on_byte(b);
            continue;
        }
        let sc = read_data();
        super::diag_entrada::suma(if from_irq {
            &super::diag_entrada::I8042_IRQ
        } else {
            &super::diag_entrada::I8042_SONDEO
        });
        // En funcionamiento normal 0xAA libera Mayús izquierda (set 1).
        // La respuesta BAT del arranque ya se consumió al inicializar.
        if sc == PS2_ACK || sc == PS2_RESEND {
            continue;
        }
        if from_irq {
            handle_scancode_try(sc);
        } else {
            handle_scancode(sc);
        }
    }
}

/// Un solo vaciado del i8042 y del HID. La IRQ 12 llega a la BSP y
/// `input_poll` puede correr en otro núcleo: sin este candado los dos leen
/// el puerto 0x60 y deshacen el paquete PS/2. Quien llama ya tiene las
/// interrupciones cerradas en su núcleo (o está dentro de la IRQ).
static HW_POLL: Mutex<()> = Mutex::new(());

fn poll_hw(from_irq: bool) {
    {
        // Solo el puerto 0x60. El sondeo USB es largo y no debe retener esto:
        // la IRQ 1 y la lectura de la tty se quedarían detrás.
        let _poll = HW_POLL.lock();
        poll_i8042(from_irq);
    }
    #[cfg(feature = "drv-usb")]
    poll_usb_hid(from_irq);
}

#[cfg(feature = "drv-usb")]
fn poll_usb_hid(from_irq: bool) {
    crate::drivers::usb_storage::drain_keyboard_events(|evt| {
        if from_irq {
            handle_usb_event_try(evt)
        } else {
            handle_usb_event(evt);
            true
        }
    });
    while let Some(evt) = crate::drivers::usb_storage::poll_pointer_event() {
        dispatch_pointer_event(evt);
    }
}

/// Durante `lx_mdelay` en la BSP. No toma `TRANS_LOCK` ni `HW_POLL`.
pub fn poll_hid_espera() {
    #[cfg(feature = "drv-usb")]
    poll_usb_hid(true);
}

#[cfg(feature = "drv-usb")]
fn dispatch_pointer_event(evt: xhci_nostd::PointerEvent) {
    super::diag_entrada::suma(&super::diag_entrada::USB_PUNTERO);
    crate::drivers::mouse::apply_hid_pointer(evt);
}

/// Vacía teclado y ratón hacia la cola de `input_poll`.
///
/// La IRQ 1 no basta: el auxiliar PS/2 avisa por la IRQ 12, y el HID USB solo
/// entra si alguien sondea el xHCI. El escritorio no lee la tty.
pub fn poll_devices() {
    crate::drivers::mouse::refresh_bounds();
    crate::drivers::hid_i2c::poll();
    without_interrupts(|| {
        let _poll = HW_POLL.lock();
        poll_i8042(false);
    });
    #[cfg(feature = "drv-usb")]
    poll_usb_hid(false);
}

pub fn i8042_ready() -> bool {
    I8042_OK.load(Ordering::Relaxed)
}

pub fn handle_irq() {
    super::diag_entrada::suma(&super::diag_entrada::IRQ_KBD);
    poll_hw(true);
}

/// Mete bytes en la entrada de la consola como si se hubieran tecleado: la
/// respuesta del terminal a una consulta (`ESC [ 6 n`).
pub fn inyectar(bytes: &[u8]) {
    without_interrupts(|| {
        let mut rx = RX.lock();
        for &b in bytes {
            rx.push(b);
        }
    });
}

pub fn read_byte() -> Option<u8> {
    without_interrupts(|| {
        let _poll = HW_POLL.lock();
        poll_i8042(false);
    });
    #[cfg(feature = "drv-usb")]
    poll_usb_hid(false);
    let b = without_interrupts(|| RX.lock().pop());
    if b.is_some() {
        CH_ENTREGADOS.fetch_add(1, Ordering::Relaxed);
    }
    b
}

pub fn has_input() -> bool {
    without_interrupts(|| {
        let _poll = HW_POLL.lock();
        poll_i8042(false);
    });
    #[cfg(feature = "drv-usb")]
    poll_usb_hid(false);
    without_interrupts(|| RX.lock().has_data())
}

fn setup_controller() -> Option<(u8, u8)> {
    flush_output();
    let before = read_config()?;

    let mut quiesce = before;
    quiesce |= CTR_KBD_DIS | CTR_AUX_DIS;
    quiesce &= !(CTR_KBD_INT | CTR_AUX_INT);
    write_config(quiesce);
    flush_output();
    crate::arch::tsc::spin_us(1000);

    let mut cfg = quiesce;
    cfg |= CTR_KBD_INT | CTR_XLATE;
    cfg &= !CTR_KBD_DIS;
    cfg |= CTR_AUX_DIS;
    cfg &= !CTR_AUX_INT;
    cfg &= !0x80;
    write_config(cfg);
    flush_output();

    write_cmd(0xAE);
    flush_output();

    atkbd_probe();
    atkbd_enable();
    flush_output();

    let after = read_config().unwrap_or(cfg);
    Some((before, after))
}

fn route_irq1() {
    if let Some(vec) = irq::allocate(handle_irq) {
        let dest = apic::id();
        match ioapic::route_isa(1, vec, dest) {
            Ok(()) => println!("kbd: ps2 irq1 vector={vec:#x} (ioapic)"),
            Err(e) => println!("kbd: ioapic irq1 fallo ({e}); pic"),
        }
        unmask_pic_irq1();
    } else {
        println!("kbd: sin vector libre; polling");
        unmask_pic_irq1();
    }
}

/// Once: the recovery key of the encrypted root needs it earlier than the rest.
pub fn init() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    let st = status();
    println!("kbd: i8042 status={st:#04x}");
    println!("kbd: layout {}", keymap::layout().name());
    if !i8042_present() {
        I8042_OK.store(false, Ordering::Relaxed);
        println!("kbd: sin i8042");
        route_irq1();
        #[cfg(feature = "drv-usb")]
        {
            if crate::drivers::usb_storage::has_usb_keyboard() {
                let n = crate::drivers::usb_storage::usb_keyboard_count();
                println!("kbd: usb hid activo ({n})");
            }
            crate::drivers::usb_storage::arm_hid_irqs();
        }
        return;
    }

    I8042_OK.store(true, Ordering::Relaxed);
    wait_input_empty();

    match setup_controller() {
        Some((before, after)) => {
            println!("kbd: cfg antes={before:#04x} despues={after:#04x}");
        }
        None => {
            println!("kbd: sin respuesta del cfg; dejando BIOS + polling");
        }
    }

    route_irq1();
    println!("kbd: ps2 listo");
    #[cfg(feature = "drv-usb")]
    {
        if crate::drivers::usb_storage::has_usb_keyboard() {
            let n = crate::drivers::usb_storage::usb_keyboard_count();
            println!("kbd: usb hid activo ({n})");
        }
        crate::drivers::usb_storage::arm_hid_irqs();
    }
}

fn unmask_pic_irq1() {
    use crate::arch::interrupts::PICS;
    without_interrupts(|| {
        let mut pics = PICS.lock();
        unsafe {
            pics.write_masks(!0b0001_0111, 0xFF);
        }
    });
}

/// IRQ 12 (auxiliar PS/2) al mismo vaciado que la IRQ 1.
pub fn route_aux_irq() {
    if let Some(vec) = irq::allocate(handle_irq) {
        let dest = apic::id();
        match ioapic::route_isa(12, vec, dest) {
            Ok(()) => println!("mouse: ps2 irq12 vector={vec:#x} (ioapic)"),
            Err(e) => println!("mouse: ioapic irq12 fallo ({e}); pic"),
        }
    } else {
        println!("mouse: sin vector libre; pic/polling");
    }
    unmask_pic_irq12();
}

fn unmask_pic_irq12() {
    use crate::arch::interrupts::PICS;
    without_interrupts(|| {
        let mut pics = PICS.lock();
        unsafe {
            let [master, mut slave] = pics.read_masks();
            slave &= !(1 << 4);
            pics.write_masks(master, slave);
        }
    });
}
