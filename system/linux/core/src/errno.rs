//! Linux x86-64 error numbers returned to foreign guests.

use core::fmt;

/// A Linux x86-64 `errno` value.
#[repr(i32)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Errno {
    /// Operation not permitted (`EPERM`).
    Eperm = 1,
    /// No such file or directory (`ENOENT`).
    Enoent = 2,
    /// Input/output error (`EIO`).
    Eio = 5,
    /// Argument list too long (`E2BIG`).
    E2big = 7,
    /// Bad file descriptor (`EBADF`).
    Ebadf = 9,
    /// Out of memory (`ENOMEM`).
    Enomem = 12,
    /// Permission denied (`EACCES`).
    Eacces = 13,
    /// Bad address (`EFAULT`).
    Efault = 14,
    /// File exists (`EEXIST`).
    Eexist = 17,
    /// No such device (`ENODEV`).
    Enodev = 19,
    /// Not a directory (`ENOTDIR`).
    Enotdir = 20,
    /// Is a directory (`EISDIR`).
    Eisdir = 21,
    /// Invalid argument (`EINVAL`).
    Einval = 22,
    /// Too many open files in system (`ENFILE`).
    Enfile = 23,
    /// Too many open files (`EMFILE`).
    Emfile = 24,
    /// Inappropriate ioctl for device (`ENOTTY`).
    Enotty = 25,
    /// No space left on device (`ENOSPC`).
    Enospc = 28,
    /// Read-only file system (`EROFS`).
    Erofs = 30,
    /// File name too long (`ENAMETOOLONG`).
    Enametoolong = 36,
    /// Function not implemented (`ENOSYS`).
    Enosys = 38,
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
            Self::Eperm => "EPERM",
            Self::Enoent => "ENOENT",
            Self::Eio => "EIO",
            Self::E2big => "E2BIG",
            Self::Ebadf => "EBADF",
            Self::Enomem => "ENOMEM",
            Self::Eacces => "EACCES",
            Self::Efault => "EFAULT",
            Self::Eexist => "EEXIST",
            Self::Enodev => "ENODEV",
            Self::Enotdir => "ENOTDIR",
            Self::Eisdir => "EISDIR",
            Self::Einval => "EINVAL",
            Self::Enfile => "ENFILE",
            Self::Emfile => "EMFILE",
            Self::Enotty => "ENOTTY",
            Self::Enospc => "ENOSPC",
            Self::Erofs => "EROFS",
            Self::Enametoolong => "ENAMETOOLONG",
            Self::Enosys => "ENOSYS",
        };
        f.write_str(name)
    }
}

impl core::error::Error for Errno {}
