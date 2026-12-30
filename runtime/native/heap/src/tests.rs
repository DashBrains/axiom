use std::alloc::{alloc, dealloc};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use super::*;

/// What a [`Pages`] has handed out, and what it still can.
struct Account {
    /// The length of each mapping.
    mapped: BTreeMap<NonNull<u8>, usize>,
    left: usize,
    /// The most bytes in one mapping.
    largest: usize,
    calls: usize,
    can_unmap: bool,
}

impl Account {
    fn bytes(&self) -> usize {
        self.mapped.values().sum()
    }
}

/// Pages from the host's allocator, filled with bytes that are not zero. Each
/// mapping starts one page after a multiple of [`LARGEST_ALIGNMENT`], which is
/// the worst place for every alignment above a page.
struct Pages(Rc<RefCell<Account>>);

const LARGEST_ALIGNMENT: usize = 1 << 16;

/// The page before a mapping, and the mapping.
fn host_layout(length: usize) -> Layout {
    assert!(length > 0 && length.is_multiple_of(PAGE), "{length} bytes");
    Layout::from_size_align(PAGE + length, LARGEST_ALIGNMENT).expect("a small layout")
}

/// Gives a mapping back to the host.
///
/// # Safety
///
/// `Pages::map` returned `start` for `length`, and nothing uses the memory.
unsafe fn give_to_host(start: NonNull<u8>, length: usize) {
    // SAFETY: `map` put the page before `start` in the same allocation.
    let host = unsafe { start.sub(PAGE) };
    // SAFETY: `map` made this memory with the same layout.
    unsafe { dealloc(host.as_ptr(), host_layout(length)) };
}

// SAFETY: the host's allocator returns memory for the caller alone, which stays
// until `dealloc`. A page after its aligned start is a page boundary.
unsafe impl Memory for Pages {
    fn map(&mut self, length: usize) -> Option<NonNull<u8>> {
        let mut account = self.0.borrow_mut();
        account.calls += 1;
        if length > account.largest {
            return None;
        }
        account.left = account.left.checked_sub(length)?;

        // SAFETY: `host_layout` never has a size of zero.
        let host = NonNull::new(unsafe { alloc(host_layout(length)) }).expect("host memory");
        // SAFETY: the layout has a page before the mapping.
        let start = unsafe { host.add(PAGE) };
        // SAFETY: the memory has `length` bytes and is new.
        unsafe { start.write_bytes(0xA5, length) };
        account.mapped.insert(start, length);
        Some(start)
    }

    unsafe fn unmap(&mut self, start: NonNull<u8>, length: usize) -> bool {
        let mut account = self.0.borrow_mut();
        account.calls += 1;
        if !account.can_unmap {
            return false;
        }

        let mapped = account.mapped.remove(&start);
        assert_eq!(mapped, Some(length), "a whole mapping goes back");
        account.left += length;
        // SAFETY: this was a mapping, and the caller promises that nothing uses
        // it.
        unsafe { give_to_host(start, length) };
        true
    }
}

/// The spare segment of a heap that is gone.
impl Drop for Pages {
    fn drop(&mut self) {
        for (&start, &length) in &self.0.borrow().mapped {
            // SAFETY: this is a mapping, and the heap that used it is gone.
            unsafe { give_to_host(start, length) };
        }
    }
}

/// A heap whose source has `left` bytes, and the source's account.
fn heap(left: usize) -> (ProgramHeap<Pages>, Rc<RefCell<Account>>) {
    let account = Rc::new(RefCell::new(Account {
        mapped: BTreeMap::new(),
        left,
        largest: usize::MAX,
        calls: 0,
        can_unmap: true,
    }));
    (ProgramHeap::new(Pages(Rc::clone(&account))), account)
}

const PLENTY: usize = 64 << 20;

fn layout(size: usize, align: usize) -> Layout {
    Layout::from_size_align(size, align).expect("a valid layout")
}

/// Bytes in use on the heap, filled with one value.
struct Block {
    start: NonNull<u8>,
    layout: Layout,
    fill: u8,
}

fn take(heap: &mut ProgramHeap<Pages>, layout: Layout, fill: u8) -> Option<Block> {
    let start = heap.allocate(layout)?;
    assert!(
        start.addr().get().is_multiple_of(layout.align()),
        "{layout:?}"
    );
    // SAFETY: the heap returned `layout.size()` bytes for this block alone.
    unsafe { start.write_bytes(fill, layout.size()) };
    Some(Block {
        start,
        layout,
        fill,
    })
}

/// Checks that nothing else wrote into the block, and gives it back.
fn give_back(heap: &mut ProgramHeap<Pages>, block: Block) {
    // SAFETY: `take` wrote every byte of the block.
    let bytes = unsafe { core::slice::from_raw_parts(block.start.as_ptr(), block.layout.size()) };
    assert!(bytes == vec![block.fill; bytes.len()], "overwritten");
    // SAFETY: the block came from this heap, and it is not used again.
    unsafe { heap.deallocate(block.start, block.layout) };
}

#[test]
fn a_heap_without_an_allocation_has_no_memory() {
    let (heap, account) = heap(PLENTY);

    assert_eq!((heap.size(), account.borrow().calls), (0, 0));
}

#[test]
fn small_allocations_share_a_segment() {
    let (mut heap, account) = heap(PLENTY);

    let blocks: Vec<Block> = (0..100)
        .map(|fill| take(&mut heap, layout(100, 8), fill).expect("room"))
        .collect();
    assert_eq!((heap.size(), account.borrow().calls), (STEP, 1));

    for block in blocks {
        give_back(&mut heap, block);
    }
    assert_eq!(account.borrow().bytes(), STEP, "one empty segment stays");
    assert_eq!(account.borrow().calls, 1);
}

#[test]
fn a_large_allocation_goes_back_at_once() {
    let (mut heap, account) = heap(PLENTY);

    let size = 40 * STEP;
    let large = take(&mut heap, layout(size, 16), 1).expect("room");
    let mapped = account.borrow().bytes();
    assert!((size..=size + 2 * PAGE).contains(&mapped), "{mapped} bytes");

    give_back(&mut heap, large);
    assert_eq!(account.borrow().bytes(), 0);
}

#[test]
fn every_size_and_alignment_fits_its_own_segment() {
    let sizes = (1..=40)
        .chain(PAGE - 40..=PAGE + 40)
        .chain(STEP - 40..=STEP + 40);
    for size in sizes.step_by(if cfg!(miri) { 39 } else { 1 }) {
        for shift in 0..=16 {
            let (mut heap, account) = heap(PLENTY);
            let wanted = layout(size, 1 << shift);
            let block = take(&mut heap, wanted, 7).expect("room");
            assert_eq!(account.borrow().mapped.len(), 1, "{wanted:?}");
            give_back(&mut heap, block);

            // The same with only the memory that the request needs.
            let needed = segment_size(wanted).expect("a small size");
            heap.release_empty(0);
            account.borrow_mut().left = needed;
            let block = take(&mut heap, wanted, 7).expect("room for exactly this");
            assert!(account.borrow().bytes() <= needed);
            give_back(&mut heap, block);
        }
    }
}

/// Whether the allocator finds room for `wanted` in a new segment of `length`
/// bytes at `start`.
///
/// # Safety
///
/// `length` bytes at `start` are valid for writes, and nothing uses them.
unsafe fn fits(start: NonNull<u8>, length: usize, wanted: Layout) -> bool {
    // SAFETY: the memory is free, and the `Heap` is gone when this returns.
    let mut segment = unsafe { Heap::new(start.as_ptr(), length) };
    segment.allocate_first_fit(wanted).is_ok()
}

#[test]
fn a_segment_has_the_pages_it_needs_and_no_more() {
    const MOST: usize = 6 * PAGE;
    let host = host_layout(MOST);
    // SAFETY: the size is not zero.
    let aligned = NonNull::new(unsafe { alloc(host) }).expect("host memory");
    // SAFETY: the layout has a page before the mapping.
    let worst = unsafe { aligned.add(PAGE) };

    let near_a_page = |size: usize| (size + 24) % PAGE < 48;
    let sizes = (1..=3 * PAGE).filter(|&size| !cfg!(miri) || size == 1 || near_a_page(size));
    for size in sizes.step_by(if cfg!(miri) { 7 } else { 1 }) {
        for shift in 0..=13 {
            let wanted = layout(size, 1 << shift);
            let needed = segment_size(wanted).expect("a small size");
            assert!(needed <= MOST, "{wanted:?}: {needed} bytes");

            for start in [worst, aligned] {
                // SAFETY: the test owns `MOST` bytes from both places on.
                let has_room = unsafe { fits(start, needed, wanted) };
                assert!(has_room, "{wanted:?} in {needed} bytes at {start:?}");
            }
            if let Some(less @ 1..) = needed.checked_sub(PAGE) {
                // SAFETY: as above.
                let still_fits = unsafe { fits(worst, less, wanted) };
                assert!(!still_fits, "{wanted:?}: a page too many in {needed}");
            }
        }
    }

    // SAFETY: `alloc` returned the memory for this layout.
    unsafe { dealloc(aligned.as_ptr(), host) };
}

#[test]
fn a_page_is_enough_for_a_page() {
    for pages in 1..=3 {
        let (mut heap, account) = heap(pages * PAGE);
        let block = take(&mut heap, layout(pages * PAGE, PAGE), 5).expect("exactly the pages");
        assert_eq!(account.borrow().left, 0);
        give_back(&mut heap, block);
    }
}

#[test]
fn a_length_that_no_allocation_may_have_is_never_asked_for() {
    let (mut heap, account) = heap(PLENTY);

    // The layout is valid, but its whole pages have more than `isize::MAX`.
    let most = usize::MAX / 2 - 7;
    assert!(heap.allocate(layout(most, 8)).is_none());
    assert_eq!(account.borrow().calls, 0);

    // This leaves room for a hole in the last page that there can be.
    assert!(heap.allocate(layout(most - PAGE - 8, 8)).is_none());
    assert_eq!(account.borrow().calls, 2, "the largest length is tried");
}

/// The quarter is one of the segments in use, not of those that wait to go.
#[test]
fn empty_segments_do_not_count_in_the_growth() {
    let (mut heap, account) = heap(PLENTY);
    account.borrow_mut().can_unmap = false;
    // The heap gets no larger segments than the requests need.
    account.borrow_mut().largest = 8 * STEP;
    let blocks: Vec<Block> = (0..8)
        .map(|_| take(&mut heap, layout(8 * STEP, 8), 1).expect("room"))
        .collect();
    for block in blocks {
        give_back(&mut heap, block);
    }

    account.borrow_mut().largest = usize::MAX;

    // Too large for an empty segment, and less than a quarter of them all.
    let before = heap.size();
    let wanted = layout(10 * STEP, 8);
    let block = take(&mut heap, wanted, 2).expect("room");
    assert!(before / 4 > 10 * STEP + PAGE);
    assert_eq!(Some(heap.size() - before), segment_size(wanted));

    give_back(&mut heap, block);
    account.borrow_mut().can_unmap = true;
}

#[test]
fn growth_follows_the_size_of_the_heap() {
    let (mut heap, account) = heap(PLENTY);

    // Far more than 64 segments of the smallest size.
    let size = 16 * 1024;
    let count = if cfg!(miri) { 256u32 } else { 2048 };
    let blocks: Vec<Block> = (0..count)
        .map(|index| {
            let [fill, ..] = index.to_le_bytes();
            take(&mut heap, layout(size, 8), fill).expect("room")
        })
        .collect();
    let (segments, bytes) = {
        let account = account.borrow();
        (account.mapped.len(), account.bytes())
    };
    assert!(segments < MAX_SEGMENTS / 2, "{segments} segments");
    let in_use = blocks.len() * size;
    assert!(bytes < in_use * 3 / 2, "{bytes} bytes for {in_use}");

    for block in blocks {
        give_back(&mut heap, block);
    }
    assert!(account.borrow().bytes() <= STEP);
}

#[test]
fn an_allocation_at_the_edge_makes_no_calls() {
    let (mut heap, account) = heap(PLENTY);
    let segments = if cfg!(miri) { 6 } else { 20 };
    let mut blocks = Vec::new();
    while account.borrow().mapped.len() < segments {
        blocks.push(take(&mut heap, layout(4000, 8), 1).expect("room"));
    }

    // The last block began a segment. Freeing it leaves that segment empty.
    let calls = account.borrow().calls;
    for _ in 0..100 {
        give_back(&mut heap, blocks.pop().expect("a block"));
        blocks.push(take(&mut heap, layout(4000, 8), 1).expect("room"));
    }
    assert_eq!(account.borrow().calls, calls);

    for block in blocks {
        give_back(&mut heap, block);
    }
    assert!(account.borrow().bytes() <= STEP, "the large spare went too");
}

#[test]
fn an_exhausted_heap_answers_none_and_goes_on() {
    let left = 10 * STEP + 3 * PAGE;
    let (mut heap, account) = heap(left);

    let mut blocks = Vec::new();
    while let Some(block) = take(&mut heap, layout(1000, 8), 3) {
        blocks.push(block);
    }
    assert_eq!(
        account.borrow().left,
        0,
        "it took smaller segments at the end"
    );
    assert!(heap.allocate(layout(1000, 8)).is_none());
    assert!(heap.allocate(layout(usize::MAX / 2 - 4096, 8)).is_none());
    assert!(heap.allocate(layout(1, 1 << 62)).is_none());

    give_back(&mut heap, blocks.pop().expect("a block"));
    let again = take(&mut heap, layout(1000, 8), 4).expect("the freed place");
    blocks.push(again);
    for block in blocks {
        give_back(&mut heap, block);
    }
    assert!(account.borrow().bytes() <= STEP);
    assert_eq!(account.borrow().left + account.borrow().bytes(), left);
}

#[test]
fn the_spare_segment_makes_room_for_a_large_request() {
    let (mut heap, account) = heap(5 * STEP);
    let small = take(&mut heap, layout(8, 8), 1).expect("room");
    give_back(&mut heap, small);
    assert_eq!(account.borrow().bytes(), STEP);

    let size = 5 * STEP - PAGE;
    let large = take(&mut heap, layout(size, 8), 2).expect("all of the memory");
    assert_eq!(account.borrow().mapped.len(), 1);
    give_back(&mut heap, large);
}

#[test]
fn the_table_of_segments_can_be_full() {
    let (mut heap, account) = heap(PLENTY);
    // The heap wants larger segments, and gets none.
    account.borrow_mut().largest = 2 * PAGE;

    let one = layout(5000, 8);
    let mut blocks: Vec<Block> = (0..MAX_SEGMENTS)
        .map(|_| take(&mut heap, one, 1).expect("room"))
        .collect();
    assert_eq!(account.borrow().mapped.len(), MAX_SEGMENTS);
    assert!(heap.allocate(one).is_none());
    assert_eq!(account.borrow().mapped.len(), MAX_SEGMENTS);

    give_back(&mut heap, blocks.pop().expect("a block"));
    blocks.push(take(&mut heap, one, 2).expect("a free place again"));
    for block in blocks {
        give_back(&mut heap, block);
    }
    assert!(account.borrow().bytes() <= STEP);
}

#[test]
fn a_segment_that_cannot_go_back_is_used_again() {
    let (mut heap, account) = heap(PLENTY);
    account.borrow_mut().can_unmap = false;
    let size = 8 * STEP;

    for _ in 0..5 {
        let block = take(&mut heap, layout(size, 8), 9).expect("room");
        give_back(&mut heap, block);
    }
    assert_eq!(account.borrow().mapped.len(), 1);

    account.borrow_mut().can_unmap = true;
    heap.release_empty(0);
    assert_eq!(account.borrow().bytes(), 0);
}

#[test]
#[should_panic(expected = "not from the heap")]
fn memory_from_elsewhere_is_refused() {
    let (mut heap, _) = heap(PLENTY);
    // SAFETY: none. The heap looks the address up before it uses it.
    unsafe { heap.deallocate(NonNull::dangling(), layout(8, 8)) };
}

/// Many random allocations of many sizes and alignments, never overlapping,
/// and all memory given back at the end.
#[test]
fn random_allocations_keep_their_bytes() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % below).expect("a small number")
    };

    let (mut heap, account) = heap(4 << 20);
    let mut blocks: Vec<Block> = Vec::new();
    let rounds: u32 = if cfg!(miri) { 400 } else { 40_000 };
    let mut refused = 0;
    for round in 0..rounds {
        // Grow for a while, then shrink for a while.
        let is_growing = (round / (rounds / 8)).is_multiple_of(2);
        if random(10) < if is_growing { 7 } else { 3 } {
            let size = match random(20) {
                0 => 1 + random(300_000),
                1..=4 => 1 + random(9000),
                _ => 1 + random(300),
            };
            let wanted = layout(size, 1 << random(14));
            let [fill, ..] = round.to_le_bytes();
            match take(&mut heap, wanted, fill) {
                Some(block) => blocks.push(block),
                None => refused += 1,
            }
        } else if !blocks.is_empty() {
            let index = random(blocks.len() as u64);
            give_back(&mut heap, blocks.swap_remove(index));
        }
        assert_eq!(heap.size(), account.borrow().bytes());
    }
    assert!(cfg!(miri) || refused > 0, "the limit was never reached");

    for block in blocks {
        give_back(&mut heap, block);
    }
    assert!(account.borrow().bytes() <= STEP);
}
