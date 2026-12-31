//! Linux x86-64 error numbers returned to foreign guests.

use core::fmt;

/// A Linux x86-64 `errno` value.
#[repr(i32)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Errno {
    /// Argument list too long (E2BIG).
    E2big = 7,
    /// Bad file descriptor (`EBADF`).
    Ebadf = 9,
    /// Out of memory (`ENOMEM`).
    Enomem = 12,
    /// Permission denied (`EACCES`).
    Eacces = 13,
    /// No such device (`ENODEV`).
    Enodev = 19,
    /// Invalid argument (`EINVAL`).
    Einval = 22,
}

impl Errno {
    /// Positive Linux error number.
    pub const fn code(self) -> i32 {
        self as i32
    }

    /// Signed negative return value placed in `rax` on x86-64 Linux.
    pub const fn negated(self) -> i64 {
        -(self as i64)
    }

    /// Raw `u64` two's-complement syscall return value for `rax`.
    pub const fn as_syscall_return(self) -> u64 {
        self.negated().cast_unsigned()
    }
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::E2big => "E2BIG",
            Self::Ebadf => "EBADF",
            Self::Enomem => "ENOMEM",
            Self::Eacces => "EACCES",
            Self::Enodev => "ENODEV",
            Self::Einval => "EINVAL",
        };
        f.write_str(name)
    }
}

impl core::error::Error for Errno {}
