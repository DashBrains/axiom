//! What starts an x86-64 thread, its thread pointer, and its stored vector
//! state. All of it is provisional, and no call takes or returns the vector
//! state yet.
//!
//! What the CPU saves is not fit to hand out: its layout has fields that the
//! CPU may leave as they were, and on AMD some of them keep values of an
//! earlier thread. [`VectorState::from_saved`] and [`VectorState::loadable`]
//! give every byte of the image a defined value. They put reserved bits inside
//! a defined word right, as the CPU does. Reserved bytes are 0, and a record
//! with another value there is refused.

use core::mem::offset_of;

use crate::record::{Reader, Writer};
use crate::{AxiomError, syscall, user};

/// `thread_set_pointer(value)`: sets the thread pointer of the calling thread,
/// which is the base of `fs`. The value must be below the calling address
/// space's exclusive limit, or the call returns `InvalidArgument`.
pub const THREAD_SET_POINTER: u64 = syscall::PROVISIONAL + 20;

/// The general registers and segment bases of a stopped thread.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Registers {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub rsp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
    pub fs_base: u64,
    pub gs_base: u64,
}

const _: () = assert!(size_of::<Registers>() == Registers::SIZE);

impl Registers {
    pub const WIRE_SIZE: u32 = 160;
    pub const SIZE: usize = Self::WIRE_SIZE as usize;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.rax);
        record.long(self.rbx);
        record.long(self.rcx);
        record.long(self.rdx);
        record.long(self.rsi);
        record.long(self.rdi);
        record.long(self.rbp);
        record.long(self.rsp);
        record.long(self.r8);
        record.long(self.r9);
        record.long(self.r10);
        record.long(self.r11);
        record.long(self.r12);
        record.long(self.r13);
        record.long(self.r14);
        record.long(self.r15);
        record.long(self.rip);
        record.long(self.rflags);
        record.long(self.fs_base);
        record.long(self.gs_base);
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            rax: record.long(),
            rbx: record.long(),
            rcx: record.long(),
            rdx: record.long(),
            rsi: record.long(),
            rdi: record.long(),
            rbp: record.long(),
            rsp: record.long(),
            r8: record.long(),
            r9: record.long(),
            r10: record.long(),
            r11: record.long(),
            r12: record.long(),
            r13: record.long(),
            r14: record.long(),
            r15: record.long(),
            rip: record.long(),
            rflags: record.long(),
            fs_base: record.long(),
            gs_base: record.long(),
        }
    }
}

/// Size of the image, which has the offsets of `FXSAVE64`.
pub const IMAGE_SIZE: usize = 512;
/// [`VectorState::format`]: x87 and SSE state as `FXSAVE64` orders it.
pub const FORMAT_FXSAVE: u32 = 1;
/// [`VectorState::components`]: the x87 registers and their control fields.
pub const COMPONENT_X87: u64 = 1 << 0;
/// [`VectorState::components`]: the XMM registers and `MXCSR`.
pub const COMPONENT_SSE: u64 = 1 << 1;

/// Whether a native thread can have this thread pointer. It need not name memory.
pub const fn is_thread_pointer(value: u64) -> bool {
    value < user::WINDOW_END
}

/// How `thread_start` enters a thread. The other general registers are 0, and
/// there is no return address.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ThreadStart {
    /// The first instruction.
    pub entry: u64,
    /// `rsp`, a multiple of 16 above the lowest address. It can be the end of
    /// the range itself.
    pub stack: u64,
    /// As for [`THREAD_SET_POINTER`].
    pub thread_pointer: u64,
    /// `rdi` and `rsi`.
    pub args: [u64; 2],
    /// 0.
    pub flags: u32,
    /// 0.
    pub reserved: u32,
}

const _: () = assert!(size_of::<ThreadStart>() == ThreadStart::SIZE);

impl ThreadStart {
    pub const SIZE: usize = 48;

    /// Checks every field. The program supplies the stack, so only its number
    /// is checked.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a value that is not accepted.
    pub const fn check(&self) -> Result<(), AxiomError> {
        self.check_in(user::WINDOW_START..user::WINDOW_END)
    }

    /// Checks the entry, stack, and thread pointer against the limits of the
    /// target space.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a field with a value that is not accepted.
    pub const fn check_in(&self, limits: core::ops::Range<u64>) -> Result<(), AxiomError> {
        let has_entry = limits.start <= self.entry && self.entry < limits.end;
        let has_stack =
            self.stack.is_multiple_of(16) && limits.start < self.stack && self.stack <= limits.end;
        let is_accepted = has_entry
            && has_stack
            && self.thread_pointer < limits.end
            && self.flags == 0
            && self.reserved == 0;

        if is_accepted {
            Ok(())
        } else {
            Err(AxiomError::InvalidArgument)
        }
    }

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let [first, second] = self.args;
        let words = [self.entry, self.stack, self.thread_pointer, first, second];

        let mut bytes = [0; Self::SIZE];
        let (slots, _) = bytes.as_chunks_mut::<8>();
        for (slot, word) in slots.iter_mut().zip(words) {
            *slot = word.to_le_bytes();
        }
        bytes[40..44].copy_from_slice(&self.flags.to_le_bytes());
        bytes[44..].copy_from_slice(&self.reserved.to_le_bytes());
        bytes
    }

    /// The record in `bytes`, which need no alignment. Nothing is checked.
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            entry: long(bytes, offset_of!(Self, entry)),
            stack: long(bytes, offset_of!(Self, stack)),
            thread_pointer: long(bytes, offset_of!(Self, thread_pointer)),
            args: [
                long(bytes, offset_of!(Self, args)),
                long(bytes, offset_of!(Self, args) + 8),
            ],
            flags: word(bytes, offset_of!(Self, flags)),
            reserved: word(bytes, offset_of!(Self, reserved)),
        }
    }
}

/// The x87 error masks, bits 0 to 5 of the control word. The status word has
/// the error flags at the same bits.
const X87_ERRORS: u16 = 0x003f;
/// The error masks, the precision, and the rounding mode, with bit 12, which
/// the CPU keeps and ignores.
const CONTROL_WRITABLE: u16 = 0x1f3f;
/// Bit 6 of the control word always reads as 1.
const CONTROL_FIXED: u16 = 1 << 6;
/// Bits 7 and 15 of the status word: an error is flagged and not masked.
const STATUS_PENDING: u16 = 1 << 7 | 1 << 15;
/// An x87 opcode has 11 bits.
const OPCODE_BITS: u16 = 0x07ff;

const MXCSR: usize = 24;
const X87_REGISTERS: usize = 32;
const XMM_REGISTERS: usize = 160;
const XMM_END: usize = 416;
/// An x87 register has 10 bytes in a slot of 16.
const REGISTER_SLOT: usize = 16;
const X87_REGISTER_BYTES: usize = 10;

/// The bits of `MXCSR` that a CPU supports. To load any other is a fault.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MxcsrMask(u32);

impl MxcsrMask {
    /// The mask from the field that `FXSAVE64` writes at offset 28. A CPU that
    /// writes 0 there supports the bits of 0xFFBF.
    pub const fn from_saved(field: u32) -> Self {
        Self(if field == 0 { 0xffbf } else { field })
    }

    pub const fn bits(self) -> u32 {
        self.0
    }
}

/// The x87 and SSE state of a thread.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct VectorState {
    /// [`Self::SIZE`].
    pub size: u32,
    /// [`FORMAT_FXSAVE`].
    pub format: u32,
    /// [`COMPONENT_X87`] and [`COMPONENT_SSE`], both.
    pub components: u64,
    /// 0.
    pub reserved: [u8; 48],
    pub image: [u8; IMAGE_SIZE],
}

const _: () = assert!(size_of::<VectorState>() == VectorState::SIZE);

impl VectorState {
    pub const SIZE: usize = 576;
    const RECORDED_SIZE: u32 = 576;
    const COMPONENTS: u64 = COMPONENT_X87 | COMPONENT_SSE;

    /// The record for `area`, which `FXSAVE64` wrote on a CPU with `mask` for
    /// a live thread that is held.
    pub fn from_saved(area: &[u8; IMAGE_SIZE], mask: MxcsrMask) -> Self {
        Self {
            size: Self::RECORDED_SIZE,
            format: FORMAT_FXSAVE,
            components: Self::COMPONENTS,
            reserved: [0; 48],
            image: defined_image(area, mask),
        }
    }

    /// The image that `FXRSTOR64` can load on a CPU with `mask` without a
    /// fault. The kernel calls this on its own copy of the record.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a wrong size, format, or component, for a
    /// reserved byte of the header or the image that is not 0, and for a bit
    /// of `MXCSR` outside `mask`.
    pub fn loadable(&self, mask: MxcsrMask) -> Result<[u8; IMAGE_SIZE], AxiomError> {
        let is_known = self.size == Self::RECORDED_SIZE
            && self.format == FORMAT_FXSAVE
            && self.components == Self::COMPONENTS
            && self.reserved == [0; 48]
            && has_zero_reserved_bytes(&self.image);
        if !is_known || word(&self.image, MXCSR) & !mask.bits() != 0 {
            return Err(AxiomError::InvalidArgument);
        }

        Ok(defined_image(&self.image, mask))
    }

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..4].copy_from_slice(&self.size.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.format.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.components.to_le_bytes());
        bytes[16..64].copy_from_slice(&self.reserved);
        bytes[64..].copy_from_slice(&self.image);
        bytes
    }

    /// The record in `bytes`, which need no alignment. Nothing is checked.
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut reserved = [0; 48];
        reserved.copy_from_slice(&bytes[16..64]);
        let mut image = [0; IMAGE_SIZE];
        image.copy_from_slice(&bytes[64..]);

        Self {
            size: word(bytes, offset_of!(Self, size)),
            format: word(bytes, offset_of!(Self, format)),
            components: long(bytes, offset_of!(Self, components)),
            reserved,
            image,
        }
    }
}

/// Whether every reserved byte of `image` is 0.
fn has_zero_reserved_bytes(image: &[u8; IMAGE_SIZE]) -> bool {
    let (registers, _) = image[X87_REGISTERS..XMM_REGISTERS].as_chunks::<REGISTER_SLOT>();

    image[5] == 0
        && registers
            .iter()
            .all(|slot| slot[X87_REGISTER_BYTES..] == [0; REGISTER_SLOT - X87_REGISTER_BYTES])
        && image[XMM_END..] == [0; IMAGE_SIZE - XMM_END]
}

/// `image` with a defined value in every byte. The registers, the masks, and
/// the flags stay as they are. A bit of `MXCSR` outside `mask` is cleared here
/// for a saved area. For a program, `loadable` has refused it before.
fn defined_image(image: &[u8; IMAGE_SIZE], mask: MxcsrMask) -> [u8; IMAGE_SIZE] {
    let control = half(image, 0) & CONTROL_WRITABLE | CONTROL_FIXED;
    let flags = half(image, 2) & !STATUS_PENDING;
    let is_pending = flags & !control & X87_ERRORS != 0;
    let status = flags | if is_pending { STATUS_PENDING } else { 0 };

    let mut defined = [0; IMAGE_SIZE];
    defined[..2].copy_from_slice(&control.to_le_bytes());
    defined[2..4].copy_from_slice(&status.to_le_bytes());
    defined[4] = image[4];
    // The opcode and the two pointers. Without a pending error, AMD does not
    // save them, so they can be those of an earlier thread.
    if is_pending {
        let opcode = half(image, 6) & OPCODE_BITS;
        defined[6..8].copy_from_slice(&opcode.to_le_bytes());
        defined[8..MXCSR].copy_from_slice(&image[8..MXCSR]);
    }
    let mxcsr = word(image, MXCSR) & mask.bits();
    defined[MXCSR..28].copy_from_slice(&mxcsr.to_le_bytes());
    defined[28..X87_REGISTERS].copy_from_slice(&mask.bits().to_le_bytes());

    let (to, _) = defined[X87_REGISTERS..XMM_REGISTERS].as_chunks_mut::<REGISTER_SLOT>();
    let (from, _) = image[X87_REGISTERS..XMM_REGISTERS].as_chunks::<REGISTER_SLOT>();
    for (to, from) in to.iter_mut().zip(from) {
        to[..X87_REGISTER_BYTES].copy_from_slice(&from[..X87_REGISTER_BYTES]);
    }
    defined[XMM_REGISTERS..XMM_END].copy_from_slice(&image[XMM_REGISTERS..XMM_END]);

    defined
}

/// The little-endian `u16` at `at`, or 0 past the end.
fn half(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(field(bytes, at))
}

/// The little-endian `u32` at `at`, or 0 past the end.
fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(field(bytes, at))
}

/// The little-endian `u64` at `at`, or 0 past the end.
fn long(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(field(bytes, at))
}

/// The `N` bytes at `at`. Every caller names a field inside its record, so
/// the zeros are never used.
fn field<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes
        .get(at..)
        .and_then(|rest| rest.first_chunk())
        .copied()
        .unwrap_or([0; N])
}

#[cfg(test)]
mod tests;
