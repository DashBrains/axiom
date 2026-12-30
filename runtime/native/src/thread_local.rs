//! The block of thread-local variables of each thread (ADR 0059).
//!
//! Every thread has its own copy of the variables, at fixed distances below its
//! thread pointer, the base of `fs`. [`thread_block`] has the layout. The
//! program's linker script describes the template and reserves the block of the
//! first thread, because that one must exist before the heap.

use abi::AxiomError;
use core::ptr;
use thread_block::{Segment, x86_64};

use crate::{PANIC_STATUS, exit, thread_set_pointer};

/// What the linker script writes into `.rodata`.
#[repr(C)]
struct Template {
    /// The initial values, which lie in the data of the program.
    start: u64,
    /// How many bytes of them there are. Zeros follow in the block.
    file_size: u64,
    size: u64,
    align: u64,
    /// The thread pointer of the first thread.
    first_pointer: u64,
}

unsafe extern "C" {
    /// The symbol of every program's `link.ld`.
    #[link_name = "axiom_thread_local"]
    safe static TEMPLATE: Template;
}

/// The thread-local segment of this program.
pub(crate) fn segment() -> Segment {
    Segment {
        address: TEMPLATE.start,
        size: TEMPLATE.size,
        align: TEMPLATE.align,
    }
}

/// Makes the block for a thread with the pointer `pointer`, and writes the
/// pointer to where it points, as the ABI wants. The other bytes stay 0.
///
/// # Safety
///
/// The bytes from [`x86_64::block_offset`] below `pointer` to
/// [`x86_64::CONTROL`] above it are 0 and can be written, and nothing else uses
/// them. `pointer` is a multiple of [`Segment::pointer_align`].
///
/// # Errors
///
/// `InvalidArgument` for a segment that no address space can hold. The loader
/// refuses such a program.
pub(crate) unsafe fn make_block(pointer: u64) -> Result<(), AxiomError> {
    let address = |value: Option<u64>| {
        value
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(AxiomError::InvalidArgument)
    };
    let start = x86_64::block_offset(&segment()).and_then(|offset| pointer.checked_sub(offset));
    let block: *mut u8 = ptr::with_exposed_provenance_mut(address(start)?);
    let template: *const u8 = ptr::with_exposed_provenance(address(Some(TEMPLATE.start))?);
    let file_size = address(Some(TEMPLATE.file_size))?;
    let own_word: *mut u64 = ptr::with_exposed_provenance_mut(address(Some(pointer))?);

    // SAFETY: the linker script names the initial values, which nothing
    // changes. They fit the block, whose bytes the caller gives up.
    unsafe { ptr::copy_nonoverlapping(template, block, file_size) };
    // SAFETY: the caller gives up these bytes too, and a thread pointer is
    // aligned to 16.
    unsafe { own_word.write(pointer) };
    Ok(())
}

/// Gives the first thread its block. `_start` calls this before all other
/// Rust code, and as a function of its own: a compiler can read the thread
/// pointer early in a function that uses a thread-local variable.
pub(crate) extern "C" fn enter_first_block() {
    let pointer = TEMPLATE.first_pointer;
    // SAFETY: the linker script reserves these bytes in `.bss`, at the
    // alignment of a thread pointer, and no other section gets them.
    let made = unsafe { make_block(pointer) };
    let set = made.and_then(|()| {
        // SAFETY: the block is ready, and this thread has used no thread-local
        // variable yet.
        unsafe { thread_set_pointer(pointer) }
    });

    // The kernel accepts every address that a program can have, but refuses the
    // call to a program for 1.0. That one has no thread-local variables, because
    // the loader refuses them there, and cannot start threads. So nothing uses its
    // thread pointer, and it runs without one.
    if set.is_err() && TEMPLATE.size != 0 {
        exit(PANIC_STATUS);
    }
}
