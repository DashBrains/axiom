//! The block device: binds the first modern VirtIO block PCI function and
//! serves polled, bounded requests from kernel code.
//!
//! - **Binding:** only vendor `0x1af4`, device `0x1042` (modern
//!   virtio-blk), the first one found, which it claims in the registry.
//!   The boot disk sits on another controller (AHCI under
//!   QEMU q35), so it is never bound (D5).
//! - **Writes:** allowed only when the device's ID is `axiom-data`, the
//!   serial the runners give the disposable data disk (D5).
//! - **Polling:** each request waits at most `TIMEOUT_TICKS` timer ticks,
//!   with a poll-count backstop in case the timer is not running. A
//!   timeout resets the device (D3, D4).
//! - **Turn:** requests to the bound disk run in the file system turn.

use core::fmt;

use virtio_blk::{DATA_PAGES, Pages, VirtioBlk, Wait, WaitError};

use super::virtio::{Region, claim, dma_page};
pub(crate) use super::virtio::{SetupError, VIRTIO_VENDOR};
use crate::console;
use crate::filesystem::turn::{DiskState, Target, Turn, owns_disk};
use crate::memory::MemoryError;
use crate::scheduler::{self, clock};

/// Device ID of a modern (non-transitional) virtio-blk device.
pub(crate) const VIRTIO_BLK_MODERN: u16 = 0x1042;
/// The ID that marks a disposable data disk (the write gate, D5).
pub(crate) const DATA_DISK_ID: &[u8] = b"axiom-data";
/// How long one request may take: 10 s at 100 Hz. A flush can wait for the
/// disk of a busy host, and a timeout costs the volume until the next mount.
/// The device tests wait for a disk that cannot answer several times in one
/// boot, so they keep 1 s.
pub(crate) const TIMEOUT_TICKS: u64 = if cfg!(feature = "device-hooks") {
    100
} else {
    1000
};
/// Polls before giving up even if ticks do not advance.
const MAX_POLLS: u64 = 1 << 32;

/// Polls, until `TIMEOUT_TICKS` or `MAX_POLLS` polls are over.
struct Poll {
    end: u64,
    polls: u64,
}

impl Wait for Poll {
    fn vector(&self) -> Option<u16> {
        None
    }

    fn begin(&mut self) -> Result<(), WaitError> {
        *self = Self {
            end: clock::ticks().saturating_add(TIMEOUT_TICKS),
            polls: 0,
        };
        Ok(())
    }

    fn wait(&mut self) -> Result<(), WaitError> {
        self.polls += 1;
        if clock::ticks() >= self.end || self.polls >= MAX_POLLS {
            console::log(format_args!(
                "block: a request timed out, the device is reset\n"
            ));
            return Err(WaitError::Expired);
        }

        core::hint::spin_loop();
        Ok(())
    }
}

/// Why the block layer refused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockError {
    /// No device was bound.
    NoDevice,
    /// A device was found but could not be set up.
    Setup(SetupError),
    /// The device is not the data disk; writes are refused (D5).
    NotWritable,
    /// The caller has been marked while waiting for its turn.
    Ended,
    Driver(virtio_blk::Error),
}

/// What `info` reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Info {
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
    driver: VirtioBlk<Region, Poll>,
    id: [u8; virtio_blk::ID_BYTES],
    writable: bool,
}

// SAFETY: the only non-`Send` parts are the driver's DMA page pointers.
// They are permanent kernel-window addresses (D2), valid in every address
// space (the kernel half is shared, P6), and the driver behind them is
// reached only in the disk turn, by one context at a time.
unsafe impl Send for Block {}

static BLOCK: DiskState<Option<Block>> = DiskState::new(None);

/// Test kernels: every write fails as if the device reported `S_IOERR`,
/// while reads keep working.
#[cfg(any(feature = "test-fat-write", feature = "test-edit"))]
static FAIL_WRITES: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether `id` (NUL-padded) is exactly the data disk's.
pub(crate) fn is_data_disk(id: &[u8; virtio_blk::ID_BYTES]) -> bool {
    id.starts_with(DATA_DISK_ID)
        && id
            .get(DATA_DISK_ID.len()..)
            .is_some_and(|rest| rest.iter().all(|&b| b == 0))
}

/// Finds and binds the block device. Called once by `devices::init`.
pub(super) fn probe() -> Result<Info, BlockError> {
    let function = super::functions()
        .find(|f| f.vendor_id == VIRTIO_VENDOR && f.device_id == VIRTIO_BLK_MODERN)
        .ok_or(BlockError::NoDevice)?;

    let block = bind(function.address)?;
    let info = describe(&block);
    let _turn = Turn::take(Target::Disk).map_err(|_| BlockError::Ended)?;
    BLOCK.with(|bound| *bound = Some(block));

    Ok(info)
}

/// Claims a virtio-blk function and sets up its driver.
fn bind(address: pci::Address) -> Result<Block, BlockError> {
    let regions = claim(address, 8).map_err(BlockError::Setup)?;
    let pages = dma_pages().map_err(|error| BlockError::Setup(SetupError::Memory(error)))?;

    // SAFETY: the pages are fresh DMA pages (zeroed RAM frames mapped into
    // the DMA window), permanent and owned by this driver alone; `phys` is
    // the address the device uses (no IOMMU).
    let mut driver = unsafe { VirtioBlk::new(regions, pages, Poll { end: 0, polls: 0 }) }
        .map_err(BlockError::Driver)?;
    let id = driver.device_id().map_err(BlockError::Driver)?;

    Ok(Block {
        address,
        writable: is_data_disk(&id),
        driver,
        id,
    })
}

/// The driver's permanent DMA pages.
fn dma_pages() -> Result<Pages, MemoryError> {
    let queue = dma_page()?;
    let header = dma_page()?;

    let mut data = [queue; DATA_PAGES];
    for slot in &mut data {
        *slot = dma_page()?;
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
pub(crate) fn info() -> Option<Info> {
    with_block(|block| Ok(describe(block))).ok()
}

fn with_block<R>(f: impl FnOnce(&mut Block) -> Result<R, BlockError>) -> Result<R, BlockError> {
    // File-system requests already own the disk. Shell and diagnostic requests
    // go through the same queue when they address the disk directly.
    let _turn = if owns_disk(scheduler::current_place()) {
        None
    } else {
        Some(Turn::take(Target::Disk).map_err(|_| BlockError::Ended)?)
    };
    BLOCK.with(|block| f(block.as_mut().ok_or(BlockError::NoDevice)?))
}

/// Reads whole sectors (at most `virtio_blk::MAX_SECTORS`).
pub(crate) fn read(sector: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
    with_block(|block| {
        block
            .driver
            .read(sector, buffer)
            .map_err(BlockError::Driver)
    })
}

/// Writes whole sectors; only to the data disk (D5).
pub(crate) fn write(sector: u64, buffer: &[u8]) -> Result<(), BlockError> {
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
            .write(sector, buffer)
            .map_err(BlockError::Driver)
    })
}

/// Makes completed writes durable.
pub(crate) fn flush() -> Result<(), BlockError> {
    with_block(|block| block.driver.flush().map_err(BlockError::Driver))
}

/// Resets and re-initializes the device after a failure.
#[cfg_attr(
    not(feature = "qemu-test"),
    expect(dead_code, reason = "only test kernels reset the device")
)]
pub(crate) fn reinitialize() -> Result<(), BlockError> {
    with_block(|block| block.driver.reinitialize().map_err(BlockError::Driver))
}

/// Makes the device refuse writes, as if it were not the data disk (test
/// kernels: exercises the write gate with the one device QEMU has).
#[cfg(feature = "test-block")]
pub(crate) fn make_read_only() {
    with_block(|block| {
        block.writable = false;
        Ok(())
    })
    .ok();
}

/// Makes the device accept writes, as if it were the data disk (test
/// kernels).
#[cfg(feature = "test-block")]
pub(crate) fn make_writable() {
    with_block(|block| {
        block.writable = true;
        Ok(())
    })
    .ok();
}

/// Makes every write fail until [`restore_writes`] (test kernels).
#[cfg(any(feature = "test-fat-write", feature = "test-edit"))]
pub(crate) fn fail_writes() {
    FAIL_WRITES.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Makes writes work again after [`fail_writes`] (test kernels).
#[cfg(any(feature = "test-fat-write", feature = "test-edit"))]
pub(crate) fn restore_writes() {
    FAIL_WRITES.store(false, core::sync::atomic::Ordering::Relaxed);
}

/// A one-sector request of any type without the range check (test kernels).
#[cfg(feature = "test-block")]
pub(crate) fn raw_read(kind: u32, sector: u64) -> Result<(), BlockError> {
    with_block(|block| {
        block
            .driver
            .raw_read(kind, sector)
            .map_err(BlockError::Driver)
    })
}

/// A one-sector read with a fault injected (test kernels).
#[cfg(any(feature = "test-block", feature = "test-fat"))]
pub(crate) fn faulty_read(sector: u64, fault: virtio_blk::Fault) -> Result<(), BlockError> {
    with_block(|block| {
        block
            .driver
            .faulty_read(sector, fault)
            .map_err(BlockError::Driver)
    })
}

/// The kernel's driver on a disk beside the one that it uses (test kernels).
/// Its memory stays allocated.
#[cfg(feature = "device-hooks")]
pub(crate) struct SpareDisk(Block);

#[cfg(feature = "device-hooks")]
impl SpareDisk {
    pub(crate) fn bind(address: pci::Address) -> Result<Self, BlockError> {
        bind(address).map(Self)
    }

    pub(crate) fn address(&self) -> pci::Address {
        self.0.address
    }

    /// Turns on what a reset turned off, and leaves the device's own state.
    pub(crate) fn enable(&self) -> Result<(), BlockError> {
        super::virtio::enable(self.0.address).map_err(BlockError::Setup)
    }

    pub(crate) fn reinitialize(&mut self) -> Result<(), BlockError> {
        self.0.driver.reinitialize().map_err(BlockError::Driver)
    }

    pub(crate) fn read(&mut self, sector: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.0
            .driver
            .read(sector, buffer)
            .map_err(BlockError::Driver)
    }

    pub(crate) fn write(&mut self, sector: u64, buffer: &[u8]) -> Result<(), BlockError> {
        self.0
            .driver
            .write(sector, buffer)
            .map_err(BlockError::Driver)
    }
}
