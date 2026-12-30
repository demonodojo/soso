//! Minimal synchronous EHCI controller driver for USB mass storage (BOT).
//!
//! First step of the legacy storage path: isolated early probe only. No IRQ,
//! no HID, no companion controllers and 32-bit DMA only. It is used by the
//! `legacy-ehci-probe` feature to validate the controller on QEMU and on real
//! legacy boards before wiring it into the normal USB storage stack.
#![allow(dead_code)]

use crate::arch::tsc;
use crate::drivers::{dma, pci};
use crate::mm;
use crate::println;

// Capability registers (offsets from BAR base).
const CAP_HCSPARAMS: usize = 0x04;

// Operational registers (offsets from operational base).
const OP_USBCMD: usize = 0x00;
const OP_USBSTS: usize = 0x04;
const OP_USBINTR: usize = 0x08;
const OP_CTRLDSSEG: usize = 0x10;
const OP_ASYNC: usize = 0x18;
const OP_CONFIGFLAG: usize = 0x40;
const OP_PORTSC: usize = 0x44;

const CMD_RS: u32 = 1;
const CMD_HCRESET: u32 = 1 << 1;
const CMD_ASYNCEN: u32 = 1 << 5;
const STS_HCHALTED: u32 = 1 << 12;

const PORT_CCS: u32 = 1 << 0;
const PORT_CSC: u32 = 1 << 1;
const PORT_PE: u32 = 1 << 2;
const PORT_PEC: u32 = 1 << 3;
const PORT_OCC: u32 = 1 << 5;
const PORT_PR: u32 = 1 << 8;
const PORT_PP: u32 = 1 << 12;
const PORT_PRC: u32 = 1 << 21;
const PORT_PLC: u32 = 1 << 22;
const PORT_CEC: u32 = 1 << 23;
const PORT_CHANGE: u32 =
    PORT_CSC | PORT_PEC | PORT_OCC | PORT_PRC | PORT_PLC | PORT_CEC;

// QH fields.
const QH_NEXT: usize = 0x00;
const QH_INFO1: usize = 0x04;
const QH_INFO2: usize = 0x08;
const QH_CURRENT: usize = 0x0c;
const QH_NEXT_QTD: usize = 0x10;
const QH_ALT_NEXT: usize = 0x14;
const QH_TOKEN: usize = 0x18;
const QH_BUF: usize = 0x1c;

// Queue head offsets inside the descriptor page.
const QH_HEAD: usize = 0x000;
const QH_EP0: usize = 0x040;
const QH_OUT: usize = 0x080;
const QH_IN: usize = 0x0c0;
const QTD_BASE: usize = 0x100;

// Data page layout.
const DATA_SEC: usize = 0x000;
const DATA_IN: usize = 0x400;
const DATA_CBW: usize = 0x600;
const DATA_CSW: usize = 0x640;
const DATA_SETUP: usize = 0x700;

const PID_OUT: u32 = 0;
const PID_IN: u32 = 1;
const PID_SETUP: u32 = 2;

const QTD_ACTIVE: u32 = 1 << 7;
const QTD_ERRORS: u32 = 0x7c;

const TIMEOUT_NS: u64 = 500_000_000;

fn is_ehci(d: &pci::PciDevice) -> bool {
    d.class == 0x0c && d.subclass == 0x03 && d.prog_if == 0x20
}

fn wait_ns(timeout_ns: u64, mut cond: impl FnMut() -> bool) -> bool {
    let start = tsc::now_ns();
    loop {
        if cond() {
            return true;
        }
        if tsc::now_ns().wrapping_sub(start) > timeout_ns {
            return false;
        }
        core::hint::spin_loop();
    }
}

fn qtd_token(pid: u32, toggle: u32, len: usize) -> u32 {
    (toggle << 31)
        | (((len as u32) & 0x7fff) << 16)
        | (3 << 10)
        | ((pid & 3) << 8)
        | QTD_ACTIVE
}

struct Ehci {
    base: usize,
    op: usize,
    nports: u8,
    desc_va: usize,
    desc_pa: u32,
    data_va: usize,
    data_pa: u32,
    dev_addr: u8,
    ep_in: u8,
    ep_out: u8,
    mps_in: u16,
    mps_out: u16,
    vid: u16,
    pid: u16,
    tag: u32,
    sector_size: u32,
    sectors: u64,
    port: u8,
    sync_cache: bool,
}

// SAFETY: acceso serializado con el Mutex global; MMIO y DMA tienen
// direcciones estables mientras viva el controlador.
unsafe impl Send for Ehci {}

impl Ehci {
    fn cap_r32(&self, off: usize) -> u32 {
        unsafe { core::ptr::read_volatile((self.base + off) as *const u32) }
    }

    fn cr(&self, off: usize) -> u32 {
        unsafe { core::ptr::read_volatile((self.op + off) as *const u32) }
    }

    fn cw(&self, off: usize, v: u32) {
        unsafe { core::ptr::write_volatile((self.op + off) as *mut u32, v) }
    }

    fn rd(&self, off: usize) -> u32 {
        unsafe { core::ptr::read_volatile((self.desc_va + off) as *const u32) }
    }

    fn wr(&self, off: usize, v: u32) {
        unsafe { core::ptr::write_volatile((self.desc_va + off) as *mut u32, v) }
    }

    fn db(&self, off: usize) -> u8 {
        unsafe { core::ptr::read_volatile((self.data_va + off) as *const u8) }
    }

    fn wb(&self, off: usize, v: u8) {
        unsafe { core::ptr::write_volatile((self.data_va + off) as *mut u8, v) }
    }

    fn qtd_off(idx: usize) -> usize {
        QTD_BASE + idx * 32
    }

    fn qtd_pa(&self, idx: usize) -> u32 {
        self.desc_pa + Self::qtd_off(idx) as u32
    }

    fn port_reg(&self, port: u8) -> usize {
        OP_PORTSC + 4 * (port as usize - 1)
    }

    fn port_read(&self, port: u8) -> u32 {
        self.cr(self.port_reg(port))
    }

    fn port_write(&self, port: u8, v: u32) {
        self.cw(self.port_reg(port), v)
    }

    fn write_qh(&self, off: usize, field: usize, v: u32) {
        self.wr(off + field, v);
    }

    fn setup_head_qh(&self) {
        self.write_qh(QH_HEAD, QH_NEXT, (self.desc_pa + QH_EP0 as u32) | 0x2);
        let info1 = (1 << 15) | (2 << 12);
        self.write_qh(QH_HEAD, QH_INFO1, info1);
        self.write_qh(QH_HEAD, QH_INFO2, 0);
        self.write_qh(QH_HEAD, QH_CURRENT, 0);
        self.write_qh(QH_HEAD, QH_NEXT_QTD, 1);
        self.write_qh(QH_HEAD, QH_ALT_NEXT, 1);
        self.write_qh(QH_HEAD, QH_TOKEN, 0);
        for i in 0..5 {
            self.write_qh(QH_HEAD, QH_BUF + i * 4, 0);
        }
    }

    fn setup_ep_qh(&self, off: usize, addr: u8, ep: u8, mps: u16, control: bool, next: usize) {
        self.write_qh(off, QH_NEXT, (self.desc_pa + next as u32) | 0x2);
        let mut info1 = (addr as u32 & 0x7f)
            | ((ep as u32 & 0x0f) << 8)
            | (2 << 12)
            | ((mps as u32 & 0x7ff) << 16);
        if control {
            // Control endpoints take the data toggle from each qTD.
            info1 |= (1 << 27) | (1 << 14);
        }
        self.write_qh(off, QH_INFO1, info1);
        // High-bandwidth multiplier = 1 packet per microframe.
        self.write_qh(off, QH_INFO2, 1 << 30);
        self.write_qh(off, QH_CURRENT, 0);
        self.write_qh(off, QH_NEXT_QTD, 1);
        self.write_qh(off, QH_ALT_NEXT, 1);
        self.write_qh(off, QH_TOKEN, 0);
        for i in 0..5 {
            self.write_qh(off, QH_BUF + i * 4, 0);
        }
    }

    fn set_ep0_addr(&self, addr: u8) {
        let info1 = self.rd(QH_EP0 + QH_INFO1);
        self.write_qh(QH_EP0, QH_INFO1, (info1 & !0x7f) | (addr as u32 & 0x7f));
    }

    fn set_ep0_maxp(&self, mps: u16) {
        let info1 = self.rd(QH_EP0 + QH_INFO1);
        self.write_qh(
            QH_EP0,
            QH_INFO1,
            (info1 & !0x07ff_0000) | ((mps as u32 & 0x7ff) << 16),
        );
    }

    fn write_qtd(&self, idx: usize, next: u32, alt: u32, token: u32, buf: u32) {
        let off = Self::qtd_off(idx);
        self.wr(off, next);
        self.wr(off + 4, alt);
        self.wr(off + 8, token);
        self.wr(off + 12, buf);
        for i in 1..5 {
            self.wr(off + 12 + i * 4, 0);
        }
    }

    fn wait_qtd(&self, idx: usize) -> Result<u32, &'static str> {
        let off = Self::qtd_off(idx) + 8;
        let start = tsc::now_ns();
        loop {
            let tok = self.rd(off);
            if tok & QTD_ACTIVE == 0 {
                if tok & QTD_ERRORS != 0 {
                    #[cfg(debug_assertions)]
                    println!(
                        "LEGACY_EHCI_QTD_ERR idx={idx} tok={tok:#010x} q0={:#010x} q1={:#010x} q2={:#010x}",
                        self.rd(Self::qtd_off(0) + 8),
                        self.rd(Self::qtd_off(1) + 8),
                        self.rd(Self::qtd_off(2) + 8),
                    );
                    return Err("qtd error");
                }
                return Ok(tok);
            }
            if tsc::now_ns().wrapping_sub(start) > TIMEOUT_NS {
                return Err("qtd timeout");
            }
            core::hint::spin_loop();
        }
    }

    fn arm_and_wait(&self, qh: usize, first_idx: usize, wait_idx: usize) -> Result<u32, &'static str> {
        self.write_qh(qh, QH_NEXT_QTD, self.qtd_pa(first_idx));
        self.write_qh(qh, QH_ALT_NEXT, 1);
        let tok = self.wait_qtd(wait_idx)?;
        self.write_qh(qh, QH_NEXT_QTD, 1);
        self.write_qh(qh, QH_ALT_NEXT, 1);
        Ok(tok)
    }

    fn control_in(&self, setup: &[u8; 8], out: &mut [u8]) -> Result<(), &'static str> {
        if out.len() > 512 {
            return Err("ctrl len");
        }
        for (i, b) in setup.iter().enumerate() {
            self.wb(DATA_SETUP + i, *b);
        }
        let setup_pa = self.data_pa + DATA_SETUP as u32;
        let data_pa = self.data_pa + DATA_IN as u32;
        let status_q = self.qtd_pa(2);
        let data_len = out.len();
        let next_after_setup = if data_len > 0 { self.qtd_pa(1) } else { status_q };
        self.write_qtd(
            0,
            next_after_setup,
            next_after_setup,
            qtd_token(PID_SETUP, 0, 8),
            setup_pa,
        );
        if data_len > 0 {
            self.write_qtd(
                1,
                status_q,
                status_q,
                qtd_token(PID_IN, 1, data_len),
                data_pa,
            );
        }
        // Status stage: IN for no-data transfers, OUT after a read.
        let status_pid = if data_len > 0 { PID_OUT } else { PID_IN };
        self.write_qtd(2, 1, 1, qtd_token(status_pid, 1, 0), 0);
        self.arm_and_wait(QH_EP0, 0, 2)?;
        for (i, b) in out.iter_mut().enumerate() {
            *b = self.db(DATA_IN + i);
        }
        Ok(())
    }

    fn bulk(&self, qh: usize, idx: usize, pid: u32, pa: u32, len: usize) -> Result<usize, &'static str> {
        self.write_qtd(idx, 1, 1, qtd_token(pid, 0, len), pa);
        let tok = self.arm_and_wait(qh, idx, idx)?;
        let remaining = ((tok >> 16) & 0x7fff) as usize;
        Ok(len.saturating_sub(remaining))
    }

    fn bulk_out(&self, pa: u32, len: usize) -> Result<usize, &'static str> {
        self.bulk(QH_OUT, 3, PID_OUT, pa, len)
    }

    fn bulk_in(&self, pa: u32, len: usize) -> Result<usize, &'static str> {
        self.bulk(QH_IN, 4, PID_IN, pa, len)
    }

    fn bot(&mut self, cdb: &[u8; 10], dir_in: bool, data_off: usize, data_len: usize) -> Result<(), &'static str> {
        self.tag = self.tag.wrapping_add(1);
        let tag = self.tag;
        for i in 0..32 {
            self.wb(DATA_CBW + i, 0);
        }
        self.wb(DATA_CBW, 0x55);
        self.wb(DATA_CBW + 1, 0x53);
        self.wb(DATA_CBW + 2, 0x42);
        self.wb(DATA_CBW + 3, 0x43);
        self.wb(DATA_CBW + 4, tag as u8);
        self.wb(DATA_CBW + 5, (tag >> 8) as u8);
        self.wb(DATA_CBW + 6, (tag >> 16) as u8);
        self.wb(DATA_CBW + 7, (tag >> 24) as u8);
        let len = data_len as u32;
        self.wb(DATA_CBW + 8, len as u8);
        self.wb(DATA_CBW + 9, (len >> 8) as u8);
        self.wb(DATA_CBW + 10, (len >> 16) as u8);
        self.wb(DATA_CBW + 11, (len >> 24) as u8);
        self.wb(DATA_CBW + 12, if dir_in { 0x80 } else { 0x00 });
        self.wb(DATA_CBW + 13, 0); // LUN 0
        self.wb(DATA_CBW + 14, 10);
        for (i, b) in cdb.iter().enumerate() {
            self.wb(DATA_CBW + 15 + i, *b);
        }
        let cbw_pa = self.data_pa + DATA_CBW as u32;
        if self.bulk_out(cbw_pa, 31)? != 31 {
            return Err("cbw");
        }
        if data_len > 0 {
            let pa = self.data_pa + data_off as u32;
            let moved = if dir_in {
                self.bulk_in(pa, data_len)?
            } else {
                self.bulk_out(pa, data_len)?
            };
            if moved != data_len {
                return Err("bot data");
            }
        }
        let csw_pa = self.data_pa + DATA_CSW as u32;
        if self.bulk_in(csw_pa, 13)? != 13 {
            return Err("csw");
        }
        if self.db(DATA_CSW) != 0x55
            || self.db(DATA_CSW + 1) != 0x53
            || self.db(DATA_CSW + 2) != 0x42
            || self.db(DATA_CSW + 3) != 0x53
        {
            return Err("csw sig");
        }
        let csw_tag = u32::from_le_bytes([
            self.db(DATA_CSW + 4),
            self.db(DATA_CSW + 5),
            self.db(DATA_CSW + 6),
            self.db(DATA_CSW + 7),
        ]);
        if csw_tag != tag {
            return Err("csw tag");
        }
        if self.db(DATA_CSW + 12) != 0 {
            return Err("csw status");
        }
        Ok(())
    }

    fn scsi(&mut self, cdb: &[u8; 10], dir_in: bool, off: usize, len: usize) -> Result<(), &'static str> {
        self.bot(cdb, dir_in, off, len)
    }

    fn enumerate(&mut self, port: u8) -> Result<(), &'static str> {
        // Device descriptor, first 8 bytes at address 0.
        let mut dev = [0u8; 18];
        let setup = [0x80, 6, 0x00, 0x01, 0, 0, 8, 0];
        self.control_in(&setup, &mut dev[..8])?;
        if dev[0] < 8 {
            return Err("bad device descriptor");
        }
        if dev[7] >= 8 {
            self.set_ep0_maxp(dev[7] as u16);
        }
        // SET_ADDRESS 1.
        let setup = [0x00, 5, 1, 0, 0, 0, 0, 0];
        self.control_in(&setup, &mut [])?;
        self.dev_addr = 1;
        self.set_ep0_addr(1);
        // Full device descriptor.
        let setup = [0x80, 6, 0x00, 0x01, 0, 0, 18, 0];
        self.control_in(&setup, &mut dev)?;
        self.vid = u16::from_le_bytes([dev[8], dev[9]]);
        self.pid = u16::from_le_bytes([dev[10], dev[11]]);
        // Configuration descriptor header, then full descriptor.
        let mut cfg9 = [0u8; 9];
        let setup = [0x80, 6, 0x00, 0x02, 0, 0, 9, 0];
        self.control_in(&setup, &mut cfg9)?;
        let total = u16::from_le_bytes([cfg9[2], cfg9[3]]) as usize;
        if total < 9 || total > 512 {
            return Err("bad config length");
        }
        let mut cfg = [0u8; 512];
        let setup = [
            0x80,
            6,
            0x00,
            0x02,
            0,
            0,
            (total & 0xff) as u8,
            (total >> 8) as u8,
        ];
        self.control_in(&setup, &mut cfg[..total])?;
        let mut i = 0;
        let mut in_ms = false;
        let mut ep_in = 0u8;
        let mut ep_out = 0u8;
        let mut mps_in = 0u16;
        let mut mps_out = 0u16;
        while i + 2 <= total {
            let len = cfg[i] as usize;
            let ty = cfg[i + 1];
            if len < 2 || i + len > total {
                break;
            }
            match ty {
                4 if len >= 9 => {
                    in_ms = cfg[i + 5] == 8 && cfg[i + 6] == 6 && cfg[i + 7] == 0x50;
                }
                5 if in_ms && len >= 7 => {
                    let addr = cfg[i + 2];
                    let attr = cfg[i + 3] & 0x03;
                    let mps = u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]);
                    if attr == 2 {
                        if addr & 0x80 != 0 {
                            ep_in = addr & 0x0f;
                            mps_in = mps;
                        } else {
                            ep_out = addr & 0x0f;
                            mps_out = mps;
                        }
                    }
                }
                _ => {}
            }
            i += len;
        }
        if ep_in == 0 || ep_out == 0 || mps_in == 0 || mps_out == 0 {
            return Err("no mass storage bulk endpoints");
        }
        self.ep_in = ep_in;
        self.ep_out = ep_out;
        self.mps_in = mps_in;
        self.mps_out = mps_out;
        // SET_CONFIGURATION 1.
        let setup = [0x00, 9, 1, 0, 0, 0, 0, 0];
        self.control_in(&setup, &mut [])?;
        self.setup_ep_qh(QH_OUT, 1, ep_out, mps_out, false, QH_IN);
        self.setup_ep_qh(QH_IN, 1, ep_in, mps_in, false, QH_HEAD);
        self.port = port;
        Ok(())
    }

    fn scsi_read(&mut self, lba: u32, buf: &mut [u8; 512]) -> Result<(), &'static str> {
        let mut cdb = [0u8; 10];
        cdb[0] = 0x28; // READ(10)
        cdb[2..6].copy_from_slice(&lba.to_be_bytes());
        cdb[7..9].copy_from_slice(&1u16.to_be_bytes());
        self.scsi(&cdb, true, DATA_SEC, 512)?;
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.db(DATA_SEC + i);
        }
        Ok(())
    }

    fn scsi_write(&mut self, lba: u32, buf: &[u8; 512]) -> Result<(), &'static str> {
        for (i, b) in buf.iter().enumerate() {
            self.wb(DATA_SEC + i, *b);
        }
        let mut cdb = [0u8; 10];
        cdb[0] = 0x2a; // WRITE(10)
        cdb[2..6].copy_from_slice(&lba.to_be_bytes());
        cdb[7..9].copy_from_slice(&1u16.to_be_bytes());
        self.bot(&cdb, false, DATA_SEC, 512)
    }

    fn scsi_sync(&mut self) -> Result<(), &'static str> {
        let mut cdb = [0u8; 10];
        cdb[0] = 0x35; // SYNCHRONIZE CACHE(10)
        self.bot(&cdb, false, 0, 0)
    }

    fn clear_sense(&mut self) -> Result<(), &'static str> {
        let mut cdb = [0u8; 10];
        cdb[0] = 0x03; // REQUEST SENSE
        cdb[4] = 18;
        self.bot(&cdb, true, DATA_SEC, 18)
    }
}

fn init_controller(d: &pci::PciDevice) -> Result<Ehci, &'static str> {
    if d.bar0 == 0 || d.bar0_size == 0 {
        return Err("no BAR0");
    }
    let cmd = pci::read16(d.bus, d.device, d.function, 0x04);
    pci::write16(d.bus, d.device, d.function, 0x04, cmd | 0x6);
    mm::ensure_mmio_mapped(d.bar0, d.bar0_size.max(0x1000));
    let base = mm::phys_to_virt(d.bar0).as_u64() as usize;
    let caplength = unsafe { core::ptr::read_volatile(base as *const u8) } as usize;
    let op = base + caplength;
    let hcsparams = unsafe { core::ptr::read_volatile((base + CAP_HCSPARAMS) as *const u32) };
    let nports = (hcsparams & 0x0f) as u8;
    let ppc = hcsparams & (1 << 4) != 0;

    let (desc_pa_raw, desc_v) = dma::alloc_zeroed_uc(1);
    let (data_pa_raw, data_v) = dma::alloc_zeroed_uc(1);
    if desc_pa_raw as u64 >= (1u64 << 32) || data_pa_raw as u64 >= (1u64 << 32) {
        return Err("DMA above 4 GiB");
    }
    let e = Ehci {
        base,
        op,
        nports,
        desc_va: desc_v.as_ptr() as usize,
        desc_pa: desc_pa_raw as u32,
        data_va: data_v.as_ptr() as usize,
        data_pa: data_pa_raw as u32,
        dev_addr: 0,
        ep_in: 0,
        ep_out: 0,
        mps_in: 0,
        mps_out: 0,
        vid: 0,
        pid: 0,
        tag: 0,
        sector_size: 512,
        sectors: 0,
        port: 0,
        sync_cache: false,
    };

    // Controller reset.
    e.cw(OP_USBCMD, CMD_HCRESET);
    if !wait_ns(250_000_000, || e.cr(OP_USBCMD) & CMD_HCRESET == 0) {
        return Err("controller reset timeout");
    }
    e.cw(OP_USBINTR, 0);
    e.cw(OP_CTRLDSSEG, 0);
    e.setup_head_qh();
    e.setup_ep_qh(QH_EP0, 0, 0, 64, true, QH_OUT);
    e.setup_ep_qh(QH_OUT, 0, 0, 64, false, QH_IN);
    e.setup_ep_qh(QH_IN, 0, 0, 64, false, QH_HEAD);
    e.cw(OP_ASYNC, e.desc_pa + QH_HEAD as u32);
    // Route all root ports to this controller before starting the schedule.
    e.cw(OP_CONFIGFLAG, 1);
    e.cw(OP_USBCMD, CMD_RS | CMD_ASYNCEN | (1 << 16));
    if !wait_ns(100_000_000, || e.cr(OP_USBSTS) & STS_HCHALTED == 0) {
        return Err("controller did not start");
    }
    if ppc {
        for port in 1..=nports {
            let sc = e.port_read(port);
            if sc & PORT_PP == 0 {
                e.port_write(port, sc | PORT_PP);
            }
        }
    }
    Ok(e)
}

fn open_controller(d: &pci::PciDevice) -> Result<Ehci, &'static str> {
    let mut e = init_controller(d)?;
    // Allow QEMU/devices to settle after power/reset.
    tsc::spin_us(100_000);
    let mut chosen = None;
    for port in 1..=e.nports {
        let sc = e.port_read(port);
        if sc & PORT_CCS == 0 {
            continue;
        }
        // Clear stale change bits, then reset the port: assert PR, hold
        // 50 ms and release it (the controller completes the reset on the
        // 1 -> 0 transition, it does not self-clear PR).
        e.port_write(port, sc | PORT_CHANGE);
        tsc::spin_us(20_000);
        let sc = e.port_read(port);
        if sc & PORT_CCS == 0 {
            continue;
        }
        e.port_write(port, (sc & !PORT_PE) | PORT_CHANGE | PORT_PR);
        tsc::spin_us(60_000);
        let sc = e.port_read(port);
        e.port_write(port, (sc & !PORT_PR) | PORT_CHANGE);
        tsc::spin_us(5_000);
        let sc = e.port_read(port);
        e.port_write(port, sc | PORT_CHANGE);
        let sc = e.port_read(port);
        if sc & PORT_CCS != 0 && sc & PORT_PE != 0 {
            // Try to enumerate this port. If the device fails (wrong class,
            // bad descriptor, no mass storage bulk endpoints), skip it and
            // keep looking on the other root ports of the same controller.
            match e.enumerate(port) {
                Ok(()) => {
                    chosen = Some(port);
                    break;
                }
                Err(err) => {
                    println!("usb: EHCI puerto {} omitido ({err})", port);
                    continue;
                }
            }
        }
    }
    let Some(port) = chosen else {
        return Err("no high-speed port");
    };
    // BOT inquiry, test unit ready, read capacity.
    let mut cdb = [0u8; 10];
    cdb[0] = 0x12; // INQUIRY
    cdb[4] = 36;
    e.scsi(&cdb, true, DATA_SEC, 36)?;
    let cdb = [0u8; 10]; // TEST UNIT READY
    e.scsi(&cdb, true, 0, 0)?;
    let mut cdb = [0u8; 10];
    cdb[0] = 0x25; // READ CAPACITY(10)
    e.scsi(&cdb, true, DATA_SEC, 8)?;
    let last_lba = u32::from_be_bytes([
        e.db(DATA_SEC),
        e.db(DATA_SEC + 1),
        e.db(DATA_SEC + 2),
        e.db(DATA_SEC + 3),
    ]);
    let block = u32::from_be_bytes([
        e.db(DATA_SEC + 4),
        e.db(DATA_SEC + 5),
        e.db(DATA_SEC + 6),
        e.db(DATA_SEC + 7),
    ]);
    if block != 512 {
        return Err("unsupported block size");
    }
    e.sector_size = block;
    e.sectors = last_lba as u64 + 1;
    // SYNCHRONIZE CACHE is optional. A refusing device gets REQUEST SENSE
    // to clear the sense state and flush becomes a no-op, as in xHCI.
    match e.scsi_sync() {
        Ok(()) => e.sync_cache = true,
        Err("csw status") => {
            e.clear_sense()?;
            e.sync_cache = false;
        }
        Err(err) => return Err(err),
    }
    Ok(e)
}

fn print_controller(d: &pci::PciDevice, e: &Ehci) {
    println!(
        "LEGACY_EHCI_CONTROLLER {:02x}:{:02x}.{} {:04x}:{:04x}",
        d.bus, d.device, d.function, d.vendor_id, d.device_id
    );
    println!(
        "LEGACY_EHCI_PORT port={} ep_in={} ep_out={} mps_in={} mps_out={}",
        e.port, e.ep_in, e.ep_out, e.mps_in, e.mps_out
    );
    println!("LEGACY_EHCI_DEVICE vid={:04x} pid={:04x}", e.vid, e.pid);
    println!(
        "LEGACY_EHCI_DISK sectors={} block={}",
        e.sectors, e.sector_size
    );
}

/// Probe every EHCI controller and read the attached mass storage disk.
pub fn probe() -> bool {
    let devs: alloc::vec::Vec<pci::PciDevice> =
        pci::devices().iter().copied().filter(is_ehci).collect();
    if devs.is_empty() {
        println!("LEGACY_EHCI_FAIL no controller");
        return false;
    }
    for d in &devs {
        match open_controller(d) {
            Ok(mut e) => {
                print_controller(d, &e);
                let mut sec = [0u8; 512];
                let mut data = [0u8; 512];
                let ok = e.scsi_read(1, &mut sec).is_ok()
                    && &sec[0..8] == b"EFI PART"
                    && e.scsi_read(2, &mut data).is_ok()
                    && &data[0..14] == b"SOSO-EHCI-DATA";
                if !ok {
                    println!("LEGACY_EHCI_TRY_FAIL {:02x}:{:02x}.{} marker mismatch", d.bus, d.device, d.function);
                    continue;
                }
                println!("LEGACY_EHCI_READ_OK");
                println!("LEGACY_EHCI_COMPLETE");
                return true;
            }
            Err(err) => {
                println!(
                    "LEGACY_EHCI_TRY_FAIL {:02x}:{:02x}.{} {err}",
                    d.bus, d.device, d.function
                );
            }
        }
    }
    println!("LEGACY_EHCI_FAIL");
    false
}

// ---------------------------------------------------------------------------
// Backend integration: one EHCI mass storage disk for usb_storage/live_disk.
// ---------------------------------------------------------------------------

static BACKEND: spin::Mutex<Option<Ehci>> = spin::Mutex::new(None);

/// Initialize the first EHCI controller that exposes a 512-byte mass storage
/// disk. Returns true when a disk is ready. Called by usb_storage as fallback
/// when no xHCI mass storage appears.
pub fn init() -> bool {
    if BACKEND.lock().is_some() {
        return true;
    }
    let devs: alloc::vec::Vec<pci::PciDevice> =
        pci::devices().iter().copied().filter(is_ehci).collect();
    if devs.is_empty() {
        println!("usb: sin controlador EHCI en PCI");
        return false;
    }
    for d in &devs {
        match open_controller(d) {
            Ok(e) => {
                println!(
                    "usb: EHCI {:02x}:{:02x}.{} {:04x}:{:04x} puerto={} — {} sectores ({} MiB) sync={}",
                    d.bus,
                    d.device,
                    d.function,
                    d.vendor_id,
                    d.device_id,
                    e.port,
                    e.sectors,
                    e.sectors * e.sector_size as u64 / (1024 * 1024),
                    e.sync_cache as u8,
                );
                *BACKEND.lock() = Some(e);
                return true;
            }
            Err(err) => {
                println!(
                    "usb: EHCI {:02x}:{:02x}.{} omitido ({err})",
                    d.bus, d.device, d.function
                );
            }
        }
    }
    println!("usb: sin mass storage EHCI");
    false
}

pub fn present() -> bool {
    BACKEND.lock().is_some()
}

pub fn sector_count() -> Option<u64> {
    BACKEND.lock().as_ref().map(|e| e.sectors)
}

pub fn supports_durable_flush() -> bool {
    BACKEND.lock().as_ref().is_some_and(|e| e.sync_cache)
}

pub fn read_sector(lba: u64, buf: &mut [u8; 512]) -> Result<(), &'static str> {
    let mut guard = BACKEND.lock();
    let e = guard.as_mut().ok_or("sin ehci")?;
    if lba > u32::MAX as u64 || lba >= e.sectors {
        return Err("lba");
    }
    e.scsi_read(lba as u32, buf)
}

pub fn write_sector(lba: u64, buf: &[u8; 512]) -> Result<(), &'static str> {
    let mut guard = BACKEND.lock();
    let e = guard.as_mut().ok_or("sin ehci")?;
    if lba > u32::MAX as u64 || lba >= e.sectors {
        return Err("lba");
    }
    e.scsi_write(lba as u32, buf)
}

pub fn flush() -> Result<(), &'static str> {
    let mut guard = BACKEND.lock();
    let e = guard.as_mut().ok_or("sin ehci")?;
    if !e.sync_cache {
        return Ok(());
    }
    e.scsi_sync()
}

/// Integrated probe through `usb_storage` (feature `legacy-ehci-storage-probe`).
/// Reads GPT and marker, writes and reads back one sector, then flushes.
#[cfg(feature = "legacy-ehci-storage-probe")]
pub fn storage_probe() -> bool {
    use crate::drivers::usb_storage;
    let ok = (|| -> bool {
        if !usb_storage::active() || usb_storage::sector_count() != Some(32768) {
            println!("LEGACY_EHCI_STORAGE_FAIL sin disco EHCI");
            return false;
        }
        let mut hdr = [0u8; 512];
        if usb_storage::read_sector(1, &mut hdr).is_err() || &hdr[0..8] != b"EFI PART" {
            println!("LEGACY_EHCI_STORAGE_FAIL LBA 1");
            return false;
        }
        let mut pair = [0u8; 1024];
        if usb_storage::read_sectors(2, &mut pair).is_err() || &pair[0..14] != b"SOSO-EHCI-DATA" {
            println!("LEGACY_EHCI_STORAGE_FAIL LBA 2");
            return false;
        }
        println!("LEGACY_EHCI_STORAGE_READ_OK");
        let mut pattern = [0u8; 512];
        pattern[0..16].copy_from_slice(b"SOSO-EHCI-WRITE!");
        for (i, b) in pattern[16..].iter_mut().enumerate() {
            *b = (i as u8) ^ 0xa5;
        }
        if usb_storage::write_sector(3, &pattern).is_err() {
            println!("LEGACY_EHCI_STORAGE_FAIL write");
            return false;
        }
        let mut back = [0u8; 512];
        if usb_storage::read_sector(3, &mut back).is_err() || back != pattern {
            println!("LEGACY_EHCI_STORAGE_FAIL readback");
            return false;
        }
        if usb_storage::write_sectors(3, &pair).is_err() || usb_storage::flush().is_err() {
            println!("LEGACY_EHCI_STORAGE_FAIL flush");
            return false;
        }
        let mut back2 = [0u8; 512];
        if usb_storage::read_sector(3, &mut back2).is_err() || back2 != pair[..512] {
            println!("LEGACY_EHCI_STORAGE_FAIL readback2");
            return false;
        }
        println!("LEGACY_EHCI_STORAGE_WRITE_OK");
        true
    })();
    if ok {
        println!("LEGACY_EHCI_STORAGE_COMPLETE");
    }
    ok
}
