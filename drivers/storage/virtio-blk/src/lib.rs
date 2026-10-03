//! VirtIO 1.x block driver core (M13; ADR 0016): one request at a time over
//! the shared modern PCI transport and split virtqueue (`virtio-core`, M19).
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
//!   The device's completion is untrusted: the queue validates the used
//!   index, the chain it names, and the length's upper bound; this driver
//!   adds that a successful request reports every byte, and that the status
//!   byte is a known value.
//! - **Failure:** a timeout or a malformed completion resets the device,
//!   which stops it from touching the pages. The driver then refuses
//!   requests (`Failed`) until [`VirtioBlk::reinitialize`] succeeds.

#![cfg_attr(not(test), no_std)]

pub use virtio_core::{
    AVAIL, CAP_COMMON, CAP_DEVICE, CAP_ISR, CAP_NOTIFY, Capability, DESC, DESC_NEXT, DESC_WRITE,
    Deadline, DmaPage, F_VERSION_1, PAGE_SIZE, Regions, Registers, STATUS_ACKNOWLEDGE,
    STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FAILED, STATUS_FEATURES_OK, STATUS_NEEDS_RESET, USED,
    common,
};
use virtio_core::{Buffer, SetupError, SplitQueue, Transport, dma};

/// Bytes per sector (the unit of `capacity` and of request offsets).
pub const SECTOR_SIZE: usize = 512;
/// Bounce pages for request data.
pub const DATA_PAGES: usize = 8;
/// Largest request, in sectors.
pub const MAX_SECTORS: u64 = (DATA_PAGES * PAGE_SIZE / SECTOR_SIZE) as u64;
/// Queue entries the driver asks for (at most).
pub const QUEUE_SIZE: u16 = 64;
/// Descriptors in the longest request chain.
const CHAIN: u16 = 2 + DATA_PAGES as u16;
/// Bytes of the device ID string.
pub const ID_BYTES: usize = 20;

/// Feature bits.
pub const F_RO: u64 = 1 << 5;
pub const F_FLUSH: u64 = 1 << 9;

const SUPPORTED: u64 = F_RO | F_FLUSH;

/// Request types.
pub const T_IN: u32 = 0;
pub const T_OUT: u32 = 1;
pub const T_FLUSH: u32 = 4;
pub const T_GET_ID: u32 = 8;

/// Request status values.
pub const S_OK: u8 = 0;
pub const S_IOERR: u8 = 1;
pub const S_UNSUPP: u8 = 2;

/// Header-page layout: request header, then the status byte.
const HEADER: usize = 0;
const STATUS: usize = 512;

/// The driver's DMA memory.
pub struct Pages {
    /// Descriptor table and rings.
    pub queue: DmaPage,
    /// Request header and status byte.
    pub header: DmaPage,
    /// Data bounce buffers.
    pub data: [DmaPage; DATA_PAGES],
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

impl From<SetupError> for Error {
    fn from(error: SetupError) -> Self {
        match error {
            SetupError::BadRegion => Self::BadRegion,
            SetupError::ResetTimeout => Self::ResetTimeout,
            SetupError::NotModern => Self::NotModern,
            SetupError::FeaturesRejected => Self::FeaturesRejected,
            SetupError::BadQueue => Self::BadQueue,
            SetupError::UnstableConfig => Self::UnstableConfig,
            SetupError::DeviceFailed => Self::DeviceFailed,
        }
    }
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

impl From<virtio_core::Malformed> for Malformed {
    fn from(malformed: virtio_core::Malformed) -> Self {
        match malformed {
            virtio_core::Malformed::UsedIndex => Self::UsedIndex,
            virtio_core::Malformed::UsedId => Self::UsedId,
            virtio_core::Malformed::UsedLength => Self::UsedLength,
        }
    }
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
    transport: Transport<R>,
    pages: Pages,
    queue: SplitQueue,
    notify_offset: usize,
    features: u64,
    capacity: u64,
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
        let transport = Transport::new(regions, 8)?;
        // SAFETY: the caller's contract covers the queue page.
        let queue = unsafe { SplitQueue::new(pages.queue, 1) };
        let mut driver = Self {
            transport,
            pages,
            queue,
            notify_offset: 0,
            features: 0,
            capacity: 0,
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
        self.queue.size()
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

    fn reset(&mut self) -> Result<(), Error> {
        self.state = State::Failed;
        self.transport.reset().map_err(Error::from)
    }

    fn initialize(&mut self) -> Result<(), Error> {
        self.reset()?;
        let result = self.setup();
        if result.is_err() {
            self.transport.fail();
        }
        result
    }

    fn setup(&mut self) -> Result<(), Error> {
        let features = self.transport.negotiate(SUPPORTED)?;
        let (size, notify) = self
            .transport
            .setup_queue(0, QUEUE_SIZE, CHAIN, self.pages.queue)?;
        let capacity = self.transport.read_config(|device| {
            (u64::from(device.read32(4)) << 32) | u64::from(device.read32(0))
        })?;
        // SAFETY: `new`'s contract covers the queue page; the device was
        // reset above and does not use the old queue.
        self.queue = unsafe { SplitQueue::new(self.pages.queue, size) };
        self.transport.ready()?;
        self.notify_offset = notify;
        self.features = features;
        self.capacity = capacity;
        self.state = State::Ready;
        Ok(())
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
        let mut chain = [Buffer {
            addr: 0,
            len: 0,
            device_writes: false,
        }; CHAIN as usize];
        chain[0] = Buffer {
            addr: header.phys + HEADER as u64,
            len: 16,
            device_writes: false,
        };
        let mut count = 1;
        let mut remaining = data_len;
        for page in self.pages.data {
            if remaining == 0 {
                break;
            }
            let chunk = remaining.min(PAGE_SIZE);
            chain[count] = Buffer {
                addr: page.phys,
                len: chunk as u32,
                device_writes,
            };
            count += 1;
            remaining -= chunk;
        }
        chain[count] = Buffer {
            addr: header.phys + STATUS as u64,
            len: 1,
            device_writes: true,
        };
        count += 1;
        let expected_len = if device_writes { data_len + 1 } else { 1 };
        let head = self
            .queue
            .add(&chain[..count])
            .map_err(|_| Error::BadQueue)?;
        self.requests += 1;

        match fault {
            None => self.transport.notify(self.notify_offset, 0),
            Some(Fault::NoNotify) => {}
            #[cfg(any(test, feature = "testing"))]
            Some(Fault::BogusCompletion) => {
                // Play a broken device: complete a chain that does not exist.
                let bogus = u32::from(self.queue.size()) + 7;
                self.queue.forge_used(bogus, expected_len as u32);
            }
            #[cfg(not(any(test, feature = "testing")))]
            Some(Fault::BogusCompletion) => {}
        }

        let used = loop {
            match self.queue.used() {
                Ok(Some(used)) => break used,
                Ok(None) => {}
                Err(malformed) => return Err(self.malformed(malformed.into())),
            }
            if deadline.expired() {
                let _ = self.reset();
                return Err(Error::Timeout);
            }
            core::hint::spin_loop();
        };
        if used.head != head {
            return Err(self.malformed(Malformed::UsedId));
        }
        let len = used.len as usize;
        // At least the status byte. A failed request may report fewer bytes
        // (devices differ); a successful one must report all of them.
        if len == 0 {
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

// Safe wrappers over the DMA accessors: every page passed here is one of
// the driver's pages, which `new`'s contract makes mapped and owned, and
// every offset is a constant or a page-local index that stays inside it.

fn get8(page: DmaPage, offset: usize) -> u8 {
    // SAFETY: see above.
    unsafe { dma::read8(page, offset) }
}

fn put8(page: DmaPage, offset: usize, value: u8) {
    // SAFETY: see above.
    unsafe { dma::write8(page, offset, value) }
}

fn put32(page: DmaPage, offset: usize, value: u32) {
    // SAFETY: see above.
    unsafe { dma::write32(page, offset, value) }
}

fn put64(page: DmaPage, offset: usize, value: u64) {
    // SAFETY: see above.
    unsafe { dma::write64(page, offset, value) }
}

#[cfg(test)]
mod tests;
