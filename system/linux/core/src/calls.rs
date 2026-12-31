//! Linux x86-64 system-call decoding and synchronous dispatch.

use alloc::vec::Vec;
use core::num::NonZeroU32;

use abi::arch::x86_64::Registers;

#[cfg(test)]
mod tests;

use crate::Errno;
use crate::files::{
    AccessMode, AppendMode, ByteSink, Cloexec, DEFAULT_MAX_FDS, DEFAULT_MAX_OPEN_FILES, DirCursor,
    FdEntry, FdTable, FileProvider, FileRead, NodeId, NodeKind, OpenFileDescription, OpenTarget,
    PathLookup, resolve_path,
};
use crate::guest_memory::{
    CstrError, GuestCopyError, GuestMemory, MAX_GUEST_COPY, NAME_MAX, copy_in_partial,
    copy_out_partial, read_guest_cstr,
};
use crate::lifecycle::{ExitStatus, SyscallAbi};
use crate::memory::{
    FileMmapKind, GuestAddr, MAP_ANONYMOUS, MemoryLedger, MmapBacking, MmapRequest,
    MprotectRequest, MunmapRequest, VmExecutor, VmOutcome,
};
use crate::records::{
    ARCH_GET_FS, ARCH_SET_FS, F_GETFD, F_SETFD, FD_CLOEXEC, LinuxDirent64, LinuxIovec, LinuxStat,
    MAX_RW_COUNT, O_APPEND, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_EXCL, O_PATH, O_TRUNC, SSIZE_MAX,
    UIO_MAXIOV,
};

pub const X32_SYSCALL_BIT: u64 = 0x4000_0000;

/// Linux x86-64 syscall numbers handled in the first guest profile.
pub mod nr {
    pub const READ: u64 = 0;
    pub const WRITE: u64 = 1;
    pub const OPEN: u64 = 2;
    pub const CLOSE: u64 = 3;
    pub const STAT: u64 = 4;
    pub const LSTAT: u64 = 6;
    pub const MMAP: u64 = 9;
    pub const MPROTECT: u64 = 10;
    pub const MUNMAP: u64 = 11;
    pub const BRK: u64 = 12;
    pub const IOCTL: u64 = 16;
    pub const WRITEV: u64 = 20;
    pub const SENDFILE: u64 = 40;
    pub const EXIT: u64 = 60;
    pub const FCNTL: u64 = 72;
    pub const GETUID: u64 = 102;
    pub const ARCH_PRCTL: u64 = 158;
    pub const GETDENTS64: u64 = 217;
    pub const SET_TID_ADDRESS: u64 = 218;
    pub const EXIT_GROUP: u64 = 231;
}

/// Raw x86-64 syscall trap registers (`rax`, `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`).
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct SyscallRegs {
    pub number: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r10: u64,
    pub r8: u64,
    pub r9: u64,
}

impl From<&Registers> for SyscallRegs {
    fn from(r: &Registers) -> Self {
        Self {
            number: r.rax,
            rdi: r.rdi,
            rsi: r.rsi,
            rdx: r.rdx,
            r10: r.r10,
            r8: r.r8,
            r9: r.r9,
        }
    }
}

/// Decoded Linux system call with x86-64 ABI argument widths applied.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LinuxCall {
    Read {
        fd: i32,
        buf: GuestAddr,
        count: u64,
    },
    Write {
        fd: i32,
        buf: GuestAddr,
        count: u64,
    },
    Open {
        path: GuestAddr,
        flags: u32,
        mode: u32,
    },
    Close(i32),
    Stat {
        path: GuestAddr,
        buf: GuestAddr,
    },
    Lstat {
        path: GuestAddr,
        buf: GuestAddr,
    },
    Mmap {
        addr: GuestAddr,
        length: u64,
        prot: u64,
        flags: u64,
        fd: i32,
        offset: u64,
    },
    Mprotect(MprotectRequest),
    Munmap(MunmapRequest),
    Brk(GuestAddr),
    Ioctl {
        fd: i32,
        request: u32,
        arg: u64,
    },
    Writev {
        fd: i32,
        iov: GuestAddr,
        iovcnt: i32,
    },
    Sendfile {
        out_fd: i32,
        in_fd: i32,
        offset: GuestAddr,
        count: u64,
    },
    Exit(ExitStatus),
    Fcntl {
        fd: i32,
        cmd: i32,
        arg: u64,
    },
    Getuid,
    ArchPrctl {
        code: i32,
        addr: u64,
    },
    Getdents64 {
        fd: i32,
        buf: GuestAddr,
        count: u32,
    },
    SetTidAddress(GuestAddr),
    ExitGroup(ExitStatus),
    UnsupportedAbi {
        abi: SyscallAbi,
        number: u64,
    },
    Unknown(u64),
}

/// Decodes an instruction ABI and raw x86-64 register frame into [`LinuxCall`].
///
/// Matches x86-64 Linux `do_syscall_64` by normalizing the selector to the low
/// 32 bits of `rax` before x32 classification and dispatch.
pub const fn decode_syscall(abi: SyscallAbi, r: SyscallRegs) -> LinuxCall {
    let nr = r.number & 0xffff_ffff;
    if !matches!(abi, SyscallAbi::Syscall) || nr & X32_SYSCALL_BIT != 0 {
        return LinuxCall::UnsupportedAbi {
            abi,
            number: r.number,
        };
    }
    match nr {
        nr::READ => LinuxCall::Read {
            fd: low_i32(r.rdi),
            buf: GuestAddr::new(r.rsi),
            count: r.rdx,
        },
        nr::WRITE => LinuxCall::Write {
            fd: low_i32(r.rdi),
            buf: GuestAddr::new(r.rsi),
            count: r.rdx,
        },
        nr::OPEN => LinuxCall::Open {
            path: GuestAddr::new(r.rdi),
            flags: low_u32(r.rsi),
            mode: low_u32(r.rdx),
        },
        nr::CLOSE => LinuxCall::Close(low_i32(r.rdi)),
        nr::STAT => LinuxCall::Stat {
            path: GuestAddr::new(r.rdi),
            buf: GuestAddr::new(r.rsi),
        },
        nr::LSTAT => LinuxCall::Lstat {
            path: GuestAddr::new(r.rdi),
            buf: GuestAddr::new(r.rsi),
        },
        nr::MMAP => LinuxCall::Mmap {
            addr: GuestAddr::new(r.rdi),
            length: r.rsi,
            prot: r.rdx,
            flags: r.r10,
            fd: low_i32(r.r8),
            offset: r.r9,
        },
        nr::MPROTECT => LinuxCall::Mprotect(MprotectRequest {
            addr: GuestAddr::new(r.rdi),
            length: r.rsi,
            prot: r.rdx,
        }),
        nr::MUNMAP => LinuxCall::Munmap(MunmapRequest {
            addr: GuestAddr::new(r.rdi),
            length: r.rsi,
        }),
        nr::BRK => LinuxCall::Brk(GuestAddr::new(r.rdi)),
        nr::IOCTL => LinuxCall::Ioctl {
            fd: low_i32(r.rdi),
            request: low_u32(r.rsi),
            arg: r.rdx,
        },
        nr::WRITEV => LinuxCall::Writev {
            fd: low_i32(r.rdi),
            iov: GuestAddr::new(r.rsi),
            iovcnt: low_i32(r.rdx),
        },
        nr::SENDFILE => LinuxCall::Sendfile {
            out_fd: low_i32(r.rdi),
            in_fd: low_i32(r.rsi),
            offset: GuestAddr::new(r.rdx),
            count: r.r10,
        },
        nr::EXIT => LinuxCall::Exit(ExitStatus::from_linux_code(r.rdi.cast_signed())),
        nr::FCNTL => LinuxCall::Fcntl {
            fd: low_i32(r.rdi),
            cmd: low_i32(r.rsi),
            arg: r.rdx,
        },
        nr::GETUID => LinuxCall::Getuid,
        nr::ARCH_PRCTL => LinuxCall::ArchPrctl {
            code: low_i32(r.rdi),
            addr: r.rsi,
        },
        nr::GETDENTS64 => LinuxCall::Getdents64 {
            fd: low_i32(r.rdi),
            buf: GuestAddr::new(r.rsi),
            count: low_u32(r.rdx),
        },
        nr::SET_TID_ADDRESS => LinuxCall::SetTidAddress(GuestAddr::new(r.rdi)),
        nr::EXIT_GROUP => LinuxCall::ExitGroup(ExitStatus::from_linux_code(r.rdi.cast_signed())),
        _ => LinuxCall::Unknown(r.number),
    }
}

/// Why a syscall handler aborted instead of returning to the guest.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AbortReason {
    /// VM ledger drifted from the kernel address space or target liveness is unknown.
    LedgerBroken,
    /// Guest-memory copy failed on the service side or with unknown target liveness.
    CopyBroken,
}

/// Typed disposition returned by [`dispatch_syscall`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CallOutcome {
    /// Resume the guest with `rax`, updating saved `fs_base` when `Some`.
    Return { rax: u64, fs_base: Option<u64> },
    /// End the guest thread (`group == false`) or process (`group == true`).
    Exit { status: ExitStatus, group: bool },
    /// Guest is confirmed ended or ticket is void; feed `LifecycleEvent::TargetEnded`.
    TargetEnded,
    /// Unrecoverable ledger or copy failure; feed `Disposition::Abort` to end the guest.
    Abort(AbortReason),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GuestConfig {
    pub tid: NonZeroU32,
    pub uid: u32,
    pub cwd: NodeId,
    pub max_fds: usize,
    pub max_open_files: usize,
}

impl GuestConfig {
    pub const fn new(cwd: NodeId) -> Self {
        Self {
            tid: NonZeroU32::MIN,
            uid: 0,
            cwd,
            max_fds: DEFAULT_MAX_FDS,
            max_open_files: DEFAULT_MAX_OPEN_FILES,
        }
    }
}

/// Per-guest thread and descriptor state owned by the service worker.
#[derive(Clone, Debug)]
pub struct GuestState {
    tid: NonZeroU32,
    uid: u32,
    cwd: NodeId,
    fs_base: u64,
    clear_child_tid: GuestAddr,
    fds: FdTable,
    scratch: Vec<u8>,
}

impl GuestState {
    /// Creates initial guest state with stdio on null/stdout/stderr and an
    /// 8 KiB reusable copy scratch buffer.
    ///
    /// # Errors
    /// Returns [`Errno::Einval`] for invalid limits or [`Errno::Enomem`].
    pub fn new(config: GuestConfig) -> Result<Self, Errno> {
        let fds = FdTable::new_stdio(config.max_fds, config.max_open_files)?;
        let mut scratch = Vec::new();
        scratch
            .try_reserve_exact(MAX_GUEST_COPY)
            .map_err(|_| Errno::Enomem)?;
        scratch.resize(MAX_GUEST_COPY, 0);
        Ok(Self {
            tid: config.tid,
            uid: config.uid,
            cwd: config.cwd,
            fs_base: 0,
            clear_child_tid: GuestAddr::new(0),
            fds,
            scratch,
        })
    }

    pub const fn tid(&self) -> NonZeroU32 {
        self.tid
    }
    pub const fn uid(&self) -> u32 {
        self.uid
    }
    pub const fn cwd(&self) -> NodeId {
        self.cwd
    }
    pub const fn fs_base(&self) -> u64 {
        self.fs_base
    }
    pub const fn clear_child_tid(&self) -> GuestAddr {
        self.clear_child_tid
    }
    pub const fn fds(&self) -> &FdTable {
        &self.fds
    }
}

/// Borrowed subsystems supplied to [`dispatch_syscall`].
pub struct CallContext<'a, F: FileProvider, M: GuestMemory, V: VmExecutor, S: ByteSink> {
    pub files: &'a F,
    pub memory: &'a mut M,
    pub ledger: &'a mut MemoryLedger,
    pub vm: &'a mut V,
    pub output: &'a mut S,
}

/// Runs one decoded [`LinuxCall`] synchronously against guest state, files,
/// VM ledger, guest memory, and output sink.
pub fn dispatch_syscall<F: FileProvider, M: GuestMemory, V: VmExecutor, S: ByteSink>(
    state: &mut GuestState,
    call: LinuxCall,
    ctx: &mut CallContext<'_, F, M, V, S>,
) -> CallOutcome {
    ctx.dispatch(state, call)
}

enum StepErr {
    Errno(Errno),
    TargetEnded,
    Abort(AbortReason),
}

impl From<Errno> for StepErr {
    fn from(err: Errno) -> Self {
        Self::Errno(err)
    }
}

impl From<GuestCopyError> for StepErr {
    fn from(err: GuestCopyError) -> Self {
        match err {
            GuestCopyError::Refused => Self::Errno(Errno::Efault),
            GuestCopyError::TargetEnded => Self::TargetEnded,
            GuestCopyError::CopyBroken => Self::Abort(AbortReason::CopyBroken),
        }
    }
}

impl From<CstrError> for StepErr {
    fn from(err: CstrError) -> Self {
        match err {
            CstrError::Fault => Self::Errno(Errno::Efault),
            CstrError::TooLong => Self::Errno(Errno::Enametoolong),
            CstrError::OutOfMemory => Self::Errno(Errno::Enomem),
            CstrError::TargetEnded => Self::TargetEnded,
            CstrError::CopyBroken => Self::Abort(AbortReason::CopyBroken),
        }
    }
}

fn finish(res: Result<u64, StepErr>) -> CallOutcome {
    match res {
        Ok(rax) => CallOutcome::Return { rax, fs_base: None },
        Err(StepErr::Errno(err)) => CallOutcome::Return {
            rax: err.as_syscall_return(),
            fs_base: None,
        },
        Err(StepErr::TargetEnded) => CallOutcome::TargetEnded,
        Err(StepErr::Abort(reason)) => CallOutcome::Abort(reason),
    }
}

impl<F: FileProvider, M: GuestMemory, V: VmExecutor, S: ByteSink> CallContext<'_, F, M, V, S> {
    fn dispatch(&mut self, state: &mut GuestState, call: LinuxCall) -> CallOutcome {
        match call {
            LinuxCall::Read { fd, buf, count } => finish(self.handle_read(state, (fd, buf, count))),
            LinuxCall::Write { fd, buf, count } => {
                finish(self.handle_write(state, (fd, buf, count)))
            }
            LinuxCall::Open { path, flags, .. } => finish(self.handle_open(state, (path, flags))),
            LinuxCall::Close(fd) => finish(state.fds.close(fd).map(|()| 0).map_err(StepErr::from)),
            LinuxCall::Stat { path, buf } | LinuxCall::Lstat { path, buf } => {
                finish(self.handle_stat(state, (path, buf)))
            }
            LinuxCall::Mmap {
                addr,
                length,
                prot,
                flags,
                fd,
                offset,
            } => {
                let backing = if flags & MAP_ANONYMOUS != 0 {
                    MmapBacking::Anonymous
                } else {
                    let kind = match state.fds.get(fd) {
                        Ok(e) if e.desc.access.is_readable() => FileMmapKind::UnsupportedDevice,
                        Ok(_) | Err(_) => FileMmapKind::BadFd,
                    };
                    MmapBacking::File(kind)
                };
                finish(vm_step(
                    self.ledger.mmap(
                        MmapRequest {
                            addr,
                            length,
                            prot,
                            flags,
                            backing,
                            offset,
                        },
                        self.vm,
                    ),
                    |p| p.raw(),
                ))
            }
            LinuxCall::Mprotect(req) => finish(vm_step(self.ledger.mprotect(req, self.vm), |()| 0)),
            LinuxCall::Munmap(req) => finish(vm_step(self.ledger.munmap(req, self.vm), |()| 0)),
            LinuxCall::Brk(addr) => match self.ledger.brk(addr, self.vm) {
                VmOutcome::Guest(cur) => CallOutcome::Return {
                    rax: cur.raw(),
                    fs_base: None,
                },
                VmOutcome::TargetEnded => CallOutcome::TargetEnded,
                VmOutcome::LedgerBroken => CallOutcome::Abort(AbortReason::LedgerBroken),
            },
            LinuxCall::Ioctl { fd, .. } => finish(
                state
                    .fds
                    .get(fd)
                    .and(Err(Errno::Enotty))
                    .map_err(StepErr::from),
            ),
            LinuxCall::Writev { fd, iov, iovcnt } => {
                finish(self.handle_writev(state, (fd, iov, iovcnt)))
            }
            LinuxCall::Sendfile {
                out_fd,
                in_fd,
                offset,
                count,
            } => finish(self.handle_sendfile(state, (out_fd, in_fd, offset, count))),
            LinuxCall::Exit(status) => CallOutcome::Exit {
                status,
                group: false,
            },
            LinuxCall::ExitGroup(status) => CallOutcome::Exit {
                status,
                group: true,
            },
            LinuxCall::Fcntl { fd, cmd, arg } => finish(handle_fcntl(state, (fd, cmd, arg))),
            LinuxCall::Getuid => CallOutcome::Return {
                rax: u64::from(state.uid),
                fs_base: None,
            },
            LinuxCall::ArchPrctl { code, addr } => self.handle_arch_prctl(state, (code, addr)),
            LinuxCall::Getdents64 { fd, buf, count } => {
                finish(self.handle_getdents64(state, (fd, buf, count)))
            }
            LinuxCall::SetTidAddress(tidptr) => {
                state.clear_child_tid = tidptr;
                CallOutcome::Return {
                    rax: u64::from(state.tid.get()),
                    fs_base: None,
                }
            }
            LinuxCall::UnsupportedAbi { .. } | LinuxCall::Unknown(_) => {
                finish(Err(Errno::Enosys.into()))
            }
        }
    }

    fn user_limit(&self) -> u64 {
        self.ledger.bounds().end().raw()
    }

    fn handle_arch_prctl(
        &mut self,
        state: &mut GuestState,
        (code, addr): (i32, u64),
    ) -> CallOutcome {
        match code {
            ARCH_SET_FS if addr >= self.user_limit() => finish(Err(Errno::Eperm.into())),
            ARCH_SET_FS => {
                state.fs_base = addr;
                CallOutcome::Return {
                    rax: 0,
                    fs_base: Some(addr),
                }
            }
            ARCH_GET_FS => finish(
                self.memory
                    .copy_out(GuestAddr::new(addr), &state.fs_base.to_le_bytes())
                    .map(|()| 0)
                    .map_err(StepErr::from),
            ),
            _ => finish(Err(Errno::Einval.into())),
        }
    }

    fn handle_open(
        &mut self,
        state: &mut GuestState,
        (path_ptr, flags): (GuestAddr, u32),
    ) -> Result<u64, StepErr> {
        if (flags & O_CREAT != 0 && flags & O_DIRECTORY != 0) || flags & O_PATH != 0 {
            return Err(Errno::Einval.into());
        }
        let access = AccessMode::from_open_flags(flags)?;
        let path = read_guest_cstr(self.memory, path_ptr, &mut state.scratch)?;
        if path.is_empty() {
            return Err(Errno::Enoent.into());
        }
        state.fds.check_capacity()?;

        let (node, trailing) = match resolve_path(self.files, state.cwd, &path)? {
            PathLookup::Found {
                node,
                trailing_slash,
            } => (node, trailing_slash),
            PathLookup::Missing { trailing_slash, .. } => {
                return Err(if flags & O_CREAT == 0 {
                    Errno::Enoent
                } else if trailing_slash {
                    Errno::Eisdir
                } else {
                    Errno::Erofs
                }
                .into());
            }
        };
        let kind = self.files.kind(node)?;
        if trailing && kind != NodeKind::Directory {
            return Err(Errno::Enotdir.into());
        }
        if trailing && flags & O_CREAT != 0 {
            return Err(Errno::Eisdir.into());
        }
        if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
            return Err(Errno::Eexist.into());
        }
        if flags & O_DIRECTORY != 0 && kind != NodeKind::Directory {
            return Err(Errno::Enotdir.into());
        }
        let wants_write = access.is_writable() || (flags & O_TRUNC != 0);
        let target = match kind {
            NodeKind::Directory if wants_write || (flags & O_CREAT != 0) => {
                return Err(Errno::Eisdir.into());
            }
            NodeKind::RegularFile if wants_write => return Err(Errno::Erofs.into()),
            NodeKind::Directory => OpenTarget::Directory(node),
            NodeKind::RegularFile => OpenTarget::File(node),
            NodeKind::NullDevice => OpenTarget::Null,
        };
        let fd = state.fds.open_new(FdEntry {
            desc: OpenFileDescription {
                target,
                access,
                append: if flags & O_APPEND != 0 {
                    AppendMode::Append
                } else {
                    AppendMode::Normal
                },
                offset: 0,
                dir_cursor: 0,
            },
            cloexec: if flags & O_CLOEXEC != 0 {
                Cloexec::Set
            } else {
                Cloexec::Clear
            },
        })?;
        Ok(u64::from(fd.cast_unsigned()))
    }

    fn handle_stat(
        &mut self,
        state: &mut GuestState,
        (path_ptr, stat_ptr): (GuestAddr, GuestAddr),
    ) -> Result<u64, StepErr> {
        let path = read_guest_cstr(self.memory, path_ptr, &mut state.scratch)?;
        let PathLookup::Found {
            node,
            trailing_slash,
        } = resolve_path(self.files, state.cwd, &path)?
        else {
            return Err(Errno::Enoent.into());
        };
        if trailing_slash && self.files.kind(node)? != NodeKind::Directory {
            return Err(Errno::Enotdir.into());
        }
        let encoded: [u8; LinuxStat::SIZE] = self.files.stat(node)?.encode();
        self.memory.copy_out(stat_ptr, &encoded)?;
        Ok(0)
    }

    fn handle_read(
        &mut self,
        state: &mut GuestState,
        (fd, mut addr, count): (i32, GuestAddr, u64),
    ) -> Result<u64, StepErr> {
        let desc = state.fds.get(fd)?.desc;
        if !desc.access.is_readable() {
            return Err(Errno::Ebadf.into());
        }
        if !in_user_range(addr, count, self.user_limit()) {
            return Err(Errno::Efault.into());
        }
        let node = match desc.target {
            OpenTarget::Directory(_) => return Err(Errno::Eisdir.into()),
            OpenTarget::Null => return Ok(0),
            OpenTarget::Stream(_) => return Err(Errno::Ebadf.into()),
            OpenTarget::File(id) => id,
        };
        if count == 0 {
            return Ok(0);
        }

        let (mut offset, mut rem, mut total) = (desc.offset, count.min(MAX_RW_COUNT), 0u64);
        while rem > 0 {
            let step = usize::try_from(rem)
                .unwrap_or(MAX_GUEST_COPY)
                .min(MAX_GUEST_COPY);
            let Some(buf) = state.scratch.get_mut(..step) else {
                break;
            };
            let n = match self.files.read_at(FileRead { node, offset }, buf) {
                Ok(0) => break,
                Ok(n) if n > step => return partial_or_err(total, Errno::Eio),
                Ok(n) => n,
                Err(err) => return partial_or_err(total, err),
            };
            let Some(data) = state.scratch.get(..n) else {
                break;
            };
            match copy_out_partial(self.memory, addr, data) {
                Ok(copied) => {
                    let c64 = u64::try_from(copied).unwrap_or(0);
                    offset = offset.saturating_add(c64);
                    total = total.saturating_add(c64);
                    rem = rem.saturating_sub(c64);
                    if let Ok(d) = state.fds.get_description_mut(fd) {
                        d.offset = offset;
                    }
                    let Some(next) = addr.checked_add(c64) else {
                        break;
                    };
                    addr = next;
                }
                Err(GuestCopyError::TargetEnded) => return Err(StepErr::TargetEnded),
                Err(GuestCopyError::CopyBroken) => {
                    return Err(StepErr::Abort(AbortReason::CopyBroken));
                }
                Err(GuestCopyError::Refused) => return partial_or_err(total, Errno::Efault),
            }
        }
        Ok(total)
    }

    fn handle_write(
        &mut self,
        state: &mut GuestState,
        (fd, buf, count): (i32, GuestAddr, u64),
    ) -> Result<u64, StepErr> {
        let desc = state.fds.get(fd)?.desc;
        if !desc.access.is_writable() {
            return Err(Errno::Ebadf.into());
        }
        if !in_user_range(buf, count, self.user_limit()) {
            return Err(Errno::Efault.into());
        }
        if count == 0 {
            return Ok(0);
        }
        let capped = count.min(MAX_RW_COUNT);
        match desc.target {
            OpenTarget::Null => Ok(capped),
            OpenTarget::Stream(stream) => self
                .stream_to_sink((stream, buf, capped, 0), &mut state.scratch)
                .map(|(n, _)| n),
            OpenTarget::File(_) | OpenTarget::Directory(_) => Err(Errno::Ebadf.into()),
        }
    }

    fn handle_writev(
        &mut self,
        state: &mut GuestState,
        (fd, iov_addr, iovcnt): (i32, GuestAddr, i32),
    ) -> Result<u64, StepErr> {
        let desc = state.fds.get(fd)?.desc;
        if !desc.access.is_writable() {
            return Err(Errno::Ebadf.into());
        }
        let count = usize::try_from(iovcnt).map_err(|_| Errno::Einval)?;
        if count > UIO_MAXIOV {
            return Err(Errno::Einval.into());
        }
        if count == 0 {
            return Ok(0);
        }
        let iov_bytes = u64::try_from(count)
            .ok()
            .and_then(|n| n.checked_mul(u64::try_from(LinuxIovec::SIZE).unwrap_or(16)))
            .ok_or(Errno::Efault)?;
        if !in_user_range(iov_addr, iov_bytes, self.user_limit()) {
            return Err(Errno::Efault.into());
        }
        let iovecs = snapshot_iovecs(self.memory, &mut state.scratch, (iov_addr, count))?;

        let mut aggregate = 0u64;
        for vec in &iovecs {
            let next = aggregate.checked_add(vec.len).ok_or(Errno::Einval)?;
            if vec.len > SSIZE_MAX || next > SSIZE_MAX {
                return Err(Errno::Einval.into());
            }
            aggregate = next;
        }
        let limit = self.user_limit();
        for vec in &iovecs {
            if !in_user_range(vec.guest_base(), vec.len, limit) {
                return Err(Errno::Efault.into());
            }
        }

        let mut rem = aggregate.min(MAX_RW_COUNT);
        let stream = match desc.target {
            OpenTarget::Null => return Ok(rem),
            OpenTarget::Stream(stream) => stream,
            OpenTarget::File(_) | OpenTarget::Directory(_) => return Err(Errno::Ebadf.into()),
        };

        let mut total = 0u64;
        for vec in iovecs {
            if rem == 0 {
                break;
            }
            if vec.len == 0 {
                continue;
            }
            let (written, stopped) = self.stream_to_sink(
                (stream, vec.guest_base(), vec.len.min(rem), total),
                &mut state.scratch,
            )?;
            rem = rem.saturating_sub(written.saturating_sub(total));
            total = written;
            if stopped == StreamStop::Stop {
                break;
            }
        }
        Ok(total)
    }

    fn handle_sendfile(
        &mut self,
        state: &mut GuestState,
        (out_fd, in_fd, offset_ptr, count): (i32, i32, GuestAddr, u64),
    ) -> Result<u64, StepErr> {
        let in_desc = state.fds.get(in_fd)?.desc;
        if !in_desc.access.is_readable() {
            return Err(Errno::Ebadf.into());
        }
        if count > SSIZE_MAX {
            return Err(Errno::Einval.into());
        }
        let out_desc = state.fds.get(out_fd)?.desc;
        if !out_desc.access.is_writable() {
            return Err(Errno::Ebadf.into());
        }
        if offset_ptr.raw() != 0 || out_desc.append == AppendMode::Append {
            return Err(Errno::Einval.into());
        }
        let OpenTarget::File(in_node) = in_desc.target else {
            return Err(Errno::Einval.into());
        };
        if count == 0 {
            return Ok(0);
        }

        let (mut offset, mut rem, mut total) = (in_desc.offset, count.min(MAX_RW_COUNT), 0u64);
        while rem > 0 {
            let step = usize::try_from(rem)
                .unwrap_or(MAX_GUEST_COPY)
                .min(MAX_GUEST_COPY);
            let Some(buf) = state.scratch.get_mut(..step) else {
                break;
            };
            let n = match self.files.read_at(
                FileRead {
                    node: in_node,
                    offset,
                },
                buf,
            ) {
                Ok(0) => break,
                Ok(n) if n > step => return partial_or_err(total, Errno::Eio),
                Ok(n) => n,
                Err(err) => return partial_or_err(total, err),
            };
            let Some(data) = state.scratch.get(..n) else {
                break;
            };
            let written = match out_desc.target {
                OpenTarget::Null => Ok(n),
                OpenTarget::Stream(stream) => self.output.write(stream, data),
                OpenTarget::File(_) | OpenTarget::Directory(_) => Err(Errno::Einval),
            };
            match written {
                Ok(acc) if acc > n => return partial_or_err(total, Errno::Eio),
                Ok(acc) => {
                    let a64 = u64::try_from(acc).unwrap_or(0);
                    offset = offset.saturating_add(a64);
                    total = total.saturating_add(a64);
                    rem = rem.saturating_sub(a64);
                    if let Ok(d) = state.fds.get_description_mut(in_fd) {
                        d.offset = offset;
                    }
                    if acc < n {
                        break;
                    }
                }
                Err(err) => return partial_or_err(total, err),
            }
        }
        Ok(total)
    }

    fn handle_getdents64(
        &mut self,
        state: &mut GuestState,
        (fd, mut addr, count): (i32, GuestAddr, u32),
    ) -> Result<u64, StepErr> {
        let desc = state.fds.get(fd)?.desc;
        let OpenTarget::Directory(dir) = desc.target else {
            return Err(Errno::Enotdir.into());
        };
        let limit = usize::try_from(count.cast_signed())
            .unwrap_or(0)
            .min(MAX_GUEST_COPY);
        let mut cursor = desc.dir_cursor;
        let mut batch_len = 0usize;
        let mut batch_entries = 0usize;
        let mut name_buf = [0u8; NAME_MAX];

        loop {
            let idx = cursor.saturating_add(batch_entries);
            let Some(entry) = self
                .files
                .dir_entry(DirCursor { dir, index: idx }, &mut name_buf)?
            else {
                break;
            };
            if entry.name_len == 0 || entry.name_len > NAME_MAX {
                return Err(Errno::Eio.into());
            }
            let name = name_buf.get(..entry.name_len).ok_or(Errno::Eio)?;
            if name.contains(&0) {
                return Err(Errno::Eio.into());
            }
            let rec_len = LinuxDirent64::record_len(entry.name_len).ok_or(Errno::Eio)?;
            if batch_len.saturating_add(rec_len) > limit {
                if batch_len == 0 {
                    return Err(Errno::Einval.into());
                }
                break;
            }
            let rec = LinuxDirent64 {
                d_ino: entry.ino,
                d_off: i64::try_from(idx + 1).unwrap_or(i64::MAX),
                d_type: entry.kind.dirent_type(),
            };
            let dst = state.scratch.get_mut(batch_len..).ok_or(Errno::Einval)?;
            let enc = rec.encode_into(name, dst).ok_or(Errno::Einval)?;
            batch_len = batch_len.saturating_add(enc);
            batch_entries = batch_entries.saturating_add(1);
        }

        if batch_len == 0 {
            return Ok(0);
        }
        let batch = state.scratch.get(..batch_len).ok_or(Errno::Efault)?;
        let b64 = u64::try_from(batch_len).unwrap_or(0);
        if addr.checked_add(b64).is_some() {
            match self.memory.copy_out(addr, batch) {
                Ok(()) => {
                    if let Ok(d) = state.fds.get_description_mut(fd) {
                        d.dir_cursor = cursor.saturating_add(batch_entries);
                    }
                    return Ok(b64);
                }
                Err(GuestCopyError::TargetEnded) => return Err(StepErr::TargetEnded),
                Err(GuestCopyError::CopyBroken) => {
                    return Err(StepErr::Abort(AbortReason::CopyBroken));
                }
                Err(GuestCopyError::Refused) => {}
            }
        }

        let mut off = 0usize;
        while off < batch_len {
            let Some(rest) = state.scratch.get(off..batch_len) else {
                break;
            };
            let Some(rec_len) = LinuxDirent64::encoded_len(rest) else {
                break;
            };
            let Some(slice) = rest.get(..rec_len) else {
                break;
            };
            let r64 = u64::try_from(rec_len).unwrap_or(0);
            let Some(next) = addr.checked_add(r64) else {
                break;
            };
            match self.memory.copy_out(addr, slice) {
                Ok(()) => {
                    cursor = cursor.saturating_add(1);
                    off = off.saturating_add(rec_len);
                    addr = next;
                    if let Ok(d) = state.fds.get_description_mut(fd) {
                        d.dir_cursor = cursor;
                    }
                }
                Err(GuestCopyError::TargetEnded) => return Err(StepErr::TargetEnded),
                Err(GuestCopyError::CopyBroken) => {
                    return Err(StepErr::Abort(AbortReason::CopyBroken));
                }
                Err(GuestCopyError::Refused) => break,
            }
        }
        partial_or_err(u64::try_from(off).unwrap_or(0), Errno::Efault)
    }

    fn stream_to_sink(
        &mut self,
        (stream, mut cursor, mut rem, mut total): (crate::files::OutputStream, GuestAddr, u64, u64),
        scratch: &mut [u8],
    ) -> Result<(u64, StreamStop), StepErr> {
        while rem > 0 {
            let step = usize::try_from(rem)
                .unwrap_or(MAX_GUEST_COPY)
                .min(MAX_GUEST_COPY)
                .min(scratch.len());
            let buf = scratch.get_mut(..step).ok_or(Errno::Efault)?;
            let copied = match copy_in_partial(self.memory, cursor, buf) {
                Ok(n) => n,
                Err(GuestCopyError::TargetEnded) => return Err(StepErr::TargetEnded),
                Err(GuestCopyError::CopyBroken) => {
                    return Err(StepErr::Abort(AbortReason::CopyBroken));
                }
                Err(GuestCopyError::Refused) => return stream_err(total, Errno::Efault),
            };
            let data = scratch.get(..copied).ok_or(Errno::Efault)?;
            match self.output.write(stream, data) {
                Ok(acc) if acc > copied => return stream_err(total, Errno::Eio),
                Ok(acc) => {
                    let a64 = u64::try_from(acc).unwrap_or(0);
                    total = total.saturating_add(a64);
                    rem = rem.saturating_sub(a64);
                    let Some(next) = cursor.checked_add(a64) else {
                        return Ok((total, StreamStop::Stop));
                    };
                    cursor = next;
                    if acc < copied {
                        return Ok((total, StreamStop::Stop));
                    }
                }
                Err(err) => return stream_err(total, err),
            }
        }
        Ok((total, StreamStop::Continue))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamStop {
    Continue,
    Stop,
}

fn stream_err(total: u64, err: Errno) -> Result<(u64, StreamStop), StepErr> {
    if total > 0 {
        Ok((total, StreamStop::Stop))
    } else {
        Err(err.into())
    }
}

const fn in_user_range(addr: GuestAddr, len: u64, limit: u64) -> bool {
    addr.raw() < limit && len <= limit - addr.raw()
}

fn handle_fcntl(state: &mut GuestState, (fd, cmd, arg): (i32, i32, u64)) -> Result<u64, StepErr> {
    let entry = state.fds.get(fd)?;
    match cmd {
        F_GETFD => Ok(match entry.cloexec {
            Cloexec::Clear => 0,
            Cloexec::Set => FD_CLOEXEC,
        }),
        F_SETFD => {
            let mode = if arg & FD_CLOEXEC != 0 {
                Cloexec::Set
            } else {
                Cloexec::Clear
            };
            state.fds.set_cloexec(fd, mode)?;
            Ok(0)
        }
        _ => Err(Errno::Einval.into()),
    }
}

fn snapshot_iovecs<M: GuestMemory>(
    memory: &mut M,
    scratch: &mut [u8],
    (mut cursor, count): (GuestAddr, usize),
) -> Result<Vec<LinuxIovec>, StepErr> {
    let total_bytes = count.checked_mul(LinuxIovec::SIZE).ok_or(Errno::Efault)?;
    let total_u64 = u64::try_from(total_bytes).map_err(|_| Errno::Efault)?;
    if cursor.checked_add(total_u64).is_none() {
        return Err(Errno::Efault.into());
    }
    let mut out = Vec::new();
    out.try_reserve_exact(count).map_err(|_| Errno::Enomem)?;
    let mut rem = total_bytes;
    while rem > 0 {
        let step = rem.min(MAX_GUEST_COPY).min(scratch.len());
        let chunk = scratch.get_mut(..step).ok_or(Errno::Efault)?;
        memory.copy_in(cursor, chunk)?;
        let (records, _) = chunk.as_chunks::<{ LinuxIovec::SIZE }>();
        for raw in records {
            out.push(LinuxIovec::decode(raw));
        }
        let s64 = u64::try_from(step).map_err(|_| Errno::Efault)?;
        cursor = cursor.checked_add(s64).ok_or(Errno::Efault)?;
        rem = rem.saturating_sub(step);
    }
    Ok(out)
}

fn vm_step<T>(
    outcome: VmOutcome<Result<T, Errno>>,
    map: impl FnOnce(T) -> u64,
) -> Result<u64, StepErr> {
    match outcome {
        VmOutcome::Guest(Ok(v)) => Ok(map(v)),
        VmOutcome::Guest(Err(err)) => Err(StepErr::Errno(err)),
        VmOutcome::TargetEnded => Err(StepErr::TargetEnded),
        VmOutcome::LedgerBroken => Err(StepErr::Abort(AbortReason::LedgerBroken)),
    }
}

fn partial_or_err(total: u64, err: Errno) -> Result<u64, StepErr> {
    if total > 0 {
        Ok(total)
    } else {
        Err(StepErr::Errno(err))
    }
}

const fn low_u32(value: u64) -> u32 {
    let [b0, b1, b2, b3, ..] = value.to_le_bytes();
    u32::from_le_bytes([b0, b1, b2, b3])
}

const fn low_i32(value: u64) -> i32 {
    low_u32(value).cast_signed()
}
