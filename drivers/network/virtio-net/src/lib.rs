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

use virtio_core::{Buffer, SplitQueue, Transport, dma};
pub use virtio_core::{
    Capability, DmaPage, F_VERSION_1, PAGE_SIZE, Regions, Registers, SetupError, common,
};

/// `VIRTIO_NET_F_MAC`: the device has a MAC address in its configuration.
pub const F_MAC: u64 = 1 << 5;
/// `virtio_net_hdr` with `VIRTIO_F_VERSION_1` (it includes `num_buffers`).
pub const HEADER_BYTES: usize = 12;
/// An Ethernet II header: the shortest frame accepted.
pub const MIN_FRAME: usize = 14;
/// The longest frame: a 1,500-byte payload and the Ethernet header (no FCS,
/// no VLAN tag).
pub const MAX_FRAME: usize = 1514;
pub const BUFFER_BYTES: usize = 2048;
const PER_PAGE: usize = PAGE_SIZE / BUFFER_BYTES;
pub const RX_BUFFERS: usize = 16;
pub const TX_BUFFERS: usize = 16;
pub const RX_PAGES: usize = RX_BUFFERS / PER_PAGE;
pub const TX_PAGES: usize = TX_BUFFERS / PER_PAGE;
const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;
const _: () = assert!(HEADER_BYTES + MAX_FRAME <= BUFFER_BYTES);
const _: () = assert!(RX_BUFFERS <= u32::BITS as usize && TX_BUFFERS <= u32::BITS as usize);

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
    Malformed(virtio_core::Malformed),
    /// A ring violation reset the device; `reinitialize` first.
    Failed,
}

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

/// The driver.
pub struct VirtioNet<R: Registers> {
    transport: Transport<R>,
    pages: Pages,
    rx: SplitQueue,
    tx: SplitQueue,
    rx_notify: usize,
    tx_notify: usize,
    mac: [u8; 6],
    /// Which buffer each in-flight chain head is.
    rx_buffer_of: [u8; virtio_core::MAX_QUEUE as usize],
    tx_buffer_of: [u8; virtio_core::MAX_QUEUE as usize],
    /// Transmit buffers not in flight (bit per buffer).
    tx_free: u32,
    /// Received frames not yet read, oldest first: (buffer, frame length).
    ready: [(u8, u16); RX_BUFFERS],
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
    pub unsafe fn new(regions: Regions<R>, pages: Pages) -> Result<Self, Error> {
        let transport = Transport::new(regions, 6)?;
        // SAFETY: the caller's contract covers the queue pages.
        let (rx, tx) = unsafe {
            (
                SplitQueue::new(pages.rx_queue, 1),
                SplitQueue::new(pages.tx_queue, 1),
            )
        };
        let mut driver = Self {
            transport,
            pages,
            rx,
            tx,
            rx_notify: 0,
            tx_notify: 0,
            mac: [0; 6],
            rx_buffer_of: [0; virtio_core::MAX_QUEUE as usize],
            tx_buffer_of: [0; virtio_core::MAX_QUEUE as usize],
            tx_free: 0,
            ready: [(0, 0); RX_BUFFERS],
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

        let (rx_size, rx_notify) = self.transport.setup_queue(
            RX_QUEUE,
            RX_BUFFERS as u16,
            RX_BUFFERS as u16,
            self.pages.rx_queue,
        )?;
        let (tx_size, tx_notify) = self.transport.setup_queue(
            TX_QUEUE,
            TX_BUFFERS as u16,
            TX_BUFFERS as u16,
            self.pages.tx_queue,
        )?;
        let mac = self
            .transport
            .read_config(|device| core::array::from_fn(|i| device.read8(i)))?;

        // SAFETY: `new`'s contract covers the queue pages; the device was
        // reset above and does not use the old queues.
        unsafe {
            self.rx = SplitQueue::new(self.pages.rx_queue, rx_size);
            self.tx = SplitQueue::new(self.pages.tx_queue, tx_size);
        }

        self.rx_notify = rx_notify;
        self.tx_notify = tx_notify;
        self.mac = mac;
        self.tx_free = (1u32 << TX_BUFFERS) - 1;
        self.ready_start = 0;
        self.ready_len = 0;

        for buffer in 0..RX_BUFFERS {
            self.post(buffer)
                .map_err(|_| Error::Setup(SetupError::BadQueue))?;
        }
        self.transport.ready()?;
        self.transport.notify(self.rx_notify, RX_QUEUE);
        self.state = State::Ready;
        Ok(())
    }

    fn rx_page(&self, buffer: usize) -> (DmaPage, usize) {
        let page = self.pages.rx[(buffer / PER_PAGE).min(RX_PAGES - 1)];
        (page, (buffer % PER_PAGE) * BUFFER_BYTES)
    }

    fn tx_page(&self, buffer: usize) -> (DmaPage, usize) {
        let page = self.pages.tx[(buffer / PER_PAGE).min(TX_PAGES - 1)];
        (page, (buffer % PER_PAGE) * BUFFER_BYTES)
    }

    /// Hands receive buffer `buffer` to the device (no notify).
    fn post(&mut self, buffer: usize) -> Result<(), virtio_core::QueueFull> {
        let (page, offset) = self.rx_page(buffer);
        let head = self.rx.add(&[Buffer {
            addr: page.phys + offset as u64,
            len: BUFFER_BYTES as u32,
            device_writes: true,
        }])?;
        self.rx_buffer_of[usize::from(head)] = buffer as u8;
        Ok(())
    }

    fn violation(&mut self, malformed: virtio_core::Malformed) -> Error {
        self.stats.malformed += 1;
        self.state = State::Failed;
        let _ = self.transport.reset();
        Error::Malformed(malformed)
    }

    /// Takes every completion the device has made: frees sent buffers, and
    /// queues (or drops) received frames.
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

            let buffer = self.tx_buffer_of[usize::from(used.head)];
            self.tx_free |= 1 << buffer;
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

            let buffer = usize::from(self.rx_buffer_of[usize::from(used.head)]);
            match self.check_frame(buffer, used.len as usize) {
                Some(length) => self.queue_frame(buffer, length),
                None => {
                    self.stats.dropped += 1;
                    dropped_buffers |= 1 << buffer;
                }
            }
        }

        if dropped_buffers != 0 {
            self.repost(dropped_buffers);
        }
        Ok(())
    }

    /// Appends a received frame to the unread ones. There is always room:
    /// a buffer holding an unread frame is not posted, so no more than
    /// `RX_BUFFERS` frames can wait.
    fn queue_frame(&mut self, buffer: usize, length: usize) {
        let slot = (self.ready_start + self.ready_len) % RX_BUFFERS;
        self.ready[slot] = (buffer as u8, length as u16);
        self.ready_len += 1;
        self.stats.received += 1;
    }

    /// Re-posts the receive buffers named by the bits of `buffers`, and
    /// notifies the device once.
    fn repost(&mut self, buffers: u32) {
        for buffer in 0..RX_BUFFERS {
            if buffers & (1 << buffer) != 0 {
                // The buffer's own chain was just freed, so there is room.
                let _ = self.post(buffer);
            }
        }
        self.transport.notify(self.rx_notify, RX_QUEUE);
    }

    /// The frame length, if the device's metadata for `buffer` is valid.
    fn check_frame(&self, buffer: usize, used: usize) -> Option<usize> {
        let length = used.checked_sub(HEADER_BYTES)?;
        if !(MIN_FRAME..=MAX_FRAME).contains(&length) {
            return None;
        }

        let (page, offset) = self.rx_page(buffer);
        // SAFETY: `new`'s contract: the page is the driver's; the header is
        // inside the buffer, which is inside the page.
        let (flags, gso, buffers) = unsafe {
            (
                dma::read8(page, offset),
                dma::read8(page, offset + 1),
                dma::read16(page, offset + 10),
            )
        };

        // No checksum or segmentation offload was negotiated, and without
        // mergeable buffers every frame is one buffer. Devices fill
        // `num_buffers` only with mergeable buffers (QEMU leaves it 0), so
        // 0 and 1 both mean one.
        (flags == 0 && gso == 0 && buffers <= 1).then_some(length)
    }

    /// Copies the oldest received frame into `out` and re-posts its buffer.
    /// `None` if there is no frame.
    pub fn receive(&mut self, out: &mut [u8]) -> Result<Option<usize>, Error> {
        self.poll()?;
        if self.ready_len == 0 {
            return Ok(None);
        }

        let (buffer, length) = self.ready[self.ready_start];
        let (buffer, length) = (usize::from(buffer), usize::from(length));
        let target = out.get_mut(..length).ok_or(Error::BufferTooSmall)?;
        let (page, offset) = self.rx_page(buffer);
        for (index, byte) in target.iter_mut().enumerate() {
            // SAFETY: as in `check_frame`; the frame lies inside the buffer
            // (its length was checked against it).
            *byte = unsafe { dma::read8(page, offset + HEADER_BYTES + index) };
        }

        self.ready_start = (self.ready_start + 1) % RX_BUFFERS;
        self.ready_len -= 1;
        if self.post(buffer).is_ok() {
            self.transport.notify(self.rx_notify, RX_QUEUE);
        }
        Ok(Some(length))
    }

    /// Hands `frame` to the device.
    pub fn send(&mut self, frame: &[u8]) -> Result<(), Error> {
        if !(MIN_FRAME..=MAX_FRAME).contains(&frame.len()) {
            return Err(Error::BadLength);
        }
        self.poll()?;
        if self.tx_free == 0 {
            return Err(Error::QueueFull);
        }

        let buffer = self.tx_free.trailing_zeros() as usize;
        let (page, offset) = self.tx_page(buffer);
        // SAFETY: `new`'s contract; header and frame fit the buffer (checked
        // at compile time), which lies inside the page.
        unsafe {
            for index in 0..HEADER_BYTES {
                dma::write8(page, offset + index, 0);
            }
            for (index, &byte) in frame.iter().enumerate() {
                dma::write8(page, offset + HEADER_BYTES + index, byte);
            }
        }

        let head = self
            .tx
            .add(&[Buffer {
                addr: page.phys + offset as u64,
                len: (HEADER_BYTES + frame.len()) as u32,
                device_writes: false,
            }])
            .map_err(|_| Error::QueueFull)?;

        self.tx_free &= !(1 << buffer);
        self.tx_buffer_of[usize::from(head)] = buffer as u8;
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

#[cfg(test)]
mod tests;
