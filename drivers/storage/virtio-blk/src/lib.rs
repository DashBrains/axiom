//! VirtIO 1.x block driver core (M13; ADR 0016): the modern PCI transport,
//! one split virtqueue, and validated, bounded requests.
//!
//! - **Transport:** the platform maps the device's capability regions and
//!   hands them over as [`Registers`] (volatile MMIO in the kernel, a
//!   simulated device in the host tests). Interrupts are not used; requests
//!   are polled against a caller-supplied [`Deadline`].
//! - **Memory:** the driver owns a fixed set of DMA pages ([`Pages`]): one
//!   holds the descriptor table and both rings, one the request header and
//!   status byte, and the rest bounce data. Caller buffers are copied in and
//!   out, so the device only ever sees driver-owned memory.
//! - **One request at a time:** a chain of header, data pages, and status.
//!   The device's completion is untrusted: the used index must advance by
//!   exactly one, the element must name the chain, its length must not
//!   exceed what the device was allowed to write (and must cover all of it
//!   on success), and the status byte must be a known value.
//! - **Failure:** a timeout or a malformed completion resets the device,
//!   which stops it from touching the pages. The driver then refuses
//!   requests (`Failed`) until [`VirtioBlk::reinitialize`] succeeds.

#![cfg_attr(not(test), no_std)]

use core::sync::atomic::{Ordering, fence};

/// Bytes per sector (the unit of `capacity` and of request offsets).
pub const SECTOR_SIZE: usize = 512;
/// Bytes per DMA page.
pub const PAGE_SIZE: usize = 4096;
/// Data bounce pages: the largest transfer is `DATA_PAGES * PAGE_SIZE`.
pub const DATA_PAGES: usize = 8;
/// Largest transfer, in sectors.
pub const MAX_SECTORS: u64 = (DATA_PAGES * PAGE_SIZE / SECTOR_SIZE) as u64;
/// Queue entries the driver uses (at most the device maximum).
pub const QUEUE_SIZE: u16 = 64;
/// Descriptors in the longest chain: header, data pages, status.
const CHAIN: u16 = 2 + DATA_PAGES as u16;
/// Bytes in a device ID string.
pub const ID_BYTES: usize = 20;

/// Feature bits.
pub const F_RO: u64 = 1 << 5;
pub const F_FLUSH: u64 = 1 << 9;
pub const F_VERSION_1: u64 = 1 << 32;
/// Every feature the driver may accept.
const SUPPORTED: u64 = F_RO | F_FLUSH | F_VERSION_1;

/// Device status bits.
pub const STATUS_ACKNOWLEDGE: u8 = 1;
pub const STATUS_DRIVER: u8 = 2;
pub const STATUS_DRIVER_OK: u8 = 4;
pub const STATUS_FEATURES_OK: u8 = 8;
pub const STATUS_NEEDS_RESET: u8 = 64;
pub const STATUS_FAILED: u8 = 128;

/// Request types.
pub const T_IN: u32 = 0;
pub const T_OUT: u32 = 1;
pub const T_FLUSH: u32 = 4;
pub const T_GET_ID: u32 = 8;

/// Request status values.
pub const S_OK: u8 = 0;
pub const S_IOERR: u8 = 1;
pub const S_UNSUPP: u8 = 2;

/// Common configuration register offsets (VirtIO 1.x §4.1.4.3).
pub mod common {
    pub const DEVICE_FEATURE_SELECT: usize = 0;
    pub const DEVICE_FEATURE: usize = 4;
    pub const DRIVER_FEATURE_SELECT: usize = 8;
    pub const DRIVER_FEATURE: usize = 12;
    pub const NUM_QUEUES: usize = 18;
    pub const DEVICE_STATUS: usize = 20;
    pub const CONFIG_GENERATION: usize = 21;
    pub const QUEUE_SELECT: usize = 22;
    pub const QUEUE_SIZE: usize = 24;
    pub const QUEUE_ENABLE: usize = 28;
    pub const QUEUE_NOTIFY_OFF: usize = 30;
    pub const QUEUE_DESC: usize = 32;
    pub const QUEUE_DRIVER: usize = 40;
    pub const QUEUE_DEVICE: usize = 48;
    /// Bytes a common configuration region must have.
    pub const LENGTH: usize = 56;
}

/// Queue-page layout: descriptor table, available ring, used ring.
const DESC: usize = 0;
const AVAIL: usize = 1024;
const USED: usize = 2048;
/// Header-page layout: request header, then the status byte.
const HEADER: usize = 0;
const STATUS: usize = 512;
/// Descriptor flags.
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
/// Bound on polls of `device_status` after a reset.
const RESET_POLLS: usize = 1_000_000;
/// Bound on retries of a torn device-config read.
const CONFIG_RETRIES: usize = 16;

/// Register access to one mapped capability region. Offsets are relative
/// to the region and within its length; implementations perform volatile,
/// naturally aligned accesses of exactly the given width.
pub trait Registers {
    fn read8(&self, offset: usize) -> u8;
    fn read16(&self, offset: usize) -> u16;
    fn read32(&self, offset: usize) -> u32;
    fn write8(&self, offset: usize, value: u8);
    fn write16(&self, offset: usize, value: u16);
    fn write32(&self, offset: usize, value: u32);
    /// The region's size in bytes.
    fn size(&self) -> usize;
}

/// The mapped regions the driver uses (the ISR region is not: no
/// interrupts).
pub struct Regions<R> {
    pub common: R,
    pub notify: R,
    /// `notify_off_multiplier` from the notify capability.
    pub notify_multiplier: u32,
    pub device: R,
}

/// A VirtIO PCI capability (VirtIO 1.x §4.1.4), as read from configuration
/// space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub cfg_type: u8,
    pub bar: u8,
    pub offset: u32,
    pub length: u32,
    /// Only for the notify capability.
    pub notify_multiplier: u32,
}

pub const CAP_COMMON: u8 = 1;
pub const CAP_NOTIFY: u8 = 2;
pub const CAP_ISR: u8 = 3;
pub const CAP_DEVICE: u8 = 4;

impl Capability {
    /// Decodes the capability's dwords (`dwords[0]` at the capability's
    /// offset). Returns `None` for a non-vendor capability, a too-short
    /// one, or a BAR index above 5.
    pub fn parse(dwords: [u32; 5]) -> Option<Self> {
        let [first, second, offset, length, multiplier] = dwords;
        let vendor = first as u8;
        let cap_len = (first >> 16) as u8;
        let cfg_type = (first >> 24) as u8;
        let bar = second as u8;
        if vendor != 0x09 || cap_len < 16 || bar > 5 {
            return None;
        }
        if cfg_type == CAP_NOTIFY && cap_len < 20 {
            return None;
        }
        Some(Self {
            cfg_type,
            bar,
            offset,
            length,
            notify_multiplier: if cfg_type == CAP_NOTIFY {
                multiplier
            } else {
                0
            },
        })
    }

    /// The region `[offset, offset + length)` if it lies inside a BAR of
    /// `bar_size` bytes and is at least `minimum` bytes long.
    pub fn region_in(&self, bar_size: u64, minimum: usize) -> Option<(u64, usize)> {
        let end = u64::from(self.offset).checked_add(u64::from(self.length))?;
        if end > bar_size || (self.length as usize) < minimum {
            return None;
        }
        Some((u64::from(self.offset), self.length as usize))
    }
}

/// One 4 KiB DMA page: its address for the driver and for the device.
#[derive(Clone, Copy, Debug)]
pub struct DmaPage {
    pub virt: *mut u8,
    pub phys: u64,
}

/// The driver's DMA memory.
pub struct Pages {
    /// Descriptor table and rings.
    pub queue: DmaPage,
    /// Request header and status byte.
    pub header: DmaPage,
    /// Data bounce buffers.
    pub data: [DmaPage; DATA_PAGES],
}

/// When a polled request gives up.
pub trait Deadline {
    fn expired(&mut self) -> bool;
}

/// Why initialization or a request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A region is too small, or the notify location falls outside its
    /// region.
    BadRegion,
    /// The device did not finish a reset.
    ResetTimeout,
    /// The device lacks `VIRTIO_F_VERSION_1` (a legacy-only device).
    NotModern,
    /// The device refused the negotiated features.
    FeaturesRejected,
    /// Queue 0 is missing, or too small for one request chain.
    BadQueue,
    /// The device configuration kept changing while being read.
    UnstableConfig,
    /// The device reported `NEEDS_RESET` or `FAILED` during setup.
    DeviceFailed,
    /// The sector range is outside the device.
    OutOfRange,
    /// The buffer is empty, not a whole number of sectors, or longer than
    /// `MAX_SECTORS`.
    BadLength,
    /// The device is read-only.
    ReadOnly,
    /// The device does not support this request (flush not offered).
    Unsupported,
    /// The device did not complete the request in time; it was reset.
    Timeout,
    /// The device completed the request with `S_IOERR`.
    IoError,
    /// The device completed the request with `S_UNSUPP`.
    DeviceUnsupported,
    /// The completion broke the protocol; the device was reset.
    Malformed(Malformed),
    /// An earlier timeout or malformed completion reset the device;
    /// `reinitialize` first.
    Failed,
}

/// How a completion broke the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Malformed {
    /// The used index advanced by more than one.
    UsedIndex,
    /// The used element names another descriptor chain.
    UsedId,
    /// The used length exceeds what the device was allowed to write, is 0,
    /// or falls short of it on success.
    UsedLength,
    /// The status byte is not `S_OK`, `S_IOERR`, or `S_UNSUPP`.
    Status,
}

/// Fault injection for kernel tests (reachable only with the `testing`
/// feature).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Queue the request but never notify the device.
    NoNotify,
    /// Instead of notifying, write a used element naming the wrong chain.
    BogusCompletion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ready,
    Failed,
}

/// Which way data moves.
#[derive(Clone, Copy)]
enum Direction {
    None,
    /// Device reads `len` bytes from the bounce pages.
    ToDevice(usize),
    /// Device writes `len` bytes into the bounce pages.
    FromDevice(usize),
}

/// The driver.
pub struct VirtioBlk<R: Registers> {
    regions: Regions<R>,
    pages: Pages,
    notify_offset: usize,
    queue_size: u16,
    features: u64,
    capacity: u64,
    avail_idx: u16,
    last_used: u16,
    state: State,
    requests: u64,
}

impl<R: Registers> VirtioBlk<R> {
    /// Resets and initializes the device.
    ///
    /// # Safety
    ///
    /// Every page in `pages` must be a distinct, mapped, 4 KiB-aligned page
    /// that the driver owns exclusively for its whole lifetime, and its
    /// `phys` must be the address the device uses to reach the same memory.
    pub unsafe fn new(regions: Regions<R>, pages: Pages) -> Result<Self, Error> {
        if regions.common.size() < common::LENGTH || regions.device.size() < 8 {
            return Err(Error::BadRegion);
        }
        let mut driver = Self {
            regions,
            pages,
            notify_offset: 0,
            queue_size: 0,
            features: 0,
            capacity: 0,
            avail_idx: 0,
            last_used: 0,
            state: State::Failed,
            requests: 0,
        };
        driver.initialize()?;
        Ok(driver)
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn read_only(&self) -> bool {
        self.features & F_RO != 0
    }

    pub fn supports_flush(&self) -> bool {
        self.features & F_FLUSH != 0
    }

    pub fn queue_size(&self) -> u16 {
        self.queue_size
    }

    /// Requests handed to the device since creation.
    pub fn requests(&self) -> u64 {
        self.requests
    }

    /// Whether a timeout or malformed completion reset the device.
    pub fn failed(&self) -> bool {
        self.state == State::Failed
    }

    /// Resets the device and sets it up again (after `Failed`).
    pub fn reinitialize(&mut self) -> Result<(), Error> {
        self.initialize()
    }

    /// Reads whole sectors starting at `sector` into `buffer`.
    pub fn read(
        &mut self,
        sector: u64,
        buffer: &mut [u8],
        deadline: &mut impl Deadline,
    ) -> Result<(), Error> {
        self.check_range(sector, buffer.len())?;
        self.request(T_IN, sector, Direction::FromDevice(buffer.len()), deadline)?;
        self.copy_out(buffer);
        Ok(())
    }

    /// Writes whole sectors from `buffer` starting at `sector`.
    pub fn write(
        &mut self,
        sector: u64,
        buffer: &[u8],
        deadline: &mut impl Deadline,
    ) -> Result<(), Error> {
        if self.read_only() {
            return Err(Error::ReadOnly);
        }
        self.check_range(sector, buffer.len())?;
        self.copy_in(buffer);
        self.request(T_OUT, sector, Direction::ToDevice(buffer.len()), deadline)
    }

    /// Asks the device to make completed writes durable.
    pub fn flush(&mut self, deadline: &mut impl Deadline) -> Result<(), Error> {
        if !self.supports_flush() {
            return Err(Error::Unsupported);
        }
        self.request(T_FLUSH, 0, Direction::None, deadline)
    }

    /// The device's ID string (up to 20 bytes, NUL-padded).
    pub fn device_id(&mut self, deadline: &mut impl Deadline) -> Result<[u8; ID_BYTES], Error> {
        self.request(T_GET_ID, 0, Direction::FromDevice(ID_BYTES), deadline)?;
        let mut id = [0u8; ID_BYTES];
        self.copy_out(&mut id);
        Ok(id)
    }

    /// A request of any type, without the range check (kernel tests: makes
    /// the device itself report errors).
    #[cfg(any(test, feature = "testing"))]
    pub fn raw_read(
        &mut self,
        kind: u32,
        sector: u64,
        sectors: usize,
        deadline: &mut impl Deadline,
    ) -> Result<(), Error> {
        let len = sectors * SECTOR_SIZE;
        if len == 0 || len > DATA_PAGES * PAGE_SIZE {
            return Err(Error::BadLength);
        }
        self.request(kind, sector, Direction::FromDevice(len), deadline)
    }

    /// A one-sector read at `sector` with a fault injected.
    #[cfg(any(test, feature = "testing"))]
    pub fn faulty_read(
        &mut self,
        sector: u64,
        fault: Fault,
        deadline: &mut impl Deadline,
    ) -> Result<(), Error> {
        self.check_range(sector, SECTOR_SIZE)?;
        self.request_with(
            T_IN,
            sector,
            Direction::FromDevice(SECTOR_SIZE),
            deadline,
            Some(fault),
        )
    }

    fn check_range(&self, sector: u64, len: usize) -> Result<(), Error> {
        if len == 0 || !len.is_multiple_of(SECTOR_SIZE) || len > DATA_PAGES * PAGE_SIZE {
            return Err(Error::BadLength);
        }
        let end = sector
            .checked_add((len / SECTOR_SIZE) as u64)
            .ok_or(Error::OutOfRange)?;
        if end > self.capacity {
            return Err(Error::OutOfRange);
        }
        Ok(())
    }

    // --- device setup --------------------------------------------------

    fn status(&self) -> u8 {
        self.regions.common.read8(common::DEVICE_STATUS)
    }

    fn set_status(&self, value: u8) {
        self.regions.common.write8(common::DEVICE_STATUS, value);
    }

    /// Writes 0 to the status and waits for the device to finish its
    /// reset; after this the device no longer touches the queues.
    fn reset(&mut self) -> Result<(), Error> {
        self.state = State::Failed;
        self.set_status(0);
        for _ in 0..RESET_POLLS {
            if self.status() == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::ResetTimeout)
    }

    fn initialize(&mut self) -> Result<(), Error> {
        self.reset()?;
        let result = self.setup();
        if result.is_err() {
            // Tell the device we gave up; it stops using the queues.
            self.set_status(self.status() | STATUS_FAILED);
        }
        result
    }

    fn setup(&mut self) -> Result<(), Error> {
        let common = &self.regions.common;
        self.set_status(STATUS_ACKNOWLEDGE);
        self.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER);

        common.write32(common::DEVICE_FEATURE_SELECT, 0);
        let low = common.read32(common::DEVICE_FEATURE);
        common.write32(common::DEVICE_FEATURE_SELECT, 1);
        let high = common.read32(common::DEVICE_FEATURE);
        let offered = (u64::from(high) << 32) | u64::from(low);
        if offered & F_VERSION_1 == 0 {
            return Err(Error::NotModern);
        }
        let features = offered & SUPPORTED;
        common.write32(common::DRIVER_FEATURE_SELECT, 0);
        common.write32(common::DRIVER_FEATURE, features as u32);
        common.write32(common::DRIVER_FEATURE_SELECT, 1);
        common.write32(common::DRIVER_FEATURE, (features >> 32) as u32);
        let status = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK;
        self.set_status(status);
        if self.status() & STATUS_FEATURES_OK == 0 {
            return Err(Error::FeaturesRejected);
        }

        if common.read16(common::NUM_QUEUES) == 0 {
            return Err(Error::BadQueue);
        }
        common.write16(common::QUEUE_SELECT, 0);
        let maximum = common.read16(common::QUEUE_SIZE);
        // The largest power of two within both limits.
        let size = match maximum.min(QUEUE_SIZE) {
            0 => return Err(Error::BadQueue),
            limit => 1u16 << (15 - limit.leading_zeros()),
        };
        if size < CHAIN {
            return Err(Error::BadQueue);
        }
        let notify = usize::from(common.read16(common::QUEUE_NOTIFY_OFF))
            .checked_mul(self.regions.notify_multiplier as usize)
            .filter(|&offset| {
                offset
                    .checked_add(2)
                    .is_some_and(|end| end <= self.regions.notify.size())
            })
            .ok_or(Error::BadRegion)?;
        zero(self.pages.queue);
        let queue = self.pages.queue.phys;
        common.write16(common::QUEUE_SIZE, size);
        write64(common, common::QUEUE_DESC, queue + DESC as u64);
        write64(common, common::QUEUE_DRIVER, queue + AVAIL as u64);
        write64(common, common::QUEUE_DEVICE, queue + USED as u64);
        common.write16(common::QUEUE_ENABLE, 1);

        let capacity = self.read_capacity()?;
        self.set_status(status | STATUS_DRIVER_OK);
        if self.status() & (STATUS_NEEDS_RESET | STATUS_FAILED) != 0 {
            return Err(Error::DeviceFailed);
        }
        self.notify_offset = notify;
        self.queue_size = size;
        self.features = features;
        self.capacity = capacity;
        self.avail_idx = 0;
        self.last_used = 0;
        self.state = State::Ready;
        Ok(())
    }

    /// Reads the 64-bit capacity, retrying while the config generation
    /// changes underneath.
    fn read_capacity(&self) -> Result<u64, Error> {
        let common = &self.regions.common;
        let device = &self.regions.device;
        for _ in 0..CONFIG_RETRIES {
            let before = common.read8(common::CONFIG_GENERATION);
            let low = device.read32(0);
            let high = device.read32(4);
            if common.read8(common::CONFIG_GENERATION) == before {
                return Ok((u64::from(high) << 32) | u64::from(low));
            }
        }
        Err(Error::UnstableConfig)
    }

    // --- requests ------------------------------------------------------

    fn request(
        &mut self,
        kind: u32,
        sector: u64,
        direction: Direction,
        deadline: &mut impl Deadline,
    ) -> Result<(), Error> {
        self.request_with(kind, sector, direction, deadline, None)
    }

    fn request_with(
        &mut self,
        kind: u32,
        sector: u64,
        direction: Direction,
        deadline: &mut impl Deadline,
        fault: Option<Fault>,
    ) -> Result<(), Error> {
        if self.state != State::Ready {
            return Err(Error::Failed);
        }
        let header = self.pages.header;
        put32(header, HEADER, kind);
        put32(header, HEADER + 4, 0);
        put64(header, HEADER + 8, sector);
        // A value the device never writes, so an untouched byte is caught.
        put8(header, STATUS, 0xff);

        let (data_len, device_writes) = match direction {
            Direction::None => (0, false),
            Direction::ToDevice(len) => (len, false),
            Direction::FromDevice(len) => (len, true),
        };
        let mut index = 0u16;
        self.descriptor(index, header.phys + HEADER as u64, 16, DESC_NEXT, index + 1);
        index += 1;
        let mut remaining = data_len;
        for page in self.pages.data {
            if remaining == 0 {
                break;
            }
            let chunk = remaining.min(PAGE_SIZE);
            let flags = DESC_NEXT | if device_writes { DESC_WRITE } else { 0 };
            self.descriptor(index, page.phys, chunk as u32, flags, index + 1);
            index += 1;
            remaining -= chunk;
        }
        self.descriptor(index, header.phys + STATUS as u64, 1, DESC_WRITE, 0);
        let expected_len = if device_writes { data_len + 1 } else { 1 };

        // Publish the chain (head 0), then the index, then notify.
        let queue = self.pages.queue;
        let slot = AVAIL + 4 + 2 * usize::from(self.avail_idx % self.queue_size);
        put16(queue, slot, 0);
        fence(Ordering::SeqCst);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        put16(queue, AVAIL + 2, self.avail_idx);
        fence(Ordering::SeqCst);
        self.requests += 1;

        match fault {
            None => self.notify(),
            Some(Fault::NoNotify) => {}
            Some(Fault::BogusCompletion) => {
                // Play a broken device: complete a chain that does not exist.
                let used = USED + 4 + 8 * usize::from(self.last_used % self.queue_size);
                put32(queue, used, u32::from(self.queue_size) + 7);
                put32(queue, used + 4, expected_len as u32);
                fence(Ordering::SeqCst);
                put16(queue, USED + 2, self.last_used.wrapping_add(1));
            }
        }

        loop {
            let used_idx = get16(queue, USED + 2);
            if used_idx != self.last_used {
                break;
            }
            if deadline.expired() {
                let _ = self.reset();
                return Err(Error::Timeout);
            }
            core::hint::spin_loop();
        }
        fence(Ordering::SeqCst);
        let used_idx = get16(queue, USED + 2);
        if used_idx.wrapping_sub(self.last_used) != 1 {
            return Err(self.malformed(Malformed::UsedIndex));
        }
        let element = USED + 4 + 8 * usize::from(self.last_used % self.queue_size);
        let id = get32(queue, element);
        let len = get32(queue, element + 4) as usize;
        self.last_used = used_idx;
        if id != 0 {
            return Err(self.malformed(Malformed::UsedId));
        }
        // Never more than the device was allowed to write, and at least the
        // status byte. A failed request may report fewer bytes (devices
        // differ); a successful one must report all of them.
        if len == 0 || len > expected_len {
            return Err(self.malformed(Malformed::UsedLength));
        }
        match get8(header, STATUS) {
            S_OK if len == expected_len => Ok(()),
            S_OK => Err(self.malformed(Malformed::UsedLength)),
            S_IOERR => Err(Error::IoError),
            S_UNSUPP => Err(Error::DeviceUnsupported),
            _ => Err(self.malformed(Malformed::Status)),
        }
    }

    fn malformed(&mut self, kind: Malformed) -> Error {
        let _ = self.reset();
        Error::Malformed(kind)
    }

    fn notify(&self) {
        self.regions.notify.write16(self.notify_offset, 0);
    }

    fn descriptor(&self, index: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let at = DESC + 16 * usize::from(index);
        let queue = self.pages.queue;
        put64(queue, at, addr);
        put32(queue, at + 8, len);
        put16(queue, at + 12, flags);
        put16(
            queue,
            at + 14,
            if flags & DESC_NEXT != 0 { next } else { 0 },
        );
    }

    fn copy_in(&self, buffer: &[u8]) {
        for (page, chunk) in self.pages.data.iter().zip(buffer.chunks(PAGE_SIZE)) {
            for (offset, &byte) in chunk.iter().enumerate() {
                put8(*page, offset, byte);
            }
        }
    }

    fn copy_out(&self, buffer: &mut [u8]) {
        for (page, chunk) in self.pages.data.iter().zip(buffer.chunks_mut(PAGE_SIZE)) {
            for (offset, byte) in chunk.iter_mut().enumerate() {
                *byte = get8(*page, offset);
            }
        }
    }
}

fn write64(registers: &impl Registers, offset: usize, value: u64) {
    registers.write32(offset, value as u32);
    registers.write32(offset + 4, (value >> 32) as u32);
}

// Volatile access to driver-owned DMA pages. Offsets are constants or
// derived from the queue size (at most 64) and stay inside the page; the
// `debug_assert`s document that.

fn at<T>(page: DmaPage, offset: usize) -> *mut T {
    debug_assert!(offset + core::mem::size_of::<T>() <= PAGE_SIZE);
    debug_assert!(offset.is_multiple_of(core::mem::align_of::<T>()));
    page.virt.wrapping_add(offset).cast()
}

macro_rules! accessors {
    ($get:ident, $put:ident, $ty:ty) => {
        fn $get(page: DmaPage, offset: usize) -> $ty {
            // SAFETY: `new`'s contract makes `page` a mapped page the driver
            // owns; `offset` keeps the access inside it and aligned.
            unsafe { core::ptr::read_volatile(at::<$ty>(page, offset)) }
        }

        fn $put(page: DmaPage, offset: usize, value: $ty) {
            // SAFETY: as for the read above; the device may read the page,
            // which is why the access is volatile.
            unsafe { core::ptr::write_volatile(at::<$ty>(page, offset), value) }
        }
    };
}

accessors!(get8, put8, u8);
accessors!(get16, put16, u16);
accessors!(get32, put32, u32);

fn put64(page: DmaPage, offset: usize, value: u64) {
    // SAFETY: as for the accessors above.
    unsafe { core::ptr::write_volatile(at::<u64>(page, offset), value) }
}

fn zero(page: DmaPage) {
    for offset in (0..PAGE_SIZE).step_by(8) {
        put64(page, offset, 0);
    }
}

#[cfg(test)]
mod tests;
