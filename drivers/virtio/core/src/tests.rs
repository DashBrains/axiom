//! Host tests of the split virtqueue, playing the device side directly on
//! the queue page.

use super::*;

#[repr(C, align(4096))]
struct Page([u8; PAGE_SIZE]);

/// A descriptor as the device sees it: address, length, flags.
type Descriptor = (u64, u32, u16);

struct Rig {
    /// The page behind `page`. A `Vec`, not a `Box`: moving a `Box` into
    /// the rig would reassert its unique ownership and invalidate the raw
    /// pointer `page` holds (Stacked Borrows).
    _page: Vec<Page>,
    page: DmaPage,
    queue: SplitQueue,
    /// The device's view: next available slot to take, next used slot.
    last_avail: u16,
    used_idx: u16,
}

impl Rig {
    fn new(size: u16) -> Self {
        let mut owned = vec![Page([0xcc; PAGE_SIZE])];
        let page = DmaPage {
            virt: owned[0].0.as_mut_ptr(),
            phys: 0x20_0000,
        };
        // SAFETY: the page is on the heap, owned by the rig, and outlives the
        // queue; "phys" is only an address the test device never uses.
        let queue = unsafe { SplitQueue::new(page, size) };
        Self {
            _page: owned,
            page,
            queue,
            last_avail: 0,
            used_idx: 0,
        }
    }

    fn read16(&self, offset: usize) -> u16 {
        // SAFETY: the rig's page, in bounds.
        unsafe { dma::read16(self.page, offset) }
    }

    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: the rig's page, in bounds.
        unsafe { dma::read32(self.page, offset) }
    }

    fn read64(&self, offset: usize) -> u64 {
        // SAFETY: the rig's page, in bounds.
        unsafe { dma::read64(self.page, offset) }
    }

    fn write16(&self, offset: usize, value: u16) {
        // SAFETY: the rig's page, in bounds.
        unsafe { dma::write16(self.page, offset, value) }
    }

    fn write32(&self, offset: usize, value: u32) {
        // SAFETY: the rig's page, in bounds.
        unsafe { dma::write32(self.page, offset, value) }
    }

    /// Takes the next published chain: its head and its (addr, len, flags).
    fn take(&mut self) -> Option<(u16, Vec<Descriptor>)> {
        if self.read16(AVAIL + 2) == self.last_avail {
            return None;
        }
        let size = self.queue.size();
        let head = self.read16(AVAIL + 4 + 2 * usize::from(self.last_avail % size));
        self.last_avail = self.last_avail.wrapping_add(1);
        let mut chain = Vec::new();
        let mut index = head;
        for _ in 0..size {
            let at = DESC + 16 * usize::from(index);
            let addr = self.read64(at);
            let len = self.read32(at + 8);
            let flags = self.read16(at + 12);
            let next = self.read16(at + 14);
            chain.push((addr, len, flags));
            if flags & DESC_NEXT == 0 {
                break;
            }
            index = next;
        }
        Some((head, chain))
    }

    /// Completes `id` with `len`.
    fn complete(&mut self, id: u32, len: u32) {
        self.write_used(id, len);
        self.advance_used(1);
    }

    /// Writes the next used element, naming `id` with `len`, unpublished.
    fn write_used(&mut self, id: u32, len: u32) {
        let size = self.queue.size();
        let element = USED + 4 + 8 * usize::from(self.used_idx % size);
        self.write32(element, id);
        self.write32(element + 4, len);
    }

    /// Advances the used index by `step` and publishes it.
    fn advance_used(&mut self, step: u16) {
        self.used_idx = self.used_idx.wrapping_add(step);
        self.write16(USED + 2, self.used_idx);
    }
}

fn read(addr: u64, len: u32) -> Buffer {
    Buffer {
        addr,
        len,
        device_writes: false,
    }
}

fn write(addr: u64, len: u32) -> Buffer {
    Buffer {
        addr,
        len,
        device_writes: true,
    }
}

#[test]
fn chains_complete_out_of_order_and_free_their_descriptors() {
    let mut rig = Rig::new(8);
    assert_eq!(rig.queue.free_descriptors(), 8);
    let a = rig
        .queue
        .add(&[read(0x1000, 16), write(0x2000, 512), write(0x3000, 1)])
        .unwrap();
    let b = rig.queue.add(&[write(0x4000, 2048)]).unwrap();
    let c = rig
        .queue
        .add(&[read(0x5000, 100), write(0x6000, 4)])
        .unwrap();
    assert_eq!(
        (rig.queue.in_flight(), rig.queue.free_descriptors()),
        (3, 2)
    );
    let (head_a, chain_a) = rig.take().unwrap();
    assert_eq!(head_a, a);
    assert_eq!(
        chain_a,
        [
            (0x1000, 16, DESC_NEXT),
            (0x2000, 512, DESC_NEXT | DESC_WRITE),
            (0x3000, 1, DESC_WRITE)
        ]
    );
    assert_eq!(rig.take().unwrap(), (b, vec![(0x4000, 2048, DESC_WRITE)]));
    assert_eq!(rig.take().unwrap().0, c);
    assert_eq!(rig.queue.used(), Ok(None));
    // Completed in another order than submitted.
    rig.complete(u32::from(b), 60);
    rig.complete(u32::from(c), 4);
    rig.complete(u32::from(a), 513);
    assert_eq!(rig.queue.used(), Ok(Some(Used { head: b, len: 60 })));
    assert_eq!(rig.queue.used(), Ok(Some(Used { head: c, len: 4 })));
    assert_eq!(rig.queue.used(), Ok(Some(Used { head: a, len: 513 })));
    assert_eq!(rig.queue.used(), Ok(None));
    assert_eq!(
        (rig.queue.in_flight(), rig.queue.free_descriptors()),
        (0, 8)
    );
}

#[test]
fn a_full_queue_refuses_chains() {
    let mut rig = Rig::new(4);
    rig.queue
        .add(&[write(0x1000, 8), write(0x2000, 8), write(0x3000, 8)])
        .unwrap();
    assert_eq!(
        rig.queue.add(&[write(0x4000, 8), write(0x5000, 8)]),
        Err(QueueFull)
    );
    assert_eq!(rig.queue.add(&[]), Err(QueueFull));
    rig.queue.add(&[write(0x4000, 8)]).unwrap();
    assert_eq!(rig.queue.add(&[write(0x6000, 8)]), Err(QueueFull));
}

#[test]
fn malformed_completions_are_refused() {
    // Index advanced past the chains in flight.
    let mut rig = Rig::new(8);
    let head = rig.queue.add(&[write(0x1000, 64)]).unwrap();
    rig.write_used(u32::from(head), 64);
    rig.advance_used(2);
    assert_eq!(rig.queue.used(), Err(Malformed::UsedIndex));

    // A head that is not in flight, or out of range.
    for id in [3u32, 8, 0xffff_ffff] {
        let mut rig = Rig::new(8);
        rig.queue.add(&[write(0x1000, 64)]).unwrap();
        rig.complete(id, 1);
        assert_eq!(rig.queue.used(), Err(Malformed::UsedId), "id {id}");
    }

    // More than the device may write (a read-only chain may write 0).
    let mut rig = Rig::new(8);
    let head = rig
        .queue
        .add(&[read(0x1000, 64), write(0x2000, 10)])
        .unwrap();
    rig.complete(u32::from(head), 11);
    assert_eq!(rig.queue.used(), Err(Malformed::UsedLength));
    let mut rig = Rig::new(8);
    let head = rig.queue.add(&[read(0x1000, 64)]).unwrap();
    rig.complete(u32::from(head), 1);
    assert_eq!(rig.queue.used(), Err(Malformed::UsedLength));

    // The same chain completed twice.
    let mut rig = Rig::new(8);
    let head = rig.queue.add(&[write(0x1000, 64)]).unwrap();
    let other = rig.queue.add(&[write(0x2000, 64)]).unwrap();
    rig.complete(u32::from(head), 1);
    rig.complete(u32::from(head), 1);
    assert_eq!(rig.queue.used(), Ok(Some(Used { head, len: 1 })));
    assert_eq!(rig.queue.used(), Err(Malformed::UsedId));
    let _ = other;
}

#[test]
fn forged_completions_are_caught_like_real_ones() {
    let mut rig = Rig::new(8);
    rig.queue.add(&[write(0x1000, 64)]).unwrap();
    rig.queue.forge_used(8 + 7, 1);
    assert_eq!(rig.queue.used(), Err(Malformed::UsedId));
}

/// Rounds that take the ring's 16-bit indices past their wrap. Under Miri,
/// a few hundred go around the 4-entry ring many times instead: a wrapped
/// index reaches the same slots (the ring size divides 2^16), and the wrap
/// itself is checked by `cargo test`.
fn wrap_rounds() -> u32 {
    if cfg!(miri) {
        300
    } else {
        u32::from(u16::MAX) + 300
    }
}

#[test]
fn indices_wrap_and_descriptors_recycle() {
    let mut rig = Rig::new(4);
    for round in 0..wrap_rounds() {
        let head = rig
            .queue
            .add(&[read(0x1000, 16), write(0x2000, round % 100 + 1)])
            .unwrap();
        let (taken, _) = rig.take().unwrap();
        assert_eq!(taken, head);
        rig.complete(u32::from(head), round % 100 + 1);
        assert_eq!(
            rig.queue.used(),
            Ok(Some(Used {
                head,
                len: round % 100 + 1
            }))
        );
    }
    assert_eq!(rig.queue.free_descriptors(), 4);
}

#[test]
fn queue_sizes_are_bounded() {
    let rig = Rig::new(200);
    assert_eq!(rig.queue.size(), MAX_QUEUE);
    assert_eq!(rig.queue.free_descriptors(), 64);
}
