//! Driver NVMe mínimo: admin queue + 1 I/O queue, MSI-X, Identify, R/W síncrono.
//!
//! Disco de modelos (sosomfs). Namespace 1; LBA 512 o 4096.
//!
//! API completa aunque el arranque actual no la use (VFIO/live la necesitan).
#![allow(dead_code)]

use crate::arch::irq;
use crate::drivers::{dma, pci};
use crate::mm;
use crate::klogln;
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use spin::{Mutex, Once};

const NVME_CLASS: u8 = 0x01;
const NVME_SUBCLASS: u8 = 0x08;

const REG_CAP: u64 = 0x00;
const REG_CC: u64 = 0x14;
const REG_CSTS: u64 = 0x1c;
const REG_AQA: u64 = 0x24;
const REG_ASQ: u64 = 0x28;
const REG_ACQ: u64 = 0x30;

const CC_EN: u32 = 1;
const CSTS_RDY: u32 = 1;

const QUEUE_ENTRIES: u16 = 16;
const SQE_SIZE: usize = 64;
const CQE_SIZE: usize = 16;

const OPC_DELETE_SQ: u8 = 0x00;
const OPC_CREATE_SQ: u8 = 0x01;
const OPC_CREATE_CQ: u8 = 0x05;
const OPC_IDENTIFY: u8 = 0x06;
const OPC_IO_WRITE: u8 = 0x01;
const OPC_IO_READ: u8 = 0x02;
const OPC_IO_FLUSH: u8 = 0x00;

struct Queue {
    sq_phys: dma::PhysAddr,
    cq_phys: dma::PhysAddr,
    /// VA uncached (no usar phys_to_virt WB).
    sq_virt: *mut u8,
    cq_virt: *mut u8,
    sq_tail: u16,
    cq_head: u16,
    phase: bool,
    qid: u16,
}

// SAFETY: acceso solo bajo Mutex del controlador.
unsafe impl Send for Queue {}

struct NvmeCtrl {
    regs: u64,
    dstrd: u32,
    admin: Queue,
    io: Queue,
    nsid: u32,
    lba_shift: u8,
    n_lba: u64,
    #[cfg(feature = "storage-pool-nvme-test")]
    pool_fixture: bool,
    #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
    pool_exclusive: bool,
    #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
    pool_evidence: Option<soso_update_core::txn::nvme_atomic::AtomicEvidence>,
    #[cfg(feature = "storage-pool-nvme-offline")]
    pool_identity: Option<[u8;32]>,
    #[cfg(feature = "v12-ota")]
    ota_atomic: Option<soso_update_core::txn::nvme_atomic::AtomicEvidence>,
    #[cfg(feature = "v12-ota")]
    ota_exclusive: bool,
    #[cfg(feature = "v12-ota")]
    ota_uncertain: bool,
    #[cfg(feature = "v12-test-ota-guest-write")]
    ota_guest_fixture: bool,
    #[cfg(feature = "v12-ota")]
    ota_root_pages: Option<(u64,u64)>,
    next_cid: AtomicU16,
    /// Una orden venció sin respuesta, o llegó una respuesta ajena. La orden
    /// puede completarse aún y escribir por DMA en el rebote compartido, así
    /// que ya no se puede creer ninguna lectura posterior: todo falla hasta
    /// reiniciar.
    averiado: bool,
    /// Bytes por comando. Sale de MDTS del Identify Controller, acotado a
    /// `REBOTE_PAGINAS`. Antes era **4 KiB fijo** «para simplicidad»: leer
    /// 128 MiB costaba 32 768 comandos, y cada uno reservaba, mapeaba sin
    /// caché y liberaba su propia página de rebote.
    max_req_bytes: usize,
    /// Rebote DMA persistente, contiguo, mapeado write-back. Se reserva una
    /// vez por controlador y no se libera: la versión anterior lo hacía por
    /// comando, y `map_dma_uc` **nunca desmapea**, así que cada 4 KiB de E/S
    /// fugaba direcciones virtuales y tablas de páginas.
    rebote_phys: dma::PhysAddr,
    rebote_virt: *mut u8,
    /// Página de lista PRP (direcciones de la 2.ª en adelante del rebote).
    prp_list_phys: dma::PhysAddr,
    prp_list_virt: *mut u8,
}

// SAFETY: los punteros crudos sólo se tocan con el Mutex del controlador
// tomado, igual que los de `Queue`.
unsafe impl Send for NvmeCtrl {}

/// Páginas del rebote DMA por controlador: 32 × 4 KiB = 128 KiB, el mismo tope
/// que usa sosomfs por petición.
const REBOTE_PAGINAS: usize = sosomfs::MAX_REQ_BLOCKS;

static CTRL: Once<Mutex<NvmeCtrl>> = Once::new();
static CTRL1: Once<Mutex<NvmeCtrl>> = Once::new();
static PRESENT: AtomicBool = AtomicBool::new(false);
static PRESENT1: AtomicBool = AtomicBool::new(false);
static IRQ_FIRED: AtomicBool = AtomicBool::new(false);

const MAX_SLOTS: usize = 2;

fn slot_ctrl(slot: usize) -> Option<&'static Mutex<NvmeCtrl>> {
    match slot {
        0 => CTRL.get(),
        1 => CTRL1.get(),
        _ => None,
    }
}

fn slot_present(slot: usize) -> bool {
    match slot {
        0 => PRESENT.load(Ordering::Acquire),
        1 => PRESENT1.load(Ordering::Acquire),
        _ => false,
    }
}

fn set_slot_present(slot: usize) {
    match slot {
        0 => PRESENT.store(true, Ordering::Release),
        1 => PRESENT1.store(true, Ordering::Release),
        _ => {}
    }
}

fn reg_read32(base: u64, off: u64) -> u32 {
    unsafe { core::ptr::read_volatile(mm::phys_to_virt(base + off).as_ptr()) }
}

fn reg_write32(base: u64, off: u64, v: u32) {
    unsafe {
        core::ptr::write_volatile(mm::phys_to_virt(base + off).as_mut_ptr(), v);
    }
}

fn reg_read64(base: u64, off: u64) -> u64 {
    unsafe { core::ptr::read_volatile(mm::phys_to_virt(base + off).as_ptr()) }
}

fn reg_write64(base: u64, off: u64, v: u64) {
    unsafe {
        core::ptr::write_volatile(mm::phys_to_virt(base + off).as_mut_ptr(), v);
    }
}

fn doorbell_sq(ctrl: &NvmeCtrl, qid: u16, tail: u16) {
    let off = 0x1000 + (2 * qid as u64) * (4 << ctrl.dstrd);
    reg_write32(ctrl.regs, off, tail as u32);
}

fn doorbell_cq(ctrl: &NvmeCtrl, qid: u16, head: u16) {
    let off = 0x1000 + (2 * qid as u64 + 1) * (4 << ctrl.dstrd);
    reg_write32(ctrl.regs, off, head as u32);
}

fn nvme_irq() {
    IRQ_FIRED.store(true, Ordering::Release);
}

pub fn present() -> bool {
    present_slot(0) || present_slot(1)
}

pub fn present_slot(slot: usize) -> bool {
    slot_present(slot)
}

pub fn init() {
    let devs: alloc::vec::Vec<_> = pci::devices()
        .iter()
        .copied()
        .filter(|d| d.class == NVME_CLASS && d.subclass == NVME_SUBCLASS)
        .collect();
    for (slot, dev) in devs.into_iter().take(MAX_SLOTS).enumerate() {
        if init_controller(&dev, slot).is_ok() {
            set_slot_present(slot);
        }
    }
}

fn init_controller(dev: &pci::PciDevice, slot: usize) -> Result<(), ()> {
    klogln!(
        "nvme[{slot}]: {:04x}:{:04x} en {:02x}:{:02x}.{}",
        dev.vendor_id, dev.device_id, dev.bus, dev.device, dev.function
    );

    // Bus master + memory space.
    let mut cmd = pci::read16(dev.bus, dev.device, dev.function, 0x04);
    cmd |= 0x6; // mem + bus master
    pci::write16(dev.bus, dev.device, dev.function, 0x04, cmd);

    let (bar, bar_size) = if dev.bar0 != 0 && dev.bar0_size != 0 {
        (dev.bar0, dev.bar0_size)
    } else {
        klogln!("nvme[{slot}]: sin BAR0");
        return Err(());
    };
    mm::ensure_mmio_mapped(bar, bar_size.max(0x2000));

    let cap = reg_read64(bar, REG_CAP);
    let dstrd = ((cap >> 32) & 0xf) as u32;
    let mps_min = ((cap >> 48) & 0xf) as u32;
    if mps_min > 0 {
        klogln!("nvme[{slot}]: MPSMIN={mps_min} (solo 4KiB soportado)");
        return Err(());
    }

    // Deshabilitar controlador si estaba activo.
    let cc = reg_read32(bar, REG_CC);
    if cc & CC_EN != 0 {
        reg_write32(bar, REG_CC, 0);
        wait_csts(bar, false);
    }

    let (asq_phys, asq_v) = dma::alloc_zeroed_uc(pages_for(QUEUE_ENTRIES as usize * SQE_SIZE));
    let (acq_phys, acq_v) = dma::alloc_zeroed_uc(pages_for(QUEUE_ENTRIES as usize * CQE_SIZE));

    // AQA: CQ size | SQ size (entries - 1 en cada campo de 16 bits)
    let aqa = ((QUEUE_ENTRIES as u32 - 1) << 16) | (QUEUE_ENTRIES as u32 - 1);
    reg_write32(bar, REG_AQA, aqa);
    reg_write64(bar, REG_ASQ, asq_phys as u64);
    reg_write64(bar, REG_ACQ, acq_phys as u64);

    // CC: EN=1, IOSQES=6 (64B), IOCQES=4 (16B), MPS=0 (4KiB)
    let cc = CC_EN | (6 << 16) | (4 << 20);
    reg_write32(bar, REG_CC, cc);
    if !wait_csts(bar, true) {
        klogln!("nvme[{slot}]: timeout esperando CSTS.RDY");
        return Err(());
    }

    let mut ctrl = NvmeCtrl {
        regs: bar,
        dstrd,
        admin: Queue {
            sq_phys: asq_phys,
            cq_phys: acq_phys,
            sq_virt: asq_v.as_ptr(),
            cq_virt: acq_v.as_ptr(),
            sq_tail: 0,
            cq_head: 0,
            phase: true,
            qid: 0,
        },
        io: Queue {
            sq_phys: 0,
            cq_phys: 0,
            sq_virt: core::ptr::null_mut(),
            cq_virt: core::ptr::null_mut(),
            sq_tail: 0,
            cq_head: 0,
            phase: true,
            qid: 1,
        },
        nsid: 1,
        lba_shift: 9,
        n_lba: 0,
        #[cfg(feature = "storage-pool-nvme-test")]
        pool_fixture: false,
        #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
        pool_exclusive: false,
        #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
        pool_evidence: None,
        #[cfg(feature = "storage-pool-nvme-offline")]
        pool_identity: None,
        #[cfg(feature = "v12-ota")]
        ota_atomic: None,
        #[cfg(feature = "v12-ota")]
        ota_exclusive: false,
        #[cfg(feature = "v12-ota")]
        ota_uncertain: false,
        #[cfg(feature = "v12-test-ota-guest-write")]
        ota_guest_fixture: false,
        #[cfg(feature = "v12-ota")]
        ota_root_pages: None,
        next_cid: AtomicU16::new(1),
        averiado: false,
        max_req_bytes: 4096,
        rebote_phys: 0,
        rebote_virt: core::ptr::null_mut(),
        prp_list_phys: 0,
        prp_list_virt: core::ptr::null_mut(),
    };

    // Identify Controller (valida admin queue).
    let (idc_phys, idc_v) = dma::alloc_zeroed_uc(1);
    if let Err(e) = admin_identify_ctrl(&mut ctrl, idc_phys) {
        klogln!("nvme[{slot}]: identify ctrl: {e}");
        dump_admin_cq(&ctrl);
        dma::free_pages(idc_phys, 1);
        return Err(());
    }
    // MDTS (byte 77): tamaño máximo de transferencia en unidades de MPSMIN,
    // que aquí es 4 KiB porque arriba se rechaza cualquier otro. 0 = sin
    // límite. Se leía el Identify entero y se tiraba sin mirar este byte, y por
    // eso el driver se creía limitado a una página.
    let mdts = unsafe { idc_v.as_ptr().add(77).read_volatile() };
    let tope_ctrl = if mdts == 0 || mdts >= 32 {
        usize::MAX
    } else {
        4096usize.saturating_mul(1 << mdts)
    };
    ctrl.max_req_bytes = tope_ctrl.min(REBOTE_PAGINAS * dma::PAGE_SIZE);
    #[cfg(any(feature = "v12-ota", feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
    let identify_controller = unsafe {
        // DMA completed synchronously; copy while the allocation is live.
        core::ptr::read(idc_v.as_ptr() as *const [u8;4096])
    };
    #[cfg(feature = "v12-test-ota-guest-write")]
    {
        // Test harness chooses a unique serial. Both PCI and Identify
        // must agree with the emulated controller; never infer QEMU
        // merely from a hypervisor bit or an installed root.
        ctrl.ota_guest_fixture = soso_update_core::txn::native_publish::guest_fixture::controller_matches(
            dev.vendor_id,dev.device_id,&identify_controller);
    }
    #[cfg(feature = "storage-pool-nvme-test")]
    {
        let serial = &identify_controller[4..24];
        let tag = b"soso-pool-test-only";
        ctrl.pool_fixture = dev.vendor_id == 0x1b36 && dev.device_id == 0x0010
            && serial.starts_with(tag)
            && serial[tag.len()..].iter().all(|&b| b == 0 || b == b' ');
    }
    dma::free_pages(idc_phys, 1);
    klogln!(
        "nvme[{slot}]: identify ctrl OK (dstrd={dstrd}, MDTS={mdts} → {} KiB/comando)",
        ctrl.max_req_bytes / 1024
    );

    // Rebote de datos: contiguo y write-back (el DMA es coherente en x86; sólo
    // las colas necesitan UC). La lista PRP sí va UC: la lee el dispositivo.
    let (reb_phys, reb_v) = dma::alloc_zeroed(REBOTE_PAGINAS);
    ctrl.rebote_phys = reb_phys;
    ctrl.rebote_virt = reb_v.as_ptr();
    let (prp_phys, prp_v) = dma::alloc_zeroed_uc(1);
    ctrl.prp_list_phys = prp_phys;
    ctrl.prp_list_virt = prp_v.as_ptr();

    // Create I/O CQ then SQ (antes de MSI-X: el admin queue se polea).
    let (io_cq_phys, io_cq_v) = dma::alloc_zeroed_uc(pages_for(QUEUE_ENTRIES as usize * CQE_SIZE));
    let (io_sq_phys, io_sq_v) = dma::alloc_zeroed_uc(pages_for(QUEUE_ENTRIES as usize * SQE_SIZE));
    ctrl.io.cq_phys = io_cq_phys;
    ctrl.io.sq_phys = io_sq_phys;
    ctrl.io.cq_virt = io_cq_v.as_ptr();
    ctrl.io.sq_virt = io_sq_v.as_ptr();

    if let Err(e) = admin_create_cq(&mut ctrl) {
        klogln!("nvme[{slot}]: create CQ: {e}");
        dump_admin_cq(&ctrl);
        return Err(());
    }
    klogln!("nvme[{slot}]: I/O CQ creada");
    if let Err(e) = admin_create_sq(&mut ctrl) {
        klogln!("nvme[{slot}]: create SQ: {e}");
        dump_admin_cq(&ctrl);
        return Err(());
    }
    klogln!("nvme[{slot}]: I/O SQ creada");

    // MSI-X tras las colas (solo wake; el I/O sigue siendo síncrono por phase bit).
    if let Some(msix) = pci::find_msix(dev.bus, dev.device, dev.function) {
        if let Some(vec) = irq::allocate(nvme_irq) {
            if pci::msix_setup(&msix, 0, vec, pci::msix_default_dest()).is_ok() {
                klogln!("nvme[{slot}]: MSI-X vector={vec:#x}");
            }
        }
    }

    // Identify namespace 1.
    let (id_phys, id_ptr) = dma::alloc_zeroed_uc(1);
    if let Err(e) = admin_identify_ns(&mut ctrl, id_phys) {
        klogln!("nvme[{slot}]: identify: {e}");
        dma::free_pages(id_phys, 1);
        return Err(());
    }
    unsafe {
        let p = id_ptr.as_ptr();
        // NSZE at offset 0 (u64), FLBAS at 26
        let nsze = core::ptr::read_unaligned(p as *const u64);
        let flbas = *p.add(26);
        let lba_fmt = (flbas & 0xf) as usize;
        // LBAF starts at offset 128; each 4 bytes: MS(16) | LBADS(8) | RP(8)
        let lbads = *p.add(128 + lba_fmt * 4 + 2);
        ctrl.n_lba = nsze;
        ctrl.lba_shift = lbads;
    }
    #[cfg(feature = "v12-ota")]
    {
        let identify_namespace = unsafe { core::ptr::read(id_ptr.as_ptr() as *const [u8;4096]) };
        ctrl.ota_atomic = soso_update_core::txn::nvme_atomic::AtomicEvidence::from_identify(
            &identify_controller, &identify_namespace);
        klogln!("nvme[{slot}]: OTA atomic evidence {:?}", ctrl.ota_atomic);
    }
    #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
    {
        let ns = unsafe { core::ptr::read(id_ptr.as_ptr() as *const [u8;4096]) };
        ctrl.pool_evidence = soso_update_core::txn::nvme_atomic::AtomicEvidence::from_identify(
            &identify_controller, &ns);
        #[cfg(feature = "storage-pool-nvme-offline")]
        {
            ctrl.pool_identity=soso_update_core::txn::nvme_atomic::namespace_fingerprint(
                &identify_controller,&ns,ctrl.nsid);
        }
    }
    dma::free_pages(id_phys, 1);

    let block_bytes = 1u64 << ctrl.lba_shift;
    let size_mib = ctrl.n_lba * block_bytes / (1024 * 1024);
    klogln!(
        "nvme[{slot}]: ns1 {} LBA × {} B ({} MiB)",
        ctrl.n_lba, block_bytes, size_mib
    );

    match slot {
        0 => {
            CTRL.call_once(|| Mutex::new(ctrl));
        }
        1 => {
            CTRL1.call_once(|| Mutex::new(ctrl));
        }
        _ => return Err(()),
    }
    Ok(())
}

fn pages_for(bytes: usize) -> usize {
    bytes.div_ceil(dma::PAGE_SIZE).max(1)
}

fn wait_csts(bar: u64, want_rdy: bool) -> bool {
    for _ in 0..1_000_000 {
        let rdy = reg_read32(bar, REG_CSTS) & CSTS_RDY != 0;
        if rdy == want_rdy {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Plazo de una orden, el mismo que usa Linux por defecto. Va por reloj: antes
/// eran 50 M de vueltas, que con KVM vencían en menos de 1 s, y un parón del
/// disco del host bastaba para rechazar un respaldo sano.
const PLAZO_ORDEN_MS: u64 = 30_000;
/// A partir de aquí una orden que sí responde deja constancia en el log.
const ORDEN_LENTA_MS: u64 = 1_000;

fn submit_sync(ctrl: &mut NvmeCtrl, admin: bool, sqe: &mut [u8; SQE_SIZE]) -> Result<u16, &'static str> {
    if ctrl.averiado {
        return Err("nvme averiado");
    }
    let opc = sqe[0];
    let q = if admin { &mut ctrl.admin } else { &mut ctrl.io };
    let cid = ctrl.next_cid.fetch_add(1, Ordering::Relaxed);
    sqe[2] = (cid & 0xff) as u8;
    sqe[3] = (cid >> 8) as u8;

    let idx = q.sq_tail as usize;
    let sq_ptr = q.sq_virt;
    unsafe {
        core::ptr::copy_nonoverlapping(sqe.as_ptr(), sq_ptr.add(idx * SQE_SIZE), SQE_SIZE);
    }
    q.sq_tail = (q.sq_tail + 1) % QUEUE_ENTRIES;
    let tail = q.sq_tail;
    let qid = q.qid;
    doorbell_sq(ctrl, qid, tail);

    // Esperar CQE (VA uncached; TCG puede ser lento).
    let inicio = crate::arch::tsc::now_ns();
    loop {
        let q = if admin { &ctrl.admin } else { &ctrl.io };
        let cq_ptr = q.cq_virt;
        let entry = unsafe { cq_ptr.add(q.cq_head as usize * CQE_SIZE) };
        // DW3: command_id [15:0], status [31:16] (phase = status bit 0).
        let dw3 = unsafe { core::ptr::read_volatile(entry.add(12) as *const u32) };
        let status = (dw3 >> 16) as u16;
        let phase = (status & 1) != 0;
        if phase == q.phase {
            let sc = (status >> 1) & 0xff;
            let q = if admin {
                &mut ctrl.admin
            } else {
                &mut ctrl.io
            };
            q.cq_head = (q.cq_head + 1) % QUEUE_ENTRIES;
            if q.cq_head == 0 {
                q.phase = !q.phase;
            }
            let head = q.cq_head;
            let qid = q.qid;
            doorbell_cq(ctrl, qid, head);
            // Sólo hay una orden en vuelo: otro CID es una respuesta que no
            // corresponde a los datos del rebote.
            if dw3 as u16 != cid {
                ctrl.averiado = true;
                klogln!("nvme: respuesta ajena cid={:#x}, esperaba {cid:#x}; controlador bloqueado", dw3 as u16);
                return Err("nvme cid inesperado");
            }
            let ms = crate::arch::tsc::now_ns().saturating_sub(inicio) / 1_000_000;
            if ms >= ORDEN_LENTA_MS {
                klogln!("nvme: orden {opc:#x} lenta: {ms} ms (cola {qid})");
            }
            if sc != 0 {
                klogln!("nvme: cmd status SC={sc:#x} raw={dw3:#x}");
                return Err("nvme status != 0");
            }
            return Ok(cid);
        }
        if crate::arch::tsc::now_ns().saturating_sub(inicio) >= PLAZO_ORDEN_MS * 1_000_000 {
            ctrl.averiado = true;
            klogln!("nvme: timeout de {PLAZO_ORDEN_MS} ms en la orden {opc:#x} (cola {qid}); controlador bloqueado");
            return Err("nvme timeout");
        }
        core::hint::spin_loop();
        let _ = IRQ_FIRED.swap(false, Ordering::AcqRel);
    }
}

fn admin_create_cq(ctrl: &mut NvmeCtrl) -> Result<(), &'static str> {
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = OPC_CREATE_CQ;
    // PRP1
    let prp = ctrl.io.cq_phys as u64;
    sqe[24..32].copy_from_slice(&prp.to_le_bytes());
    // CDW10: QSIZE | QID
    let cdw10 = ((QUEUE_ENTRIES as u32 - 1) << 16) | 1;
    sqe[40..44].copy_from_slice(&cdw10.to_le_bytes());
    // CDW11: PC=1, IEN=0 (polled; MSI-X opcional más adelante)
    let cdw11 = 0b1u32;
    sqe[44..48].copy_from_slice(&cdw11.to_le_bytes());
    submit_sync(ctrl, true, &mut sqe).map(|_| ())
}

fn admin_create_sq(ctrl: &mut NvmeCtrl) -> Result<(), &'static str> {
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = OPC_CREATE_SQ;
    let prp = ctrl.io.sq_phys as u64;
    sqe[24..32].copy_from_slice(&prp.to_le_bytes());
    let cdw10 = ((QUEUE_ENTRIES as u32 - 1) << 16) | 1;
    sqe[40..44].copy_from_slice(&cdw10.to_le_bytes());
    // CDW11: PC=1, QPRIO=0, CQID=1
    let cdw11 = (1u32 << 16) | 1;
    sqe[44..48].copy_from_slice(&cdw11.to_le_bytes());
    submit_sync(ctrl, true, &mut sqe).map(|_| ())
}

fn dump_admin_cq(ctrl: &NvmeCtrl) {
    let cq = ctrl.admin.cq_virt;
    klogln!(
        "nvme: dump head={} phase={} sq_tail={}",
        ctrl.admin.cq_head, ctrl.admin.phase as u8, ctrl.admin.sq_tail
    );
    for i in 0..4usize {
        unsafe {
            let e = cq.add(i * CQE_SIZE);
            let d0 = core::ptr::read_volatile(e as *const u32);
            let d1 = core::ptr::read_volatile(e.add(4) as *const u32);
            let d2 = core::ptr::read_volatile(e.add(8) as *const u32);
            let d3 = core::ptr::read_volatile(e.add(12) as *const u32);
            klogln!("nvme: CQ[{i}] {d0:#x} {d1:#x} {d2:#x} {d3:#x}");
        }
    }
}

fn admin_identify_ctrl(ctrl: &mut NvmeCtrl, buf_phys: dma::PhysAddr) -> Result<(), &'static str> {
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = OPC_IDENTIFY;
    // NSID = 0
    let prp = buf_phys as u64;
    sqe[24..32].copy_from_slice(&prp.to_le_bytes());
    // CDW10 CNS = 1 (controller)
    sqe[40] = 1;
    submit_sync(ctrl, true, &mut sqe).map(|_| ())
}

fn admin_identify_ns(ctrl: &mut NvmeCtrl, buf_phys: dma::PhysAddr) -> Result<(), &'static str> {
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = OPC_IDENTIFY;
    // NSID = 1
    sqe[4..8].copy_from_slice(&1u32.to_le_bytes());
    let prp = buf_phys as u64;
    sqe[24..32].copy_from_slice(&prp.to_le_bytes());
    // CDW10 CNS = 0 (namespace)
    sqe[40] = 0;
    submit_sync(ctrl, true, &mut sqe).map(|_| ())
}

/// Capacidad en sectores lógicos del dispositivo (slot 0, compat).
pub fn capacity_lba() -> Option<u64> {
    capacity_lba_slot(0)
}

pub fn capacity_lba_slot(slot: usize) -> Option<u64> {
    slot_ctrl(slot).map(|c| c.lock().n_lba)
}

pub fn lba_size() -> Option<usize> {
    lba_size_slot(0)
}

pub fn lba_size_slot(slot: usize) -> Option<usize> {
    slot_ctrl(slot).map(|c| 1usize << c.lock().lba_shift)
}

/// Lee `buf.len()` bytes desde LBA `lba` (debe ser múltiplo de LBA size).
pub fn read_lba(lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
    read_lba_slot(0, lba, buf)
}

pub fn read_lba_slot(slot: usize, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
    let ctrl_m = slot_ctrl(slot).ok_or("nvme no init")?;
    let mut ctrl = ctrl_m.lock();
    #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
    if ctrl.pool_exclusive {return Err("NVMe pool read fence");}
    read_lba_locked(&mut ctrl,lba,buf)
}
fn read_lba_locked(ctrl:&mut NvmeCtrl,lba:u64,buf:&mut [u8])->Result<(),&'static str>{
    let lba_size = 1usize << ctrl.lba_shift;
    if buf.len() % lba_size != 0 {
        return Err("len no alineado a LBA");
    }
    if lba.checked_add((buf.len()/lba_size) as u64).is_none_or(|end|end>ctrl.n_lba){
        return Err("NVMe LBA outside namespace");
    }
    if buf.is_empty() {
        return Ok(());
    }
    if ctrl.rebote_virt.is_null() {
        return Err("nvme sin rebote DMA");
    }
    let max = ctrl.max_req_bytes;
    let mut done = 0usize;
    while done < buf.len() {
        let chunk = (buf.len() - done).min(max);
        let chunk_nlb = (chunk / lba_size) as u32;
        let mut sqe = [0u8; SQE_SIZE];
        sqe[0] = OPC_IO_READ;
        sqe[4..8].copy_from_slice(&ctrl.nsid.to_le_bytes());
        let (prp1, prp2) = prp_para(ctrl, chunk);
        sqe[24..32].copy_from_slice(&prp1.to_le_bytes());
        sqe[32..40].copy_from_slice(&prp2.to_le_bytes());
        let slba = lba + (done / lba_size) as u64;
        sqe[40..48].copy_from_slice(&slba.to_le_bytes());
        // CDW12: NLB (0-based)
        let cdw12 = chunk_nlb - 1;
        sqe[48..52].copy_from_slice(&cdw12.to_le_bytes());
        let rebote = ctrl.rebote_virt;
        submit_sync(ctrl, false, &mut sqe)?;
        unsafe {
            core::ptr::copy_nonoverlapping(rebote, buf.as_mut_ptr().add(done), chunk);
        }
        done += chunk;
    }
    Ok(())
}

/// PRP1/PRP2 para `bytes` desde el rebote del controlador.
///
/// Una página → sólo PRP1. Dos → PRP2 es la segunda página. Más → PRP2 apunta
/// a la lista PRP, que se rellena aquí con las páginas 2..n. Con el tope de
/// 128 KiB caben 31 entradas en una página de 512: nunca hay que encadenar.
fn prp_para(ctrl: &NvmeCtrl, bytes: usize) -> (u64, u64) {
    let base = ctrl.rebote_phys as u64;
    let paginas = bytes.div_ceil(dma::PAGE_SIZE);
    if paginas <= 1 {
        return (base, 0);
    }
    if paginas == 2 {
        return (base, base + dma::PAGE_SIZE as u64);
    }
    for i in 1..paginas {
        let entrada = base + (i * dma::PAGE_SIZE) as u64;
        unsafe {
            ctrl.prp_list_virt
                .cast::<u64>()
                .add(i - 1)
                .write_volatile(entrada);
        }
    }
    (base, ctrl.prp_list_phys as u64)
}

/// Escribe `buf` en LBA `lba`.
pub fn write_lba(lba: u64, buf: &[u8]) -> Result<(), &'static str> {
    write_lba_slot(0, lba, buf)
}

pub fn write_lba_slot(slot: usize, lba: u64, buf: &[u8]) -> Result<(), &'static str> {
    let ctrl_m = slot_ctrl(slot).ok_or("nvme no init")?;
    let mut ctrl = ctrl_m.lock();
    #[cfg(feature = "v12-ota")]
    if ctrl.ota_exclusive || ctrl.ota_uncertain { return Err("NVMe OTA write fence"); }
    #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
    if ctrl.pool_exclusive {return Err("NVMe pool write fence");}
    write_lba_locked(&mut ctrl,lba,buf)
}
fn write_lba_locked(ctrl:&mut NvmeCtrl,lba:u64,buf:&[u8])->Result<(),&'static str>{
    let lba_size = 1usize << ctrl.lba_shift;
    if buf.len() % lba_size != 0 {
        return Err("len no alineado a LBA");
    }
    if lba.checked_add((buf.len()/lba_size) as u64).is_none_or(|end|end>ctrl.n_lba){
        return Err("NVMe LBA outside namespace");
    }
    if buf.is_empty() {
        return Ok(());
    }
    if ctrl.rebote_virt.is_null() {
        return Err("nvme sin rebote DMA");
    }
    let max = ctrl.max_req_bytes;
    let mut done = 0usize;
    while done < buf.len() {
        let chunk = (buf.len() - done).min(max);
        let chunk_nlb = (chunk / lba_size) as u32;
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr().add(done), ctrl.rebote_virt, chunk);
        }
        let mut sqe = [0u8; SQE_SIZE];
        sqe[0] = OPC_IO_WRITE;
        sqe[4..8].copy_from_slice(&ctrl.nsid.to_le_bytes());
        let (prp1, prp2) = prp_para(ctrl, chunk);
        sqe[24..32].copy_from_slice(&prp1.to_le_bytes());
        sqe[32..40].copy_from_slice(&prp2.to_le_bytes());
        let slba = lba + (done / lba_size) as u64;
        sqe[40..48].copy_from_slice(&slba.to_le_bytes());
        let cdw12 = chunk_nlb - 1;
        sqe[48..52].copy_from_slice(&cdw12.to_le_bytes());
        submit_sync(ctrl, false, &mut sqe)?;
        done += chunk;
    }
    Ok(())
}

/// Advertised properties only; not a certificate of real hardware behavior.
#[cfg(feature = "v12-ota")]
pub(super) fn ota_atomic_evidence(slot: usize) -> Option<soso_update_core::txn::nvme_atomic::AtomicEvidence> {
    let c = slot_ctrl(slot)?.lock();
    c.ota_atomic
}

/// This is only a disposable-test selector, not trusted hardware identity.
/// It judges the disk holding the selected root: other NVMe disks may be
/// present, and nothing in the OTA path ever addresses them.
#[cfg(feature = "v12-test-ota-guest-write")]
pub(crate) fn is_ota_guest_fixture() -> bool {
    super::live_disk::nvme_root_slot().and_then(slot_ctrl).is_some_and(|c| c.lock().ota_guest_fixture)
}

/// May this disk take update writes? The one holding the installed root, with
/// a block size whose single-block write is the commit point of every record.
/// Test builds only accept their emulated disk.
#[cfg(feature = "v12-ota")]
pub(crate) fn ota_writer_admitted() -> bool {
    if cfg!(feature="storage-pool-ota-offline"){return false;}
    #[cfg(feature = "v12-test-ota-guest-write")]
    { is_ota_guest_fixture() }
    #[cfg(not(feature = "v12-test-ota-guest-write"))]
    { super::live_disk::nvme_root_slot().and_then(lba_size_slot).is_some_and(|n|matches!(n,512|4096)) }
}

/// The same controller mutex serializes lease acquisition and every
/// ordinary write. No mutex is held across certificate reads. The lease
/// fences the entire namespace, not just the decision allocation.
#[cfg(feature = "v12-ota")]
pub(super) struct OtaNamespaceLease { slot: usize }

#[cfg(feature = "v12-ota")]
pub(super) fn acquire_ota_namespace(slot: usize) -> Result<OtaNamespaceLease, &'static str> {
    if cfg!(feature="storage-pool-ota-offline"){return Err("conventional OTA unavailable on offline Primary maintenance image");}
    let mut ctrl = slot_ctrl(slot).ok_or("nvme no init")?.lock();
    if ctrl.ota_exclusive || ctrl.ota_uncertain { return Err("NVMe OTA lease unavailable"); }
    #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
    if ctrl.pool_exclusive {return Err("NVMe pool lease active");}
    ctrl.ota_exclusive = true;
    Ok(OtaNamespaceLease { slot })
}

#[cfg(feature = "v12-ota")]
impl Drop for OtaNamespaceLease {
    fn drop(&mut self) {
        if let Some(ctrl) = slot_ctrl(self.slot) {
            let mut c=ctrl.lock();
            #[cfg(feature = "v12-ota")]
            { c.ota_root_pages=None; }
            c.ota_exclusive=false;
        }
    }
}

#[cfg(feature = "v12-ota")]
impl OtaNamespaceLease {
    pub(super) fn poison(&self) {
        if let Some(ctrl) = slot_ctrl(self.slot) { ctrl.lock().ota_uncertain = true; }
    }

    pub(super) fn flush(&self) -> Result<(), &'static str> {
        let mut ctrl = slot_ctrl(self.slot).ok_or("nvme no init")?.lock();
        if !ctrl.ota_exclusive || ctrl.ota_uncertain { return Err("NVMe OTA lease invalid"); }
        #[cfg(feature = "v12-ota")]
        if ctrl.ota_root_pages.is_some() {return Err("EFI flush during root window");}
        let mut sqe = [0u8; SQE_SIZE];
        sqe[0] = OPC_IO_FLUSH;
        sqe[4..8].copy_from_slice(&ctrl.nsid.to_le_bytes());
        if let Err(e) = submit_sync(&mut ctrl, false, &mut sqe) {
            ctrl.ota_uncertain = true;
            return Err(e);
        }
        Ok(())
    }
}

/// Temporary root-only window nested inside the exclusive namespace
/// lease. Addresses are 4 KiB pages with an exclusive upper bound.
/// Only the pinned installed-root device calls the root transport.
#[cfg(feature = "v12-ota")]
pub(super) struct OtaRootWindow<'a> { lease: &'a OtaNamespaceLease }

#[cfg(feature = "v12-ota")]
impl OtaNamespaceLease {
    pub(super) fn root_window(&self,first:u64,end:u64)->Result<OtaRootWindow<'_>, &'static str> {
        if !ota_writer_admitted() {return Err("disk not admitted for updates");}
        let mut c=slot_ctrl(self.slot).ok_or("nvme no init")?.lock();
        let size=1u64.checked_shl(c.lba_shift as u32).ok_or("invalid LBA")?;
        if !c.ota_exclusive || c.ota_uncertain || c.ota_root_pages.is_some()
            || !matches!(size,512|4096) || first>=end
            || end.checked_mul(4096/size).is_none_or(|n|n>c.n_lba) {
            return Err("invalid OTA root window");
        }
        c.ota_root_pages=Some((first,end));
        Ok(OtaRootWindow{lease:self})
    }
}
#[cfg(feature = "v12-ota")]
impl Drop for OtaRootWindow<'_> {
    fn drop(&mut self) {
        if let Some(c)=slot_ctrl(self.lease.slot) {c.lock().ota_root_pages=None;}
    }
}

/// None means no namespace lease is active, so the pinned root may use
/// its normal path. An active lease never falls back to ordinary writes.
#[cfg(feature = "v12-ota")]
pub(super) fn ota_root_write(slot:usize,block:u64,buf:&[u8;4096])->Option<Result<(), &'static str>> {
    let mut c=slot_ctrl(slot)?.lock();
    if !c.ota_exclusive {return None;}
    if c.ota_uncertain || !c.ota_root_pages.is_some_and(|(first,end)|first<=block && block<end) {
        return Some(Err("OTA root write outside window"));
    }
    Some(write_ota_page_locked(&mut c,block,buf))
}
#[cfg(feature = "v12-ota")]
pub(super) fn ota_root_flush(slot:usize)->Option<Result<(), &'static str>> {
    let mut c=slot_ctrl(slot)?.lock();
    if !c.ota_exclusive {return None;}
    if c.ota_uncertain || c.ota_root_pages.is_none() {
        return Some(Err("OTA root flush outside window"));
    }
    let mut sqe=[0u8;SQE_SIZE];
    sqe[0]=OPC_IO_FLUSH;
    sqe[4..8].copy_from_slice(&c.nsid.to_le_bytes());
    let result=submit_sync(&mut c,false,&mut sqe).map(|_|());
    if result.is_err() {c.ota_uncertain=true;}
    Some(result)
}

/// Publish one 4 KiB record slot so that a power cut leaves the previous state
/// or the complete record. With 512-byte logical blocks the commit point is a
/// single block (`record::write_slot_ordered`), so no advertised 4 KiB
/// atomicity is needed. With 4096-byte blocks the slot already is one block.
#[cfg(feature = "v12-ota")]
pub(super) fn write_ota_record_fua(lease: &OtaNamespaceLease, block: u64, buf: &[u8; 4096]) -> Result<(), &'static str> {
    let ctrl_m = slot_ctrl(lease.slot).ok_or("nvme no init")?;
    let mut ctrl = ctrl_m.lock();
    if !ctrl.ota_exclusive || ctrl.ota_uncertain { return Err("NVMe OTA lease invalid"); }
    #[cfg(feature = "v12-ota")]
    if ctrl.ota_root_pages.is_some() {return Err("EFI write during root window");}
    if ctrl.lba_shift != 9 { return write_ota_page_locked(&mut ctrl, block, buf); }
    soso_update_core::record::write_slot_ordered(buf, |offset, bytes|
        write_ota_range_locked(&mut ctrl, block, offset, bytes))
}

#[cfg(feature = "v12-ota")]
fn write_ota_page_locked(ctrl:&mut NvmeCtrl,block:u64,buf:&[u8;4096])->Result<(), &'static str> {
    write_ota_range_locked(ctrl,block,0,buf)
}

/// One FUA command inside a single 4 KiB page: no RMW and no request splitting.
#[cfg(feature = "v12-ota")]
fn write_ota_range_locked(ctrl:&mut NvmeCtrl,block:u64,offset:usize,buf:&[u8])->Result<(), &'static str> {
    let lba_size = 1usize.checked_shl(ctrl.lba_shift as u32).ok_or("invalid LBA")?;
    if !matches!(lba_size, 512 | 4096) || ctrl.max_req_bytes < 4096
        || ctrl.rebote_virt.is_null() || ctrl.nsid != 1 {
        return Err("unsupported OTA NVMe transport");
    }
    if buf.is_empty() || offset % lba_size != 0 || buf.len() % lba_size != 0
        || offset.checked_add(buf.len()).is_none_or(|end| end > 4096) {
        return Err("OTA range is not a whole number of blocks in one page");
    }
    let count = (buf.len()/lba_size) as u64;
    let lba = block.checked_mul((4096/lba_size) as u64)
        .and_then(|n| n.checked_add((offset/lba_size) as u64)).ok_or("OTA LBA overflow")?;
    if lba.checked_add(count).is_none_or(|end| end > ctrl.n_lba) {
        return Err("OTA page outside namespace");
    }
    unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), ctrl.rebote_virt, buf.len()); }
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = OPC_IO_WRITE;
    sqe[4..8].copy_from_slice(&ctrl.nsid.to_le_bytes());
    let (prp1, prp2) = prp_para(ctrl, buf.len());
    sqe[24..32].copy_from_slice(&prp1.to_le_bytes());
    sqe[32..40].copy_from_slice(&prp2.to_le_bytes());
    sqe[40..48].copy_from_slice(&lba.to_le_bytes());
    // NLB is zero based; FUA is bit 30 in CDW12.
    let cdw12 = (count as u32 - 1) | (1 << 30);
    sqe[48..52].copy_from_slice(&cdw12.to_le_bytes());
    if let Err(e) = submit_sync(ctrl, false, &mut sqe) {
        ctrl.ota_uncertain = true;
        return Err(e);
    }
    Ok(())
}

/// Flush del namespace (no-op si el controlador no tiene caché volátil).
pub fn flush_slot(slot: usize) -> Result<(), &'static str> {
    let ctrl_m = slot_ctrl(slot).ok_or("nvme no init")?;
    let mut ctrl = ctrl_m.lock();
    #[cfg(feature = "v12-ota")]
    if ctrl.ota_exclusive || ctrl.ota_uncertain { return Err("NVMe OTA flush fence"); }
    #[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
    if ctrl.pool_exclusive {return Err("NVMe pool flush fence");}
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = OPC_IO_FLUSH;
    sqe[4..8].copy_from_slice(&ctrl.nsid.to_le_bytes());
    submit_sync(&mut ctrl, false, &mut sqe)?;
    Ok(())
}

/// `buf.len()/4096` bloques consecutivos desde el bloque `start`.
pub fn read_blocks4k_slot(slot: usize, start: u64, buf: &mut [u8]) -> Result<(), &'static str> {
    let lba_size = lba_size_slot(slot).ok_or("nvme no init")?;
    read_lba_slot(slot, start * (4096 / lba_size as u64), buf)
}

/// Bloques de 4 KiB que admite el controlador en un solo comando.
pub fn max_blocks4k_slot(slot: usize) -> usize {
    slot_ctrl(slot)
        .map(|c| (c.lock().max_req_bytes / 4096).max(1))
        .unwrap_or(1)
}

/// Lee un bloque de 4 KiB (índice de bloque sosofs/sosomfs).
pub fn read_block4k(block: u64, buf: &mut [u8; 4096]) -> Result<(), &'static str> {
    read_block4k_slot(0, block, buf)
}

pub fn read_block4k_slot(slot: usize, block: u64, buf: &mut [u8; 4096]) -> Result<(), &'static str> {
    let lba_size = lba_size_slot(slot).ok_or("nvme no init")?;
    let lba = block * (4096 / lba_size as u64);
    read_lba_slot(slot, lba, buf)
}

pub fn write_block4k(block: u64, buf: &[u8; 4096]) -> Result<(), &'static str> {
    write_block4k_slot(0, block, buf)
}

pub fn write_block4k_slot(slot: usize, block: u64, buf: &[u8; 4096]) -> Result<(), &'static str> {
    let lba_size = lba_size_slot(slot).ok_or("nvme no init")?;
    let lba = block * (4096 / lba_size as u64);
    write_lba_slot(slot, lba, buf)
}

pub fn block_count_4k() -> Option<u64> {
    block_count_4k_slot(0)
}

pub fn block_count_4k_slot(slot: usize) -> Option<u64> {
    let n = capacity_lba_slot(slot)?;
    let ls = lba_size_slot(slot)? as u64;
    Some(n * ls / 4096)
}

// Silenciar warning si create opcodes no usados en paths.
#[allow(dead_code)]
const _OPC: (u8, u8) = (OPC_DELETE_SQ, OPC_IO_WRITE);


/// Early-boot pool fixture only. No handle is exposed to VFS, syscalls,
/// or normal boot. The dedicated test kernel exits before starting any
/// filesystem or user task. Exactly one emulated, tagged namespace is
/// permitted; a second NVMe controller or missing evidence refuses it.
#[cfg(feature = "storage-pool-nvme-test")]
pub(super) fn pool_test_evidence() -> Option<soso_update_core::txn::nvme_atomic::AtomicEvidence> {
    if !crate::qemu::bajo_hypervisor() || present_slot(1) { return None; }
    let ctrl = slot_ctrl(0)?.lock();
    let evidence = ctrl.pool_evidence?;
    if !ctrl.pool_fixture || ctrl.averiado || ctrl.nsid != 1
        || evidence.namespace_lbas != ctrl.n_lba
        || Some(evidence.lba_bytes) != 1u64.checked_shl(ctrl.lba_shift as u32)
    {
        return None;
    }
    Some(evidence)
}


/// Exclusive synchronous namespace transport for the isolated pool
/// fixture or explicit privileged offline profile. Ordinary read/write/
/// flush and OTA acquisition cannot race it. The controller mutex is
/// taken only for one command, never held across allocator/NV work.
/// Failed I/O poisons the namespace until reset. Neither feature changes
/// the normal installed boot dispatcher.
#[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
pub(super) struct PoolNamespaceLease { slot:usize }

#[cfg(feature = "storage-pool-nvme-test")]
pub(super) fn acquire_pool_test_namespace()->Result<PoolNamespaceLease,&'static str>{
    let evidence=pool_test_evidence().ok_or("not a pool test fixture")?;
    let mut ctrl=slot_ctrl(0).ok_or("nvme no init")?.lock();
    if ctrl.pool_exclusive || ctrl.averiado || !ctrl.pool_fixture || ctrl.nsid!=1 ||
        ctrl.n_lba!=evidence.namespace_lbas ||
        Some(evidence.lba_bytes)!=1u64.checked_shl(ctrl.lba_shift as u32) {
        return Err("NVMe pool lease unavailable");
    }
    #[cfg(feature = "v12-ota")]
    if ctrl.ota_exclusive || ctrl.ota_uncertain{return Err("NVMe OTA lease active");}
    ctrl.pool_exclusive=true;Ok(PoolNamespaceLease{slot:0})
}
#[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
impl PoolNamespaceLease{
    fn with<T>(&self,f:impl FnOnce(&mut NvmeCtrl)->Result<T,&'static str>)->Result<T,&'static str>{
        let mut c=slot_ctrl(self.slot).ok_or("nvme no init")?.lock();
        if !c.pool_exclusive || c.averiado{return Err("invalid NVMe pool lease");}
        let result=f(&mut c);
        if result.is_err(){c.averiado=true;}
        result
    }
    pub(super) fn read(&self,lba:u64,out:&mut [u8])->Result<(),&'static str>{
        out.fill(0);let r=self.with(|c|read_lba_locked(c,lba,out));
        if r.is_err(){out.fill(0);}r
    }
    pub(super) fn write(&self,lba:u64,bytes:&[u8])->Result<(),&'static str>{
        self.with(|c|write_lba_locked(c,lba,bytes))
    }
    pub(super) fn flush(&self)->Result<(),&'static str>{
        self.with(|c|{
            let mut sqe=[0u8;SQE_SIZE];sqe[0]=OPC_IO_FLUSH;
            sqe[4..8].copy_from_slice(&c.nsid.to_le_bytes());
            submit_sync(c,false,&mut sqe).map(|_|())
        })
    }
}
#[cfg(any(feature = "storage-pool-nvme-test", feature = "storage-pool-nvme-offline"))]
impl Drop for PoolNamespaceLease{
    fn drop(&mut self){
        if let Some(ctrl)=slot_ctrl(self.slot){
            ctrl.lock().pool_exclusive=false;
        }
    }
}


// Re-read Identify under the controller mutex immediately before
// admission. The boot-time fingerprint alone cannot detect namespace
// reconfiguration while the controller remains online. Reuse its
// synchronous 4 KiB DMA bounce page; no second raw device lease.
#[cfg(feature = "storage-pool-nvme-offline")]
fn revalidate_offline_identity(ctrl:&mut NvmeCtrl)->Result<(),soso_secrets::Error>{
    use soso_secrets::Error;
    use soso_update_core::txn::nvme_atomic::{AtomicEvidence,namespace_fingerprint};
    let result=(||{
        if ctrl.rebote_virt.is_null(){return Err(Error::Authentication);}
        let phys=ctrl.rebote_phys;
        admin_identify_ctrl(ctrl,phys).map_err(|_|Error::Authentication)?;
        // Synchronous completion + coherent x86 DMA, same buffer as
        // normal I/O. Copy before the next admin command reuses it.
        let controller=unsafe{core::ptr::read_volatile(ctrl.rebote_virt as *const [u8;4096])};
        admin_identify_ns(ctrl,phys).map_err(|_|Error::Authentication)?;
        let namespace=unsafe{core::ptr::read_volatile(ctrl.rebote_virt as *const [u8;4096])};
        let identity=namespace_fingerprint(&controller,&namespace,ctrl.nsid)
            .ok_or(Error::Authentication)?;
        let evidence=AtomicEvidence::from_identify(&controller,&namespace)
            .ok_or(Error::Authentication)?;
        if Some(identity)!=ctrl.pool_identity || Some(evidence)!=ctrl.pool_evidence{
            return Err(Error::Authentication);
        }
        Ok(())
    })();
    if result.is_err(){ctrl.averiado=true;}
    result
}

// No automatic profile discovery. The offline provisioner must quiesce
// all filesystem/firmware consumers (including pre-existing cached
// handles), independently authenticate the physical namespace and TPM,
// and pin the trusted profile before requesting this exclusive lease.
#[cfg(feature = "storage-pool-nvme-offline")]
fn acquire_offline_primary(slot:usize,profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile)
    ->Result<(PoolNamespaceLease,u64),soso_secrets::Error>{
    acquire_offline_primary_extra(slot,profile,None)
}
#[cfg(feature = "storage-pool-nvme-offline")]
fn acquire_offline_primary_extra(slot:usize,profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    extra:Option<(u64,u64)>)->Result<(PoolNamespaceLease,u64),soso_secrets::Error>{
    use soso_secrets::Error;
    let mut ctrl=slot_ctrl(slot).ok_or(Error::Authentication)?.lock();
    let evidence=ctrl.pool_evidence.ok_or(Error::Authentication)?;
    let per_page=4096u64.checked_div(evidence.lba_bytes).ok_or(Error::InvalidContext)?;
    if ctrl.pool_exclusive || ctrl.averiado || ctrl.nsid!=1 ||
        ctrl.pool_identity!=Some(profile.device) ||
        evidence.namespace_lbas!=ctrl.n_lba ||
        Some(evidence.lba_bytes)!=1u64.checked_shl(ctrl.lba_shift as u32) ||
        !matches!(evidence.lba_bytes,512|4096) ||
        profile.geometry.device_blocks().checked_mul(per_page)!=Some(ctrl.n_lba) ||
        ctrl.max_req_bytes<4096{
        return Err(Error::Authentication);
    }
    #[cfg(feature = "v12-ota")]
    if ctrl.ota_exclusive || ctrl.ota_uncertain{return Err(Error::Authentication);}
    let [pool,_]=profile.geometry.ranges();
    let valid=|(start,len):(u64,u64)|{
        start.checked_mul(4096).zip(len.checked_mul(4096)).is_some_and(|(first,bytes)|
            evidence.permits_ordered_region(first,bytes))
    };
    if !valid(pool) || profile.authorities.iter().any(|p|!valid((p.slot_start,2))) ||
        extra.is_some_and(|r|!valid(r)){
        return Err(Error::Authentication);
    }
    revalidate_offline_identity(&mut ctrl)?;
    // The same mutex protects every ordinary I/O path and OTA admission.
    ctrl.pool_exclusive=true;
    Ok((PoolNamespaceLease{slot},per_page))
}

#[cfg(feature = "storage-pool-nvme-offline")]
struct OfflinePrimaryDisk<'a>{
    lease:&'a PoolNamespaceLease,
    profile:&'a soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    per_page:u64,
    extra:Option<(u64,u64)>,
}
#[cfg(feature = "storage-pool-nvme-offline")]
impl OfflinePrimaryDisk<'_>{
    fn lba(&self,n:u64)->Result<u64,block_dev::BlockError>{
        let [pool,_]=self.profile.geometry.ranges();
        let contains=|(start,len):(u64,u64)|n>=start && n-start<len;
        if n>=self.profile.geometry.device_blocks() ||
            !(contains(pool) || self.profile.authorities.iter().any(|p|contains((p.slot_start,2))) ||
                self.extra.is_some_and(contains)){
            return Err(block_dev::BlockError::OutOfRange);
        }
        n.checked_mul(self.per_page).ok_or(block_dev::BlockError::OutOfRange)
    }
}
#[cfg(feature = "storage-pool-nvme-offline")]
impl block_dev::BlockDevice for OfflinePrimaryDisk<'_>{
    fn block_count(&self)->u64{self.profile.geometry.device_blocks()}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        #[cfg(feature="v12-test-encrypted-root")]
        let _time=super::encrypted_root::cost::DISK.start();
        out.fill(0);
        self.lease.read(self.lba(n)?,out).map_err(|_|block_dev::BlockError::Io)
    }
    fn write_block(&mut self,n:u64,bytes:&block_dev::Block)->Result<(),block_dev::BlockError>{
        self.lease.write(self.lba(n)?,bytes).map_err(|_|block_dev::BlockError::Io)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{
        self.lease.flush().map_err(|_|block_dev::BlockError::Io)
    }
}

/// Explicit offline integration for a future trusted kernel provisioner.
/// Only custody-backed authenticated TPM clients are accepted. No raw
/// key import, NV initialization, EFI operation or legacy fallback.
/// No ordinary boot caller is added. A failed operation after admission
/// conservatively fences further namespace I/O until reset/recovery.
#[cfg(feature = "storage-pool-nvme-offline")]
fn with_offline_primary_mount<C:soso_secrets::encrypted_storage::pooled::primary_mount::Consumer>(
    lease:&PoolNamespaceLease,per_page:u64,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    authorized:[u8;32],clients:&mut [soso_secrets::tpm_authority::Client<
        soso_secrets::tpm_authority::Channel<'_,super::tpm::StorageTransport>>;7],
    key:&soso_secrets::block::DataKey,consumer:&mut C)->Result<C::Output,soso_secrets::Error>{
    use soso_secrets::Error;
    let mut disk=OfflinePrimaryDisk{lease,profile,per_page,extra:None};
    let output=profile.with_mount(&mut disk,profile.device,authorized,clients,key,consumer)?;
    lease.flush().map_err(|_|Error::Authentication)?;
    Ok(output)
}

/// Acquire the separately identified custody namespace. Its ranges
/// never include the payload namespace, even if a caller supplies a
/// superficially valid geometry. The same driver fence excludes all
/// normal R/W/flush and OTA consumers. Identify is refreshed before use.
#[cfg(feature = "storage-pool-nvme-offline")]
fn acquire_custody_media(slot:usize,media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media)
    ->Result<(PoolNamespaceLease,u64),soso_secrets::Error>{
    acquire_custody_media_extra(slot,media,&[])
}
#[cfg(feature = "storage-pool-nvme-offline")]
fn acquire_custody_media_extra(slot:usize,media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    extra:&[(u64,u64)])->Result<(PoolNamespaceLease,u64),soso_secrets::Error>{
    use soso_secrets::Error;
    let mut ctrl=slot_ctrl(slot).ok_or(Error::Authentication)?.lock();
    let evidence=ctrl.pool_evidence.ok_or(Error::Authentication)?;
    let per_page=4096u64.checked_div(evidence.lba_bytes).ok_or(Error::InvalidContext)?;
    if ctrl.pool_exclusive || ctrl.averiado || ctrl.nsid!=1 ||
        ctrl.pool_identity!=Some(media.device) ||
        evidence.namespace_lbas!=ctrl.n_lba ||
        Some(evidence.lba_bytes)!=1u64.checked_shl(ctrl.lba_shift as u32) ||
        !matches!(evidence.lba_bytes,512|4096) ||
        media.blocks.checked_mul(per_page)!=Some(ctrl.n_lba) ||
        ctrl.max_req_bytes<4096{
        return Err(Error::Authentication);
    }
    #[cfg(feature = "v12-ota")]
    if ctrl.ota_exclusive || ctrl.ota_uncertain{return Err(Error::Authentication);}
    if media.ranges().iter().chain(extra.iter()).any(|&(start,len)|{
        !start.checked_mul(4096).zip(len.checked_mul(4096)).is_some_and(|(first,bytes)|
            evidence.permits_ordered_region(first,bytes))
    }){return Err(Error::Authentication);}
    revalidate_offline_identity(&mut ctrl)?;
    ctrl.pool_exclusive=true;
    Ok((PoolNamespaceLease{slot},per_page))
}

#[cfg(feature = "storage-pool-nvme-offline")]
struct OfflineCustodyDisk<'a>{
    lease:&'a PoolNamespaceLease,
    media:&'a soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    per_page:u64,
    extra:&'a [(u64,u64)],
}
#[cfg(feature = "storage-pool-nvme-offline")]
impl OfflineCustodyDisk<'_>{
    fn lba(&self,n:u64)->Result<u64,block_dev::BlockError>{
        if n>=self.media.blocks || !(self.media.ranges().iter().any(|&(s,len)|n>=s && n-s<len) ||
            self.extra.iter().any(|&(s,len)|n>=s && n-s<len)){
            return Err(block_dev::BlockError::OutOfRange);
        }
        n.checked_mul(self.per_page).ok_or(block_dev::BlockError::OutOfRange)
    }
}
#[cfg(feature = "storage-pool-nvme-offline")]
impl block_dev::BlockDevice for OfflineCustodyDisk<'_>{
    fn block_count(&self)->u64{self.media.blocks}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        out.fill(0);
        self.lease.read(self.lba(n)?,out).map_err(|_|block_dev::BlockError::Io)
    }
    // This is recovery of a previously selected profile. Physical
    // custody provisioning/rotation is a distinct privileged operation.
    fn write_block(&mut self,_:u64,_:&block_dev::Block)->Result<(),block_dev::BlockError>{
        Err(block_dev::BlockError::Io)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{Err(block_dev::BlockError::Io)}
}

// Keep the writable custody capability private and separate from the
// recovery adapter. Only the explicit genesis path below may construct
// this wrapper; it cannot address the payload or unassigned guard pages.
#[cfg(feature = "storage-pool-nvme-offline")]
struct ProvisioningCustodyDisk<'a>(OfflineCustodyDisk<'a>);
#[cfg(feature = "storage-pool-nvme-offline")]
impl block_dev::BlockDevice for ProvisioningCustodyDisk<'_>{
    fn block_count(&self)->u64{self.0.media.blocks}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        block_dev::BlockDevice::read_block(&mut self.0,n,out)
    }
    fn write_block(&mut self,n:u64,bytes:&block_dev::Block)->Result<(),block_dev::BlockError>{
        self.0.lease.write(self.0.lba(n)?,bytes).map_err(|_|block_dev::BlockError::Io)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{
        self.0.lease.flush().map_err(|_|block_dev::BlockError::Io)
    }
}

/// Explicit offline genesis/resume of the independent custody medium.
/// The privileged caller supplies an independently authorized placement,
/// exact genesis plan, keyring, signatures and zeroizing bootstrap secrets.
/// Both NVMe namespaces must be quiesced and physically authenticated
/// before entry, as must the TPM. This does not create/reset NV indices,
/// initialize the payload catalog, or install a boot/VFS caller.
/// Hold the payload fence even though genesis writes only custody: its
/// selected mount credentials are authenticated against the real TPM.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn provision_primary_custody_media(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    genesis:soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::GenesisPlan)
    ->Result<(),soso_secrets::Error>{
    use soso_secrets::{Error,encrypted_storage::pooled::primary_mount::provision::media::provision_media};
    if slot==custody_slot || authenticated_tpm==[0;32] ||
        authenticated_tpm!=media.selector.tpm_identity{return Err(Error::Authentication);}
    media.check(profile,media.device,authorized_media,keys,trusted_keyring,bundles,bootstrap,signature)?;
    // Same physical admission and Identify revalidation as recovery.
    // Never hold a controller mutex over TPM commands or other I/O.
    let (_payload,_)=acquire_offline_primary(slot,profile)?;
    let (custody,per_page)=acquire_custody_media(custody_slot,media)?;
    let transport=super::tpm::StorageTransport::acquire()?;
    let mut disk=ProvisioningCustodyDisk(OfflineCustodyDisk{lease:&custody,media,per_page,extra:&[]});
    let result=provision_media(media,profile,&mut disk,media.device,authorized_media,transport,secrets,
        keys,trusted_keyring,bundles,bootstrap,signature,genesis);
    // A failed extend can have reached the TPM. Never reopen the
    // writable custody namespace in the same boot after an error.
    // Recovery requires fresh leases after reset and the SAME external
    // genesis plan, not an ordinary mount or a recreated NV selector.
    if result.is_err(){
        if let Some(ctrl)=slot_ctrl(custody_slot){ctrl.lock().averiado=true;}
    }
    result
}

/// Explicit first payload genesis, after selected hybrid custody.
/// The independently authorized empty-map commitment is NOT inferred
/// from the payload disk. The custody namespace is read-only throughout.
/// No normal mount or callback is exposed; the map must still be empty.
/// A failed publication requires reset and exact authorized recovery.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn initialize_provisioned_primary_map(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],authorized_genesis:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>)
    ->Result<(),soso_secrets::Error>{
    use soso_secrets::{Error,block::DataKey,tpm_authority::{Client,Channel},
        encrypted_storage::pooled::primary_mount::{Profile,
            provision::{AuthorizedConsumer,media::with_media}}};
    type T=super::tpm::StorageTransport;
    if slot==custody_slot || authenticated_tpm==[0;32] ||
        authenticated_tpm!=media.selector.tpm_identity{return Err(Error::Authentication);}
    media.check(profile,media.device,authorized_media,keys,trusted_keyring,bundles,bootstrap,signature)?;
    if profile.preview_empty_map()?.1!=authorized_genesis{return Err(Error::Authentication);}
    let (payload,per_page)=acquire_offline_primary(slot,profile)?;
    let (custody,custody_per_page)=acquire_custody_media(custody_slot,media)?;
    let transport=T::acquire()?;
    let mut disk=OfflineCustodyDisk{lease:&custody,media,per_page:custody_per_page,extra:&[]};
    struct Init<'a>{lease:&'a PoolNamespaceLease,per_page:u64,genesis:[u8;32],started:bool}
    impl AuthorizedConsumer<T> for Init<'_>{
        type Output=();
        fn consume(&mut self,profile:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],_:&DataKey)->Result<(),Error>{
            if self.started{return Err(Error::Authentication);}
            self.started=true;
            let mut payload=OfflinePrimaryDisk{lease:self.lease,profile,per_page:self.per_page,extra:None};
            profile.initialize_empty_map(&mut payload,profile.device,authorized,self.genesis,clients)
        }
    }
    let mut init=Init{lease:&payload,per_page,genesis:authorized_genesis,started:false};
    let result=with_media(media,profile,&mut disk,media.device,authorized_media,transport,secrets,
        keys,trusted_keyring,bundles,bootstrap,signature,&mut init);
    if result.is_err() && init.started{
        if let Some(ctrl)=slot_ctrl(slot){ctrl.lock().averiado=true;}
    }
    result
}

/// Explicit, custody-backed direct catalog provisioning. The independently
/// authorized persisted ciphertext plan is not recovered from the payload
/// namespace. No mutable catalog handle is returned. Both NVMe namespace
/// leases and the TPM transport remain exclusive through the final policy
/// check, including the read-only reservation inspection phase.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn provision_direct_primary_catalog(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    plan:&mut soso_secrets::encrypted_storage::CatalogGenesisPlan,
    permissions:sosofs::layout::InodePermissions,
    step:soso_secrets::encrypted_storage::pooled::primary_mount::DirectCatalogStep)
    ->Result<soso_secrets::encrypted_storage::pooled::primary_mount::DirectCatalogResult,soso_secrets::Error>{
    use soso_secrets::{Error,block::DataKey,tpm_authority::{Client,Channel},
        encrypted_storage::{CatalogGenesisPlan,pooled::primary_mount::{Profile,
            DirectCatalogStep,DirectCatalogResult,provision::{AuthorizedConsumer,media::with_media}}}};
    type T=super::tpm::StorageTransport;
    if slot==custody_slot || authenticated_tpm==[0;32] ||
        authenticated_tpm!=media.selector.tpm_identity || !profile.config.is_direct(){
        return Err(Error::Authentication);
    }
    media.check(profile,media.device,authorized_media,keys,trusted_keyring,bundles,bootstrap,signature)?;
    let (payload,per_page)=acquire_offline_primary(slot,profile)?;
    let (custody,custody_per_page)=acquire_custody_media(custody_slot,media)?;
    let transport=T::acquire()?;
    let mut disk=OfflineCustodyDisk{lease:&custody,media,per_page:custody_per_page,extra:&[]};
    struct Init<'a>{
        lease:&'a PoolNamespaceLease,per_page:u64,plan:&'a mut CatalogGenesisPlan,
        permissions:sosofs::layout::InodePermissions,step:DirectCatalogStep,started:bool,
    }
    impl AuthorizedConsumer<T> for Init<'_>{
        type Output=DirectCatalogResult;
        fn consume(&mut self,profile:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey)->Result<Self::Output,Error>{
            if self.started{return Err(Error::Authentication);}
            self.started=true;
            let mut payload=OfflinePrimaryDisk{lease:self.lease,profile,per_page:self.per_page,extra:None};
            profile.direct_catalog(&mut payload,profile.device,authorized,clients,key,
                self.plan,self.permissions,self.step)
        }
    }
    let mut init=Init{lease:&payload,per_page,plan,permissions,step,started:false};
    let result=with_media(media,profile,&mut disk,media.device,authorized_media,transport,secrets,
        keys,trusted_keyring,bundles,bootstrap,signature,&mut init);
    if result.is_err() && init.started{
        if let Some(ctrl)=slot_ctrl(slot){ctrl.lock().averiado=true;}
    }
    result
}

/// Explicit post-location provisioning phases under recovered custody.
/// Migration plans and their independent authorizations are supplied
/// by the trusted maintenance caller; retention is never inferred from
/// the presence of a copied volume. No generic device consumer escapes.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) enum DirectPrimaryPhase{
    PrepareCatalog{sosofs_permissions:sosofs::layout::InodePermissions},
    Migration(soso_secrets::encrypted_storage::pooled::primary_mount::DirectMigrationStep),
    Retention{
        migration:soso_secrets::encrypted_storage::pooled::primary_mount::DirectMigration,
        authorized_migration:[u8;32],authorized_anchor:[u8;32],copy_memory_bytes:usize,
    },
}
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) enum DirectPrimaryPhaseResult{
    Catalog(soso_secrets::encrypted_storage::pooled::primary_mount::PreparedDirectCatalog),
    Migration(soso_secrets::encrypted_storage::pooled::primary_mount::DirectMigration),
    Retention(soso_secrets::encrypted_storage::pooled::relocation::retention::RetainedRoot),
}
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn provision_direct_primary_phase(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    phase:DirectPrimaryPhase)->Result<DirectPrimaryPhaseResult,soso_secrets::Error>{
    use soso_secrets::{Error,block::DataKey,tpm_authority::{Client,Channel},
        encrypted_storage::pooled::primary_mount::{Profile,DirectMigrationStep,
            provision::{AuthorizedConsumer,media::with_media}}};
    type T=super::tpm::StorageTransport;
    if slot==custody_slot || authenticated_tpm==[0;32] ||
        authenticated_tpm!=media.selector.tpm_identity || !profile.config.is_direct(){
        return Err(Error::Authentication);
    }
    media.check(profile,media.device,authorized_media,keys,trusted_keyring,bundles,bootstrap,signature)?;
    match &phase{
        DirectPrimaryPhase::Migration(DirectMigrationStep::Resume{plan,authorized})=>{
            if plan.commitment(profile)?!=*authorized{return Err(Error::Authentication);}
        },
        DirectPrimaryPhase::Retention{migration,authorized_migration,authorized_anchor,..}=>{
            if migration.commitment(profile)?!=*authorized_migration ||
                migration.anchor.commitment()?!=*authorized_anchor{return Err(Error::Authentication);}
        },
        DirectPrimaryPhase::Migration(DirectMigrationStep::Preview{..})|
        DirectPrimaryPhase::PrepareCatalog{..}=>{},
    }
    let (payload,per_page)=acquire_offline_primary(slot,profile)?;
    let (custody,custody_per_page)=acquire_custody_media(custody_slot,media)?;
    let transport=T::acquire()?;
    let mut disk=OfflineCustodyDisk{lease:&custody,media,per_page:custody_per_page,extra:&[]};
    struct Init<'a>{
        lease:&'a PoolNamespaceLease,per_page:u64,phase:Option<DirectPrimaryPhase>,started:bool,
    }
    impl AuthorizedConsumer<T> for Init<'_>{
        type Output=DirectPrimaryPhaseResult;
        fn consume(&mut self,profile:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey)->Result<Self::Output,Error>{
            let phase=self.phase.take().ok_or(Error::Authentication)?;
            self.started=true;
            let mut payload=OfflinePrimaryDisk{lease:self.lease,profile,per_page:self.per_page,extra:None};
            match phase{
                DirectPrimaryPhase::PrepareCatalog{sosofs_permissions}=>Ok(DirectPrimaryPhaseResult::Catalog(
                    profile.prepare_direct_catalog(&mut payload,profile.device,authorized,clients,key,sosofs_permissions)?)),
                DirectPrimaryPhase::Migration(step)=>Ok(DirectPrimaryPhaseResult::Migration(
                    profile.direct_primary_migration(&mut payload,profile.device,authorized,clients,key,step)?)),
                DirectPrimaryPhase::Retention{migration,authorized_migration,authorized_anchor,copy_memory_bytes}=>
                    Ok(DirectPrimaryPhaseResult::Retention(profile.direct_initial_retention(
                        &mut payload,profile.device,authorized,clients,key,migration,authorized_migration,
                        authorized_anchor,copy_memory_bytes)?)),
            }
        }
    }
    let mut init=Init{lease:&payload,per_page,phase:Some(phase),started:false};
    let result=with_media(media,profile,&mut disk,media.device,authorized_media,transport,secrets,
        keys,trusted_keyring,bundles,bootstrap,signature,&mut init);
    if result.is_err() && init.started{
        if let Some(ctrl)=slot_ctrl(slot){ctrl.lock().averiado=true;}
    }
    result
}

/// The only kernel-facing offline mount entry. Requires two distinct
/// NVMe namespace leases, independently pinned placement, hybrid policy
/// and exact custody envelopes. No default boot caller, no discovery of
/// trust from Identify or disk, no plaintext credential import.
/// Trusted maintenance code must authenticate the TPM physical identity,
/// supply the independently protected bootstrap material and quiesce
/// external consumers and cached handles. Use the hybrid verification
/// stack budget; no firmware/userspace consumer is started here.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn with_provisioned_primary_mount<
    C:soso_secrets::encrypted_storage::pooled::primary_mount::Consumer>(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    consumer:&mut C)->Result<C::Output,soso_secrets::Error>{
    use soso_secrets::{Error,block::DataKey,tpm_authority::{Client,Channel},
        encrypted_storage::pooled::primary_mount::{Profile,Consumer,
            provision::{AuthorizedConsumer,media::with_media}}};
    type T=super::tpm::StorageTransport;
    if slot==custody_slot || authenticated_tpm==[0;32] ||
        authenticated_tpm!=media.selector.tpm_identity{return Err(Error::Authentication);}
    media.check(profile,media.device,authorized_media,keys,trusted_keyring,bundles,bootstrap,signature)?;
    // Acquire payload first, then custody, without holding either
    // controller mutex across TPM or catalog work. Both fences survive
    // through the last policy re-read. No ordinary IO between recovery
    // of credentials and acquisition of the protected target.
    let (payload,per_page)=acquire_offline_primary(slot,profile)?;
    let (custody,custody_per_page)=acquire_custody_media(custody_slot,media)?;
    let transport=T::acquire()?;
    let mut disk=OfflineCustodyDisk{lease:&custody,media,per_page:custody_per_page,extra:&[]};
    struct Mount<'a,C>{lease:&'a PoolNamespaceLease,per_page:u64,consumer:&'a mut C,started:bool}
    impl<C:Consumer> AuthorizedConsumer<T> for Mount<'_,C>{
        type Output=C::Output;
        fn consume(&mut self,profile:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey)->Result<Self::Output,Error>{
            if self.started{return Err(Error::Authentication);}
            self.started=true;
            profile.check(profile.device,authorized,clients)?;
            with_offline_primary_mount(self.lease,self.per_page,profile,authorized,clients,key,self.consumer)
        }
    }
    let mut mount=Mount{lease:&payload,per_page,consumer,started:false};
    let result=with_media(media,profile,&mut disk,media.device,authorized_media,transport,secrets,
        keys,trusted_keyring,bundles,bootstrap,signature,&mut mount);
    if result.is_err() && mount.started{
        if let Some(ctrl)=slot_ctrl(slot){ctrl.lock().averiado=true;}
    }
    result
}


/// Explicit genesis can write only the two newly authorized custody
/// regions. The base policy, its custodians and all guard pages remain
/// read-only, even if a future library change attempts a base write.
#[cfg(feature = "storage-pool-nvme-offline")]
struct ProvisioningOtaCustodyDisk<'a>(OfflineCustodyDisk<'a>);
#[cfg(feature = "storage-pool-nvme-offline")]
impl block_dev::BlockDevice for ProvisioningOtaCustodyDisk<'_>{
    fn block_count(&self)->u64{block_dev::BlockDevice::block_count(&self.0)}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        block_dev::BlockDevice::read_block(&mut self.0,n,out)
    }
    fn write_block(&mut self,n:u64,bytes:&block_dev::Block)->Result<(),block_dev::BlockError>{
        if !self.0.extra.iter().any(|&(s,len)|n>=s && n-s<len){
            return Err(block_dev::BlockError::OutOfRange);
        }
        self.0.lease.write(self.0.lba(n)?,bytes).map_err(|_|block_dev::BlockError::Io)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{
        self.0.lease.flush().map_err(|_|block_dev::BlockError::Io)
    }
}

/// Explicit offline genesis of the inventory custodian only. Hold
/// the payload namespace lease without opening it for any I/O. The
/// new credential must authenticate the still-initial inventory NV.
/// No production caller, TPM reset or inventory selection.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn provision_primary_ota_custody(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    extension:soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::ota::Recovery<'_,'_>,
    genesis:soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::ota::GenesisPlan)
    ->Result<(),soso_secrets::Error>{
    use soso_secrets::{Error,encrypted_storage::pooled::primary_mount::provision::media::ota};
    if slot==custody_slot || authenticated_tpm==[0;32] ||
        authenticated_tpm!=media.selector.tpm_identity{return Err(Error::Authentication);}
    media.check(profile,media.device,authorized_media,keys,trusted_keyring,bundles,bootstrap,signature)?;
    if extension.extension.commitment(media,profile,authorized_media,keys,extension.bundle)?!=extension.authorized ||
        genesis.authorized!=ota::genesis_commitment(extension.authorized)?{
        return Err(Error::Authentication);
    }
    let payload_extra=(extension.extension.inventory.authority.slot_start,2);
    let custody_extra=extension.extension.ranges();
    let (_payload,_)=acquire_offline_primary_extra(slot,profile,Some(payload_extra))?;
    let (custody,per_page)=acquire_custody_media_extra(custody_slot,media,&custody_extra)?;
    let transport=super::tpm::StorageTransport::acquire()?;
    let mut disk=ProvisioningOtaCustodyDisk(OfflineCustodyDisk{
        lease:&custody,media,per_page,extra:&custody_extra});
    let result=ota::provision_ota_media(media,profile,&mut disk,media.device,authorized_media,
        transport,secrets,keys,trusted_keyring,bundles,bootstrap,signature,extension,genesis);
    if result.is_err(){
        // No subsequent ordinary access to an ambiguously changed
        // custody namespace in this driver session.
        if let Some(ctrl)=slot_ctrl(custody_slot){ctrl.lock().averiado=true;}
    }
    result
}

/// Physical read-only capability for inventory inspection. Even an
/// accidental call to a write/flush path cannot mutate this namespace.
#[cfg(feature = "storage-pool-nvme-offline")]
struct OfflinePrimaryInspectDisk<'a>(OfflinePrimaryDisk<'a>);
#[cfg(feature = "storage-pool-nvme-offline")]
impl block_dev::BlockDevice for OfflinePrimaryInspectDisk<'_>{
    fn block_count(&self)->u64{block_dev::BlockDevice::block_count(&self.0)}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        block_dev::BlockDevice::read_block(&mut self.0,n,out)
    }
    fn write_block(&mut self,_:u64,_:&block_dev::Block)->Result<(),block_dev::BlockError>{
        Err(block_dev::BlockError::Io)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{Err(block_dev::BlockError::Io)}
}

/// Genesis can write only pool storage, its map checkpoint and the
/// additional inventory checkpoint. The root/location/retention/role
/// authority pages are read-only even on an accidental library write.
#[cfg(feature = "storage-pool-nvme-offline")]
struct OtaInventoryGenesisDisk<'a>(OfflinePrimaryDisk<'a>);
#[cfg(feature = "storage-pool-nvme-offline")]
impl block_dev::BlockDevice for OtaInventoryGenesisDisk<'_>{
    fn block_count(&self)->u64{block_dev::BlockDevice::block_count(&self.0)}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        block_dev::BlockDevice::read_block(&mut self.0,n,out)
    }
    fn write_block(&mut self,n:u64,bytes:&block_dev::Block)->Result<(),block_dev::BlockError>{
        let [pool,map]=self.0.profile.geometry.ranges();
        let contains=|(start,len):(u64,u64)|n>=start && n-start<len;
        if !(contains(pool)||contains(map)||self.0.extra.is_some_and(contains)){
            return Err(block_dev::BlockError::OutOfRange);
        }
        block_dev::BlockDevice::write_block(&mut self.0,n,bytes)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{
        block_dev::BlockDevice::flush(&mut self.0)
    }
}
#[cfg(feature = "storage-pool-nvme-offline")]
#[derive(Clone,Copy)]
enum OtaInventoryAccess{PreviewGenesis,Initialize{authorized:[u8;32]},InspectRecovery}

/// Restricted physical entry for the inventory genesis and recovery query.
/// No transaction admission, root writer, EFI operation or boot permission.
#[cfg(feature = "storage-pool-nvme-offline")]
fn with_primary_ota_inventory(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    extension:soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::ota::Recovery<'_,'_>,
    access:OtaInventoryAccess)
    ->Result<soso_secrets::encrypted_storage::pooled::primary_mount::ota::ResultState,soso_secrets::Error>{
    use soso_secrets::{Error,block::DataKey,tpm_authority::{Client,Channel},
        encrypted_storage::pooled::{primary_mount::{Profile,ota::{Placement,Phase,ResultState},
            provision::{AuthorizedConsumer,media::ota::with_ota_media}}}};
    type T=super::tpm::StorageTransport;
    if slot==custody_slot || authenticated_tpm==[0;32] ||
        authenticated_tpm!=media.selector.tpm_identity{return Err(Error::Authentication);}
    media.check(profile,media.device,authorized_media,keys,trusted_keyring,bundles,bootstrap,signature)?;
    if extension.authorized==[0;32] ||
        extension.extension.commitment(media,profile,authorized_media,keys,extension.bundle)?!=extension.authorized{
        return Err(Error::Authentication);
    }
    let payload_extra=(extension.extension.inventory.authority.slot_start,2);
    let custody_extra=extension.extension.ranges();
    let (payload,per_page)=acquire_offline_primary_extra(slot,profile,Some(payload_extra))?;
    let (custody,custody_per_page)=acquire_custody_media_extra(custody_slot,media,&custody_extra)?;
    let transport=T::acquire()?;
    let mut disk=OfflineCustodyDisk{lease:&custody,media,per_page:custody_per_page,extra:&custody_extra};
    struct Inspect<'a>{lease:&'a PoolNamespaceLease,per_page:u64,started:bool,extra:(u64,u64),access:OtaInventoryAccess}
    impl AuthorizedConsumer<T> for Inspect<'_>{
        type Output=ResultState;
        fn consume(&mut self,_:&Profile,_:[u8;32],_:&mut [Client<Channel<'_,T>>;7],_:&DataKey)
            ->Result<ResultState,Error>{Err(Error::Authentication)}
        fn consume_with_inventory(&mut self,profile:&Profile,authorized:[u8;32],
            clients:&mut [Client<Channel<'_,T>>;7],key:&DataKey,
            placement:&Placement,pin:[u8;32],inventory:&mut Client<Channel<'_,T>>)
            ->Result<ResultState,Error>{
            if self.started || self.extra!=(placement.authority.slot_start,2){return Err(Error::Authentication);}
            self.started=true;
            profile.check(profile.device,authorized,clients)?;
            placement.check(profile,pin,inventory)?;
            let disk=OfflinePrimaryDisk{
                lease:self.lease,profile,per_page:self.per_page,extra:Some(self.extra)};
            match self.access{
                OtaInventoryAccess::PreviewGenesis|OtaInventoryAccess::InspectRecovery=>{
                    let mut disk=OfflinePrimaryInspectDisk(disk);
                    let phase=match self.access{
                        OtaInventoryAccess::PreviewGenesis=>Phase::PreviewGenesis,
                        _=>Phase::InspectRecovery,
                    };
                    profile.ota_inventory_phase(&mut disk,profile.device,authorized,clients,key,
                        placement,pin,inventory,phase)
                },
                OtaInventoryAccess::Initialize{authorized:genesis}=>{
                    let mut disk=OtaInventoryGenesisDisk(disk);
                    let result=profile.ota_inventory_phase(&mut disk,profile.device,authorized,clients,key,
                        placement,pin,inventory,Phase::Initialize{authorized:genesis})?;
                    if !matches!(&result,ResultState::Status{history,..} if history.revision()==1 &&
                        history.entries().is_empty()){return Err(Error::Authentication);}
                    Ok(result)
                },
            }
        }
    }
    let mut inspect=Inspect{lease:&payload,per_page,started:false,extra:payload_extra,access};
    let result=with_ota_media(media,profile,&mut disk,media.device,authorized_media,transport,secrets,
        keys,trusted_keyring,bundles,bootstrap,signature,extension,&mut inspect);
    if result.is_err() && inspect.started{
        if let Some(ctrl)=slot_ctrl(slot){ctrl.lock().averiado=true;}
    }
    result
}

/// Read-only recovery classification; never a boot permit.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn inspect_provisioned_primary_ota(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    extension:soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::ota::Recovery<'_,'_>)
    ->Result<soso_secrets::encrypted_storage::pooled::relocation::inventory::recovery::Status,soso_secrets::Error>{
    use soso_secrets::{Error,encrypted_storage::pooled::primary_mount::ota::ResultState};
    match with_primary_ota_inventory(slot,custody_slot,profile,media,authorized_media,authenticated_tpm,
        secrets,signature,keys,trusted_keyring,bundles,bootstrap,extension,OtaInventoryAccess::InspectRecovery)?{
        ResultState::Recovery(status)=>Ok(status),
        _=>Err(Error::Authentication),
    }
}

/// Read-only exact empty inventory candidate for independent approval.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn preview_provisioned_primary_ota_inventory(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    extension:soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::ota::Recovery<'_,'_>)
    ->Result<[u8;32],soso_secrets::Error>{
    use soso_secrets::{Error,encrypted_storage::pooled::primary_mount::ota::ResultState};
    match with_primary_ota_inventory(slot,custody_slot,profile,media,authorized_media,authenticated_tpm,
        secrets,signature,keys,trusted_keyring,bundles,bootstrap,extension,OtaInventoryAccess::PreviewGenesis)?{
        ResultState::Genesis(candidate)=>Ok(candidate),
        _=>Err(Error::Authentication),
    }
}

/// Explicit approved genesis; no transaction, root or EFI mutation.
#[cfg(feature = "storage-pool-nvme-offline")]
pub(crate) fn initialize_provisioned_primary_ota_inventory(
    slot:usize,custody_slot:usize,
    profile:&soso_secrets::encrypted_storage::pooled::primary_mount::Profile,
    media:&soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::Media,
    authorized_media:[u8;32],authenticated_tpm:[u8;32],
    secrets:[soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::BootstrapSecrets;9],
    signature:&[u8],keys:&[alloc::vec::Vec<u8>],trusted_keyring:[u8;32],
    bundles:&[soso_secrets::custody::publication::SignedEnvelope<'_>;8],
    bootstrap:&soso_secrets::custody::publication::SignedEnvelope<'_>,
    extension:soso_secrets::encrypted_storage::pooled::primary_mount::provision::media::ota::Recovery<'_,'_>,
    genesis:[u8;32])
    ->Result<(),soso_secrets::Error>{
    use soso_secrets::{Error,encrypted_storage::pooled::primary_mount::ota::ResultState};
    match with_primary_ota_inventory(slot,custody_slot,profile,media,authorized_media,authenticated_tpm,
        secrets,signature,keys,trusted_keyring,bundles,bootstrap,extension,OtaInventoryAccess::Initialize{authorized:genesis})?{
        ResultState::Status{history,..} if history.revision()==1 && history.entries().is_empty()=>Ok(()),
        _=>Err(Error::Authentication),
    }
}

/// Fingerprint of a namespace, for provisioning. Public, never a proof.
#[cfg(feature = "v12-encrypted-root")]
pub(super) fn offline_fingerprint(slot:usize)->Option<[u8;32]>{slot_ctrl(slot)?.lock().pool_identity}

/// Read the boot area of a custody medium, if this namespace has one. Nothing
/// read here is trusted: the keyring inside authenticates it.
#[cfg(feature = "v12-encrypted-root")]
pub(super) fn read_boot_area(slot:usize)->Result<Option<soso_secrets::boot_root::Area>,soso_secrets::Error>{
    use soso_secrets::{Error,boot_root::{Area,AREA_BLOCKS}};
    let (lease,per_page,start)={
        let Some(ctrl)=slot_ctrl(slot) else{return Ok(None);};
        let mut ctrl=ctrl.lock();
        let (Some(evidence),Some(_))=(ctrl.pool_evidence,ctrl.pool_identity) else{return Ok(None);};
        if ctrl.pool_exclusive || ctrl.averiado || ctrl.nsid!=1 || ctrl.max_req_bytes<4096 ||
            evidence.namespace_lbas!=ctrl.n_lba || !matches!(evidence.lba_bytes,512|4096) ||
            Some(evidence.lba_bytes)!=1u64.checked_shl(ctrl.lba_shift as u32){return Ok(None);}
        #[cfg(feature = "v12-ota")]
        if ctrl.ota_exclusive || ctrl.ota_uncertain{return Ok(None);}
        let per_page=4096/evidence.lba_bytes;
        let Some(start)=(ctrl.n_lba/per_page).checked_sub(AREA_BLOCKS) else{return Ok(None);};
        ctrl.pool_exclusive=true;
        (PoolNamespaceLease{slot},per_page,start)
    };
    let mut bytes=alloc::vec::Vec::new();
    bytes.try_reserve_exact(AREA_BLOCKS as usize*4096).map_err(|_|Error::InvalidContext)?;
    for n in start..start+AREA_BLOCKS{
        let mut page=[0u8;4096];
        lease.read(n*per_page,&mut page).map_err(|_|Error::Authentication)?;
        if n==start && !Area::present(&page){return Ok(None);}
        bytes.extend_from_slice(&page);
    }
    Area::parse(bytes).map(Some)
}

/// The disk of a running root: it can write the pool and the checkpoints of
/// its map and its root. Those of the update history are read-only.
#[cfg(feature = "v12-encrypted-root")]
struct BootRootDisk<'a>(OfflinePrimaryDisk<'a>);
#[cfg(feature = "v12-encrypted-root")]
impl block_dev::BlockDevice for BootRootDisk<'_>{
    fn block_count(&self)->u64{block_dev::BlockDevice::block_count(&self.0)}
    fn read_block(&mut self,n:u64,out:&mut block_dev::Block)->Result<(),block_dev::BlockError>{
        block_dev::BlockDevice::read_block(&mut self.0,n,out)
    }
    fn write_block(&mut self,n:u64,bytes:&block_dev::Block)->Result<(),block_dev::BlockError>{
        let [pool,map]=self.0.profile.geometry.ranges();
        // In the order of `primary_mount::DOMAINS`: the map, then the root.
        let root=(self.0.profile.authorities[1].slot_start,2);
        if ![pool,map,root].iter().any(|&(start,len)|n>=start && n-start<len){
            return Err(block_dev::BlockError::OutOfRange);
        }
        #[cfg(feature="v12-test-encrypted-root")]
        super::encrypted_root::cost::DISK_WRITES.fetch_add(1,core::sync::atomic::Ordering::Relaxed);
        block_dev::BlockDevice::write_block(&mut self.0,n,bytes)
    }
    fn flush(&mut self)->Result<(),block_dev::BlockError>{block_dev::BlockDevice::flush(&mut self.0)}
}

/// Open the encrypted root described by an already unlocked boot area. The
/// two namespaces are chosen by their fingerprints, never by position. Only
/// what a change of the root needs can be written, and never the custody.
#[cfg(feature = "v12-encrypted-root")]
pub(super) fn with_boot_root<C:soso_secrets::encrypted_storage::pooled::primary_mount::Consumer>(
    descriptor:&soso_secrets::boot_root::Descriptor,secrets:soso_secrets::boot_keyring::BootSecrets,
    consumer:&mut C)->Result<C::Output,soso_secrets::Error>{
    use soso_secrets::Error;
    let (profile,media)=(&descriptor.profile,&descriptor.media);
    let find=|device:[u8;32]|(0..MAX_SLOTS).find(|&s|offline_fingerprint(s)==Some(device))
        .ok_or(Error::Authentication);
    let (slot,custody_slot)=(find(profile.device)?,find(media.device)?);
    if slot==custody_slot{return Err(Error::Authentication);}
    let inventory=(descriptor.inventory.inventory.authority.slot_start,2);
    let extra=descriptor.extra_custody_ranges();
    let (payload,per_page)=acquire_offline_primary_extra(slot,profile,Some(inventory))?;
    let (custody,custody_per_page)=acquire_custody_media_extra(custody_slot,media,&extra)?;
    let transport=super::tpm::StorageTransport::acquire()?;
    let mut custody=OfflineCustodyDisk{lease:&custody,media,per_page:custody_per_page,extra:&extra};
    let mut payload=BootRootDisk(OfflinePrimaryDisk{
        lease:&payload,profile,per_page,extra:Some(inventory)});
    descriptor.mount(&mut custody,&mut payload,transport,secrets,consumer)
}
