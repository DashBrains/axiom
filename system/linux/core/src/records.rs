//! Explicit x86-64 Linux wire records and syscall ABI constants.

use core::mem::offset_of;

use crate::memory::GuestAddr;

pub const S_IFMT: u32 = 0o170_000;
pub const S_IFCHR: u32 = 0o020_000;
pub const S_IFDIR: u32 = 0o040_000;
pub const S_IFREG: u32 = 0o100_000;

pub const DT_CHR: u8 = 2;
pub const DT_DIR: u8 = 4;
pub const DT_REG: u8 = 8;

pub const O_ACCMODE: u32 = 0o3;
pub const O_RDONLY: u32 = 0o0;
pub const O_WRONLY: u32 = 0o1;
pub const O_RDWR: u32 = 0o2;
pub const O_CREAT: u32 = 0o100;
pub const O_EXCL: u32 = 0o200;
pub const O_NOCTTY: u32 = 0o400;
pub const O_TRUNC: u32 = 0o1_000;
pub const O_APPEND: u32 = 0o2_000;
pub const O_NONBLOCK: u32 = 0o4_000;
pub const O_LARGEFILE: u32 = 0o100_000;
pub const O_DIRECTORY: u32 = 0o200_000;
pub const O_NOFOLLOW: u32 = 0o400_000;
pub const O_CLOEXEC: u32 = 0o2_000_000;

pub const F_GETFD: i32 = 1;
pub const F_SETFD: i32 = 2;
pub const FD_CLOEXEC: u64 = 1;
pub const TIOCGWINSZ: u32 = 0x5413;
pub const ARCH_SET_FS: i32 = 0x1002;
pub const ARCH_GET_FS: i32 = 0x1003;

pub const MAX_RW_COUNT: u64 = 0x7fff_f000;
pub const UIO_MAXIOV: usize = 1_024;
pub const SSIZE_MAX: u64 = i64::MAX.cast_unsigned();

/// Encodes a 64-bit Linux `dev_t` from `(major, minor)`.
pub const fn makedev(major: u32, minor: u32) -> u64 {
    let (maj, min) = (major as u64, minor as u64);
    ((maj & 0x0000_0fff) << 8)
        | ((maj & 0xffff_f000) << 32)
        | (min & 0x0000_00ff)
        | ((min & 0xffff_ff00) << 12)
}

/// Device number for `/dev/null` (Linux character major 1, minor 3).
pub const NULL_DEVICE_RDEV: u64 = makedev(1, 3);

/// Linux x86-64 `struct stat` (144 bytes).
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct LinuxStat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_nlink: u64,
    pub st_mode: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub pad0: u32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
    pub st_atime: i64,
    pub st_atime_nsec: i64,
    pub st_mtime: i64,
    pub st_mtime_nsec: i64,
    pub st_ctime: i64,
    pub st_ctime_nsec: i64,
    pub unused: [i64; 3],
}

const _: () = {
    assert!(size_of::<LinuxStat>() == LinuxStat::SIZE);
    assert!(offset_of!(LinuxStat, st_nlink) == 16);
    assert!(offset_of!(LinuxStat, st_mode) == 24);
    assert!(offset_of!(LinuxStat, pad0) == 36);
    assert!(offset_of!(LinuxStat, st_rdev) == 40);
    assert!(offset_of!(LinuxStat, st_size) == 48);
    assert!(offset_of!(LinuxStat, st_atime) == 72);
    assert!(offset_of!(LinuxStat, unused) == 120);
};

impl LinuxStat {
    pub const SIZE: usize = 144;

    /// Encodes to little-endian x86-64 bytes with zeroed `pad0` and `unused`.
    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        put_le(&mut out, 0, &self.st_dev.to_le_bytes());
        put_le(&mut out, 8, &self.st_ino.to_le_bytes());
        put_le(&mut out, 16, &self.st_nlink.to_le_bytes());
        put_le(&mut out, 24, &self.st_mode.to_le_bytes());
        put_le(&mut out, 28, &self.st_uid.to_le_bytes());
        put_le(&mut out, 32, &self.st_gid.to_le_bytes());
        put_le(&mut out, 40, &self.st_rdev.to_le_bytes());
        let tail = [
            self.st_size,
            self.st_blksize,
            self.st_blocks,
            self.st_atime,
            self.st_atime_nsec,
            self.st_mtime,
            self.st_mtime_nsec,
            self.st_ctime,
            self.st_ctime_nsec,
        ];
        for (idx, word) in tail.into_iter().enumerate() {
            put_le(&mut out, 48 + idx * 8, &word.to_le_bytes());
        }
        out
    }

    /// Decodes a little-endian x86-64 `struct stat`.
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            st_dev: u64::from_le_bytes(take_bytes(bytes, 0)),
            st_ino: u64::from_le_bytes(take_bytes(bytes, 8)),
            st_nlink: u64::from_le_bytes(take_bytes(bytes, 16)),
            st_mode: u32::from_le_bytes(take_bytes(bytes, 24)),
            st_uid: u32::from_le_bytes(take_bytes(bytes, 28)),
            st_gid: u32::from_le_bytes(take_bytes(bytes, 32)),
            pad0: u32::from_le_bytes(take_bytes(bytes, 36)),
            st_rdev: u64::from_le_bytes(take_bytes(bytes, 40)),
            st_size: i64::from_le_bytes(take_bytes(bytes, 48)),
            st_blksize: i64::from_le_bytes(take_bytes(bytes, 56)),
            st_blocks: i64::from_le_bytes(take_bytes(bytes, 64)),
            st_atime: i64::from_le_bytes(take_bytes(bytes, 72)),
            st_atime_nsec: i64::from_le_bytes(take_bytes(bytes, 80)),
            st_mtime: i64::from_le_bytes(take_bytes(bytes, 88)),
            st_mtime_nsec: i64::from_le_bytes(take_bytes(bytes, 96)),
            st_ctime: i64::from_le_bytes(take_bytes(bytes, 104)),
            st_ctime_nsec: i64::from_le_bytes(take_bytes(bytes, 112)),
            unused: [
                i64::from_le_bytes(take_bytes(bytes, 120)),
                i64::from_le_bytes(take_bytes(bytes, 128)),
                i64::from_le_bytes(take_bytes(bytes, 136)),
            ],
        }
    }
}

/// Header fields of a Linux x86-64 `struct linux_dirent64`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LinuxDirent64 {
    pub d_ino: u64,
    pub d_off: i64,
    pub d_type: u8,
}

impl LinuxDirent64 {
    pub const HEADER_SIZE: usize = 19;

    pub fn record_len(name_len: usize) -> Option<usize> {
        let aligned = Self::HEADER_SIZE
            .checked_add(name_len)?
            .checked_add(1)?
            .checked_next_multiple_of(8)?;
        u16::try_from(aligned).ok().map(|_| aligned)
    }

    pub fn encode_into(&self, name: &[u8], dst: &mut [u8]) -> Option<usize> {
        if name.contains(&0) {
            return None;
        }
        let rec_len = Self::record_len(name.len())?;
        let rec_u16 = u16::try_from(rec_len).ok()?;
        let slot = dst.get_mut(..rec_len)?;
        slot.fill(0);
        put_le(slot, 0, &self.d_ino.to_le_bytes());
        put_le(slot, 8, &self.d_off.to_le_bytes());
        put_le(slot, 16, &rec_u16.to_le_bytes());
        if let Some(dtype) = slot.get_mut(18) {
            *dtype = self.d_type;
        }
        slot.get_mut(Self::HEADER_SIZE..Self::HEADER_SIZE.checked_add(name.len())?)?
            .copy_from_slice(name);
        Some(rec_len)
    }
}

/// Linux x86-64 `struct iovec` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct LinuxIovec {
    pub base: u64,
    pub len: u64,
}

const _: () = {
    assert!(size_of::<LinuxIovec>() == LinuxIovec::SIZE);
    assert!(offset_of!(LinuxIovec, base) == 0);
    assert!(offset_of!(LinuxIovec, len) == 8);
};

impl LinuxIovec {
    pub const SIZE: usize = 16;

    pub const fn guest_base(self) -> GuestAddr {
        GuestAddr::new(self.base)
    }

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        put_le(&mut out, 0, &self.base.to_le_bytes());
        put_le(&mut out, 8, &self.len.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            base: u64::from_le_bytes(take_bytes(bytes, 0)),
            len: u64::from_le_bytes(take_bytes(bytes, 8)),
        }
    }
}

fn put_le(buf: &mut [u8], offset: usize, bytes: &[u8]) {
    if let Some(dst) = buf.get_mut(offset..offset.saturating_add(bytes.len())) {
        dst.copy_from_slice(bytes);
    }
}

fn take_bytes<const N: usize>(buf: &[u8], offset: usize) -> [u8; N] {
    buf.get(offset..)
        .and_then(|s| s.first_chunk::<N>())
        .copied()
        .unwrap_or([0; N])
}
