//! The block device (M13; ADR 0016): binds the first modern VirtIO block
//! PCI function and serves polled, bounded requests from kernel code.
//!
//! - **Binding:** only vendor `0x1af4`, device `0x1042` (modern
//!   virtio-blk). The boot disk sits on another controller (AHCI under
//!   QEMU q35), so it is never bound (D5).
//! - **Writes:** allowed only when the device's ID is `axiom-data`, the
//!   serial the runners give the disposable data disk (D5).
//! - **Polling:** each request waits at most `TIMEOUT_TICKS` timer ticks,
//!   with a poll-count backstop in case the timer is not running. A
//!   timeout resets the device (D3, D4).
//! - **Locking:** `BLOCK` is held for the whole request. No interrupt
//!   handler takes it, and it is never held across a switch.

use core::fmt;

use pci::ConfigSpace;
use spin::Mutex;
use virtio_blk::{
    CAP_COMMON, CAP_DEVICE, CAP_NOTIFY, Capability, DATA_PAGES, Deadline, Pages, Regions,
    Registers, VirtioBlk,
};

use crate::memory::mmio::{self, MmioRange, MmioRegion};
use crate::memory::{MemoryError, dma};
use crate::scheduler::clock;

/// Vendor and device ID of a modern (non-transitional) virtio-blk device.
pub const VIRTIO_VENDOR: u16 = 0x1af4;
pub const VIRTIO_BLK_MODERN: u16 = 0x1042;
/// The ID that marks a disposable data disk (the write gate, D5).
pub const DATA_DISK_ID: &[u8] = b"axiom-data";
/// How long one request may take: 1 s at 100 Hz.
pub const TIMEOUT_TICKS: u64 = 100;
/// Polls before giving up even if ticks do not advance.
const MAX_POLLS: u64 = 1 << 28;
/// PCI vendor-specific capability ID (VirtIO structures).
const CAP_VENDOR: u8 = 0x09;

/// The kernel's view of the device-register regions.
pub struct Region(MmioRegion);

impl Registers for Region {
    fn read8(&self, offset: usize) -> u8 {
        self.0.read8(offset)
    }
    fn read16(&self, offset: usize) -> u16 {
        self.0.read16(offset)
    }
    fn read32(&self, offset: usize) -> u32 {
        self.0.read32(offset)
    }
    fn write8(&self, offset: usize, value: u8) {
        self.0.write8(offset, value);
    }
    fn write16(&self, offset: usize, value: u16) {
        self.0.write16(offset, value);
    }
    fn write32(&self, offset: usize, value: u32) {
        self.0.write32(offset, value);
    }
    fn size(&self) -> usize {
        self.0.len()
    }
}

/// Expires after `TIMEOUT_TICKS`, or after `MAX_POLLS` polls.
struct TickDeadline {
    end: u64,
    polls: u64,
}

impl TickDeadline {
    fn new() -> Self {
        Self {
            end: clock::ticks().saturating_add(TIMEOUT_TICKS),
            polls: 0,
        }
    }
}

impl Deadline for TickDeadline {
    fn expired(&mut self) -> bool {
        self.polls += 1;
        clock::ticks() >= self.end || self.polls >= MAX_POLLS
    }
}

/// Why the block layer refused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    /// No device was bound.
    NoDevice,
    /// A device was found but could not be set up.
    Setup(SetupError),
    /// The device is not the data disk; writes are refused (D5).
    #[cfg_attr(
        not(feature = "qemu-test"),
        allow(dead_code, reason = "made by `write`")
    )]
    NotWritable,
    Driver(virtio_blk::Error),
}

/// Why binding failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupError {
    /// A required VirtIO capability is missing or malformed.
    Capability,
    /// A BAR could not be decoded, is not memory, or a region lies outside
    /// it.
    Bar,
    Memory(MemoryError),
}

/// What `info` reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub address: pci::Address,
    pub capacity: u64,
    pub id: [u8; virtio_blk::ID_BYTES],
    pub writable: bool,
    pub read_only: bool,
    pub flush: bool,
    pub queue_size: u16,
    pub requests: u64,
    pub failed: bool,
}

impl Info {
    fn id_text(&self) -> &str {
        let end = self
            .id
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.id.len());
        core::str::from_utf8(self.id.get(..end).unwrap_or(&[])).unwrap_or("?")
    }
}

impl fmt::Display for Info {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pci::Address {
            bus,
            device,
            function,
        } = self.address;
        write!(
            f,
            "virtio-blk at {bus:02x}:{device:02x}.{function}, {} sectors, id \"{}\", {}{}, queue {}, {} requests{}",
            self.capacity,
            self.id_text(),
            match (self.writable, self.read_only) {
                (_, true) => "read-only device",
                (true, false) => "writable",
                (false, false) => "read-only to the kernel",
            },
            if self.flush { ", flush" } else { "" },
            self.queue_size,
            self.requests,
            if self.failed { ", failed" } else { "" },
        )
    }
}

struct Block {
    address: pci::Address,
    driver: VirtioBlk<Region>,
    id: [u8; virtio_blk::ID_BYTES],
    writable: bool,
}

// SAFETY: the only non-`Send` parts are the driver's DMA page pointers.
// They are permanent kernel-window addresses (D2), valid in every address
// space (the kernel half is shared, P6), and the driver behind them is
// reached only through the `BLOCK` lock, by one context at a time.
unsafe impl Send for Block {}

static BLOCK: Mutex<Option<Block>> = Mutex::new(None);

/// Test kernels: every write fails as if the device reported `S_IOERR`,
/// while reads keep working.
#[cfg(any(feature = "test-fat-write", feature = "test-edit"))]
static FAIL_WRITES: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether `id` (NUL-padded) is exactly the data disk's.
pub fn is_data_disk(id: &[u8; virtio_blk::ID_BYTES]) -> bool {
    id.starts_with(DATA_DISK_ID)
        && id
            .get(DATA_DISK_ID.len()..)
            .is_some_and(|rest| rest.iter().all(|&b| b == 0))
}

/// Finds and binds the block device. Called once by `devices::init`.
pub(super) fn probe() -> Result<Info, BlockError> {
    let (functions, count) = super::functions();
    let function = functions
        .iter()
        .take(count)
        .flatten()
        .find(|f| f.vendor_id == VIRTIO_VENDOR && f.device_id == VIRTIO_BLK_MODERN)
        .copied()
        .ok_or(BlockError::NoDevice)?;
    let regions = super::with_config(|config| regions(config, function.address))
        .ok_or(BlockError::NoDevice)?
        .map_err(BlockError::Setup)?;
    let pages = dma_pages().map_err(|error| BlockError::Setup(SetupError::Memory(error)))?;
    // SAFETY: the pages are fresh DMA pages (zeroed RAM frames mapped into
    // the DMA window), permanent and owned by this driver alone; `phys` is
    // the address the device uses (no IOMMU).
    let mut driver = unsafe { VirtioBlk::new(regions, pages) }.map_err(BlockError::Driver)?;
    let id = driver
        .device_id(&mut TickDeadline::new())
        .map_err(BlockError::Driver)?;
    let block = Block {
        address: function.address,
        writable: is_data_disk(&id),
        driver,
        id,
    };
    let info = describe(&block);
    *BLOCK.lock() = Some(block);
    Ok(info)
}

/// Enables the function and maps the regions its VirtIO capabilities name.
fn regions(
    config: &mut crate::arch::PciConfig,
    address: pci::Address,
) -> Result<Regions<Region>, SetupError> {
    let command = pci::command(config, address);
    pci::set_command(
        config,
        address,
        (command | pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER | pci::COMMAND_INTX_DISABLE)
            & !pci::COMMAND_IO,
    );
    let mut list = [pci::Capability { id: 0, offset: 0 }; pci::MAX_CAPABILITIES];
    let count = pci::capabilities(config, address, &mut list);
    let mut found: [Option<Capability>; 5] = [None; 5];
    for capability in list.iter().take(count).filter(|c| c.id == CAP_VENDOR) {
        // The structure is 20 bytes; it must fit in configuration space.
        if usize::from(capability.offset) + 20 > 256 {
            continue;
        }
        let dwords: [u32; 5] =
            core::array::from_fn(|i| config.read32(address, capability.offset + 4 * i as u8));
        if let Some(parsed) = Capability::parse(dwords)
            && let Some(slot) = found.get_mut(usize::from(parsed.cfg_type))
            && slot.is_none()
        {
            *slot = Some(parsed);
        }
    }
    let [Some(common), Some(notify), Some(device)] = [CAP_COMMON, CAP_NOTIFY, CAP_DEVICE]
        .map(|kind| found.get(usize::from(kind)).copied().flatten())
    else {
        return Err(SetupError::Capability);
    };
    let mut mapped: [Option<(MmioRange, u64)>; pci::BAR_COUNT as usize] = [None; 6];
    let mut region = |capability: Capability, minimum: usize| -> Result<Region, SetupError> {
        let slot = mapped
            .get_mut(usize::from(capability.bar))
            .ok_or(SetupError::Bar)?;
        if slot.is_none() {
            let pci::Bar::Memory { base, size, .. } =
                pci::bar(config, address, capability.bar).map_err(|_| SetupError::Bar)?
            else {
                return Err(SetupError::Bar);
            };
            let range = mmio::map(base, size).map_err(SetupError::Memory)?;
            *slot = Some((range, size));
        }
        let (range, size) = slot.ok_or(SetupError::Bar)?;
        let (offset, len) = capability.region_in(size, minimum).ok_or(SetupError::Bar)?;
        range.region(offset, len).map(Region).ok_or(SetupError::Bar)
    };
    Ok(Regions {
        common: region(common, virtio_blk::common::LENGTH)?,
        notify: region(notify, 2)?,
        notify_multiplier: notify.notify_multiplier,
        device: region(device, 8)?,
    })
}

/// The driver's permanent DMA pages.
fn dma_pages() -> Result<Pages, MemoryError> {
    let page = || {
        dma::allocate().map(|page| virtio_blk::DmaPage {
            virt: core::ptr::with_exposed_provenance_mut(page.virt as usize),
            phys: page.phys,
        })
    };
    let queue = page()?;
    let header = page()?;
    let mut data = [queue; DATA_PAGES];
    for slot in &mut data {
        *slot = page()?;
    }
    Ok(Pages {
        queue,
        header,
        data,
    })
}

fn describe(block: &Block) -> Info {
    Info {
        address: block.address,
        capacity: block.driver.capacity(),
        id: block.id,
        writable: block.writable,
        read_only: block.driver.read_only(),
        flush: block.driver.supports_flush(),
        queue_size: block.driver.queue_size(),
        requests: block.driver.requests(),
        failed: block.driver.failed(),
    }
}

/// The bound device, if any.
pub fn info() -> Option<Info> {
    BLOCK.lock().as_ref().map(describe)
}

fn with_block<R>(f: impl FnOnce(&mut Block) -> Result<R, BlockError>) -> Result<R, BlockError> {
    let mut block = BLOCK.lock();
    f(block.as_mut().ok_or(BlockError::NoDevice)?)
}

/// Reads whole sectors (at most `virtio_blk::MAX_SECTORS`).
pub fn read(sector: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
    with_block(|block| {
        block
            .driver
            .read(sector, buffer, &mut TickDeadline::new())
            .map_err(BlockError::Driver)
    })
}

/// Writes whole sectors; only to the data disk (D5).
pub fn write(sector: u64, buffer: &[u8]) -> Result<(), BlockError> {
    with_block(|block| {
        if !block.writable {
            return Err(BlockError::NotWritable);
        }
        #[cfg(any(feature = "test-fat-write", feature = "test-edit"))]
        if FAIL_WRITES.load(core::sync::atomic::Ordering::Relaxed) {
            return Err(BlockError::Driver(virtio_blk::Error::IoError));
        }
        block
            .driver
            .write(sector, buffer, &mut TickDeadline::new())
            .map_err(BlockError::Driver)
    })
}

/// Makes completed writes durable.
pub fn flush() -> Result<(), BlockError> {
    with_block(|block| {
        block
            .driver
            .flush(&mut TickDeadline::new())
            .map_err(BlockError::Driver)
    })
}

/// Resets and re-initializes the device after a failure.
#[cfg_attr(not(feature = "qemu-test"), allow(dead_code))]
pub fn reinitialize() -> Result<(), BlockError> {
    with_block(|block| block.driver.reinitialize().map_err(BlockError::Driver))
}

/// Overrides the data-disk decision (test kernels: exercises the write
/// gate with the one device QEMU has).
#[cfg(feature = "test-block")]
pub fn set_writable(writable: bool) {
    if let Some(block) = BLOCK.lock().as_mut() {
        block.writable = writable;
    }
}

/// Makes every write fail, or work again (test kernels).
#[cfg(any(feature = "test-fat-write", feature = "test-edit"))]
pub fn fail_writes(fail: bool) {
    FAIL_WRITES.store(fail, core::sync::atomic::Ordering::Relaxed);
}

/// A request of any type without the range check (test kernels).
#[cfg(feature = "test-block")]
pub fn raw_read(kind: u32, sector: u64, sectors: usize) -> Result<(), BlockError> {
    with_block(|block| {
        block
            .driver
            .raw_read(kind, sector, sectors, &mut TickDeadline::new())
            .map_err(BlockError::Driver)
    })
}

/// A one-sector read with a fault injected (test kernels).
#[cfg(any(feature = "test-block", feature = "test-fat"))]
pub fn faulty_read(sector: u64, fault: virtio_blk::Fault) -> Result<(), BlockError> {
    with_block(|block| {
        block
            .driver
            .faulty_read(sector, fault, &mut TickDeadline::new())
            .map_err(BlockError::Driver)
    })
}
