//! The parts of a VirtIO 1.x driver that do not depend on the device (M19;
//! ADR 0016, ADR 0022): the modern PCI transport and the split virtqueue,
//! shared by `virtio-blk` and `virtio-net`.
//!
//! - **Transport:** the platform maps the device's capability regions and
//!   hands them over as [`Registers`] (volatile MMIO in the kernel, a
//!   simulated device in host tests). [`Transport`] resets the device,
//!   negotiates features (`VIRTIO_F_VERSION_1` is required), sets queues
//!   up, reads device configuration consistently, and notifies queues.
//!   Interrupts are not used: drivers poll.
//! - **Split virtqueue:** [`SplitQueue`] keeps several descriptor chains in
//!   flight. It allocates descriptors from its own free list, remembers each
//!   chain in driver memory (never read back from the device-visible
//!   table), and validates every used element before trusting it: the used
//!   index may advance by at most the number of chains in flight, the
//!   element must name a chain in flight, and its length must not exceed
//!   what the device was allowed to write.
//! - **DMA memory:** [`DmaPage`]s are driver-owned pages; the accessors in
//!   [`dma`] are `unsafe` and require that contract.

#![cfg_attr(not(test), no_std)]

use core::sync::atomic::{Ordering, fence};

pub const PAGE_SIZE: usize = 4096;
/// The most entries a queue may have (bounds the driver's shadow arrays).
pub const MAX_QUEUE: u16 = 64;

pub const F_VERSION_1: u64 = 1 << 32;

/// Device status bits.
pub const STATUS_ACKNOWLEDGE: u8 = 1;
pub const STATUS_DRIVER: u8 = 2;
pub const STATUS_DRIVER_OK: u8 = 4;
pub const STATUS_FEATURES_OK: u8 = 8;
pub const STATUS_NEEDS_RESET: u8 = 64;
pub const STATUS_FAILED: u8 = 128;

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

/// Queue-page layout: descriptor table, available ring, used ring (fits a
/// queue of up to [`MAX_QUEUE`] entries).
pub const DESC: usize = 0;
pub const AVAIL: usize = 1024;
pub const USED: usize = 2048;
/// Descriptor flags.
pub const DESC_NEXT: u16 = 1;
pub const DESC_WRITE: u16 = 2;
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

/// The mapped regions a driver uses (the ISR region is not: no interrupts).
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

/// When a polled operation gives up.
pub trait Deadline {
    fn expired(&mut self) -> bool;
}

/// Why setting the device up failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupError {
    /// A region is too small, or the notify location falls outside its
    /// region.
    BadRegion,
    /// The device did not finish a reset.
    ResetTimeout,
    /// The device lacks `VIRTIO_F_VERSION_1` (a legacy-only device).
    NotModern,
    /// The device refused the negotiated features.
    FeaturesRejected,
    /// A queue is missing, or too small.
    BadQueue,
    /// The device configuration kept changing while being read.
    UnstableConfig,
    /// The device reported `NEEDS_RESET` or `FAILED` during setup.
    DeviceFailed,
}

/// The modern PCI transport over a device's mapped regions.
pub struct Transport<R: Registers> {
    regions: Regions<R>,
}

impl<R: Registers> Transport<R> {
    /// Checks the regions' sizes (`device_config` bytes of device config).
    pub fn new(regions: Regions<R>, device_config: usize) -> Result<Self, SetupError> {
        if regions.common.size() < common::LENGTH || regions.device.size() < device_config {
            return Err(SetupError::BadRegion);
        }
        Ok(Self { regions })
    }

    pub fn regions(&self) -> &Regions<R> {
        &self.regions
    }

    pub fn status(&self) -> u8 {
        self.regions.common.read8(common::DEVICE_STATUS)
    }

    pub fn set_status(&self, value: u8) {
        self.regions.common.write8(common::DEVICE_STATUS, value);
    }

    /// Writes 0 to the status and waits for the device to finish its
    /// reset; after this the device no longer touches the queues.
    pub fn reset(&self) -> Result<(), SetupError> {
        self.set_status(0);
        for _ in 0..RESET_POLLS {
            if self.status() == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(SetupError::ResetTimeout)
    }

    /// Tells the device the driver gave up; it stops using the queues.
    pub fn fail(&self) {
        self.set_status(self.status() | STATUS_FAILED);
    }

    /// Acknowledges the device and negotiates the `supported` features it
    /// offers (`VIRTIO_F_VERSION_1` is required). Returns the accepted set.
    pub fn negotiate(&self, supported: u64) -> Result<u64, SetupError> {
        let common = &self.regions.common;
        self.set_status(STATUS_ACKNOWLEDGE);
        self.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        common.write32(common::DEVICE_FEATURE_SELECT, 0);
        let low = common.read32(common::DEVICE_FEATURE);
        common.write32(common::DEVICE_FEATURE_SELECT, 1);
        let high = common.read32(common::DEVICE_FEATURE);
        let offered = (u64::from(high) << 32) | u64::from(low);
        if offered & F_VERSION_1 == 0 {
            return Err(SetupError::NotModern);
        }
        let features = offered & (supported | F_VERSION_1);
        common.write32(common::DRIVER_FEATURE_SELECT, 0);
        common.write32(common::DRIVER_FEATURE, features as u32);
        common.write32(common::DRIVER_FEATURE_SELECT, 1);
        common.write32(common::DRIVER_FEATURE, (features >> 32) as u32);
        self.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK);
        if self.status() & STATUS_FEATURES_OK == 0 {
            return Err(SetupError::FeaturesRejected);
        }
        Ok(features)
    }

    /// Sets queue `index` up in `page` with the largest power-of-two size
    /// within the device's maximum and `limit`, at least `minimum`.
    /// Returns the size and the queue's notify offset.
    pub fn setup_queue(
        &self,
        index: u16,
        limit: u16,
        minimum: u16,
        page: DmaPage,
    ) -> Result<(u16, usize), SetupError> {
        let common = &self.regions.common;
        if common.read16(common::NUM_QUEUES) <= index {
            return Err(SetupError::BadQueue);
        }
        common.write16(common::QUEUE_SELECT, index);
        let maximum = common.read16(common::QUEUE_SIZE);
        let size = match maximum.min(limit).min(MAX_QUEUE) {
            0 => return Err(SetupError::BadQueue),
            bound => 1u16 << (15 - bound.leading_zeros()),
        };
        if size < minimum {
            return Err(SetupError::BadQueue);
        }
        let notify = usize::from(common.read16(common::QUEUE_NOTIFY_OFF))
            .checked_mul(self.regions.notify_multiplier as usize)
            .filter(|&offset| {
                offset
                    .checked_add(2)
                    .is_some_and(|end| end <= self.regions.notify.size())
            })
            .ok_or(SetupError::BadRegion)?;
        common.write16(common::QUEUE_SIZE, size);
        write64(common, common::QUEUE_DESC, page.phys + DESC as u64);
        write64(common, common::QUEUE_DRIVER, page.phys + AVAIL as u64);
        write64(common, common::QUEUE_DEVICE, page.phys + USED as u64);
        common.write16(common::QUEUE_ENABLE, 1);
        Ok((size, notify))
    }

    /// Marks the driver ready (`DRIVER_OK`), and checks the device agrees.
    pub fn ready(&self) -> Result<(), SetupError> {
        let status = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK;
        self.set_status(status | STATUS_DRIVER_OK);
        if self.status() & (STATUS_NEEDS_RESET | STATUS_FAILED) != 0 {
            return Err(SetupError::DeviceFailed);
        }
        Ok(())
    }

    /// Reads device configuration with `read`, retrying while the config
    /// generation changes underneath.
    pub fn read_config<T>(&self, read: impl Fn(&R) -> T) -> Result<T, SetupError> {
        let common = &self.regions.common;
        for _ in 0..CONFIG_RETRIES {
            let before = common.read8(common::CONFIG_GENERATION);
            let value = read(&self.regions.device);
            if common.read8(common::CONFIG_GENERATION) == before {
                return Ok(value);
            }
        }
        Err(SetupError::UnstableConfig)
    }

    /// Tells the device that queue `index` (at `notify_offset`) has new
    /// buffers.
    pub fn notify(&self, notify_offset: usize, index: u16) {
        self.regions.notify.write16(notify_offset, index);
    }
}

fn write64(registers: &impl Registers, offset: usize, value: u64) {
    registers.write32(offset, value as u32);
    registers.write32(offset + 4, (value >> 32) as u32);
}

/// One buffer of a descriptor chain.
#[derive(Clone, Copy, Debug)]
pub struct Buffer {
    pub addr: u64,
    pub len: u32,
    /// The device writes it (otherwise it reads it).
    pub device_writes: bool,
}

/// A completed chain: its head, and the bytes the device says it wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Used {
    pub head: u16,
    pub len: u32,
}

/// No free descriptors for the chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueFull;

/// How a used element broke the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Malformed {
    /// The used index advanced past the chains in flight.
    UsedIndex,
    /// The used element names no chain in flight.
    UsedId,
    /// The used length exceeds what the device was allowed to write.
    UsedLength,
}

/// A split virtqueue with several chains in flight.
pub struct SplitQueue {
    page: DmaPage,
    size: u16,
    avail_idx: u16,
    last_used: u16,
    /// Free descriptors (bit per index; `size <= 64`).
    free: u64,
    /// Driver-side copy of each descriptor's `next`.
    next: [u16; MAX_QUEUE as usize],
    /// For each chain head in flight: how many bytes the device may write.
    writable: [Option<u32>; MAX_QUEUE as usize],
    /// For each chain head in flight: its descriptor count.
    lengths: [u16; MAX_QUEUE as usize],
    in_flight: u16,
}

impl SplitQueue {
    /// A queue of `size` entries (a power of two up to [`MAX_QUEUE`]) in
    /// `page`, which it zeroes.
    ///
    /// # Safety
    ///
    /// `page` must be a mapped, 4 KiB-aligned page the driver owns
    /// exclusively while the queue exists, and `phys` must be the address
    /// the device uses for it.
    pub unsafe fn new(page: DmaPage, size: u16) -> Self {
        let size = size.clamp(1, MAX_QUEUE);
        // SAFETY: the caller's contract above.
        unsafe { dma::zero(page) };
        Self {
            page,
            size,
            avail_idx: 0,
            last_used: 0,
            free: if size == 64 {
                u64::MAX
            } else {
                (1u64 << size) - 1
            },
            next: [0; MAX_QUEUE as usize],
            writable: [None; MAX_QUEUE as usize],
            lengths: [0; MAX_QUEUE as usize],
            in_flight: 0,
        }
    }

    pub const fn size(&self) -> u16 {
        self.size
    }

    /// Chains handed to the device and not yet completed.
    pub const fn in_flight(&self) -> u16 {
        self.in_flight
    }

    pub const fn free_descriptors(&self) -> u32 {
        self.free.count_ones()
    }

    /// Publishes a chain of `buffers` (not empty) to the device and returns
    /// its head. The caller notifies.
    pub fn add(&mut self, buffers: &[Buffer]) -> Result<u16, QueueFull> {
        if buffers.is_empty() || buffers.len() > self.free.count_ones() as usize {
            return Err(QueueFull);
        }
        let mut indices = [0u16; MAX_QUEUE as usize];
        let mut free = self.free;
        for slot in indices.iter_mut().take(buffers.len()) {
            let index = free.trailing_zeros() as u16;
            free &= !(1u64 << index);
            *slot = index;
        }
        self.free = free;
        let mut writable = 0u32;
        for (position, buffer) in buffers.iter().enumerate() {
            let index = indices[position];
            let last = position + 1 == buffers.len();
            let next = if last { 0 } else { indices[position + 1] };
            let mut flags = if last { 0 } else { DESC_NEXT };
            if buffer.device_writes {
                flags |= DESC_WRITE;
                writable = writable.saturating_add(buffer.len);
            }
            self.next[usize::from(index)] = next;
            let at = DESC + 16 * usize::from(index);
            // SAFETY: `new`'s contract; `at` stays inside the descriptor
            // table, which holds `MAX_QUEUE` entries.
            unsafe {
                dma::write64(self.page, at, buffer.addr);
                dma::write32(self.page, at + 8, buffer.len);
                dma::write16(self.page, at + 12, flags);
                dma::write16(self.page, at + 14, next);
            }
        }
        let head = indices[0];
        self.writable[usize::from(head)] = Some(writable);
        self.lengths[usize::from(head)] = buffers.len() as u16;
        self.in_flight += 1;
        // Publish the head, then the index.
        let slot = AVAIL + 4 + 2 * usize::from(self.avail_idx % self.size);
        // SAFETY: as above; the slot is inside the available ring.
        unsafe { dma::write16(self.page, slot, head) };
        fence(Ordering::SeqCst);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        // SAFETY: as above.
        unsafe { dma::write16(self.page, AVAIL + 2, self.avail_idx) };
        fence(Ordering::SeqCst);
        Ok(head)
    }

    /// The next completed chain, validated, with its descriptors freed;
    /// `None` if the device completed nothing new.
    pub fn used(&mut self) -> Result<Option<Used>, Malformed> {
        // SAFETY: `new`'s contract.
        let used_idx = unsafe { dma::read16(self.page, USED + 2) };
        if used_idx == self.last_used {
            return Ok(None);
        }
        fence(Ordering::SeqCst);
        if used_idx.wrapping_sub(self.last_used) > self.in_flight {
            return Err(Malformed::UsedIndex);
        }
        let element = USED + 4 + 8 * usize::from(self.last_used % self.size);
        // SAFETY: as above; the element is inside the used ring.
        let (id, len) = unsafe {
            (
                dma::read32(self.page, element),
                dma::read32(self.page, element + 4),
            )
        };
        let head = u16::try_from(id)
            .ok()
            .filter(|&head| head < self.size)
            .ok_or(Malformed::UsedId)?;
        let writable = self.writable[usize::from(head)].ok_or(Malformed::UsedId)?;
        if len > writable {
            return Err(Malformed::UsedLength);
        }
        self.last_used = self.last_used.wrapping_add(1);
        self.writable[usize::from(head)] = None;
        self.in_flight -= 1;
        // Free the chain, following the driver's own copy of the links (the
        // device-visible table is never read back).
        let mut index = head;
        for _ in 0..self.lengths[usize::from(head)] {
            self.free |= 1u64 << index;
            index = self.next[usize::from(index)];
        }
        self.lengths[usize::from(head)] = 0;
        Ok(Some(Used { head, len }))
    }

    /// Writes a used element naming `id` with `len`, as a broken device
    /// would (fault injection for tests).
    #[cfg(any(test, feature = "testing"))]
    pub fn forge_used(&mut self, id: u32, len: u32) {
        let element = USED + 4 + 8 * usize::from(self.last_used % self.size);
        // SAFETY: `new`'s contract; the element is inside the used ring.
        unsafe {
            dma::write32(self.page, element, id);
            dma::write32(self.page, element + 4, len);
        }
        fence(Ordering::SeqCst);
        // SAFETY: as above.
        unsafe { dma::write16(self.page, USED + 2, self.last_used.wrapping_add(1)) };
    }
}

/// Volatile access to driver-owned DMA pages.
///
/// # Safety (every function)
///
/// `page` must be a mapped page the caller's driver owns exclusively (the
/// [`DmaPage`] contract its constructor took), and `offset` plus the
/// access width must stay inside the page, naturally aligned.
pub mod dma {
    use super::{DmaPage, PAGE_SIZE};

    fn at<T>(page: DmaPage, offset: usize) -> *mut T {
        debug_assert!(offset + core::mem::size_of::<T>() <= PAGE_SIZE);
        debug_assert!(offset.is_multiple_of(core::mem::align_of::<T>()));
        page.virt.wrapping_add(offset).cast()
    }

    macro_rules! accessors {
        ($read:ident, $write:ident, $ty:ty) => {
            /// # Safety
            ///
            /// See the module documentation.
            pub unsafe fn $read(page: DmaPage, offset: usize) -> $ty {
                // SAFETY: the caller's contract: a mapped, owned page and
                // an in-bounds, aligned offset.
                unsafe { core::ptr::read_volatile(at::<$ty>(page, offset)) }
            }

            /// # Safety
            ///
            /// See the module documentation.
            pub unsafe fn $write(page: DmaPage, offset: usize, value: $ty) {
                // SAFETY: as above; the device may read the page, which is
                // why the access is volatile.
                unsafe { core::ptr::write_volatile(at::<$ty>(page, offset), value) }
            }
        };
    }

    accessors!(read8, write8, u8);
    accessors!(read16, write16, u16);
    accessors!(read32, write32, u32);
    accessors!(read64, write64, u64);

    /// Zeroes the page.
    ///
    /// # Safety
    ///
    /// See the module documentation.
    pub unsafe fn zero(page: DmaPage) {
        for offset in (0..PAGE_SIZE).step_by(8) {
            // SAFETY: the caller's contract; every offset is in bounds.
            unsafe { write64(page, offset, 0) };
        }
    }
}

#[cfg(test)]
mod tests;
