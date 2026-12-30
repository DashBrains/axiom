//! A disk in memory that remembers every write since the last flush.

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ops::Range;

use super::super::device::{BlockWrite, Persistence};
use super::bytes::{Rng, crc};
use crate::{BlockRead, DeviceError};

pub(super) const SECTOR: usize = 512;

/// The bytes from a place on, for [`Image::edit`].
pub(super) fn span(start: usize, length: usize) -> Range<usize> {
    start..start + length
}

/// The checksum of a range of bytes, by its start, its end, and the first state.
type Sums = BTreeMap<(usize, usize, u32), u32>;

/// The content of a disk. Copies share the sectors that no write changed.
#[derive(Clone)]
pub(super) struct Image {
    base: Rc<Vec<u8>>,
    /// Checksums of bytes that no write of a copy changed.
    sums: Rc<RefCell<Sums>>,
    changed: BTreeMap<usize, Sector>,
}

#[derive(Clone)]
struct Sector {
    bytes: Rc<[u8; SECTOR]>,
    /// Of the bytes and their place.
    hash: u64,
}

impl Image {
    pub(super) fn new(bytes: Vec<u8>) -> Self {
        Self {
            base: Rc::new(bytes),
            sums: Rc::default(),
            changed: BTreeMap::new(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.base.len()
    }

    pub(super) fn read(&self, offset: usize, output: &mut [u8]) {
        assert!(offset.is_multiple_of(SECTOR) && output.len().is_multiple_of(SECTOR));
        output.copy_from_slice(&self.base[offset..offset + output.len()]);
        let first = offset / SECTOR;
        for (&sector, bytes) in self.changed.range(first..first + output.len() / SECTOR) {
            let at = (sector - first) * SECTOR;
            output[at..at + SECTOR].copy_from_slice(&*bytes.bytes);
        }
    }

    pub(super) fn bytes(&self, offset: usize, length: usize) -> Vec<u8> {
        let mut bytes = vec![0; length];
        self.read(offset, &mut bytes);

        bytes
    }

    /// The checksum of these bytes, which starts from `state`. The offset is that
    /// of a sector.
    pub(super) fn crc(&self, state: u32, span: Range<usize>) -> u32 {
        let first = span.start / SECTOR;
        let end = span.end.div_ceil(SECTOR);
        let sum = || {
            let bytes = self.bytes(span.start, (end - first) * SECTOR);
            crc(state, &bytes[..span.len()])
        };
        if self.changed.range(first..end).next().is_some() {
            return sum();
        }
        let key = (span.start, span.end, state);
        if let Some(&known) = self.sums.borrow().get(&key) {
            return known;
        }
        let sum = sum();
        self.sums.borrow_mut().insert(key, sum);

        sum
    }

    pub(super) fn write(&mut self, offset: usize, data: &[u8]) {
        self.write_part(
            offset,
            Part {
                data,
                sectors: u64::MAX,
            },
        );
    }

    pub(super) fn write_part(&mut self, offset: usize, part: Part<'_>) {
        let Part { data, sectors } = part;
        assert!(offset.is_multiple_of(SECTOR) && offset + data.len() <= self.len());
        let (chunks, rest) = data.as_chunks::<SECTOR>();
        assert!(rest.is_empty());
        for (index, bytes) in chunks.iter().enumerate() {
            if sectors & (1 << index) != 0 {
                let sector = offset / SECTOR + index;
                self.changed.insert(
                    sector,
                    Sector {
                        bytes: Rc::new(*bytes),
                        hash: hash(sector, bytes),
                    },
                );
            }
        }
    }

    /// Changes some bytes, for the tests that damage or prepare a volume.
    pub(super) fn edit(&mut self, span: Range<usize>, change: impl FnOnce(&mut [u8])) {
        let Range { start: offset, end } = span;
        let start = offset / SECTOR * SECTOR;
        let mut bytes = self.bytes(start, end.next_multiple_of(SECTOR) - start);
        change(&mut bytes[offset - start..end - start]);
        self.write(start, &bytes);
    }

    /// The sectors that differ in place, though maybe not in content.
    pub(super) fn changes(&self) -> impl Iterator<Item = (usize, &[u8; SECTOR])> {
        self.changed
            .iter()
            .map(|(&sector, bytes)| (sector * SECTOR, &*bytes.bytes))
    }

    /// Two copies of one image with the same value have the same bytes in all
    /// sectors that `wanted` names.
    pub(super) fn fingerprint(&self, wanted: impl Fn(usize) -> bool) -> u64 {
        self.changed
            .iter()
            .filter(|&(&sector, _)| wanted(sector * SECTOR))
            .fold(0, |sum, (_, sector)| sum ^ sector.hash)
    }

    pub(super) fn base(&self) -> &[u8] {
        &self.base
    }

    /// The same content without a history.
    pub(super) fn flatten(&self) -> Self {
        Self::new(self.bytes(0, self.len()))
    }
}

fn hash(sector: usize, bytes: &[u8; SECTOR]) -> u64 {
    let start = (sector as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);

    bytes.as_chunks::<8>().0.iter().fold(start, |sum, word| {
        (sum ^ u64::from_le_bytes(*word))
            .wrapping_mul(0xff51_afd7_ed55_8ccd)
            .rotate_left(29)
    })
}

/// The sectors of a write that reached the disk. Each has a bit.
pub(super) struct Part<'a> {
    pub(super) data: &'a [u8],
    pub(super) sectors: u64,
}

/// What the test knows at a place in the list of writes.
#[derive(Clone, Copy, Debug)]
pub(super) enum Note {
    /// The call that leads to this state of the model has started.
    Started(usize),
    Completed(usize),
    /// A call promised that this state is durable, and all data up to another
    /// one. A sync of data can leave new times behind.
    Durable {
        state: usize,
        data: usize,
    },
}

#[derive(Clone)]
pub(super) enum Event {
    Write {
        offset: usize,
        data: Rc<[u8]>,
    },
    Flush,
    Note(Note),
    /// The device was reset. This is what it kept.
    Reset(Image),
}

/// What happens to one request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Fault {
    /// It fails. A write leaves its first sector.
    Fails,
    /// It fails, and the device loses what was not flushed.
    FailsAndLoses,
    /// It succeeds, but the device lost what was not flushed.
    SucceedsAndLoses,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Requests {
    pub(super) reads: usize,
    pub(super) writes: usize,
    pub(super) flushes: usize,
    /// The bytes of all writes.
    pub(super) written: usize,
}

impl Requests {
    /// What came after `earlier`.
    pub(super) fn since(self, earlier: Self) -> Self {
        Self {
            reads: self.reads - earlier.reads,
            writes: self.writes - earlier.writes,
            flushes: self.flushes - earlier.flushes,
            written: self.written - earlier.written,
        }
    }
}

struct Shared {
    /// What a read returns.
    image: Image,
    /// What the last flush made durable.
    durable: Image,
    pending: Vec<(usize, Rc<[u8]>)>,
    events: Vec<Event>,
    requests: Requests,
    total: usize,
    fault: Option<(usize, Fault)>,
    /// The number of events when the fault happened.
    faulted_at: usize,
    lost: bool,
    persistence: Persistence,
    block: usize,
}

/// The device of a volume. The test keeps a second handle to the same disk.
#[derive(Clone)]
pub(super) struct Drive(Rc<RefCell<Shared>>);

impl Drive {
    pub(super) fn new(image: Image) -> Self {
        let log = image.bytes(1024, SECTOR)[0x18];
        Self(Rc::new(RefCell::new(Shared {
            durable: image.clone(),
            image,
            pending: Vec::new(),
            events: Vec::new(),
            requests: Requests::default(),
            total: 0,
            fault: None,
            faulted_at: 0,
            lost: false,
            persistence: Persistence::Flush,
            block: 1024 << log,
        })))
    }

    pub(super) fn set_persistence(&self, persistence: Persistence) {
        self.0.borrow_mut().persistence = persistence;
    }

    /// Plans a fault for the request with this number, counted from 0.
    pub(super) fn plan(&self, request: usize, fault: Fault) {
        self.0.borrow_mut().fault = Some((request, fault));
    }

    /// True once the planned fault has happened.
    pub(super) fn faulted(&self) -> bool {
        self.0.borrow().fault.is_none()
    }

    /// Damages the disk behind the back of its user.
    pub(super) fn edit(&self, change: impl FnOnce(&mut Image)) {
        let disk = &mut *self.0.borrow_mut();
        change(&mut disk.image);
    }

    /// True if the fault cost earlier writes.
    pub(super) fn lost(&self) -> bool {
        self.0.borrow().lost
    }

    pub(super) fn faulted_at(&self) -> usize {
        self.0.borrow().faulted_at
    }

    pub(super) fn note(&self, note: Note) {
        self.0.borrow_mut().events.push(Event::Note(note));
    }

    pub(super) fn requests(&self) -> Requests {
        self.0.borrow().requests
    }

    pub(super) fn block(&self) -> usize {
        self.0.borrow().block
    }

    pub(super) fn total(&self) -> usize {
        self.0.borrow().total
    }

    pub(super) fn image(&self) -> Image {
        self.0.borrow().image.clone()
    }

    pub(super) fn events(&self) -> Vec<Event> {
        self.0.borrow().events.clone()
    }
}

impl Shared {
    fn next_fault(&mut self) -> Option<Fault> {
        let request = self.total;
        self.total += 1;
        let (at, fault) = self.fault?;
        if at != request {
            return None;
        }
        self.fault = None;
        self.faulted_at = self.events.len();

        Some(fault)
    }

    /// Drops what was not flushed. Some of it had reached the disk.
    fn reset(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let mut random = Rng::new(self.total as u64);
        for (offset, data) in self.pending.drain(..) {
            self.durable.write_part(
                offset,
                Part {
                    data: &data,
                    sectors: random.next(),
                },
            );
        }
        self.image = self.durable.clone();
        self.events.push(Event::Reset(self.durable.clone()));
        self.lost = true;
    }
}

impl BlockRead for Drive {
    fn size(&self) -> u64 {
        self.0.borrow().image.len() as u64
    }

    fn read(&mut self, offset: u64, output: &mut [u8]) -> Result<(), DeviceError> {
        let disk = &mut *self.0.borrow_mut();
        let offset = usize::try_from(offset).unwrap();
        assert!(
            (offset == 0 && output.len() == 4096)
                || (offset.is_multiple_of(disk.block) && output.len() == disk.block),
            "read of {} bytes at {offset}",
            output.len()
        );
        disk.requests.reads += 1;
        let fault = disk.next_fault();
        if matches!(fault, Some(Fault::FailsAndLoses | Fault::SucceedsAndLoses)) {
            disk.reset();
        }
        if matches!(fault, Some(Fault::Fails | Fault::FailsAndLoses)) {
            return Err(DeviceError);
        }
        disk.image.read(offset, output);

        Ok(())
    }
}

impl BlockWrite for Drive {
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DeviceError> {
        let disk = &mut *self.0.borrow_mut();
        let offset = usize::try_from(offset).unwrap();
        assert!(offset.is_multiple_of(disk.block) && data.len().is_multiple_of(disk.block));
        assert!((1..=32 * 1024).contains(&data.len()));
        disk.requests.writes += 1;
        disk.requests.written += data.len();
        let fault = disk.next_fault();
        if matches!(fault, Some(Fault::FailsAndLoses | Fault::SucceedsAndLoses)) {
            disk.reset();
        }
        let data: Rc<[u8]> = Rc::from(data);
        disk.events.push(Event::Write {
            offset,
            data: data.clone(),
        });
        let fails = matches!(fault, Some(Fault::Fails | Fault::FailsAndLoses));
        disk.image.write_part(
            offset,
            Part {
                data: &data,
                sectors: if fails { 1 } else { u64::MAX },
            },
        );
        disk.pending.push((offset, data));

        if fails { Err(DeviceError) } else { Ok(()) }
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        let disk = &mut *self.0.borrow_mut();
        disk.requests.flushes += 1;
        let fault = disk.next_fault();
        if matches!(fault, Some(Fault::FailsAndLoses | Fault::SucceedsAndLoses)) {
            disk.reset();
        }
        if matches!(fault, Some(Fault::Fails | Fault::FailsAndLoses)) {
            return Err(DeviceError);
        }
        for (offset, data) in disk.pending.drain(..) {
            disk.durable.write(offset, &data);
        }
        disk.events.push(Event::Flush);

        Ok(())
    }

    fn writes_lost(&self) -> bool {
        self.0.borrow().lost
    }

    fn persistence(&self) -> Persistence {
        self.0.borrow().persistence
    }
}
