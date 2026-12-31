//! Host tests against a simulated VirtIO block device. The device reads and
//! writes the driver's DMA pages through their "physical" addresses, like
//! hardware would, and can be told to misbehave.

use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
use std::rc::Rc;

use super::*;

#[repr(C, align(4096))]
struct Page([u8; PAGE_SIZE]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Misbehave {
    None,
    NoCompletion,
    WrongId,
    LengthOff(i32),
    DoubleIndex,
    Status(u8),
    NoStatusWrite,
    IoError,
    /// An I/O error that claims more bytes than the device could write.
    IoErrorOverlong,
}

struct Device {
    status: u8,
    feature_select: u32,
    driver_feature_select: u32,
    offered: u64,
    accepted: u64,
    queue_max: u16,
    queue_size: u16,
    queue_enable: u16,
    desc: u64,
    driver: u64,
    device_area: u64,
    generation: u8,
    capacity: u64,
    disk: Vec<u8>,
    id: [u8; ID_BYTES],
    last_avail: u16,
    used_idx: u16,
    memory: HashMap<u64, *mut u8>,
    misbehave: Misbehave,
    reject_features: bool,
    stuck_in_reset: bool,
    torn_config: bool,
    resets: usize,
    handled: usize,
    config_vector: u16,
    queue_vector: u16,
    /// Entries of its interrupt table.
    vectors: u16,
    /// Writes to the vector registers.
    vector_writes: usize,
    /// It completes a request only when somebody waits.
    slow: bool,
    /// A slow device was notified.
    pending: bool,
    /// Its registers are gone, so every access is a mistake.
    gone: bool,
}

fn to_usize(value: u64) -> usize {
    usize::try_from(value).unwrap()
}

/// The low 32 bits of `value`.
fn low32(value: u64) -> u32 {
    u32::try_from(value & 0xffff_ffff).unwrap()
}

/// The low 8 bits of `value`.
fn low_byte(value: usize) -> u8 {
    value.to_le_bytes()[0]
}

const NOTIFY_OFF: u16 = 3;
const MULTIPLIER: u32 = 4;
/// The disk the setup, round-trip, and range tests use. Under Miri, building
/// the simulated disk byte by byte dominates their time, so it is smaller
/// there; the largest transfer still fits.
const DISK_SECTORS: u64 = if cfg!(miri) { 256 } else { 2048 };

impl Device {
    fn new(capacity: u64) -> Self {
        let disk = (0..to_usize(capacity) * SECTOR_SIZE)
            .map(|i| low_byte(i / SECTOR_SIZE) ^ low_byte(i).wrapping_mul(7))
            .collect();
        let mut id = [0u8; ID_BYTES];
        id[..10].copy_from_slice(b"axiom-data");
        Self {
            status: 0,
            feature_select: 0,
            driver_feature_select: 0,
            offered: F_VERSION_1 | F_FLUSH | (1 << 2) | (1 << 28),
            accepted: 0,
            queue_max: 256,
            queue_size: 0,
            queue_enable: 0,
            desc: 0,
            driver: 0,
            device_area: 0,
            generation: 0,
            capacity,
            disk,
            id,
            last_avail: 0,
            used_idx: 0,
            memory: HashMap::new(),
            misbehave: Misbehave::None,
            reject_features: false,
            stuck_in_reset: false,
            torn_config: false,
            resets: 0,
            handled: 0,
            config_vector: common::NO_VECTOR,
            queue_vector: common::NO_VECTOR,
            vectors: 3,
            vector_writes: 0,
            slow: false,
            pending: false,
            gone: false,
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
        self.queue_enable = 0;
        self.last_avail = 0;
        self.used_idx = 0;
        self.config_vector = common::NO_VECTOR;
        self.queue_vector = common::NO_VECTOR;
        self.pending = false;
    }

    /// What a vector register holds after a write: the entry, or none if there is no
    /// such entry.
    fn vector(&mut self, value: u16) -> u16 {
        self.vector_writes += 1;
        if value < self.vectors {
            value
        } else {
            common::NO_VECTOR
        }
    }

    fn process(&mut self) {
        let size = self.queue_size;
        loop {
            let avail_idx: u16 = self.read(self.driver + 2);
            if self.last_avail == avail_idx {
                return;
            }
            let head: u16 = self.read(self.driver + 4 + 2 * u64::from(self.last_avail % size));
            self.last_avail = self.last_avail.wrapping_add(1);
            if self.misbehave == Misbehave::NoCompletion {
                continue;
            }
            // Walk the chain (bounded by the queue size).
            let mut chain = Vec::new();
            let mut index = head;
            for _ in 0..size {
                let at = self.desc + 16 * u64::from(index);
                let addr: u64 = self.read(at);
                let len: u32 = self.read(at + 8);
                let flags: u16 = self.read(at + 12);
                let next: u16 = self.read(at + 14);
                chain.push((addr, len, flags));
                if flags & DESC_NEXT == 0 {
                    break;
                }
                index = next;
            }
            let (header, _, _) = chain[0];
            let kind: u32 = self.read(header);
            let sector: u64 = self.read(header + 8);
            let (status_addr, _, _) = *chain.last().unwrap();
            let data = &chain[1..chain.len() - 1];
            let data_len: usize = data.iter().map(|&(_, len, _)| len as usize).sum();
            let mut written = 0usize;
            let in_range = sector
                .checked_mul(SECTOR_SIZE as u64)
                .and_then(|start| start.checked_add(data_len as u64))
                .is_some_and(|end| end <= self.capacity * SECTOR_SIZE as u64);
            let status = match kind {
                _ if matches!(
                    self.misbehave,
                    Misbehave::IoError | Misbehave::IoErrorOverlong
                ) =>
                {
                    S_IOERR
                }
                T_IN | T_OUT if !in_range => S_IOERR,
                T_IN => {
                    let mut position = to_usize(sector) * SECTOR_SIZE;
                    for &(addr, len, flags) in data {
                        assert!(flags & DESC_WRITE != 0, "read data must be device-writable");
                        let buffer = self.buffer(addr, len);
                        for offset in 0..len as usize {
                            // SAFETY: `buffer` checked that the bytes lie in
                            // one live test page.
                            unsafe {
                                core::ptr::write_volatile(
                                    buffer.wrapping_add(offset),
                                    self.disk[position],
                                );
                            }
                            position += 1;
                        }
                        written += len as usize;
                    }
                    S_OK
                }
                T_OUT => {
                    let mut position = to_usize(sector) * SECTOR_SIZE;
                    for &(addr, len, flags) in data {
                        assert!(
                            flags & DESC_WRITE == 0,
                            "write data must be device-readable"
                        );
                        let buffer = self.buffer(addr, len);
                        for offset in 0..len as usize {
                            // SAFETY: as above.
                            self.disk[position] =
                                unsafe { core::ptr::read_volatile(buffer.wrapping_add(offset)) };
                            position += 1;
                        }
                    }
                    S_OK
                }
                T_FLUSH => S_OK,
                T_GET_ID => {
                    for (offset, &byte) in self.id.iter().enumerate() {
                        self.write(data[0].0 + offset as u64, byte);
                    }
                    written += ID_BYTES;
                    S_OK
                }
                _ => S_UNSUPP,
            };
            match self.misbehave {
                Misbehave::Status(value) => self.write(status_addr, value),
                Misbehave::NoStatusWrite => {}
                Misbehave::None
                | Misbehave::NoCompletion
                | Misbehave::WrongId
                | Misbehave::LengthOff(_)
                | Misbehave::DoubleIndex
                | Misbehave::IoError
                | Misbehave::IoErrorOverlong => self.write(status_addr, status),
            }
            written += 1;
            let id = if self.misbehave == Misbehave::WrongId {
                u32::from(head) + 5
            } else {
                u32::from(head)
            };
            let len = match self.misbehave {
                Misbehave::LengthOff(delta) => {
                    u32::try_from(written).unwrap().wrapping_add_signed(delta)
                }
                Misbehave::IoErrorOverlong => u32::try_from(data_len + 2).unwrap(),
                Misbehave::None
                | Misbehave::NoCompletion
                | Misbehave::WrongId
                | Misbehave::DoubleIndex
                | Misbehave::Status(_)
                | Misbehave::NoStatusWrite
                | Misbehave::IoError => u32::try_from(written).unwrap(),
            };
            let element = self.device_area + 4 + 8 * u64::from(self.used_idx % size);
            self.write(element, id);
            self.write(element + 4, len);
            let step = if self.misbehave == Misbehave::DoubleIndex {
                2
            } else {
                1
            };
            self.used_idx = self.used_idx.wrapping_add(step);
            self.write(self.device_area + 2, self.used_idx);
            self.handled += 1;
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
    len: usize,
}

impl Region {
    fn device(&self) -> RefMut<'_, Device> {
        let device = self.device.borrow_mut();
        assert!(!device.gone, "a register of a device that was taken away");
        device
    }
}

impl Registers for Region {
    fn read8(&self, offset: usize) -> u8 {
        let mut d = self.device();
        match offset {
            common::DEVICE_STATUS => {
                if d.stuck_in_reset {
                    1
                } else {
                    d.status
                }
            }
            common::CONFIG_GENERATION => {
                if d.torn_config {
                    d.generation = d.generation.wrapping_add(1);
                }
                d.generation
            }
            _ => panic!("read8 {offset}"),
        }
    }

    fn read16(&self, offset: usize) -> u16 {
        let d = self.device();
        match offset {
            common::NUM_QUEUES => 1,
            common::QUEUE_SIZE => d.queue_max,
            common::QUEUE_NOTIFY_OFF => NOTIFY_OFF,
            common::CONFIG_VECTOR => d.config_vector,
            common::QUEUE_VECTOR => d.queue_vector,
            _ => panic!("read16 {offset}"),
        }
    }

    fn read32(&self, offset: usize) -> u32 {
        let d = self.device();
        match (self.kind, offset) {
            (Kind::Common, common::DEVICE_FEATURE) => low32(d.offered >> (32 * d.feature_select)),
            (Kind::DeviceConfig, 0) => low32(d.capacity),
            (Kind::DeviceConfig, 4) => low32(d.capacity >> 32),
            _ => panic!("read32 {offset}"),
        }
    }

    fn write8(&self, offset: usize, value: u8) {
        let mut d = self.device();
        assert_eq!(offset, common::DEVICE_STATUS);
        if value == 0 {
            d.reset();
            return;
        }
        let mut value = value;
        if value & STATUS_FEATURES_OK != 0 {
            let acceptable = d.accepted & !d.offered == 0 && d.accepted & F_VERSION_1 != 0;
            if d.reject_features || !acceptable {
                value &= !STATUS_FEATURES_OK;
            }
        }
        d.status = value;
    }

    fn write16(&self, offset: usize, value: u16) {
        let mut d = self.device();
        if self.kind == Kind::Notify {
            assert_eq!(offset, usize::from(NOTIFY_OFF) * MULTIPLIER as usize);
            assert_eq!(value, 0, "queue 0");
            assert!(d.status & STATUS_DRIVER_OK != 0 && d.queue_enable == 1);
            if d.slow {
                d.pending = true;
            } else {
                d.process();
            }
            return;
        }
        match offset {
            common::QUEUE_SELECT => assert_eq!(value, 0),
            common::QUEUE_SIZE => {
                assert!(value <= d.queue_max && value.is_power_of_two());
                d.queue_size = value;
            }
            common::QUEUE_ENABLE => d.queue_enable = value,
            common::CONFIG_VECTOR => d.config_vector = d.vector(value),
            common::QUEUE_VECTOR => {
                assert_eq!(d.queue_enable, 0, "the vector of a running queue");
                d.queue_vector = d.vector(value);
            }
            _ => panic!("write16 {offset}"),
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        let mut d = self.device();
        let value = u64::from(value);
        match offset {
            common::DEVICE_FEATURE_SELECT => d.feature_select = low32(value),
            common::DRIVER_FEATURE_SELECT => d.driver_feature_select = low32(value),
            common::DRIVER_FEATURE => {
                let shift = 32 * d.driver_feature_select;
                d.accepted = (d.accepted & !(0xffff_ffff << shift)) | (value << shift);
            }
            32 => d.desc = (d.desc & !0xffff_ffff) | value,
            36 => d.desc = (d.desc & 0xffff_ffff) | (value << 32),
            40 => d.driver = (d.driver & !0xffff_ffff) | value,
            44 => d.driver = (d.driver & 0xffff_ffff) | (value << 32),
            48 => d.device_area = (d.device_area & !0xffff_ffff) | value,
            52 => d.device_area = (d.device_area & 0xffff_ffff) | (value << 32),
            _ => panic!("write32 {offset}"),
        }
    }

    fn size(&self) -> usize {
        self.len
    }
}

struct Rig {
    device: Rc<RefCell<Device>>,
    _pages: Vec<Box<Page>>,
    pages: Option<Pages>,
}

impl Rig {
    fn new(capacity: u64) -> Self {
        let device = Rc::new(RefCell::new(Device::new(capacity)));
        let mut owned: Vec<Box<Page>> = (0..2 + DATA_PAGES)
            .map(|_| Box::new(Page([0xcc; PAGE_SIZE])))
            .collect();
        let mut dma = Vec::new();
        for (index, page) in owned.iter_mut().enumerate() {
            let phys = 0x10_0000 + 0x1000 * index as u64 * 3; // sparse, not contiguous
            let virt = page.0.as_mut_ptr();
            device.borrow_mut().memory.insert(phys, virt);
            dma.push(DmaPage { virt, phys });
        }
        let pages = Pages {
            queue: dma[0],
            header: dma[1],
            data: core::array::from_fn(|i| dma[2 + i]),
        };
        Self {
            device,
            _pages: owned,
            pages: Some(pages),
        }
    }

    fn regions(&self, common_len: usize, notify_len: usize) -> Regions<Region> {
        let region = |kind, len| Region {
            device: Rc::clone(&self.device),
            kind,
            len,
        };
        Regions {
            common: region(Kind::Common, common_len),
            notify: region(Kind::Notify, notify_len),
            notify_multiplier: MULTIPLIER,
            device: region(Kind::DeviceConfig, 64),
        }
    }

    fn driver(&mut self) -> Result<VirtioBlk<Region, Budget>, Error> {
        self.driver_with(Budget::new(1000))
    }

    fn driver_with<W: Wait>(&mut self, wait: W) -> Result<VirtioBlk<Region, W>, Error> {
        let regions = self.regions(64, 4096);
        // SAFETY: the pages are boxed and owned by the rig, which outlives
        // the driver in every test; the device maps the same memory.
        unsafe { VirtioBlk::new(regions, self.pages.take().unwrap(), wait) }
    }

    fn misbehave(&self, how: Misbehave) {
        self.device.borrow_mut().misbehave = how;
    }

    fn disk(&self, sector: u64, len: usize) -> Vec<u8> {
        let start = to_usize(sector) * SECTOR_SIZE;
        self.device.borrow().disk[start..start + len].to_vec()
    }
}

/// Polls a number of times for each request.
struct Budget {
    limit: u32,
    left: u32,
}

impl Budget {
    fn new(limit: u32) -> Self {
        Self { limit, left: 0 }
    }
}

impl Wait for Budget {
    fn vector(&self) -> Option<u16> {
        None
    }

    fn begin(&mut self) -> Result<(), WaitError> {
        self.left = self.limit;
        Ok(())
    }

    fn wait(&mut self) -> Result<(), WaitError> {
        self.left = self.left.saturating_sub(1);
        if self.left == 0 {
            return Err(WaitError::Expired);
        }
        Ok(())
    }
}

/// The entry that [`Interrupts`] names.
const ENTRY: u16 = 2;

/// What a wait by interrupt did, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// `begin`, and how many requests the device had handled by then.
    Begin(usize),
    Wait,
}

/// Waits for interrupts of a device that completes a request only when somebody waits for
/// it, like one that needs time.
struct Interrupts {
    device: Rc<RefCell<Device>>,
    steps: Rc<RefCell<Vec<Step>>>,
    /// Waits that end without a completion before the one that has it.
    early: usize,
    /// The device is taken away at this step.
    gone_at: Option<usize>,
}

impl Interrupts {
    fn step(&self, step: Step) -> Result<(), WaitError> {
        let mut steps = self.steps.borrow_mut();
        steps.push(step);
        if self.gone_at.is_some_and(|at| steps.len() > at) {
            self.device.borrow_mut().gone = true;
            return Err(WaitError::Gone);
        }
        Ok(())
    }
}

impl Wait for Interrupts {
    fn vector(&self) -> Option<u16> {
        Some(ENTRY)
    }

    fn begin(&mut self) -> Result<(), WaitError> {
        let handled = self.device.borrow().handled;
        self.step(Step::Begin(handled))
    }

    fn wait(&mut self) -> Result<(), WaitError> {
        self.step(Step::Wait)?;
        if self.early > 0 {
            self.early -= 1;
            return Ok(());
        }

        let mut device = self.device.borrow_mut();
        assert!(device.pending, "a wait without a request");
        assert_eq!(device.queue_vector, ENTRY, "no interrupt for the queue");
        device.pending = false;
        device.process();
        Ok(())
    }
}

#[test]
fn initialization_negotiates_and_sizes_the_queue() {
    let mut rig = Rig::new(DISK_SECTORS);
    let driver = rig.driver().unwrap();
    assert_eq!(driver.capacity(), DISK_SECTORS);
    assert_eq!(driver.queue_size(), QUEUE_SIZE);
    assert!(driver.supports_flush() && !driver.read_only());
    let device = rig.device.borrow();
    assert_eq!(
        device.accepted,
        F_VERSION_1 | F_FLUSH,
        "only supported features accepted"
    );
    assert_eq!(
        device.status,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK
    );
    assert_eq!(device.queue_enable, 1);
    assert!(device.resets >= 1, "reset first");
}

#[test]
fn reads_writes_and_flushes_round_trip() {
    let mut rig = Rig::new(DISK_SECTORS);
    let mut driver = rig.driver().unwrap();
    let mut buffer = vec![0u8; 3 * SECTOR_SIZE];
    driver.read(10, &mut buffer).unwrap();
    assert_eq!(buffer, rig.disk(10, buffer.len()));

    // The largest transfer, spanning every bounce page.
    let pattern: Vec<u8> = (0..to_usize(MAX_SECTORS) * SECTOR_SIZE)
        .map(|i| u8::try_from(i * 13 % 251).unwrap())
        .collect();
    driver.write(100, &pattern).unwrap();
    assert_eq!(rig.disk(100, pattern.len()), pattern);
    driver.flush().unwrap();
    let mut back = vec![0u8; pattern.len()];
    driver.read(100, &mut back).unwrap();
    assert_eq!(back, pattern);
    // The last sector.
    let last = DISK_SECTORS - 1;
    driver.write(last, &pattern[..SECTOR_SIZE]).unwrap();
    assert_eq!(rig.disk(last, SECTOR_SIZE), pattern[..SECTOR_SIZE]);
    assert_eq!(&driver.device_id().unwrap()[..11], b"axiom-data\0");
}

#[test]
fn ranges_and_lengths_are_checked_before_the_device_sees_anything() {
    let mut rig = Rig::new(DISK_SECTORS);
    let mut driver = rig.driver().unwrap();
    let mut sector = [0u8; SECTOR_SIZE];
    let before = driver.requests();
    assert_eq!(
        driver.read(DISK_SECTORS, &mut sector),
        Err(Error::OutOfRange)
    );
    assert_eq!(
        driver.read(DISK_SECTORS - 1, &mut [0u8; 2 * SECTOR_SIZE]),
        Err(Error::OutOfRange)
    );
    assert_eq!(driver.read(u64::MAX, &mut sector), Err(Error::OutOfRange));
    assert_eq!(
        driver.write(u64::MAX - 1, &[0u8; 4 * SECTOR_SIZE]),
        Err(Error::OutOfRange)
    );
    assert_eq!(driver.read(0, &mut []), Err(Error::BadLength));
    assert_eq!(driver.read(0, &mut [0u8; 513]), Err(Error::BadLength));
    let too_long = vec![0u8; (to_usize(MAX_SECTORS) + 1) * SECTOR_SIZE];
    assert_eq!(driver.write(0, &too_long), Err(Error::BadLength));
    assert_eq!(driver.requests(), before, "nothing reached the device");
    assert_eq!(rig.device.borrow().handled, 0);
}

#[test]
fn read_only_and_flushless_devices_refuse_writes_and_flushes() {
    let mut rig = Rig::new(64);
    rig.device.borrow_mut().offered = F_VERSION_1 | F_RO;
    let mut driver = rig.driver().unwrap();
    assert!(driver.read_only());
    assert_eq!(driver.write(0, &[0u8; SECTOR_SIZE]), Err(Error::ReadOnly));
    assert_eq!(driver.flush(), Err(Error::Unsupported));
    let mut sector = [0u8; SECTOR_SIZE];
    driver.read(1, &mut sector).unwrap();
}

#[test]
fn device_errors_fail_the_request_but_not_the_driver() {
    let mut rig = Rig::new(64);
    let mut driver = rig.driver().unwrap();
    let mut sector = [0u8; SECTOR_SIZE];
    rig.misbehave(Misbehave::IoError);
    assert_eq!(driver.read(1, &mut sector), Err(Error::IoError));
    rig.misbehave(Misbehave::None);
    assert!(!driver.failed());
    driver.read(1, &mut sector).unwrap();
    // The device's own range check and unknown types, past the driver's.
    assert_eq!(driver.raw_read(T_IN, 64), Err(Error::IoError));
    assert_eq!(driver.raw_read(99, 0), Err(Error::DeviceUnsupported));
    driver.read(2, &mut sector).unwrap();
    assert_eq!(sector.to_vec(), rig.disk(2, SECTOR_SIZE));
}

#[test]
fn malformed_completions_reset_the_device_until_reinitialized() {
    for (how, expected) in [
        (Misbehave::WrongId, Malformed::UsedId),
        (Misbehave::LengthOff(1), Malformed::UsedLength),
        (Misbehave::LengthOff(-1), Malformed::UsedLength),
        (Misbehave::LengthOff(-1000), Malformed::UsedLength),
        (Misbehave::DoubleIndex, Malformed::UsedIndex),
        (Misbehave::IoErrorOverlong, Malformed::UsedLength),
        (Misbehave::Status(7), Malformed::Status),
        (Misbehave::NoStatusWrite, Malformed::Status),
    ] {
        let mut rig = Rig::new(64);
        let mut driver = rig.driver().unwrap();
        let resets = rig.device.borrow().resets;
        rig.misbehave(how);
        let mut sector = [0u8; SECTOR_SIZE];
        assert_eq!(
            driver.read(3, &mut sector),
            Err(Error::Malformed(expected)),
            "{how:?}"
        );
        assert!(driver.failed());
        assert_eq!(
            rig.device.borrow().resets,
            resets + 1,
            "{how:?}: the device was reset"
        );
        assert_eq!(driver.read(3, &mut sector), Err(Error::Failed));
        rig.misbehave(Misbehave::None);
        driver.reinitialize().unwrap();
        driver.read(3, &mut sector).unwrap();
        assert_eq!(sector.to_vec(), rig.disk(3, SECTOR_SIZE), "{how:?}");
    }
}

#[test]
fn a_silent_device_times_out_and_is_reset() {
    let mut rig = Rig::new(64);
    let mut driver = rig.driver_with(Budget::new(50)).unwrap();
    rig.misbehave(Misbehave::NoCompletion);
    let mut sector = [0u8; SECTOR_SIZE];
    assert_eq!(driver.read(0, &mut sector), Err(Error::Timeout));
    assert_eq!(driver.wait.left, 0, "polled until the deadline");
    assert!(driver.failed());
    assert_eq!(rig.device.borrow().status, 0, "reset");
    rig.misbehave(Misbehave::None);
    driver.reinitialize().unwrap();
    driver.read(0, &mut sector).unwrap();
}

/// A driver that waits for interrupts of a slow device, and what its waits did.
#[expect(clippy::type_complexity, reason = "the parts of one test")]
fn by_interrupt(
    rig: &mut Rig,
    (early, gone_at): (usize, Option<usize>),
) -> (
    Result<VirtioBlk<Region, Interrupts>, Error>,
    Rc<RefCell<Vec<Step>>>,
) {
    rig.device.borrow_mut().slow = true;
    let steps = Rc::new(RefCell::new(Vec::new()));
    let wait = Interrupts {
        device: Rc::clone(&rig.device),
        steps: Rc::clone(&steps),
        early,
        gone_at,
    };
    (rig.driver_with(wait), steps)
}

#[test]
fn a_driver_that_polls_leaves_the_vectors_alone() {
    let mut rig = Rig::new(64);
    let mut driver = rig.driver().unwrap();
    driver.flush().unwrap();
    assert_eq!(rig.device.borrow().vector_writes, 0);
}

#[test]
fn a_driver_can_wait_for_interrupts() {
    let mut rig = Rig::new(64);
    let (driver, steps) = by_interrupt(&mut rig, (2, None));
    let mut driver = driver.unwrap();
    {
        let device = rig.device.borrow();
        assert_eq!(device.queue_vector, ENTRY);
        assert_eq!(device.config_vector, common::NO_VECTOR);
        assert_eq!(device.vector_writes, 2);
    }

    // Two waits that end early do no harm. The time limit starts before the device knows
    // of the request.
    let mut sector = [0u8; SECTOR_SIZE];
    driver.read(1, &mut sector).unwrap();
    driver.read(2, &mut sector).unwrap();
    assert_eq!(sector.to_vec(), rig.disk(2, SECTOR_SIZE));
    assert_eq!(
        *steps.borrow(),
        [
            Step::Begin(0),
            Step::Wait,
            Step::Wait,
            Step::Wait,
            Step::Begin(1),
            Step::Wait
        ]
    );

    // The entry is set again after a reset.
    driver.reinitialize().unwrap();
    assert_eq!(rig.device.borrow().queue_vector, ENTRY);
}

#[test]
fn a_device_that_refuses_the_vector_is_refused() {
    let mut rig = Rig::new(64);
    rig.device.borrow_mut().vectors = ENTRY;
    let (driver, _) = by_interrupt(&mut rig, (0, None));
    assert_eq!(driver.err(), Some(Error::VectorRefused));
    let device = rig.device.borrow();
    assert_eq!(device.queue_enable, 0);
    assert!(device.status & STATUS_FAILED != 0);
}

#[test]
fn invalid_notify_alignment_and_the_no_vector_sentinel_refuse_setup() {
    let rig = Rig::new(64);
    let page = rig.pages.as_ref().unwrap().queue;
    for (multiplier, vector, error) in [
        (1, None, SetupError::BadRegion),
        (
            MULTIPLIER,
            Some(common::NO_VECTOR),
            SetupError::VectorRefused,
        ),
    ] {
        let mut regions = rig.regions(64, 4096);
        regions.notify_multiplier = multiplier;
        let transport = Transport::new(regions, 8).unwrap();
        let setup = QueueSetup {
            index: 0,
            limit: QUEUE_SIZE,
            minimum: CHAIN,
            page,
            vector,
        };
        assert_eq!(transport.setup_queue(&setup), Err(error));
        let device = rig.device.borrow();
        assert_eq!(
            (
                device.desc,
                device.driver,
                device.device_area,
                device.queue_enable
            ),
            (0, 0, 0, 0)
        );
        assert_eq!(device.vector_writes, 0);
    }
}

#[test]
fn a_device_that_was_taken_away_is_not_touched() {
    // Before the request, during the first wait, and during the second one. The simulated
    // registers fail the test at any access after that.
    for (gone_at, handed_over) in [(0, 0), (1, 1), (2, 1)] {
        let mut rig = Rig::new(64);
        let data = rig.pages.as_ref().unwrap().data[0].phys;
        let (driver, _) = by_interrupt(&mut rig, (2, Some(gone_at)));
        let mut driver = driver.unwrap();
        let mut sector = [0u8; SECTOR_SIZE];
        assert_eq!(driver.read(1, &mut sector), Err(Error::Gone));
        assert_eq!(driver.requests(), handed_over);
        assert!(driver.failed());
        assert_eq!(driver.read(1, &mut sector), Err(Error::Failed));
        assert_eq!(driver.reinitialize(), Err(Error::Gone));
        let before = rig.device.borrow().read::<u8>(data);
        assert_eq!(driver.write(1, &[!before; SECTOR_SIZE]), Err(Error::Failed));
        assert_eq!(rig.device.borrow().read::<u8>(data), before);
    }
}

#[test]
fn injected_faults_take_the_same_paths() {
    let mut rig = Rig::new(64);
    let mut driver = rig.driver().unwrap();
    assert_eq!(driver.faulty_read(1, Fault::NoNotify), Err(Error::Timeout));
    driver.reinitialize().unwrap();
    assert_eq!(
        driver.faulty_read(1, Fault::BogusCompletion),
        Err(Error::Malformed(Malformed::UsedId))
    );
    driver.reinitialize().unwrap();
    assert_eq!(
        driver.faulty_read(64, Fault::NoNotify),
        Err(Error::OutOfRange)
    );
}

/// Requests that take the ring's 16-bit indices past their wrap. Under Miri,
/// a few hundred go around the ring several times instead: a wrapped index
/// reaches the same slots (the ring size divides 2^16), and the wrap itself
/// is checked by `cargo test`.
fn wrap_rounds() -> u32 {
    if cfg!(miri) {
        300
    } else {
        u32::from(u16::MAX) + 300
    }
}

#[test]
fn ring_indices_wrap_around() {
    let mut rig = Rig::new(64);
    let mut driver = rig.driver().unwrap();
    for _ in 0..wrap_rounds() {
        driver.flush().unwrap();
    }
    let mut sector = [0u8; SECTOR_SIZE];
    driver.read(5, &mut sector).unwrap();
    assert_eq!(sector.to_vec(), rig.disk(5, SECTOR_SIZE));
}

#[test]
fn setup_failures_are_reported_and_marked_failed() {
    type Setup = fn(&mut Device);
    let cases: [(&str, Setup, Error); 6] = [
        ("legacy-only", |d| d.offered = F_FLUSH, Error::NotModern),
        (
            "features refused",
            |d| d.reject_features = true,
            Error::FeaturesRejected,
        ),
        ("no queue", |d| d.queue_max = 0, Error::BadQueue),
        (
            "queue too small for a chain",
            |d| d.queue_max = 8,
            Error::BadQueue,
        ),
        (
            "never finishes a reset",
            |d| d.stuck_in_reset = true,
            Error::ResetTimeout,
        ),
        (
            "torn configuration",
            |d| d.torn_config = true,
            Error::UnstableConfig,
        ),
    ];
    for (name, setup, expected) in cases {
        let mut rig = Rig::new(64);
        setup(&mut rig.device.borrow_mut());
        assert_eq!(rig.driver().err(), Some(expected), "{name}");
        if expected != Error::ResetTimeout {
            assert!(
                rig.device.borrow().status & STATUS_FAILED != 0,
                "{name}: FAILED set"
            );
        }
    }
    // Small queues are rounded down to a power of two.
    let mut rig = Rig::new(64);
    rig.device.borrow_mut().queue_max = 48;
    assert_eq!(rig.driver().unwrap().queue_size(), 32);
}

#[test]
fn bad_regions_are_refused() {
    let mut rig = Rig::new(64);
    let regions = rig.regions(32, 4096);
    // SAFETY: as in `Rig::driver`.
    let short_common =
        unsafe { VirtioBlk::new(regions, rig.pages.take().unwrap(), Budget::new(1)) };
    assert_eq!(short_common.err(), Some(Error::BadRegion));
    let mut rig = Rig::new(64);
    let regions = rig.regions(64, 12); // the notify slot is at 12..14
    // SAFETY: as above.
    let short_notify =
        unsafe { VirtioBlk::new(regions, rig.pages.take().unwrap(), Budget::new(1)) };
    assert_eq!(short_notify.err(), Some(Error::BadRegion));
}
