//! The heap of a program: segments of whole pages, each mapped when it is
//! needed and given back when nothing in it is in use.
//!
//! `linked_list_allocator`, which the kernel's own heap uses too, hands out
//! the bytes of a segment. This crate decides when a segment comes and goes.
//!
//! - **Growth:** a new segment has [`STEP`] bytes, a quarter of the segments
//!   in use, or what the request needs, whichever is most. If there is no
//!   memory for that, it has only what the request needs, to the page.
//! - **Release:** a segment goes back as soon as it is empty. One empty
//!   segment stays, so that a program that frees and allocates at a
//!   segment's edge does not make calls each time. It is never larger than
//!   the present growth.
//! - **Limits:** [`MAX_SEGMENTS`], and what [`Memory`] provides. While there
//!   is memory for the quarter, a heap needs few segments. When memory is
//!   short, it can reach the limit with small ones and then grows no more.
//! - **Cost:** an allocation tries each segment with enough free bytes in turn,
//!   and in it each free piece, until one fits. Freeing looks for the segment, and then for the
//!   place among its free pieces. Both take time in proportion to the number of
//!   free pieces, so many operations on a heap in many pieces can take
//!   quadratic time together.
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
use linked_list_allocator::hole::HoleList;

/// The size of a page, and the alignment of every segment.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a page is 4 KiB, which fits any `usize`"
)]
const PAGE: usize = abi::user::PAGE_SIZE as usize;
/// The smallest segment.
pub const STEP: usize = 16 * PAGE;
/// The most segments at a time. This is a limit of the heap's own, so that one
/// program does not take all of the 128 memory objects that the kernel has for
/// everyone.
pub const MAX_SEGMENTS: usize = 64;

/// Where the pages of the segments come from.
///
/// # Safety
///
/// Memory that [`map`](Self::map) returns is readable and writable and starts
/// at a page boundary. The pointer may be used for all of its bytes. The memory
/// belongs to the caller alone, and stays until [`unmap`](Self::unmap) returns
/// `true` for it.
pub unsafe trait Memory {
    /// `length` bytes, a number of whole pages, at least one, and at most
    /// `isize::MAX` bytes. `None` if there are not that many.
    fn map(&mut self, length: usize) -> Option<NonNull<u8>>;

    /// Takes memory back. Returns whether it is gone. If not, it stays as it
    /// was and still belongs to the caller.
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
    /// cleared. A layout without bytes takes the smallest piece there is.
    pub fn allocate(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        for segment in self.segments.iter_mut().flatten() {
            // Without a walk through the free pieces of a full segment.
            if segment.free() < layout.size() {
                continue;
            }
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
        // SAFETY: the memory is mapped, and it belongs to this segment alone.
        //
        // The allocator's documentation wants memory that stays forever, and
        // this memory can go. Version 0.10.6, which the manifest pins, keeps
        // raw pointers and uses them only in calls on the `Heap`, which has no
        // destructor. `release_empty` takes the `Heap` out of the table before
        // the memory goes, so there is no such call afterward. Another version
        // needs the same check.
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

/// Bytes of the smallest segment that has room for `layout` at any page
/// boundary. `None` if they do not fit an `isize`, as no allocation may exceed
/// that.
fn segment_size(layout: Layout) -> Option<usize> {
    let size = HoleList::align_layout(layout).ok()?.size();
    // The longest way from a page boundary to an aligned address.
    let to_alignment = layout.align().saturating_sub(PAGE);
    let end = to_alignment.checked_add(size)?;

    // The allocator refuses a place with a rest that is too small for a hole.
    let whole = end.checked_next_multiple_of(PAGE)?;
    let rest = whole - end;
    let length = if rest == 0 || rest >= HoleList::min_size() {
        whole
    } else {
        whole.checked_add(PAGE)?
    };
    isize::try_from(length).is_ok().then_some(length)
}

#[cfg(test)]
mod tests;
