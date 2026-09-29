//! Stable, wire-safe types shared across Axiom's kernel boundary: handles,
//! rights, object kinds, and errors.
//!
//! Deliberately boring: plain values with fixed layouts, no dependencies, and
//! no kernel imports. Nothing here is a pointer or carries authority by
//! itself; the kernel validates every handle against its own table.

#![cfg_attr(not(test), no_std)]

use core::fmt;
use core::ops::BitOr;

/// An opaque handle: bits 0–15 hold a slot index, bits 16–31 the slot's
/// generation. Generation 0 is never issued, so the raw value 0 is never a
/// valid handle. A handle is a token, never a pointer; holding one grants
/// nothing until the owning table validates it.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Handle(u32);

impl Handle {
    pub const fn new(index: u16, generation: u16) -> Self {
        Self(((generation as u32) << 16) | index as u32)
    }

    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn to_raw(self) -> u32 {
        self.0
    }

    pub const fn index(self) -> u16 {
        self.0 as u16
    }

    pub const fn generation(self) -> u16 {
        (self.0 >> 16) as u16
    }
}

/// What a handle permits. Unknown bits are rejected by [`Rights::from_bits`].
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rights(u16);

impl Rights {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const ADMIN: Self = Self(1 << 2);
    /// Permits duplicating the handle (with equal or fewer rights).
    pub const DUPLICATE: Self = Self(1 << 3);
    pub const ALL: Self = Self(0b1111);

    const NAMES: [(Self, &'static str); 4] = [
        (Self::READ, "READ"),
        (Self::WRITE, "WRITE"),
        (Self::ADMIN, "ADMIN"),
        (Self::DUPLICATE, "DUPLICATE"),
    ];

    /// Rights from raw bits, or `None` if any unknown bit is set.
    pub const fn from_bits(bits: u16) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Whether every right in `other` is also in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl BitOr for Rights {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl fmt::Debug for Rights {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Rights(")?;
        let mut first = true;
        for (right, name) in Self::NAMES {
            if self.contains(right) {
                if !first {
                    f.write_str(" | ")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        if first {
            f.write_str("NONE")?;
        }
        f.write_str(")")
    }
}

/// The type of object a handle refers to.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ObjectKind {
    Task = 1,
    Channel = 2,
    MemoryRegion = 3,
    Console = 4,
}

impl ObjectKind {
    pub const ALL: [Self; 4] = [Self::Task, Self::Channel, Self::MemoryRegion, Self::Console];

    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Task),
            2 => Some(Self::Channel),
            3 => Some(Self::MemoryRegion),
            4 => Some(Self::Console),
            _ => None,
        }
    }

    /// Dense index into [`ObjectKind::ALL`].
    pub const fn index(self) -> usize {
        self as usize - 1
    }
}

/// Errors reported across the kernel boundary. Codes are stable.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum AxiomError {
    /// No live object behind this handle (bad slot or stale generation).
    InvalidHandle = 1,
    /// The handle lacks a required right, or a request would add rights.
    AccessDenied = 2,
    /// A fixed-capacity resource (memory, frames, handle slots) is exhausted.
    OutOfMemory = 3,
    /// The resource is in a state that does not allow the operation now.
    Busy = 4,
    /// An argument is malformed or out of range.
    InvalidArgument = 5,
    /// The handle is valid but refers to a different kind of object.
    WrongKind = 6,
}

impl AxiomError {
    pub const fn code(self) -> u32 {
        self as u32
    }

    pub const fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Self::InvalidHandle),
            2 => Some(Self::AccessDenied),
            3 => Some(Self::OutOfMemory),
            4 => Some(Self::Busy),
            5 => Some(Self::InvalidArgument),
            6 => Some(Self::WrongKind),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_packs_index_and_generation() {
        let handle = Handle::new(0x1234, 0xBEEF);
        assert_eq!(handle.to_raw(), 0xBEEF_1234);
        assert_eq!(handle.index(), 0x1234);
        assert_eq!(handle.generation(), 0xBEEF);
        assert_eq!(Handle::from_raw(handle.to_raw()), handle);
        assert_eq!(Handle::from_raw(0).generation(), 0);
    }

    #[test]
    fn rights_reject_unknown_bits() {
        assert_eq!(Rights::from_bits(0b1111), Some(Rights::ALL));
        assert_eq!(Rights::from_bits(0), Some(Rights::NONE));
        assert_eq!(Rights::from_bits(1 << 4), None);
        assert_eq!(Rights::from_bits(u16::MAX), None);
    }

    #[test]
    fn rights_set_operations() {
        let read_write = Rights::READ | Rights::WRITE;
        assert!(read_write.contains(Rights::READ));
        assert!(read_write.contains(Rights::NONE));
        assert!(!read_write.contains(Rights::ADMIN));
        assert!(!Rights::READ.contains(read_write));
        assert_eq!(
            read_write.intersection(Rights::WRITE | Rights::ADMIN),
            Rights::WRITE
        );
        assert_eq!(format!("{read_write:?}"), "Rights(READ | WRITE)");
        assert_eq!(format!("{:?}", Rights::NONE), "Rights(NONE)");
    }

    #[test]
    fn object_kinds_round_trip() {
        for (position, kind) in ObjectKind::ALL.into_iter().enumerate() {
            assert_eq!(ObjectKind::from_u8(kind as u8), Some(kind));
            assert_eq!(kind.index(), position);
        }
        assert_eq!(ObjectKind::from_u8(0), None);
        assert_eq!(ObjectKind::from_u8(5), None);
    }

    #[test]
    fn error_codes_round_trip() {
        for code in 1..=6 {
            assert_eq!(
                AxiomError::from_code(code).map(AxiomError::code),
                Some(code)
            );
        }
        assert_eq!(AxiomError::from_code(0), None);
        assert_eq!(AxiomError::from_code(7), None);
    }
}
