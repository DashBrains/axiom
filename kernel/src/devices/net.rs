//! The network device: binds the first modern VirtIO network PCI function and
//! serves raw Ethernet frames through the kernel's one `NetDevice` object.
//!
//! - **Binding:** vendor `0x1af4`, device `0x1041` (modern virtio-net), the
//!   first one found. No interrupts.
//! - **Polling:** the device is polled whenever the object is used: each
//!   send and receive, and each readiness check by `wait_any`. A thread
//!   waiting on the device in `wait_any` is woken every tick to poll
//!   again (`POLL_TICKS`), so frames are noticed within a tick.
//! - **Buffers and backpressure:** the driver's fixed pools (16 + 16
//!   buffers, 18 DMA pages). Unread frames hold receive buffers; while all
//!   16 do, the device keeps (QEMU queues) or drops further frames. A send
//!   with every transmit buffer in flight is `Busy`.
//! - **Locking:** `NET` is held for one operation. It is taken alone, or
//!   after `OBJECTS` (readiness inside `wait_any`), never before it, and no
//!   interrupt handler takes it.

use core::fmt;

use spin::Mutex;
use virtio_net::{Pages, RX_PAGES, Stats, TX_PAGES, VirtioNet};

use super::virtio::{Region, SetupError, VIRTIO_VENDOR, dma_page, regions};
use crate::memory::MemoryError;

/// Device ID of a modern (non-transitional) virtio-net device.
pub(crate) const VIRTIO_NET_MODERN: u16 = 0x1041;
/// Ticks between polls while a thread waits on the device.
pub(crate) const POLL_TICKS: u64 = 1;

/// Why the network layer refused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetError {
    /// No device was bound.
    NoDevice,
    /// A device was found but could not be set up.
    Setup(SetupError),
    Driver(virtio_net::Error),
}

/// What `info` reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Info {
    pub address: pci::Address,
    pub mac: [u8; 6],
    pub stats: Stats,
    pub pending: usize,
    pub failed: bool,
}

impl fmt::Display for Info {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pci::Address {
            bus,
            device,
            function,
        } = self.address;
        let [a, b, c, d, e, g] = self.mac;
        write!(
            f,
            "virtio-net at {bus:02x}:{device:02x}.{function}, mac {a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}, \
             {} sent, {} received, {} dropped, {} malformed{}",
            self.stats.sent,
            self.stats.received,
            self.stats.dropped,
            self.stats.malformed,
            if self.failed { ", failed" } else { "" },
        )
    }
}

struct Net {
    address: pci::Address,
    driver: VirtioNet<Region>,
}

// SAFETY: the only non-`Send` parts are the driver's DMA page pointers.
// They are permanent kernel-window addresses (D2), valid in every address
// space (the kernel half is shared, P6), and the driver behind them is
// reached only through the `NET` lock, by one context at a time.
unsafe impl Send for Net {}

static NET: Mutex<Option<Net>> = Mutex::new(None);

/// Finds and binds the network device. Called once by `devices::init`.
pub(super) fn probe() -> Result<Info, NetError> {
    let (functions, count) = super::functions();
    let function = functions
        .iter()
        .take(count)
        .flatten()
        .find(|f| f.vendor_id == VIRTIO_VENDOR && f.device_id == VIRTIO_NET_MODERN)
        .copied()
        .ok_or(NetError::NoDevice)?;

    let regions = super::with_config(|config| regions(config, function.address, 6))
        .ok_or(NetError::NoDevice)?
        .map_err(NetError::Setup)?;
    let pages = dma_pages().map_err(|error| NetError::Setup(SetupError::Memory(error)))?;

    // SAFETY: the pages are fresh DMA pages (zeroed RAM frames mapped into
    // the DMA window), permanent and owned by this driver alone; `phys` is
    // the address the device uses (no IOMMU).
    let driver = unsafe { VirtioNet::new(regions, pages) }.map_err(NetError::Driver)?;

    let net = Net {
        address: function.address,
        driver,
    };
    let info = describe(&net);
    *NET.lock() = Some(net);

    Ok(info)
}

/// The driver's permanent DMA pages: two queues and the buffer pools.
fn dma_pages() -> Result<Pages, MemoryError> {
    let rx_queue = dma_page()?;
    let tx_queue = dma_page()?;

    let mut rx = [rx_queue; RX_PAGES];
    for slot in &mut rx {
        *slot = dma_page()?;
    }

    let mut tx = [tx_queue; TX_PAGES];
    for slot in &mut tx {
        *slot = dma_page()?;
    }

    Ok(Pages {
        rx_queue,
        tx_queue,
        rx,
        tx,
    })
}

fn describe(net: &Net) -> Info {
    Info {
        address: net.address,
        mac: net.driver.mac(),
        stats: net.driver.stats(),
        pending: net.driver.pending(),
        failed: net.driver.failed(),
    }
}

fn with_net<R>(f: impl FnOnce(&mut Net) -> Result<R, NetError>) -> Result<R, NetError> {
    let mut net = NET.lock();
    f(net.as_mut().ok_or(NetError::NoDevice)?)
}

/// The bound device, if any.
pub(crate) fn info() -> Option<Info> {
    NET.lock().as_ref().map(describe)
}

/// Whether a device is bound.
pub(crate) fn present() -> bool {
    NET.lock().is_some()
}

/// Hands one frame to the device.
pub(crate) fn send(frame: &[u8]) -> Result<(), NetError> {
    with_net(|net| net.driver.send(frame).map_err(NetError::Driver))
}

/// Copies the oldest received frame into `out`; `None` if none.
pub(crate) fn receive(out: &mut [u8]) -> Result<Option<usize>, NetError> {
    with_net(|net| net.driver.receive(out).map_err(NetError::Driver))
}

/// Polls, and says whether a waiter should return: a frame is waiting, or
/// the device has failed (so `net_receive` reports it).
pub(crate) fn ready() -> bool {
    with_net(|net| {
        let polled = net.driver.poll();
        Ok(polled.is_err() || net.driver.pending() > 0)
    })
    .unwrap_or(true)
}

/// Received frames waiting to be read (test kernels).
#[cfg(any(feature = "test-net", feature = "test-netd"))]
pub(crate) fn pending() -> usize {
    with_net(|net| {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a failed poll marks the device failed, which `info` reports"
        )]
        let _ = net.driver.poll();
        Ok(net.driver.pending())
    })
    .unwrap_or(0)
}

/// Injects a fault into the driver (test kernels).
#[cfg(any(feature = "test-net", feature = "test-netd"))]
pub(crate) fn inject(fault: virtio_net::Fault) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "without a device there is nothing to inject into"
    )]
    let _ = with_net(|net| {
        net.driver.inject(fault);
        Ok(())
    });
}

/// Resets the device and sets it up again (test kernels).
#[cfg(any(feature = "test-net", feature = "test-netd"))]
pub(crate) fn reinitialize() -> Result<(), NetError> {
    with_net(|net| net.driver.reinitialize().map_err(NetError::Driver))
}
