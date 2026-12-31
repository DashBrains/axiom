//! VirtIO 1.x network driver core: one receive and one transmit queue over
//! the shared transport and split virtqueue (`virtio-core`), with fixed
//! buffer pools and validated frames.
//!
//! - **Buffers:** [`RX_BUFFERS`] receive and [`TX_BUFFERS`] transmit
//!   buffers of [`BUFFER_BYTES`], two per DMA page, owned by the driver for
//!   its whole life. A buffer is in exactly one place: posted to the device,
//!   holding a received frame not yet read, or free (transmit only). Each
//!   frame is one descriptor: the 12-byte `virtio_net_hdr` and the frame.
//! - **Receive:** every receive buffer starts posted. [`VirtioNet::poll`]
//!   takes completions; a frame with valid metadata waits in arrival order
//!   until [`VirtioNet::receive`] copies it out and re-posts its buffer. A
//!   frame with bad metadata (too short, too long, offloads the driver did
//!   not negotiate, more than one buffer) is dropped and counted. Its buffer
//!   is re-posted once `poll` has taken every completion, so a device that
//!   completes re-posted buffers at once cannot keep one `poll` running.
//!   While every buffer holds an unread frame, the device has nowhere to put
//!   new ones and drops them: that is the receive backpressure.
//! - **Transmit:** [`VirtioNet::send`] copies a frame of [`MIN_FRAME`] to
//!   [`MAX_FRAME`] bytes into a free buffer; with none free (all in
//!   flight), it is `QueueFull` and the caller retries.
//! - **Ring violations** (a used index, chain, or length the device could
//!   not legitimately report) reset the device, as in the block driver, and
//!   the driver refuses everything (`Failed`) until
//!   [`VirtioNet::reinitialize`].
//! - **No interrupts:** the platform calls `poll` (receive and send poll
//!   too); nothing here waits.

#![cfg_attr(not(test), no_std)]
#![expect(unsafe_code, reason = "volatile access to the driver's DMA pages")]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::fmt;

use virtio_core::{Buffer, Malformed, QueueFull, QueueSetup, SplitQueue, Transport, dma};
pub use virtio_core::{DmaPage, F_VERSION_1, PAGE_SIZE, Regions, Registers, SetupError, common};

/// `VIRTIO_NET_F_MAC`: the device has a MAC address in its configuration.
pub const F_MAC: u64 = 1 << 5;
/// `virtio_net_hdr` with `VIRTIO_F_VERSION_1` (it includes `num_buffers`).
pub const HEADER_BYTES: usize = 12;
/// An Ethernet II header: the shortest frame accepted.
pub const MIN_FRAME: usize = 14;
/// The longest frame: a 1,500-byte payload and the Ethernet header (no FCS,
/// no VLAN tag).
pub const MAX_FRAME: usize = 1514;
/// The size of one buffer as a descriptor length.
const BUFFER_LEN: u32 = 2048;
pub const BUFFER_BYTES: usize = BUFFER_LEN as usize;
const PER_PAGE: usize = PAGE_SIZE / BUFFER_BYTES;
pub const RX_BUFFERS: usize = 16;
pub const TX_BUFFERS: usize = 16;
pub const RX_PAGES: usize = RX_BUFFERS / PER_PAGE;
pub const TX_PAGES: usize = TX_BUFFERS / PER_PAGE;
const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;
const RX_QUEUE_ENTRIES: u16 = queue_entries(RX_BUFFERS);
const TX_QUEUE_ENTRIES: u16 = queue_entries(TX_BUFFERS);
const _: () = assert!(HEADER_BYTES + MAX_FRAME <= BUFFER_BYTES);
const _: () = assert!(RX_BUFFERS <= u32::BITS as usize && TX_BUFFERS <= u32::BITS as usize);

/// A queue holding one chain per buffer needs this many entries.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a const fn cannot use TryFrom; the assert bounds the value"
)]
const fn queue_entries(buffers: usize) -> u16 {
    assert!(buffers <= virtio_core::MAX_QUEUE as usize);
    buffers as u16
}

/// The driver's DMA memory.
pub struct Pages {
    pub rx_queue: DmaPage,
    pub tx_queue: DmaPage,
    pub rx: [DmaPage; RX_PAGES],
    pub tx: [DmaPage; TX_PAGES],
}

/// Why initialization or an operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Setup(SetupError),
    /// The device has no MAC address (`VIRTIO_NET_F_MAC` not offered).
    NoMac,
    /// A frame to send is shorter than [`MIN_FRAME`] or longer than
    /// [`MAX_FRAME`].
    BadLength,
    /// Every transmit buffer is in flight.
    QueueFull,
    /// The caller's buffer is smaller than the next frame (which stays).
    BufferTooSmall,
    /// The device broke the ring protocol; it was reset.
    Malformed(Malformed),
    /// A ring violation reset the device; `reinitialize` first.
    Failed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(error) => write!(f, "device setup failed: {error}"),
            Self::NoMac => f.write_str("the device has no MAC address"),
            Self::BadLength => f.write_str("the frame length is not 14 to 1,514 bytes"),
            Self::QueueFull => f.write_str("every transmit buffer is in flight"),
            Self::BufferTooSmall => f.write_str("the buffer is smaller than the next frame"),
            Self::Malformed(malformed) => {
                write!(f, "the device broke the ring protocol: {malformed}")
            }
            Self::Failed => f.write_str("the device was reset and must be reinitialized"),
        }
    }
}

impl core::error::Error for Error {}

impl From<SetupError> for Error {
    fn from(error: SetupError) -> Self {
        Self::Setup(error)
    }
}

/// Counters since the driver was created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames handed to the device.
    pub sent: u64,
    /// Frames received with valid metadata.
    pub received: u64,
    /// Frames dropped for bad metadata.
    pub dropped: u64,
    /// Ring violations (each reset the device).
    pub malformed: u64,
}

/// Fault injection for kernel tests (reachable only with `testing`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A receive completion naming a chain that does not exist.
    BogusReceive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ready,
    Failed,
}

/// A buffer's number within its pool, below 32 (the width of the masks).
///
/// The tables that remember which buffer a chain carries hold these rather
/// than [`Slot`]s, which keeps the driver small enough to build on a kernel
/// stack.
#[derive(Clone, Copy)]
struct BufferId(u8);

impl BufferId {
    /// This buffer's bit in the receive and transmit masks.
    fn bit(self) -> u32 {
        1 << self.0
    }
}

/// One packet buffer inside a DMA page the driver owns.
///
/// Only [`buffers`] and [`slot_of`] create one, from the pages
/// `VirtioNet::new`'s contract covers, so the accessors below stay inside a
/// mapped, exclusively owned buffer.
#[derive(Clone, Copy)]
struct Slot {
    page: DmaPage,
    offset: usize,
    id: BufferId,
}

/// The buffers of `pages`, [`PER_PAGE`] to a page, numbered from 0.
fn buffers<const N: usize>(pages: [DmaPage; N]) -> impl Iterator<Item = Slot> {
    let slots = pages
        .into_iter()
        .flat_map(|page| (0..PER_PAGE).map(move |position| (page, position * BUFFER_BYTES)));

    (0..=u8::MAX)
        .zip(slots)
        .map(|(index, (page, offset))| Slot {
            page,
            offset,
            id: BufferId(index),
        })
}

/// The buffer `id` of `pages`, the pool [`buffers`] numbered it in.
#[expect(
    clippy::indexing_slicing,
    reason = "ids come from `buffers` over the same pool, so the page exists"
)]
fn slot_of<const N: usize>(pages: [DmaPage; N], id: BufferId) -> Slot {
    let index = usize::from(id.0);

    Slot {
        page: pages[index / PER_PAGE],
        offset: index % PER_PAGE * BUFFER_BYTES,
        id,
    }
}

impl Slot {
    /// The buffer's address for the device.
    fn addr(&self) -> u64 {
        self.page.phys + self.offset as u64
    }

    fn read8(&self, at: usize) -> u8 {
        debug_assert!(at < BUFFER_BYTES);
        // SAFETY: a driver-owned buffer (see `Slot`), read volatile because
        // the device writes it; callers stay below BUFFER_BYTES.
        unsafe { dma::read8(self.page, self.offset + at) }
    }

    fn read16(&self, at: usize) -> u16 {
        debug_assert!(at + 2 <= BUFFER_BYTES);
        // SAFETY: as in `read8`; `at` is even, so the access is aligned.
        unsafe { dma::read16(self.page, self.offset + at) }
    }

    fn write8(&self, at: usize, value: u8) {
        debug_assert!(at < BUFFER_BYTES);
        // SAFETY: as in `read8`; the device reads this buffer once posted.
        unsafe { dma::write8(self.page, self.offset + at, value) }
    }

    /// The `virtio_net_hdr` fields the driver checks: `flags`, `gso_type`,
    /// and `num_buffers`.
    fn header(&self) -> (u8, u8, u16) {
        (self.read8(0), self.read8(1), self.read16(10))
    }

    /// Writes an all-zero header (no offloads) and `frame` after it.
    fn write_packet(&self, frame: &[u8]) -> Result<(), Error> {
        if frame.len() > MAX_FRAME {
            return Err(Error::BadLength);
        }

        for at in 0..HEADER_BYTES {
            self.write8(at, 0);
        }
        for (index, &byte) in frame.iter().enumerate() {
            self.write8(HEADER_BYTES + index, byte);
        }
        Ok(())
    }

    /// Copies the frame after the header into `out`.
    fn read_frame(&self, out: &mut [u8]) -> Result<(), Error> {
        if out.len() > MAX_FRAME {
            return Err(Error::BadLength);
        }

        for (index, byte) in out.iter_mut().enumerate() {
            *byte = self.read8(HEADER_BYTES + index);
        }
        Ok(())
    }
}

/// The buffer each in-flight chain head carries.
struct HeadTable([Option<BufferId>; virtio_core::MAX_QUEUE as usize]);

impl HeadTable {
    const fn new() -> Self {
        Self([None; virtio_core::MAX_QUEUE as usize])
    }

    /// Records that the chain `head`, which a queue's `add` returned,
    /// carries the buffer `id`.
    fn set(&mut self, head: u16, id: BufferId) {
        #[expect(
            clippy::indexing_slicing,
            reason = "`add` returns heads below MAX_QUEUE, the table length"
        )]
        {
            self.0[usize::from(head)] = Some(id);
        }
    }

    /// The buffer behind `head`, if a chain with that head was recorded.
    fn get(&self, head: u16) -> Option<BufferId> {
        self.0.get(usize::from(head)).copied().flatten()
    }
}

/// A received frame waiting to be read.
#[derive(Clone, Copy)]
struct ReadyFrame {
    id: BufferId,
    length: usize,
}

/// The driver.
pub struct VirtioNet<R: Registers> {
    transport: Transport<R>,
    rx_queue_page: DmaPage,
    tx_queue_page: DmaPage,
    rx_pages: [DmaPage; RX_PAGES],
    tx_pages: [DmaPage; TX_PAGES],
    rx: SplitQueue,
    tx: SplitQueue,
    rx_notify: usize,
    tx_notify: usize,
    mac: [u8; 6],
    rx_buffer_of: HeadTable,
    tx_buffer_of: HeadTable,
    /// Transmit buffers not in flight (bit per buffer).
    tx_free: u32,
    /// Received frames not yet read, a ring with the oldest at
    /// `ready_start`.
    ready: [Option<ReadyFrame>; RX_BUFFERS],
    ready_start: usize,
    ready_len: usize,
    state: State,
    stats: Stats,
}

impl<R: Registers> VirtioNet<R> {
    /// Resets and initializes the device, and posts every receive buffer.
    ///
    /// # Safety
    ///
    /// Every page in `pages` must be a distinct, mapped, 4 KiB-aligned page
    /// that the driver owns exclusively for its whole lifetime, and its
    /// `phys` must be the address the device uses to reach the same memory.
    ///
    /// # Errors
    ///
    /// `Setup` for a failed transport step (a region too small, a reset
    /// that does not finish, a legacy-only device, rejected features, a
    /// missing or too small queue), `NoMac` if the device has no MAC
    /// address.
    pub unsafe fn new(regions: Regions<R>, pages: Pages) -> Result<Self, Error> {
        let transport = Transport::new(regions, 6)?;
        // SAFETY: the caller's contract covers the queue pages.
        let rx = unsafe { SplitQueue::new(pages.rx_queue, 1) };
        // SAFETY: as above.
        let tx = unsafe { SplitQueue::new(pages.tx_queue, 1) };
        let mut driver = Self {
            transport,
            rx_queue_page: pages.rx_queue,
            tx_queue_page: pages.tx_queue,
            rx_pages: pages.rx,
            tx_pages: pages.tx,
            rx,
            tx,
            rx_notify: 0,
            tx_notify: 0,
            mac: [0; 6],
            rx_buffer_of: HeadTable::new(),
            tx_buffer_of: HeadTable::new(),
            tx_free: 0,
            ready: [None; RX_BUFFERS],
            ready_start: 0,
            ready_len: 0,
            state: State::Failed,
            stats: Stats::default(),
        };
        driver.initialize()?;
        Ok(driver)
    }

    pub const fn mac(&self) -> [u8; 6] {
        self.mac
    }

    pub const fn stats(&self) -> Stats {
        self.stats
    }

    pub fn failed(&self) -> bool {
        self.state == State::Failed
    }

    /// Received frames waiting to be read (after the last `poll`).
    pub const fn pending(&self) -> usize {
        self.ready_len
    }

    /// Transmit buffers free for `send` (after the last `poll`).
    pub fn free_transmit_buffers(&self) -> u32 {
        self.tx_free.count_ones()
    }

    /// Resets the device and sets it up again (after `Failed`). Unread
    /// frames are discarded.
    ///
    /// # Errors
    ///
    /// The same errors as [`VirtioNet::new`].
    pub fn reinitialize(&mut self) -> Result<(), Error> {
        self.initialize()
    }

    fn initialize(&mut self) -> Result<(), Error> {
        self.state = State::Failed;
        self.transport.reset()?;

        let result = self.setup();
        if result.is_err() {
            self.transport.fail();
        }
        result
    }

    fn setup(&mut self) -> Result<(), Error> {
        let features = self.transport.negotiate(F_MAC)?;
        if features & F_MAC == 0 {
            return Err(Error::NoMac);
        }

        let (rx_size, rx_notify) = self.transport.setup_queue(&QueueSetup {
            index: RX_QUEUE,
            limit: RX_QUEUE_ENTRIES,
            minimum: RX_QUEUE_ENTRIES,
            page: self.rx_queue_page,
            vector: None,
        })?;
        let (tx_size, tx_notify) = self.transport.setup_queue(&QueueSetup {
            index: TX_QUEUE,
            limit: TX_QUEUE_ENTRIES,
            minimum: TX_QUEUE_ENTRIES,
            page: self.tx_queue_page,
            vector: None,
        })?;
        let mac = self
            .transport
            .read_config(|device| core::array::from_fn(|i| device.read8(i)))?;

        // SAFETY: `new`'s contract covers the queue pages; the device was
        // reset above and does not use the old queues.
        self.rx = unsafe { SplitQueue::new(self.rx_queue_page, rx_size) };
        // SAFETY: as above.
        self.tx = unsafe { SplitQueue::new(self.tx_queue_page, tx_size) };

        self.rx_notify = rx_notify;
        self.tx_notify = tx_notify;
        self.mac = mac;
        self.tx_free = buffers(self.tx_pages).fold(0, |free, slot| free | slot.id.bit());
        self.ready = [None; RX_BUFFERS];
        self.ready_start = 0;
        self.ready_len = 0;

        for slot in buffers(self.rx_pages) {
            self.post(slot)
                .map_err(|_| Error::Setup(SetupError::BadQueue))?;
        }
        self.transport.ready()?;
        self.transport.notify(self.rx_notify, RX_QUEUE);
        self.state = State::Ready;
        Ok(())
    }

    /// Hands receive buffer `slot` to the device (no notify).
    fn post(&mut self, slot: Slot) -> Result<(), QueueFull> {
        let head = self.rx.add(&[Buffer {
            addr: slot.addr(),
            len: BUFFER_LEN,
            device_writes: true,
        }])?;
        self.rx_buffer_of.set(head, slot.id);
        Ok(())
    }

    fn violation(&mut self, malformed: Malformed) -> Error {
        self.stats.malformed += 1;
        self.state = State::Failed;
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the driver is already Failed; reinitialize resets again"
        )]
        let _ = self.transport.reset();
        Error::Malformed(malformed)
    }

    /// Takes every completion the device has made: frees sent buffers, and
    /// queues (or drops) received frames.
    ///
    /// # Errors
    ///
    /// `Failed` after an earlier violation; `Malformed` if a completion
    /// breaks the ring protocol (the device is reset).
    pub fn poll(&mut self) -> Result<(), Error> {
        if self.state != State::Ready {
            return Err(Error::Failed);
        }

        self.reclaim_transmitted()?;
        self.take_received()
    }

    fn reclaim_transmitted(&mut self) -> Result<(), Error> {
        loop {
            let used = match self.tx.used() {
                Ok(Some(used)) => used,
                Ok(None) => return Ok(()),
                Err(malformed) => return Err(self.violation(malformed)),
            };

            let id = self.tx_buffer(used.head)?;
            self.tx_free |= id.bit();
        }
    }

    /// Queues or drops every receive completion. The dropped frames' buffers
    /// go back to the device only after the last completion, so the loop
    /// takes at most the chains that were in flight when it started
    /// (`RX_BUFFERS`), whatever the device does meanwhile.
    fn take_received(&mut self) -> Result<(), Error> {
        let mut dropped_buffers = 0u32;

        loop {
            let used = match self.rx.used() {
                Ok(Some(used)) => used,
                Ok(None) => break,
                Err(malformed) => return Err(self.violation(malformed)),
            };

            let id = self.rx_buffer(used.head)?;
            match check_frame(slot_of(self.rx_pages, id), used.len) {
                Some(length) => self.queue_frame(id, length),
                None => {
                    self.stats.dropped += 1;
                    dropped_buffers |= id.bit();
                }
            }
        }

        if dropped_buffers != 0 {
            self.repost(dropped_buffers)?;
        }
        Ok(())
    }

    /// The receive buffer behind a chain head the queue accepted.
    fn rx_buffer(&mut self, head: u16) -> Result<BufferId, Error> {
        let id = self.rx_buffer_of.get(head);

        id.ok_or_else(|| self.violation(Malformed::UsedId))
    }

    /// The transmit buffer behind a chain head the queue accepted.
    fn tx_buffer(&mut self, head: u16) -> Result<BufferId, Error> {
        let id = self.tx_buffer_of.get(head);

        id.ok_or_else(|| self.violation(Malformed::UsedId))
    }

    /// The ring cell `offset` frames after the oldest unread one.
    #[expect(
        clippy::indexing_slicing,
        reason = "the index is reduced modulo the array length"
    )]
    fn ready_cell(&mut self, offset: usize) -> &mut Option<ReadyFrame> {
        &mut self.ready[(self.ready_start + offset) % RX_BUFFERS]
    }

    /// Appends a received frame to the unread ones. There is always room:
    /// a buffer holding an unread frame is not posted, so no more than
    /// `RX_BUFFERS` frames can wait.
    fn queue_frame(&mut self, id: BufferId, length: usize) {
        *self.ready_cell(self.ready_len) = Some(ReadyFrame { id, length });
        self.ready_len += 1;
        self.stats.received += 1;
    }

    /// Re-posts the receive buffers named by the bits of `buffers`, and
    /// notifies the device once.
    ///
    /// The buffers' own chains were just freed, so there is room; a queue
    /// without it means the device completed more chains than it was given,
    /// which is a violation.
    fn repost(&mut self, wanted: u32) -> Result<(), Error> {
        for slot in buffers(self.rx_pages) {
            if wanted & slot.id.bit() != 0 {
                self.post_or_fail(slot)?;
            }
        }
        self.transport.notify(self.rx_notify, RX_QUEUE);
        Ok(())
    }

    /// Posts `slot`, which was just freed; no room is a violation.
    fn post_or_fail(&mut self, slot: Slot) -> Result<(), Error> {
        self.post(slot)
            .map_err(|_| self.violation(Malformed::UsedIndex))
    }

    /// Copies the oldest received frame into `out` and re-posts its buffer.
    /// `None` if there is no frame.
    ///
    /// # Errors
    ///
    /// `BufferTooSmall` if `out` is shorter than the frame (which stays);
    /// otherwise the errors of [`VirtioNet::poll`].
    pub fn receive(&mut self, out: &mut [u8]) -> Result<Option<usize>, Error> {
        self.poll()?;
        let Some(frame) = *self.ready_cell(0) else {
            return Ok(None);
        };

        let target = out.get_mut(..frame.length).ok_or(Error::BufferTooSmall)?;
        let slot = slot_of(self.rx_pages, frame.id);
        slot.read_frame(target)?;

        *self.ready_cell(0) = None;
        self.ready_start = (self.ready_start + 1) % RX_BUFFERS;
        self.ready_len -= 1;
        self.post_or_fail(slot)?;
        self.transport.notify(self.rx_notify, RX_QUEUE);
        Ok(Some(frame.length))
    }

    /// Hands `frame` to the device.
    ///
    /// # Errors
    ///
    /// `BadLength` if `frame` is not [`MIN_FRAME`] to [`MAX_FRAME`] bytes;
    /// `QueueFull` if every transmit buffer is in flight; otherwise the
    /// errors of [`VirtioNet::poll`].
    pub fn send(&mut self, frame: &[u8]) -> Result<(), Error> {
        if !(MIN_FRAME..=MAX_FRAME).contains(&frame.len()) {
            return Err(Error::BadLength);
        }
        let descriptor_len =
            u32::try_from(HEADER_BYTES + frame.len()).map_err(|_| Error::BadLength)?;

        self.poll()?;
        let tx_free = self.tx_free;
        let slot = buffers(self.tx_pages)
            .find(|slot| tx_free & slot.id.bit() != 0)
            .ok_or(Error::QueueFull)?;
        slot.write_packet(frame)?;

        let head = self
            .tx
            .add(&[Buffer {
                addr: slot.addr(),
                len: descriptor_len,
                device_writes: false,
            }])
            .map_err(|_| Error::QueueFull)?;

        self.tx_free &= !slot.id.bit();
        self.tx_buffer_of.set(head, slot.id);
        self.stats.sent += 1;
        self.transport.notify(self.tx_notify, TX_QUEUE);
        Ok(())
    }

    /// Injects `fault` (kernel tests); the next `poll` meets it.
    #[cfg(any(test, feature = "testing"))]
    pub fn inject(&mut self, fault: Fault) {
        match fault {
            Fault::BogusReceive => {
                let bogus = u32::from(self.rx.size()) + 7;
                self.rx.forge_used(bogus, 60);
            }
        }
    }
}

/// The frame length, if the device's metadata for the buffer `slot` is
/// valid after it reported `used` bytes.
fn check_frame(slot: Slot, used: u32) -> Option<usize> {
    let length = (used as usize).checked_sub(HEADER_BYTES)?;
    if !(MIN_FRAME..=MAX_FRAME).contains(&length) {
        return None;
    }

    let (flags, gso, num_buffers) = slot.header();

    // No checksum or segmentation offload was negotiated, and without
    // mergeable buffers every frame is one buffer. Devices fill
    // `num_buffers` only with mergeable buffers (QEMU leaves it 0), so 0 and
    // 1 both mean one.
    (flags == 0 && gso == 0 && num_buffers <= 1).then_some(length)
}

#[cfg(test)]
mod tests;
