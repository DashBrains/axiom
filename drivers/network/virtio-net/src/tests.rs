//! Host tests against a simulated VirtIO network device. The device reads
//! and writes the driver's DMA pages through their "physical" addresses,
//! like hardware would, and can be told to misbehave.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use virtio_core::{DESC_WRITE, STATUS_DRIVER_OK, STATUS_FEATURES_OK, common as reg};

use super::*;

#[repr(C, align(4096))]
struct Page([u8; PAGE_SIZE]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Misbehave {
    None,
    /// Receive completions report this many extra bytes.
    LengthOff(i32),
    /// Receive headers carry this GSO type.
    Gso(u8),
    /// Receive headers carry this `num_buffers`.
    Buffers(u16),
    /// Receive completions name a chain that is not in flight.
    WrongId,
    /// The receive used index jumps past every chain in flight.
    JumpIndex,
    /// Transmit chains are taken but never completed.
    HoldTransmits,
    /// Every posted receive buffer is completed at once with a frame too
    /// short to be valid, for as long as buffers are posted.
    InvalidFlood,
}

#[derive(Default, Clone, Copy)]
struct Queue {
    size: u16,
    enable: u16,
    desc: u64,
    driver: u64,
    device: u64,
    last_avail: u16,
    used_idx: u16,
}

/// A used element the device writes, and how far it moves the used index.
#[derive(Clone, Copy)]
struct Completion {
    id: u32,
    len: u32,
    step: u16,
}

impl Completion {
    /// A well-formed completion of the chain `head` with `len` bytes.
    fn of(head: u16, len: u32) -> Self {
        Self {
            id: u32::from(head),
            len,
            step: 1,
        }
    }
}

struct Device {
    status: u8,
    feature_select: u32,
    driver_feature_select: u32,
    offered: u64,
    accepted: u64,
    queue_select: u16,
    queues: [Queue; 2],
    mac: [u8; 6],
    memory: HashMap<u64, *mut u8>,
    /// Frames waiting for receive buffers.
    incoming: VecDeque<Vec<u8>>,
    /// Frames the driver sent.
    sent: Vec<Vec<u8>>,
    /// Receive buffers completed so far.
    receive_completions: usize,
    misbehave: Misbehave,
    resets: usize,
}

/// `value` converted to a narrower type the test knows it fits.
fn narrow<T, U>(value: U) -> T
where
    T: TryFrom<U>,
    T::Error: fmt::Debug,
{
    T::try_from(value).unwrap()
}

const NOTIFY_MULTIPLIER: u32 = 4;
const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
/// More flood completions than a test ever asks for: past it, a single poll
/// is taking buffers without end, and the test fails instead of hanging.
const FLOOD_LIMIT: usize = 100 * RX_BUFFERS;

impl Device {
    fn new() -> Self {
        Self {
            status: 0,
            feature_select: 0,
            driver_feature_select: 0,
            offered: F_VERSION_1 | F_MAC | (1 << 0) | (1 << 15),
            accepted: 0,
            queue_select: 0,
            queues: [Queue::default(); 2],
            mac: MAC,
            memory: HashMap::new(),
            incoming: VecDeque::new(),
            sent: Vec::new(),
            receive_completions: 0,
            misbehave: Misbehave::None,
            resets: 0,
        }
    }

    fn ptr(&self, phys: u64) -> *mut u8 {
        let base = self.memory[&(phys & !0xfff)];
        base.wrapping_add((phys & 0xfff) as usize)
    }

    /// The start of a `len`-byte buffer at `phys`, found once rather than
    /// per byte. The buffer must lie in one test page: the pages are not
    /// contiguous.
    fn buffer(&self, phys: u64, len: u32) -> *mut u8 {
        assert!(
            (phys & 0xfff) + u64::from(len) <= 0x1000,
            "a DMA buffer crosses a page"
        );
        self.ptr(phys)
    }

    fn read<T: Copy>(&self, phys: u64) -> T {
        // SAFETY: tests map only live, page-aligned test pages.
        unsafe { core::ptr::read_volatile(self.ptr(phys).cast::<T>()) }
    }

    fn write<T>(&self, phys: u64, value: T) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.ptr(phys).cast::<T>(), value) }
    }

    fn reset(&mut self) {
        self.resets += 1;
        self.status = 0;
        self.accepted = 0;
        self.queues = [Queue::default(); 2];
    }

    fn running(&self) -> bool {
        self.status & STATUS_DRIVER_OK != 0
    }

    /// Takes the next available chain of queue `q`: its head and the first
    /// descriptor (every chain here is one descriptor).
    fn take(&mut self, q: usize) -> Option<(u16, u64, u32, u16)> {
        let queue = self.queues[q];
        let avail: u16 = self.read(queue.driver + 2);
        if queue.last_avail == avail {
            return None;
        }
        let head: u16 = self.read(queue.driver + 4 + 2 * u64::from(queue.last_avail % queue.size));
        self.queues[q].last_avail = queue.last_avail.wrapping_add(1);
        let at = queue.desc + 16 * u64::from(head);
        Some((head, self.read(at), self.read(at + 8), self.read(at + 12)))
    }

    fn complete(&mut self, q: usize, completion: Completion) {
        let queue = self.queues[q];
        let element = queue.device + 4 + 8 * u64::from(queue.used_idx % queue.size);
        self.write(element, completion.id);
        self.write(element + 4, completion.len);
        self.queues[q].used_idx = queue.used_idx.wrapping_add(completion.step);
        self.write(queue.device + 2, self.queues[q].used_idx);
    }

    /// Delivers waiting frames into posted receive buffers.
    fn deliver(&mut self) {
        let flood = self.misbehave == Misbehave::InvalidFlood;

        while self.running() && (flood || !self.incoming.is_empty()) {
            let Some((head, addr, len, flags)) = self.take(0) else {
                return;
            };
            assert!(
                flags & DESC_WRITE != 0,
                "receive buffers are device-writable"
            );
            assert!(
                self.receive_completions < FLOOD_LIMIT,
                "the receive loop kept taking re-posted buffers"
            );
            let frame = if flood {
                vec![0; MIN_FRAME - 1]
            } else {
                self.incoming.pop_front().unwrap()
            };
            assert!(HEADER_BYTES + frame.len() <= len as usize);
            let (gso, buffers) = match self.misbehave {
                Misbehave::Gso(value) => (value, 1),
                Misbehave::Buffers(value) => (0, value),
                Misbehave::None
                | Misbehave::LengthOff(_)
                | Misbehave::WrongId
                | Misbehave::JumpIndex
                | Misbehave::HoldTransmits
                | Misbehave::InvalidFlood => (0, 1),
            };
            self.write(addr, 0u8);
            self.write(addr + 1, gso);
            self.write(addr + 10, buffers);
            let buffer = self.buffer(addr, len);
            for (index, &byte) in frame.iter().enumerate() {
                // SAFETY: `buffer` checked that the buffer lies in one live
                // test page, and the frame fits it (asserted above).
                unsafe {
                    core::ptr::write_volatile(buffer.wrapping_add(HEADER_BYTES + index), byte)
                };
            }
            let used: u32 = narrow(HEADER_BYTES + frame.len());
            let normal = Completion::of(head, used);
            let completion = match self.misbehave {
                Misbehave::LengthOff(delta) => Completion {
                    len: used.wrapping_add_signed(delta),
                    ..normal
                },
                Misbehave::WrongId => Completion {
                    id: u32::from(head) + 1000,
                    ..normal
                },
                Misbehave::JumpIndex => Completion { step: 40, ..normal },
                Misbehave::None
                | Misbehave::Gso(_)
                | Misbehave::Buffers(_)
                | Misbehave::HoldTransmits
                | Misbehave::InvalidFlood => normal,
            };
            self.complete(0, completion);
            self.receive_completions += 1;
        }
    }

    /// Consumes transmit chains.
    fn transmit(&mut self) {
        while let Some((head, addr, len, flags)) = self.take(1) {
            assert!(
                flags & DESC_WRITE == 0,
                "transmit buffers are device-readable"
            );
            let buffer = self.buffer(addr, len);
            // SAFETY: `buffer` checked that the buffer lies in one live test
            // page.
            let byte =
                |offset: usize| unsafe { core::ptr::read_volatile(buffer.wrapping_add(offset)) };
            let header: [u8; HEADER_BYTES] = core::array::from_fn(byte);
            assert_eq!(header, [0; HEADER_BYTES], "no offloads requested");
            let frame = (HEADER_BYTES..len as usize).map(byte).collect();
            self.sent.push(frame);
            if self.misbehave != Misbehave::HoldTransmits {
                self.complete(1, Completion::of(head, 0));
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Common,
    Notify,
    DeviceConfig,
}

struct Region {
    device: Rc<RefCell<Device>>,
    kind: Kind,
}

impl Registers for Region {
    fn read8(&self, offset: usize) -> u8 {
        let device = self.device.borrow();
        match (self.kind, offset) {
            (Kind::Common, reg::DEVICE_STATUS) => device.status,
            (Kind::Common, reg::CONFIG_GENERATION) => 0,
            (Kind::DeviceConfig, at) if at < 6 => device.mac[at],
            _ => 0,
        }
    }

    fn read16(&self, offset: usize) -> u16 {
        let device = self.device.borrow();
        match (self.kind, offset) {
            (Kind::Common, reg::NUM_QUEUES) => 2,
            (Kind::Common, reg::QUEUE_SIZE) => 256,
            (Kind::Common, reg::QUEUE_NOTIFY_OFF) => device.queue_select,
            _ => 0,
        }
    }

    fn read32(&self, offset: usize) -> u32 {
        let device = self.device.borrow();
        match (self.kind, offset) {
            (Kind::Common, reg::DEVICE_FEATURE) => {
                narrow::<u32, _>((device.offered >> (32 * device.feature_select)) & 0xffff_ffff)
            }
            _ => 0,
        }
    }

    fn write8(&self, offset: usize, value: u8) {
        let mut device = self.device.borrow_mut();
        if (self.kind, offset) == (Kind::Common, reg::DEVICE_STATUS) {
            if value == 0 {
                device.reset();
            } else {
                device.status = value;
            }
        }
    }

    fn write16(&self, offset: usize, value: u16) {
        let mut device = self.device.borrow_mut();
        let q = usize::from(device.queue_select.min(1));
        match (self.kind, offset) {
            (Kind::Common, reg::QUEUE_SELECT) => device.queue_select = value,
            (Kind::Common, reg::QUEUE_SIZE) => device.queues[q].size = value,
            (Kind::Common, reg::QUEUE_ENABLE) => device.queues[q].enable = value,
            (Kind::Notify, _) => {
                if value == 1 {
                    device.transmit();
                } else {
                    device.deliver();
                }
            }
            _ => {}
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        let mut device = self.device.borrow_mut();
        let q = usize::from(device.queue_select.min(1));
        let set = |field: &mut u64, high: bool| {
            *field = if high {
                (*field & 0xffff_ffff) | (u64::from(value) << 32)
            } else {
                (*field & !0xffff_ffff) | u64::from(value)
            };
        };
        match (self.kind, offset) {
            (Kind::Common, reg::DEVICE_FEATURE_SELECT) => device.feature_select = value,
            (Kind::Common, reg::DRIVER_FEATURE_SELECT) => device.driver_feature_select = value,
            (Kind::Common, reg::DRIVER_FEATURE) => {
                let high = device.driver_feature_select == 1;
                set(&mut device.accepted, high);
            }
            (Kind::Common, at @ reg::QUEUE_DESC..=52) => {
                let high = (at - reg::QUEUE_DESC) % 8 == 4;
                let queue = &mut device.queues[q];
                match (at - reg::QUEUE_DESC) / 8 {
                    0 => set(&mut queue.desc, high),
                    1 => set(&mut queue.driver, high),
                    _ => set(&mut queue.device, high),
                }
            }
            _ => {}
        }
    }

    fn size(&self) -> usize {
        match self.kind {
            Kind::Common => 64,
            Kind::Notify => 4096,
            Kind::DeviceConfig => 16,
        }
    }
}

struct Rig {
    device: Rc<RefCell<Device>>,
    _pages: Vec<Box<Page>>,
}

impl Rig {
    fn new() -> (Self, VirtioNet<Region>) {
        let device = Rc::new(RefCell::new(Device::new()));
        let mut owned: Vec<Box<Page>> = (0..2 + RX_PAGES + TX_PAGES)
            .map(|_| Box::new(Page([0xcc; PAGE_SIZE])))
            .collect();
        let mut dma = Vec::new();
        for (index, page) in owned.iter_mut().enumerate() {
            let phys = 0x40_0000 + 0x3000 * index as u64;
            let virt = page.0.as_mut_ptr();
            device.borrow_mut().memory.insert(phys, virt);
            dma.push(DmaPage { virt, phys });
        }
        let pages = Pages {
            rx_queue: dma[0],
            tx_queue: dma[1],
            rx: core::array::from_fn(|i| dma[2 + i]),
            tx: core::array::from_fn(|i| dma[2 + RX_PAGES + i]),
        };
        let region = |kind| Region {
            device: Rc::clone(&device),
            kind,
        };
        let regions = Regions {
            common: region(Kind::Common),
            notify: region(Kind::Notify),
            notify_multiplier: NOTIFY_MULTIPLIER,
            device: region(Kind::DeviceConfig),
        };
        // SAFETY: the pages are boxed, owned by the rig, which outlives the
        // driver in every test; the device maps the same memory.
        let driver = unsafe { VirtioNet::new(regions, pages) }.unwrap();
        (
            Self {
                device,
                _pages: owned,
            },
            driver,
        )
    }

    /// Frames arrive from the wire.
    fn arrive(&self, frames: impl IntoIterator<Item = Vec<u8>>) {
        let mut device = self.device.borrow_mut();
        device.incoming.extend(frames);
        device.deliver();
    }

    fn misbehave(&self, how: Misbehave) {
        self.device.borrow_mut().misbehave = how;
    }
}

fn frame(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add(narrow::<u8, _>(i % 256)))
        .collect()
}

#[test]
fn initialization_negotiates_and_posts_every_receive_buffer() {
    let (rig, driver) = Rig::new();
    assert_eq!(driver.mac(), MAC);
    assert_eq!(driver.free_transmit_buffers(), narrow::<u32, _>(TX_BUFFERS));
    let device = rig.device.borrow();
    assert_eq!(
        device.accepted,
        F_VERSION_1 | F_MAC,
        "only what the driver supports"
    );
    assert_eq!(
        device.status & (STATUS_FEATURES_OK | STATUS_DRIVER_OK),
        STATUS_FEATURES_OK | STATUS_DRIVER_OK
    );
    assert_eq!([device.queues[0].size, device.queues[1].size], [16, 16]);
    let posted: u16 = device.read(device.queues[0].driver + 2);
    assert_eq!(usize::from(posted), RX_BUFFERS);
}

#[test]
fn frames_go_out_and_come_in_exactly() {
    let (rig, mut driver) = Rig::new();
    driver.send(&frame(1, MIN_FRAME)).unwrap();
    driver.send(&frame(2, MAX_FRAME)).unwrap();
    assert_eq!(
        rig.device.borrow().sent,
        [frame(1, MIN_FRAME), frame(2, MAX_FRAME)]
    );
    rig.arrive([frame(3, 60), frame(4, MAX_FRAME)]);
    let mut out = [0u8; MAX_FRAME];
    assert_eq!(driver.receive(&mut out), Ok(Some(60)));
    assert_eq!(&out[..60], &frame(3, 60)[..]);
    assert_eq!(driver.receive(&mut out), Ok(Some(MAX_FRAME)));
    assert_eq!(&out[..], &frame(4, MAX_FRAME)[..]);
    assert_eq!(driver.receive(&mut out), Ok(None));
    let stats = driver.stats();
    assert_eq!((stats.sent, stats.received, stats.dropped), (2, 2, 0));
}

#[test]
fn frame_sizes_and_buffers_are_checked() {
    let (rig, mut driver) = Rig::new();
    assert_eq!(driver.send(&frame(0, MIN_FRAME - 1)), Err(Error::BadLength));
    assert_eq!(driver.send(&frame(0, MAX_FRAME + 1)), Err(Error::BadLength));
    assert!(
        rig.device.borrow().sent.is_empty(),
        "nothing reached the device"
    );
    rig.arrive([frame(5, 100)]);
    let mut small = [0u8; 99];
    assert_eq!(driver.receive(&mut small), Err(Error::BufferTooSmall));
    let mut out = [0u8; 100];
    assert_eq!(driver.receive(&mut out), Ok(Some(100)), "the frame stayed");
}

#[test]
fn transmit_buffers_run_out_and_come_back() {
    let (rig, mut driver) = Rig::new();
    rig.misbehave(Misbehave::HoldTransmits);
    for index in 0..TX_BUFFERS {
        driver.send(&frame(narrow(index), 64)).unwrap();
    }
    assert_eq!(driver.send(&frame(0, 64)), Err(Error::QueueFull));
    // The device completes every held chain.
    {
        let mut device = rig.device.borrow_mut();
        device.misbehave = Misbehave::None;
        let pending: Vec<u16> = (0..narrow::<u16, _>(TX_BUFFERS)).collect();
        let mut heads = Vec::new();
        let queue = device.queues[1];
        for slot in &pending {
            let head: u16 = device.read(queue.driver + 4 + 2 * u64::from(*slot % queue.size));
            heads.push(head);
        }
        for head in heads {
            device.complete(1, Completion::of(head, 0));
        }
    }
    driver.send(&frame(9, 64)).unwrap();
    assert_eq!(
        driver.free_transmit_buffers(),
        narrow::<u32, _>(TX_BUFFERS) - 1
    );
}

#[test]
fn unread_frames_fill_the_buffers_and_the_device_holds_the_rest() {
    let (rig, mut driver) = Rig::new();
    rig.arrive((0..20u8).map(|seed| frame(seed, 64)));
    driver.poll().unwrap();
    assert_eq!(driver.pending(), RX_BUFFERS);
    assert_eq!(rig.device.borrow().incoming.len(), 4, "nowhere to put them");
    let mut out = [0u8; 64];
    for seed in 0..20u8 {
        assert_eq!(driver.receive(&mut out), Ok(Some(64)));
        assert_eq!(out[0], seed, "in arrival order");
        rig.device.borrow_mut().deliver();
    }
    assert_eq!(driver.receive(&mut out), Ok(None));
}

#[test]
fn bad_metadata_drops_the_frame_and_keeps_the_buffer() {
    for how in [
        Misbehave::LengthOff(-narrow::<i32, _>(HEADER_BYTES + 60 - MIN_FRAME + 1)),
        Misbehave::LengthOff(-narrow::<i32, _>(HEADER_BYTES + 60)),
        Misbehave::Gso(1),
        Misbehave::Buffers(2),
        Misbehave::Buffers(u16::MAX),
    ] {
        let (rig, mut driver) = Rig::new();
        rig.misbehave(how);
        rig.arrive([frame(1, 60)]);
        let mut out = [0u8; MAX_FRAME];
        assert_eq!(driver.receive(&mut out), Ok(None), "{how:?}");
        assert_eq!(driver.stats().dropped, 1, "{how:?}");
        rig.misbehave(Misbehave::None);
        rig.arrive((0..narrow::<u8, _>(RX_BUFFERS)).map(|seed| frame(seed, 60)));
        // All 16 at once: reading would return buffers and hide a lost one.
        assert_eq!(driver.poll(), Ok(()), "{how:?}");
        assert_eq!(
            driver.pending(),
            RX_BUFFERS,
            "{how:?}: every buffer is back"
        );
        for _ in 0..RX_BUFFERS {
            assert_eq!(
                driver.receive(&mut out),
                Ok(Some(60)),
                "{how:?}: every buffer is back"
            );
        }
    }
}

#[test]
fn a_device_that_completes_every_buffer_at_once_gets_one_batch_per_poll() {
    let (rig, mut driver) = Rig::new();
    rig.misbehave(Misbehave::InvalidFlood);
    // The first batch: every initially posted buffer.
    rig.arrive([]);
    assert_eq!(rig.device.borrow().receive_completions, RX_BUFFERS);

    // Each poll takes the batch that is there, drops it, and re-posts the
    // buffers; the device completes them again, but only for the next poll.
    for round in 1..=10 {
        assert_eq!(driver.poll(), Ok(()));
        assert_eq!(driver.stats().dropped, (round * RX_BUFFERS) as u64);
        assert_eq!(
            rig.device.borrow().receive_completions,
            (round + 1) * RX_BUFFERS
        );
        assert_eq!(driver.pending(), 0);
    }
    assert_eq!(driver.stats().received, 0);

    // No buffer was lost on the way: once the last batch is taken, all of
    // them take frames again.
    rig.misbehave(Misbehave::None);
    assert_eq!(driver.poll(), Ok(()));
    rig.arrive((0..narrow::<u8, _>(RX_BUFFERS)).map(|seed| frame(seed, 60)));
    assert_eq!(driver.poll(), Ok(()));
    assert_eq!(driver.pending(), RX_BUFFERS);
}

#[test]
fn ring_violations_reset_the_device_until_reinitialized() {
    for (how, expected) in [
        (Misbehave::WrongId, Malformed::UsedId),
        (Misbehave::JumpIndex, Malformed::UsedIndex),
        (
            Misbehave::LengthOff(narrow::<i32, _>(BUFFER_BYTES - HEADER_BYTES - 60 + 1)),
            Malformed::UsedLength,
        ),
    ] {
        let (rig, mut driver) = Rig::new();
        let resets = rig.device.borrow().resets;
        rig.misbehave(how);
        rig.arrive([frame(1, 60)]);
        let mut out = [0u8; MAX_FRAME];
        assert_eq!(
            driver.receive(&mut out),
            Err(Error::Malformed(expected)),
            "{how:?}"
        );
        assert!(driver.failed());
        assert_eq!(rig.device.borrow().resets, resets + 1, "{how:?}: reset");
        assert_eq!(driver.send(&frame(0, 64)), Err(Error::Failed));
        rig.misbehave(Misbehave::None);
        driver.reinitialize().unwrap();
        rig.arrive([frame(7, 80)]);
        assert_eq!(driver.receive(&mut out), Ok(Some(80)), "{how:?}");
        assert_eq!(driver.stats().malformed, 1);
    }
}

#[test]
fn an_unset_buffer_count_means_one_buffer() {
    let (rig, mut driver) = Rig::new();
    rig.misbehave(Misbehave::Buffers(0));
    rig.arrive([frame(1, 60)]);
    let mut out = [0u8; MAX_FRAME];
    assert_eq!(driver.receive(&mut out), Ok(Some(60)));
    assert_eq!(driver.stats().dropped, 0);
}

#[test]
fn injected_faults_take_the_same_path() {
    let (_rig, mut driver) = Rig::new();
    driver.inject(Fault::BogusReceive);
    assert_eq!(driver.poll(), Err(Error::Malformed(Malformed::UsedId)));
    driver.reinitialize().unwrap();
    assert_eq!(driver.poll(), Ok(()));
}

#[test]
fn a_device_without_a_mac_is_refused() {
    let device = Rc::new(RefCell::new(Device::new()));
    device.borrow_mut().offered = F_VERSION_1;
    let mut owned: Vec<Box<Page>> = (0..2 + RX_PAGES + TX_PAGES)
        .map(|_| Box::new(Page([0; PAGE_SIZE])))
        .collect();
    let dma: Vec<_> = owned
        .iter_mut()
        .enumerate()
        .map(|(index, page)| DmaPage {
            virt: page.0.as_mut_ptr(),
            phys: 0x80_0000 + 0x1000 * index as u64,
        })
        .collect();
    for page in &dma {
        device.borrow_mut().memory.insert(page.phys, page.virt);
    }
    let pages = Pages {
        rx_queue: dma[0],
        tx_queue: dma[1],
        rx: core::array::from_fn(|i| dma[2 + i]),
        tx: core::array::from_fn(|i| dma[2 + RX_PAGES + i]),
    };
    let region = |kind| Region {
        device: Rc::clone(&device),
        kind,
    };
    let regions = Regions {
        common: region(Kind::Common),
        notify: region(Kind::Notify),
        notify_multiplier: NOTIFY_MULTIPLIER,
        device: region(Kind::DeviceConfig),
    };
    // SAFETY: as in `Rig::new`.
    let result = unsafe { VirtioNet::new(regions, pages) };
    assert_eq!(result.err(), Some(Error::NoMac));
}
