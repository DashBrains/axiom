//! VirtIO 1.x block driver core: one request at a time over the shared
//! modern PCI transport and split virtqueue (`virtio-core`).
//!
//! - **Transport:** the platform maps the device's capability regions and
//!   hands them over as [`Registers`] (volatile MMIO in the kernel, a
//!   simulated device in the host tests).
//! - **Waiting:** the caller supplies a [`Wait`], which says how to wait for a
//!   request and for how long: the kernel polls, and a driver outside it blocks
//!   until the device's interrupt.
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
//!   requests (`Failed`) until [`VirtioBlk::reinitialize`] succeeds. It also
//!   refuses them when the device was taken away (`Gone`), but does not touch
//!   the registers then, because they may be gone too.

#![cfg_attr(not(test), no_std)]
#![expect(unsafe_code, reason = "volatile access to the driver's DMA pages")]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::fmt;
pub use virtio_core::{
    AVAIL, DESC, DESC_NEXT, DESC_WRITE, DmaPage, F_VERSION_1, PAGE_SIZE, Regions, Registers,
    STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FAILED, STATUS_FEATURES_OK,
    STATUS_NEEDS_RESET, USED, common,
};

use virtio_core::{Buffer, QueueSetup, SetupError, SplitQueue, Transport, dma};

/// A sector as a descriptor length.
const SECTOR_LEN: u32 = 512;
/// Bytes per sector (the unit of `capacity` and of request offsets).
pub const SECTOR_SIZE: usize = SECTOR_LEN as usize;
/// Bounce pages for request data.
pub const DATA_PAGES: usize = 8;
/// Largest request, in sectors.
pub const MAX_SECTORS: u64 = (DATA_PAGES * PAGE_SIZE / SECTOR_SIZE) as u64;
/// Queue entries the driver asks for (at most).
pub const QUEUE_SIZE: u16 = 64;
/// Descriptors in the longest request chain: header, data pages, status.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a const initializer cannot use TryFrom; DATA_PAGES is 8"
)]
const CHAIN: u16 = 2 + DATA_PAGES as u16;
/// The bounce page size as a descriptor length.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a const initializer cannot use TryFrom; PAGE_SIZE is 4096"
)]
const PAGE_BYTES: u32 = PAGE_SIZE as u32;
/// Bytes of the device ID string, as a descriptor length.
const ID_LEN: u32 = 20;
/// Bytes of the device ID string.
pub const ID_BYTES: usize = ID_LEN as usize;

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

/// How the driver waits until the device has completed a request.
pub trait Wait {
    /// The entry of the device's interrupt table that the implementation waits on. `None`
    /// if it polls. The driver asks for it at each initialization.
    fn vector(&self) -> Option<u16>;

    /// Starts the time limit of one request. The device does not know the request yet, so
    /// an interrupt from now on can be the one for it.
    ///
    /// # Errors
    ///
    /// `Gone` if the device was taken away. The request is not made then.
    fn begin(&mut self) -> Result<(), WaitError>;

    /// Returns when it is worth looking at the queue again. The driver has just looked, and
    /// the request was not complete. A return without a completion does no harm.
    ///
    /// # Errors
    ///
    /// `Expired` after the time limit, and `Gone` if the device was taken away.
    fn wait(&mut self) -> Result<(), WaitError>;
}

/// Why a [`Wait`] ended without the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitError {
    /// The time limit is over. The driver resets the device.
    Expired,
    /// The device was taken away, and its registers with it. The driver does not touch it
    /// any more.
    Gone,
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
    /// The device did not take the entry of its interrupt table.
    VectorRefused,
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
    /// The device was taken away. Nobody knows whether it completed the
    /// request.
    Gone,
    /// An earlier timeout or malformed completion reset the device, or it was
    /// taken away; `reinitialize` first.
    Failed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRegion => f.write_str("a device region is too small"),
            Self::ResetTimeout => f.write_str("the device did not finish a reset"),
            Self::NotModern => f.write_str("the device lacks VIRTIO_F_VERSION_1"),
            Self::FeaturesRejected => f.write_str("the device refused the negotiated features"),
            Self::BadQueue => f.write_str("queue 0 is missing or too small"),
            Self::UnstableConfig => f.write_str("the device configuration kept changing"),
            Self::DeviceFailed => f.write_str("the device reported NEEDS_RESET or FAILED"),
            Self::VectorRefused => f.write_str("the device did not take the interrupt"),
            Self::OutOfRange => f.write_str("the sector range is outside the device"),
            Self::BadLength => f.write_str("the buffer length is not a valid request size"),
            Self::ReadOnly => f.write_str("the device is read-only"),
            Self::Unsupported => f.write_str("the device does not support this request"),
            Self::Timeout => f.write_str("the device did not complete the request in time"),
            Self::IoError => f.write_str("the device reported an I/O error"),
            Self::DeviceUnsupported => f.write_str("the device rejected the request type"),
            Self::Malformed(malformed) => write!(f, "malformed completion: {malformed}"),
            Self::Gone => f.write_str("the device was taken away"),
            Self::Failed => f.write_str("the device was reset and must be reinitialized"),
        }
    }
}

impl core::error::Error for Error {}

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
            SetupError::VectorRefused => Self::VectorRefused,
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

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::UsedIndex => "the used index advanced by more than one",
            Self::UsedId => "the used element names another descriptor chain",
            Self::UsedLength => "the used length is not what the request allows",
            Self::Status => "the status byte is not a known value",
        };
        f.write_str(message)
    }
}

impl core::error::Error for Malformed {}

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
    Gone,
}

/// Which way data moves.
#[derive(Clone, Copy)]
enum Direction {
    None,
    /// Device reads `len` bytes from the bounce pages.
    ToDevice(u32),
    /// Device writes `len` bytes into the bounce pages.
    FromDevice(u32),
}

impl Direction {
    fn data_len(self) -> u32 {
        match self {
            Self::None => 0,
            Self::ToDevice(len) | Self::FromDevice(len) => len,
        }
    }

    fn device_writes(self) -> bool {
        match self {
            Self::None | Self::ToDevice(_) => false,
            Self::FromDevice(_) => true,
        }
    }
}

/// A request to the device: its type, its first sector, and its data.
#[derive(Clone, Copy)]
struct Request {
    kind: u32,
    sector: u64,
    direction: Direction,
}

/// The driver.
pub struct VirtioBlk<R: Registers, W: Wait> {
    transport: Transport<R>,
    wait: W,
    pages: Pages,
    queue: SplitQueue,
    notify_offset: usize,
    features: u64,
    capacity: u64,
    state: State,
    requests: u64,
}

impl<R: Registers, W: Wait> VirtioBlk<R, W> {
    /// Resets and initializes the device. Each request then waits with `wait`
    /// until it completes or the time limit is over.
    ///
    /// # Safety
    ///
    /// Every page in `pages` must be a distinct, mapped, 4 KiB-aligned page
    /// that the driver owns exclusively for its whole lifetime, and its
    /// `phys` must be the address the device uses to reach the same memory.
    ///
    /// # Errors
    ///
    /// Any [`Error`] from setup: a region too small, a reset that does not
    /// finish, a legacy-only device, rejected features, a missing or too small
    /// queue, or a refused interrupt.
    pub unsafe fn new(regions: Regions<R>, pages: Pages, wait: W) -> Result<Self, Error> {
        let transport = Transport::new(regions, 8)?;
        // SAFETY: the caller's contract covers the queue page.
        let queue = unsafe { SplitQueue::new(pages.queue, 1) };
        let mut driver = Self {
            transport,
            wait,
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

    /// Whether a timeout or malformed completion reset the device, or it was
    /// taken away.
    pub fn failed(&self) -> bool {
        self.state != State::Ready
    }

    /// Resets the device and sets it up again.
    ///
    /// # Errors
    ///
    /// `Gone` if the device was taken away, and the setup errors of [`VirtioBlk::new`].
    pub fn reinitialize(&mut self) -> Result<(), Error> {
        if self.state == State::Gone {
            return Err(Error::Gone);
        }

        self.initialize()
    }

    /// Reads whole sectors starting at `sector` into `buffer`.
    ///
    /// # Errors
    ///
    /// `BadLength` if `buffer` is empty, not a whole number of sectors, or
    /// longer than [`MAX_SECTORS`]; `OutOfRange` past the device's end;
    /// `Failed` after an earlier reset; otherwise the request errors
    /// (`Timeout`, `IoError`, `DeviceUnsupported`, `Malformed`, `Gone`).
    pub fn read(&mut self, sector: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let len = self.check_range(sector, buffer.len())?;
        self.request(Request {
            kind: T_IN,
            sector,
            direction: Direction::FromDevice(len),
        })?;

        self.copy_out(buffer);
        Ok(())
    }

    /// Writes whole sectors from `buffer` starting at `sector`.
    ///
    /// # Errors
    ///
    /// `ReadOnly` if the device is read-only; otherwise the errors of
    /// [`VirtioBlk::read`].
    pub fn write(&mut self, sector: u64, buffer: &[u8]) -> Result<(), Error> {
        if self.read_only() {
            return Err(Error::ReadOnly);
        }
        let len = self.check_range(sector, buffer.len())?;
        if self.failed() {
            return Err(Error::Failed);
        }

        self.copy_in(buffer);
        self.request(Request {
            kind: T_OUT,
            sector,
            direction: Direction::ToDevice(len),
        })
    }

    /// Asks the device to make completed writes durable.
    ///
    /// # Errors
    ///
    /// `Unsupported` if the device does not offer flush; otherwise the
    /// request errors of [`VirtioBlk::read`].
    pub fn flush(&mut self) -> Result<(), Error> {
        if !self.supports_flush() {
            return Err(Error::Unsupported);
        }
        self.request(Request {
            kind: T_FLUSH,
            sector: 0,
            direction: Direction::None,
        })
    }

    /// The device's ID string (up to 20 bytes, NUL-padded).
    ///
    /// # Errors
    ///
    /// The request errors of [`VirtioBlk::read`].
    pub fn device_id(&mut self) -> Result<[u8; ID_BYTES], Error> {
        self.request(Request {
            kind: T_GET_ID,
            sector: 0,
            direction: Direction::FromDevice(ID_LEN),
        })?;

        let mut id = [0u8; ID_BYTES];
        self.copy_out(&mut id);
        Ok(id)
    }

    /// A one-sector request of any type, without the range check (kernel
    /// tests: makes the device itself report errors).
    ///
    /// # Errors
    ///
    /// The request errors of [`VirtioBlk::read`].
    #[cfg(any(test, feature = "testing"))]
    pub fn raw_read(&mut self, kind: u32, sector: u64) -> Result<(), Error> {
        self.request(Request {
            kind,
            sector,
            direction: Direction::FromDevice(SECTOR_LEN),
        })
    }

    /// A one-sector read at `sector` with a fault injected.
    ///
    /// # Errors
    ///
    /// `OutOfRange` past the device's end; otherwise the request errors of
    /// [`VirtioBlk::read`].
    #[cfg(any(test, feature = "testing"))]
    pub fn faulty_read(&mut self, sector: u64, fault: Fault) -> Result<(), Error> {
        let len = self.check_range(sector, SECTOR_SIZE)?;
        let request = Request {
            kind: T_IN,
            sector,
            direction: Direction::FromDevice(len),
        };

        self.request_with(request, Some(fault))
    }

    /// The request length in bytes, if `len` bytes at `sector` are a valid
    /// request on this device.
    fn check_range(&self, sector: u64, len: usize) -> Result<u32, Error> {
        let bytes = data_length(len)?;
        let sectors = (len / SECTOR_SIZE) as u64;
        let end = sector.checked_add(sectors).ok_or(Error::OutOfRange)?;
        if end > self.capacity {
            return Err(Error::OutOfRange);
        }

        Ok(bytes)
    }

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
        let vector = self.wait.vector();
        let features = self.transport.negotiate(SUPPORTED)?;
        if vector.is_some() {
            self.transport.silence_config()?;
        }
        let (size, notify) = self.transport.setup_queue(&QueueSetup {
            index: 0,
            limit: QUEUE_SIZE,
            minimum: CHAIN,
            page: self.pages.queue,
            vector,
        })?;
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

    fn request(&mut self, request: Request) -> Result<(), Error> {
        self.request_with(request, None)
    }

    fn request_with(&mut self, request: Request, fault: Option<Fault>) -> Result<(), Error> {
        if self.state != State::Ready {
            return Err(Error::Failed);
        }

        let Request {
            kind,
            sector,
            direction,
        } = request;
        self.wait.begin().map_err(|error| self.given_up(error))?;

        let header = self.pages.header;
        put32(header, HEADER, kind);
        put32(header, HEADER + 4, 0);
        put64(header, HEADER + 8, sector);
        // A value the device never writes, so an untouched byte is caught.
        put8(header, STATUS, 0xff);

        let chain = self.request_chain(direction);
        let buffers = chain
            .get(..chain_len(direction.data_len()))
            .ok_or(Error::BadQueue)?;
        let head = self.queue.add(buffers).map_err(|_| Error::BadQueue)?;
        self.requests += 1;

        let expected_len = if direction.device_writes() {
            direction.data_len() + 1
        } else {
            1
        };
        match fault {
            None => self.transport.notify(self.notify_offset, 0),
            Some(Fault::NoNotify) => {}
            #[cfg(any(test, feature = "testing"))]
            Some(Fault::BogusCompletion) => {
                // Play a broken device: complete a chain that does not exist.
                let bogus = u32::from(self.queue.size()) + 7;
                self.queue.forge_used(bogus, expected_len);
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
            self.wait.wait().map_err(|error| self.given_up(error))?;
        };
        if used.head != head {
            return Err(self.malformed(Malformed::UsedId));
        }

        // At least the status byte. A failed request may report fewer bytes
        // (devices differ); a successful one must report all of them.
        if used.len == 0 {
            return Err(self.malformed(Malformed::UsedLength));
        }
        match get8(header, STATUS) {
            S_OK if used.len == expected_len => Ok(()),
            S_OK => Err(self.malformed(Malformed::UsedLength)),
            S_IOERR => Err(Error::IoError),
            S_UNSUPP => Err(Error::DeviceUnsupported),
            _ => Err(self.malformed(Malformed::Status)),
        }
    }

    /// The request's descriptors: header, one buffer per data page, status.
    /// Only the first [`chain_len`] entries are meaningful.
    fn request_chain(&self, direction: Direction) -> [Buffer; CHAIN as usize] {
        let header = self.pages.header;
        let status = Buffer {
            addr: header.phys + STATUS as u64,
            len: 1,
            device_writes: true,
        };
        let header_buffer = Buffer {
            addr: header.phys + HEADER as u64,
            len: 16,
            device_writes: false,
        };

        let device_writes = direction.device_writes();
        let mut remaining = direction.data_len();
        let data = self.pages.data.iter().map_while(|page| {
            if remaining == 0 {
                return None;
            }
            let len = remaining.min(PAGE_BYTES);
            remaining -= len;
            Some(Buffer {
                addr: page.phys,
                len,
                device_writes,
            })
        });

        let mut chain = [status; CHAIN as usize];
        let buffers = core::iter::once(header_buffer)
            .chain(data)
            .chain(core::iter::once(status));
        for (slot, buffer) in chain.iter_mut().zip(buffers) {
            *slot = buffer;
        }

        chain
    }

    /// Ends the use of the device after a wait without a completion.
    fn given_up(&mut self, error: WaitError) -> Error {
        match error {
            WaitError::Expired => {
                self.reset_and_ignore_failure();
                Error::Timeout
            }
            WaitError::Gone => {
                self.state = State::Gone;
                Error::Gone
            }
        }
    }

    fn malformed(&mut self, kind: Malformed) -> Error {
        self.reset_and_ignore_failure();
        Error::Malformed(kind)
    }

    /// Resets the device after a violation. A reset that does not finish
    /// changes nothing: `reset` already marked the driver `Failed`, and
    /// `reinitialize` resets again.
    fn reset_and_ignore_failure(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the driver is already Failed; reinitialize resets again"
        )]
        let _ = self.reset();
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

/// `len` as a request size, if it is a whole number of sectors that fit the
/// bounce pages.
fn data_length(len: usize) -> Result<u32, Error> {
    if len == 0 || !len.is_multiple_of(SECTOR_SIZE) || len > DATA_PAGES * PAGE_SIZE {
        return Err(Error::BadLength);
    }

    u32::try_from(len).map_err(|_| Error::BadLength)
}

/// Descriptors in the chain of a request moving `data_len` bytes.
fn chain_len(data_len: u32) -> usize {
    2 + data_len.div_ceil(PAGE_BYTES) as usize
}

// Safe wrappers over the DMA accessors: every page passed here is one of
// the driver's pages, which `new`'s contract makes mapped and owned, and
// every offset is a layout constant or a page-local index that stays inside
// it.

fn get8(page: DmaPage, offset: usize) -> u8 {
    // SAFETY: a driver page at an in-bounds offset; see above.
    unsafe { dma::read8(page, offset) }
}

fn put8(page: DmaPage, offset: usize, value: u8) {
    // SAFETY: a driver page at an in-bounds offset; see above.
    unsafe { dma::write8(page, offset, value) }
}

fn put32(page: DmaPage, offset: usize, value: u32) {
    // SAFETY: a driver page at an in-bounds offset; see above.
    unsafe { dma::write32(page, offset, value) }
}

fn put64(page: DmaPage, offset: usize, value: u64) {
    // SAFETY: a driver page at an in-bounds offset; see above.
    unsafe { dma::write64(page, offset, value) }
}

#[cfg(test)]
mod tests;
