//! The parts of a VirtIO 1.x driver that do not depend on the device: the
//! modern PCI transport and the split virtqueue, shared by `virtio-blk` and
//! `virtio-net`.
//!
//! - **Transport:** the platform maps the device's capability regions and
//!   hands them over as [`Registers`] (volatile MMIO in the kernel, a
//!   simulated device in host tests). [`Transport`] resets the device,
//!   negotiates features (`VIRTIO_F_VERSION_1` is required), sets queues
//!   up, reads device configuration consistently, and notifies queues. A
//!   driver that waits for interrupts names an entry of the device's interrupt
//!   table (MSI-X) for each queue. A driver that polls names none, and the
//!   vector registers stay as they are.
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
#![expect(unsafe_code, reason = "volatile access to driver-owned DMA pages")]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::fmt;
use core::num::NonZeroU64;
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
    /// The entry of the interrupt table for changes of the device configuration.
    pub const CONFIG_VECTOR: usize = 16;
    pub const NUM_QUEUES: usize = 18;
    pub const DEVICE_STATUS: usize = 20;
    pub const CONFIG_GENERATION: usize = 21;
    pub const QUEUE_SELECT: usize = 22;
    pub const QUEUE_SIZE: usize = 24;
    /// The entry of the interrupt table for the selected queue.
    pub const QUEUE_VECTOR: usize = 26;
    pub const QUEUE_ENABLE: usize = 28;
    pub const QUEUE_NOTIFY_OFF: usize = 30;
    pub const QUEUE_DESC: usize = 32;
    pub const QUEUE_DRIVER: usize = 40;
    pub const QUEUE_DEVICE: usize = 48;
    /// What a vector register holds without an entry, also when the device refused one.
    pub const NO_VECTOR: u16 = 0xffff;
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

/// The mapped regions a driver uses (the ISR region is not: no interrupts by pin).
pub struct Regions<R> {
    pub common: R,
    pub notify: R,
    /// `notify_off_multiplier` from the notify capability.
    pub notify_multiplier: u32,
    pub device: R,
}

/// One 4 KiB DMA page: its address for the driver and for the device.
#[derive(Clone, Copy, Debug)]
pub struct DmaPage {
    pub virt: *mut u8,
    pub phys: u64,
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
    /// The device did not take the entry of its interrupt table.
    VectorRefused,
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::BadRegion => "a device region is too small or its notify location is invalid",
            Self::ResetTimeout => "the device did not finish a reset",
            Self::NotModern => "the device lacks VIRTIO_F_VERSION_1",
            Self::FeaturesRejected => "the device refused the negotiated features",
            Self::BadQueue => "a queue is missing or too small",
            Self::UnstableConfig => "the device configuration kept changing while being read",
            Self::DeviceFailed => "the device reported NEEDS_RESET or FAILED during setup",
            Self::VectorRefused => "the device did not take the entry of its interrupt table",
        };
        f.write_str(message)
    }
}

impl core::error::Error for SetupError {}

/// The modern PCI transport over a device's mapped regions.
pub struct Transport<R: Registers> {
    regions: Regions<R>,
}

impl<R: Registers> Transport<R> {
    /// Checks the regions' sizes (`device_config` bytes of device config).
    ///
    /// # Errors
    ///
    /// `BadRegion` if the common region or the device region is too small.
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
    ///
    /// # Errors
    ///
    /// `ResetTimeout` if the status does not read 0 within the poll bound.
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
    ///
    /// # Errors
    ///
    /// `NotModern` if the device does not offer `VIRTIO_F_VERSION_1`;
    /// `FeaturesRejected` if it clears `FEATURES_OK`.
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
        let (features_low, features_high) = halves(features);
        common.write32(common::DRIVER_FEATURE_SELECT, 0);
        common.write32(common::DRIVER_FEATURE, features_low);
        common.write32(common::DRIVER_FEATURE_SELECT, 1);
        common.write32(common::DRIVER_FEATURE, features_high);
        self.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK);
        if self.status() & STATUS_FEATURES_OK == 0 {
            return Err(SetupError::FeaturesRejected);
        }
        Ok(features)
    }

    /// Sets queue `queue.index` up in `queue.page` with the largest
    /// power-of-two size within the device's maximum and `queue.limit`, at
    /// least `queue.minimum`.
    /// Returns the size and the queue's notify offset.
    ///
    /// # Errors
    ///
    /// `BadQueue` if the device has no such queue or offers one smaller than
    /// `minimum`; `BadRegion` if the queue's notify location is unaligned
    /// or falls outside the notify region; `VectorRefused` if the device does not take
    /// `vector`.
    pub fn setup_queue(&self, queue: &QueueSetup) -> Result<(u16, usize), SetupError> {
        let QueueSetup {
            index,
            limit,
            minimum,
            page,
            vector,
        } = *queue;
        if vector == Some(common::NO_VECTOR) {
            return Err(SetupError::VectorRefused);
        }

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
        let multiplier =
            usize::try_from(self.regions.notify_multiplier).map_err(|_| SetupError::BadRegion)?;
        let notify = usize::from(common.read16(common::QUEUE_NOTIFY_OFF))
            .checked_mul(multiplier)
            .filter(|&offset| {
                offset.is_multiple_of(size_of::<u16>())
                    && offset
                        .checked_add(size_of::<u16>())
                        .is_some_and(|end| end <= self.regions.notify.size())
            })
            .ok_or(SetupError::BadRegion)?;
        common.write16(common::QUEUE_SIZE, size);
        write64(common, common::QUEUE_DESC, page.phys + DESC as u64);
        write64(common, common::QUEUE_DRIVER, page.phys + AVAIL as u64);
        write64(common, common::QUEUE_DEVICE, page.phys + USED as u64);
        if let Some(vector) = vector {
            self.set_vector(common::QUEUE_VECTOR, vector)?;
        }
        common.write16(common::QUEUE_ENABLE, 1);
        Ok((size, notify))
    }

    /// Lets changes of the device configuration raise no interrupt, for a driver that uses
    /// interrupts for its queues alone.
    ///
    /// # Errors
    ///
    /// `VectorRefused` if the device keeps an entry.
    pub fn silence_config(&self) -> Result<(), SetupError> {
        self.set_vector(common::CONFIG_VECTOR, common::NO_VECTOR)
    }

    /// Writes a vector register and reads it back, which is how a device without room for
    /// the entry says so.
    fn set_vector(&self, register: usize, vector: u16) -> Result<(), SetupError> {
        self.regions.common.write16(register, vector);
        if self.regions.common.read16(register) != vector {
            return Err(SetupError::VectorRefused);
        }
        Ok(())
    }

    /// Marks the driver ready (`DRIVER_OK`), and checks the device agrees.
    ///
    /// # Errors
    ///
    /// `DeviceFailed` if the device reports `NEEDS_RESET` or `FAILED`.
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
    ///
    /// # Errors
    ///
    /// `UnstableConfig` if the generation changed on every attempt.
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

/// The low and high 32 bits of `value`.
fn halves(value: u64) -> (u32, u32) {
    let [a, b, c, d, e, f, g, h] = value.to_le_bytes();

    (
        u32::from_le_bytes([a, b, c, d]),
        u32::from_le_bytes([e, f, g, h]),
    )
}

fn write64(registers: &impl Registers, offset: usize, value: u64) {
    let (low, high) = halves(value);
    registers.write32(offset, low);
    registers.write32(offset + 4, high);
}

/// One buffer of a descriptor chain.
#[derive(Clone, Copy, Debug)]
pub struct Buffer {
    pub addr: u64,
    pub len: u32,
    /// The device writes it (otherwise it reads it).
    pub device_writes: bool,
}

/// The queue [`Transport::setup_queue`] sets up.
#[derive(Clone, Copy)]
pub struct QueueSetup {
    /// The queue's number on the device.
    pub index: u16,
    /// The most entries the driver wants.
    pub limit: u16,
    /// The fewest entries the driver can work with.
    pub minimum: u16,
    /// The page that holds the queue's rings.
    pub page: DmaPage,
    /// The entry of the interrupt table that tells of completions. `None` leaves the
    /// register alone, for a driver that polls.
    pub vector: Option<u16>,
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

impl fmt::Display for QueueFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no free descriptors for the chain")
    }
}

impl core::error::Error for QueueFull {}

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

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::UsedIndex => "the used index advanced past the chains in flight",
            Self::UsedId => "the used element names no chain in flight",
            Self::UsedLength => "the used length exceeds what the device may write",
        };
        f.write_str(message)
    }
}

impl core::error::Error for Malformed {}

/// One descriptor-table entry, as the device reads it.
struct Descriptor {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

/// A chain handed to the device and not yet completed.
#[derive(Clone, Copy)]
struct Chain {
    /// How many bytes the device may write.
    writable: u32,
    /// The chain's descriptors (bit per index). Never empty, which lets
    /// `Option<Chain>` use the zero niche and keeps a queue small enough
    /// to build on a kernel stack.
    descriptors: NonZeroU64,
}

/// A split virtqueue with several chains in flight.
pub struct SplitQueue {
    page: DmaPage,
    size: u16,
    avail_idx: u16,
    last_used: u16,
    /// Free descriptors (bit per index; `size <= 64`).
    free: u64,
    /// For each chain head in flight: the chain. Kept in driver memory, so
    /// the device-visible descriptor table is never read back.
    chains: [Option<Chain>; MAX_QUEUE as usize],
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
            chains: [None; MAX_QUEUE as usize],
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
    ///
    /// # Errors
    ///
    /// `QueueFull` if `buffers` is empty or longer than the free descriptors.
    pub fn add(&mut self, buffers: &[Buffer]) -> Result<u16, QueueFull> {
        if buffers.len() > self.free.count_ones() as usize {
            return Err(QueueFull);
        }

        // No descriptors taken means `buffers` is empty.
        let Some(descriptors) = NonZeroU64::new(self.take_descriptors(buffers.len())) else {
            return Err(QueueFull);
        };
        let head = lowest_index(descriptors.get());
        let mut pending = descriptors.get();
        let mut writable = 0u32;
        for buffer in buffers {
            let index = lowest_index(pending);
            pending &= pending - 1;

            let mut flags = 0;
            let mut next = 0;
            if pending != 0 {
                flags |= DESC_NEXT;
                next = lowest_index(pending);
            }
            if buffer.device_writes {
                flags |= DESC_WRITE;
                writable = writable.saturating_add(buffer.len);
            }
            self.write_descriptor(
                index,
                &Descriptor {
                    addr: buffer.addr,
                    len: buffer.len,
                    flags,
                    next,
                },
            );
        }

        #[expect(
            clippy::indexing_slicing,
            reason = "`head` is a bit index of the 64-bit free mask, below MAX_QUEUE"
        )]
        {
            self.chains[usize::from(head)] = Some(Chain {
                writable,
                descriptors,
            });
        }
        self.in_flight += 1;

        // Publish the head, then the index.
        let slot = AVAIL + 4 + 2 * usize::from(self.avail_idx % self.size);
        self.write16(slot, head);
        fence(Ordering::SeqCst);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.write16(AVAIL + 2, self.avail_idx);
        fence(Ordering::SeqCst);
        Ok(head)
    }

    /// The next completed chain, validated, with its descriptors freed;
    /// `None` if the device completed nothing new.
    ///
    /// # Errors
    ///
    /// `Malformed` if the used index advanced past the chains in flight, the
    /// element names no chain in flight, or its length exceeds what the
    /// device may write. The queue is then unusable until re-created.
    pub fn used(&mut self) -> Result<Option<Used>, Malformed> {
        let used_idx = self.read16(USED + 2);
        if used_idx == self.last_used {
            return Ok(None);
        }
        fence(Ordering::SeqCst);
        if used_idx.wrapping_sub(self.last_used) > self.in_flight {
            return Err(Malformed::UsedIndex);
        }

        let element = USED + 4 + 8 * usize::from(self.last_used % self.size);
        let id = self.read32(element);
        let len = self.read32(element + 4);
        let head = u16::try_from(id).map_err(|_| Malformed::UsedId)?;
        let slot = self
            .chains
            .get_mut(usize::from(head))
            .ok_or(Malformed::UsedId)?;
        let chain = (*slot).ok_or(Malformed::UsedId)?;
        if len > chain.writable {
            return Err(Malformed::UsedLength);
        }

        *slot = None;
        self.last_used = self.last_used.wrapping_add(1);
        self.in_flight -= 1;
        self.free |= chain.descriptors.get();
        Ok(Some(Used { head, len }))
    }

    /// Writes a used element naming `id` with `len`, as a broken device
    /// would (fault injection for tests).
    #[cfg(any(test, feature = "testing"))]
    pub fn forge_used(&mut self, id: u32, len: u32) {
        let element = USED + 4 + 8 * usize::from(self.last_used % self.size);
        self.write32(element, id);
        self.write32(element + 4, len);
        fence(Ordering::SeqCst);
        self.write16(USED + 2, self.last_used.wrapping_add(1));
    }

    /// Takes the `count` lowest free descriptors (at most the free ones).
    fn take_descriptors(&mut self, count: usize) -> u64 {
        let mut taken = 0;
        for _ in 0..count {
            let lowest = self.free & self.free.wrapping_neg();
            self.free &= !lowest;
            taken |= lowest;
        }

        taken
    }

    fn write_descriptor(&self, index: u16, descriptor: &Descriptor) {
        let at = DESC + 16 * usize::from(index);
        self.write64(at, descriptor.addr);
        self.write32(at + 8, descriptor.len);
        self.write16(at + 12, descriptor.flags);
        self.write16(at + 14, descriptor.next);
    }

    // The accessors below are safe because `new`'s contract makes
    // `self.page` a mapped page the queue owns exclusively, and every
    // caller passes an aligned offset inside the descriptor table or a ring,
    // which fit the page for every size up to `MAX_QUEUE`.

    fn read16(&self, offset: usize) -> u16 {
        // SAFETY: the queue's page, device-shared and volatile; see above.
        unsafe { dma::read16(self.page, offset) }
    }

    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: the queue's page, device-shared and volatile; see above.
        unsafe { dma::read32(self.page, offset) }
    }

    fn write16(&self, offset: usize, value: u16) {
        // SAFETY: the queue's page, device-shared and volatile; see above.
        unsafe { dma::write16(self.page, offset, value) }
    }

    fn write32(&self, offset: usize, value: u32) {
        // SAFETY: the queue's page, device-shared and volatile; see above.
        unsafe { dma::write32(self.page, offset, value) }
    }

    fn write64(&self, offset: usize, value: u64) {
        // SAFETY: the queue's page, device-shared and volatile; see above.
        unsafe { dma::write64(self.page, offset, value) }
    }
}

/// The index of the lowest set bit of a descriptor mask, which is below 64
/// when the mask is not empty.
fn lowest_index(mask: u64) -> u16 {
    let [index, ..] = mask.trailing_zeros().to_le_bytes();

    u16::from(index)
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
        debug_assert!(offset + size_of::<T>() <= PAGE_SIZE);
        debug_assert!(offset.is_multiple_of(align_of::<T>()));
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
