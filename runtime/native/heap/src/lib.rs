//! The heap of a program: segments of whole pages, each mapped when it is
//! needed and given back when nothing in it is in use.
//!
//! `linked_list_allocator`, which the kernel's own heap uses too, hands out
//! the bytes of a segment. This crate decides when a segment comes and goes.
//!
//! - **Growth:** a new segment has [`STEP`] bytes, a quarter of the present
//!   heap, or what the request needs, whichever is most. If there is no
//!   memory for that, it has only what the request needs.
//! - **Release:** a segment goes back as soon as it is empty. One empty
//!   segment stays, so that a program that frees and allocates at a
//!   segment's edge does not make calls each time. It is never larger than
//!   the present growth.
//! - **Limits:** [`MAX_SEGMENTS`], and what [`Memory`] provides. The quarter
//!   keeps a heap of any size below that number of segments.
//! - **Failure:** [`ProgramHeap::allocate`] returns `None` and changes
//!   nothing that is in use.
//!
//! The crate has no lock and makes no system call.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]
#![expect(
    unsafe_code,
    reason = "an allocator hands out raw memory that its caller promises to use correctly"
)]

use core::alloc::Layout;
use core::ptr::NonNull;

use linked_list_allocator::Heap;

/// The size of a page, and the alignment of every segment.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a page is 4 KiB, which fits any `usize`"
)]
const PAGE: usize = abi::user::PAGE_SIZE as usize;
/// The smallest segment.
pub const STEP: usize = 16 * PAGE;
/// The most segments at a time. Each one is a memory object, and all
/// programs share the kernel's 128 objects.
pub const MAX_SEGMENTS: usize = 64;
/// The allocator refuses a place that leaves fewer bytes than this behind an
/// allocation, or before one.
const SMALLEST_HOLE: usize = 2 * size_of::<usize>();

/// Where the pages of the segments come from.
///
/// # Safety
///
/// Memory that [`map`](Self::map) returns is readable and writable, starts at
/// a page boundary, belongs to the caller alone, and stays until
/// [`unmap`](Self::unmap) gets it back.
pub unsafe trait Memory {
    /// `length` bytes, a number of whole pages. `None` if there are not that
    /// many.
    fn map(&mut self, length: usize) -> Option<NonNull<u8>>;

    /// Takes memory back. Returns whether it is gone. If not, it stays as it
    /// was.
    ///
    /// # Safety
    ///
    /// `start` and `length` are those of one [`map`](Self::map), and nothing
    /// uses the memory any more.
    unsafe fn unmap(&mut self, start: NonNull<u8>, length: usize) -> bool;
}

/// A heap that starts without memory.
pub struct ProgramHeap<M> {
    memory: M,
    segments: [Option<Heap>; MAX_SEGMENTS],
}

impl<M: Memory> ProgramHeap<M> {
    pub const fn new(memory: M) -> Self {
        Self {
            memory,
            segments: [const { None }; MAX_SEGMENTS],
        }
    }

    /// Bytes in all segments.
    pub fn size(&self) -> usize {
        self.segments.iter().flatten().map(Heap::size).sum()
    }

    /// Memory for `layout`, or `None` if there is none. The bytes are not
    /// cleared.
    pub fn allocate(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        for segment in self.segments.iter_mut().flatten() {
            if let Ok(start) = segment.allocate_first_fit(layout) {
                return Some(start);
            }
        }

        self.grow(layout)?.allocate_first_fit(layout).ok()
    }

    /// Takes back memory from [`allocate`](Self::allocate).
    ///
    /// # Safety
    ///
    /// `start` came from this heap for the same `layout` and has not been
    /// given back, and nothing uses the memory any more.
    ///
    /// # Panics
    ///
    /// If `start` lies in no segment, which breaks the first of these rules.
    pub unsafe fn deallocate(&mut self, start: NonNull<u8>, layout: Layout) {
        let Some(segment) = self
            .segments
            .iter_mut()
            .flatten()
            .find(|segment| (segment.bottom()..segment.top()).contains(&start.as_ptr()))
        else {
            panic!("the freed memory is not from the heap");
        };

        // SAFETY: the caller promises the layout, and the segment that `start`
        // lies in is the one that handed it out.
        unsafe { segment.deallocate(start, layout) };
        if segment.used() == 0 {
            self.release_empty(self.growth());
        }
    }

    /// The size of a segment that no large request asks for.
    fn growth(&self) -> usize {
        let in_use: usize = self
            .segments
            .iter()
            .flatten()
            .filter(|segment| segment.used() != 0)
            .map(Heap::size)
            .sum();
        (in_use / 4).next_multiple_of(PAGE).max(STEP)
    }

    /// Adds a segment that has room for `layout`.
    fn grow(&mut self, layout: Layout) -> Option<&mut Heap> {
        let needed = segment_size(layout)?;
        let wanted = needed.max(self.growth());
        let (start, length) = match self.map_with_slot(wanted) {
            Some(start) => (start, wanted),
            None => {
                self.release_empty(0);
                (self.map_with_slot(needed)?, needed)
            }
        };

        let slot = self.segments.iter_mut().find(|slot| slot.is_none())?;
        // SAFETY: the memory is mapped, and it belongs to this segment alone
        // until `release_empty` takes the segment out of the table.
        Some(slot.insert(unsafe { Heap::new(start.as_ptr(), length) }))
    }

    /// Maps `length` bytes, if there is a free place for the segment.
    fn map_with_slot(&mut self, length: usize) -> Option<NonNull<u8>> {
        self.segments.iter().any(Option::is_none).then_some(())?;
        self.memory.map(length)
    }

    /// Gives every empty segment back, except the first one of at most
    /// `spare` bytes.
    fn release_empty(&mut self, spare: usize) {
        let mut has_spare = false;
        for slot in &mut self.segments {
            let Some(segment) = slot.take_if(|segment| segment.used() == 0) else {
                continue;
            };

            if !has_spare && segment.size() <= spare {
                has_spare = true;
                *slot = Some(segment);
                continue;
            }
            let is_gone = NonNull::new(segment.bottom()).is_some_and(|start| {
                // SAFETY: the segment is one whole mapping with nothing in
                // use, and it is no longer in the table.
                unsafe { self.memory.unmap(start, segment.size()) }
            });
            if !is_gone {
                *slot = Some(segment);
            }
        }
    }
}

/// Bytes of a new segment that surely has room for `layout`: the allocation,
/// the holes the allocator may leave around it, and the way to its alignment.
/// `None` for more bytes than there are.
fn segment_size(layout: Layout) -> Option<usize> {
    let to_alignment = if layout.align() > PAGE {
        layout.align()
    } else {
        0
    };
    layout
        .size()
        .checked_add(3 * SMALLEST_HOLE)?
        .checked_add(to_alignment)?
        .checked_next_multiple_of(PAGE)
}

#[cfg(test)]
mod tests;
