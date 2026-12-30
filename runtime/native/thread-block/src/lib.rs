//! Where the variables of a thread lie around its thread pointer (ADR 0059).
//!
//! The compiler and the linker turn each thread-local variable into a fixed
//! distance from the thread pointer. They follow the formulas of the ELF
//! supplement for the architecture, so whoever makes a block has to use the
//! same ones. Everything here is arithmetic on the fields of the program's one
//! thread-local segment, for a pointer that is a multiple of
//! [`Segment::pointer_align`].
//!
//! - **x86-64:** the block lies below the pointer. The [`x86_64::CONTROL`]
//!   bytes at the pointer hold the pointer itself, a 0, and room for the
//!   runtime.
//! - **ARM64:** the block lies above the pointer and its
//!   [`aarch64::CONTROL`] bytes. No program uses this yet.

#![cfg_attr(not(test), no_std)]

/// The least alignment of a thread pointer.
const POINTER_ALIGN: u64 = 16;

/// The fields of a `PT_TLS` program header that decide the layout.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Segment {
    /// `p_vaddr`. Only its remainder by the alignment matters.
    pub address: u64,
    /// `p_memsz`: the template and the zeros after it.
    pub size: u64,
    /// `p_align`: 0, 1, or a power of two. 0 counts as 1.
    pub align: u64,
}

impl Segment {
    /// What every thread pointer is a multiple of.
    pub const fn pointer_align(&self) -> u64 {
        if self.align > POINTER_ALIGN {
            self.align
        } else {
            POINTER_ALIGN
        }
    }

    /// The remainder of `value` by the alignment.
    const fn remainder(&self, value: u64) -> u64 {
        // A power of two divides 2^64, so a sum that wrapped has the right
        // remainder too.
        match self.align {
            0 => 0,
            align => value % align,
        }
    }
}

/// Variant II of the layout.
pub mod x86_64 {
    use super::Segment;

    /// Bytes at the pointer that are not variables.
    pub const CONTROL: u64 = 64;

    /// How far the block starts below the pointer: the least distance that has
    /// room for the block and gives its start the same remainder by the
    /// alignment as the address of the segment. `None` if that is no `u64`.
    pub const fn block_offset(segment: &Segment) -> Option<u64> {
        let past = segment.remainder(segment.address.wrapping_add(segment.size));
        let padding = if past == 0 { 0 } else { segment.align - past };
        segment.size.checked_add(padding)
    }

    /// Bytes for the block and all that is at the pointer, if they end at a
    /// multiple of [`Segment::pointer_align`]. `None` if they do not fit a `u64`.
    ///
    /// The pointer is [`control_size`] bytes below that end.
    pub const fn area_size(segment: &Segment) -> Option<u64> {
        match block_offset(segment) {
            Some(offset) => offset.checked_add(control_size(segment)),
            None => None,
        }
    }

    /// Bytes from the pointer to the end of the area: [`CONTROL`], or more if
    /// the pointer needs a larger alignment.
    pub const fn control_size(segment: &Segment) -> u64 {
        if segment.pointer_align() > CONTROL {
            segment.pointer_align()
        } else {
            CONTROL
        }
    }
}

/// Variant I of the layout.
pub mod aarch64 {
    use super::Segment;

    /// Bytes at the pointer that are not variables.
    pub const CONTROL: u64 = 16;

    /// How far the block starts above the pointer. `None` if that is no `u64`.
    pub const fn block_offset(segment: &Segment) -> Option<u64> {
        CONTROL.checked_add(segment.remainder(segment.address.wrapping_sub(CONTROL)))
    }
}

#[cfg(test)]
mod tests;
