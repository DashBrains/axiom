//! Linux x86-64 system-call decoding and synchronous dispatch.

use alloc::vec::Vec;
use core::num::NonZeroU32;

use abi::arch::x86_64::Registers;

#[cfg(test)]
mod tests;

use crate::Errno;
use crate::files::{
    AccessMode, AppendMode, ByteSink, Cloexec, DEFAULT_MAX_FDS, DEFAULT_MAX_OPEN_FILES, DirCursor,
    FdTable, FileProvider, FileRead, NodeId, NodeKind, OpenSpec, OpenTarget, PathLookup,
    resolve_path,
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
    MAX_RW_COUNT, O_APPEND, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_EXCL, O_TRUNC, SSIZE_MAX,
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
pub const fn decode_syscall(abi: SyscallAbi, r: SyscallRegs) -> LinuxCall {
    if !matches!(abi, SyscallAbi::Syscall) || r.number & X32_SYSCALL_BIT != 0 {
        return LinuxCall::UnsupportedAbi {
            abi,
            number: r.number,
        };
    }
    match r.number {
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
        number => LinuxCall::Unknown(number),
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
pub struct CallContext<
    'a,
    F: FileProvider,
    M: GuestMemory,
    V: VmExecutor,
    Out: ByteSink,
    Err: ByteSink,
> {
    pub files: &'a F,
    pub memory: &'a mut M,
    pub ledger: &'a mut MemoryLedger,
    pub vm: &'a mut V,
    pub stdout: &'a mut Out,
    pub stderr: &'a mut Err,
}

/// Runs one decoded [`LinuxCall`] synchronously against guest state, files,
/// VM ledger, guest memory, and output sinks.
pub fn dispatch_syscall<
    F: FileProvider,
    M: GuestMemory,
    V: VmExecutor,
    Out: ByteSink,
    Err: ByteSink,
>(
    state: &mut GuestState,
    call: LinuxCall,
    ctx: &mut CallContext<'_, F, M, V, Out, Err>,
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

impl<F: FileProvider, M: GuestMemory, V: VmExecutor, Out: ByteSink, Err: ByteSink>
    CallContext<'_, F, M, V, Out, Err>
{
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
                        Ok((_, d)) if d.access.is_readable() => FileMmapKind::UnsupportedDevice,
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

    fn handle_arch_prctl(
        &mut self,
        state: &mut GuestState,
        (code, addr): (i32, u64),
    ) -> CallOutcome {
        match code {
            ARCH_SET_FS if addr >= self.ledger.bounds().end().raw() => {
                finish(Err(Errno::Eperm.into()))
            }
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
        let path = read_guest_cstr(self.memory, path_ptr, &mut state.scratch)?;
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
        if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
            return Err(Errno::Eexist.into());
        }
        if flags & O_DIRECTORY != 0 && kind != NodeKind::Directory {
            return Err(Errno::Enotdir.into());
        }
        let access = AccessMode::from_open_flags(flags);
        let wants_write = access.is_writable() || (flags & O_TRUNC != 0);
        let target = match kind {
            NodeKind::Directory if wants_write => return Err(Errno::Eisdir.into()),
            NodeKind::RegularFile if wants_write => return Err(Errno::Erofs.into()),
            NodeKind::Directory => OpenTarget::Directory(node),
            NodeKind::RegularFile => OpenTarget::File(node),
            NodeKind::NullDevice => OpenTarget::Null,
        };
        let fd = state.fds.open_new(OpenSpec {
            target,
            access,
            append: if flags & O_APPEND != 0 {
                AppendMode::Append
            } else {
                AppendMode::Normal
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
        let (_, desc) = state.fds.get(fd)?;
        let (target, access, mut offset) = (desc.target, desc.access, desc.offset);
        if !access.is_readable() {
            return Err(Errno::Ebadf.into());
        }
        let node = match target {
            OpenTarget::Directory(_) => return Err(Errno::Eisdir.into()),
            OpenTarget::Null => return Ok(0),
            OpenTarget::Stdout | OpenTarget::Stderr => return Err(Errno::Ebadf.into()),
            OpenTarget::File(id) => id,
        };
        if count == 0 {
            return Ok(0);
        }

        let (mut rem, mut total) = (count.min(MAX_RW_COUNT), 0u64);
        while rem > 0 {
            let step = usize::try_from(rem)
                .unwrap_or(MAX_GUEST_COPY)
                .min(MAX_GUEST_COPY);
            let Some(buf) = state.scratch.get_mut(..step) else {
                break;
            };
            let n = match self.files.read_at(FileRead { node, offset }, buf) {
                Ok(0) => break,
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
        let (_, desc) = state.fds.get(fd)?;
        let (target, access) = (desc.target, desc.access);
        if !access.is_writable() {
            return Err(Errno::Ebadf.into());
        }
        if count == 0 {
            return Ok(0);
        }
        let capped = count.min(MAX_RW_COUNT);
        if target == OpenTarget::Null {
            return Ok(capped);
        }
        self.stream_to_sink((target, buf, capped, 0), &mut state.scratch)
            .map(|(n, _)| n)
    }

    fn handle_writev(
        &mut self,
        state: &mut GuestState,
        (fd, iov_addr, iovcnt): (i32, GuestAddr, i32),
    ) -> Result<u64, StepErr> {
        let (_, desc) = state.fds.get(fd)?;
        let (target, access) = (desc.target, desc.access);
        if !access.is_writable() {
            return Err(Errno::Ebadf.into());
        }
        let count = usize::try_from(iovcnt).map_err(|_| Errno::Einval)?;
        if count > UIO_MAXIOV {
            return Err(Errno::Einval.into());
        }
        if count == 0 {
            return Ok(0);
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
        let mut rem = aggregate.min(MAX_RW_COUNT);
        if target == OpenTarget::Null {
            return Ok(rem);
        }

        let mut total = 0u64;
        for vec in iovecs {
            if rem == 0 {
                break;
            }
            if vec.len == 0 {
                continue;
            }
            let (written, stopped) = self.stream_to_sink(
                (target, vec.guest_base(), vec.len.min(rem), total),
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
        let (_, in_desc) = state.fds.get(in_fd)?;
        let (in_target, in_access, mut offset) = (in_desc.target, in_desc.access, in_desc.offset);
        if !in_access.is_readable() {
            return Err(Errno::Ebadf.into());
        }
        let (_, out_desc) = state.fds.get(out_fd)?;
        let (out_target, out_access, out_append) =
            (out_desc.target, out_desc.access, out_desc.append);
        if !out_access.is_writable() {
            return Err(Errno::Ebadf.into());
        }
        if offset_ptr.raw() != 0 || out_append == AppendMode::Append {
            return Err(Errno::Einval.into());
        }
        let OpenTarget::File(in_node) = in_target else {
            return Err(Errno::Einval.into());
        };
        if count == 0 {
            return Ok(0);
        }

        let (mut rem, mut total) = (count.min(MAX_RW_COUNT), 0u64);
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
                Ok(n) => n,
                Err(err) => return partial_or_err(total, err),
            };
            let Some(data) = state.scratch.get(..n) else {
                break;
            };
            let written = match out_target {
                OpenTarget::Null => Ok(n),
                OpenTarget::Stdout => self.stdout.write(data),
                OpenTarget::Stderr => self.stderr.write(data),
                OpenTarget::File(_) | OpenTarget::Directory(_) => Err(Errno::Einval),
            };
            match written {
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
        let (_, desc) = state.fds.get(fd)?;
        let (target, mut cursor) = (desc.target, desc.dir_cursor);
        let OpenTarget::Directory(dir) = target else {
            return Err(Errno::Enotdir.into());
        };

        let capacity = usize::try_from(count).unwrap_or(0);
        let mut total = 0usize;
        let mut name_buf = [0u8; NAME_MAX];

        loop {
            let limit = capacity.saturating_sub(total).min(MAX_GUEST_COPY);
            let mut batch_len = 0usize;
            let mut sizes = Vec::new();
            loop {
                let idx = cursor.saturating_add(sizes.len());
                let entry = match self
                    .files
                    .dir_entry(DirCursor { dir, index: idx }, &mut name_buf)
                {
                    Ok(Some(info)) => info,
                    Ok(None) => break,
                    Err(err) => return partial_or_err(u64::try_from(total).unwrap_or(0), err),
                };
                let rec_len = LinuxDirent64::record_len(entry.name_len).ok_or(Errno::Einval)?;
                if batch_len.saturating_add(rec_len) > limit {
                    if total == 0 && batch_len == 0 {
                        return Err(Errno::Einval.into());
                    }
                    break;
                }
                let rec = LinuxDirent64 {
                    d_ino: entry.ino,
                    d_off: i64::try_from(idx + 1).unwrap_or(i64::MAX),
                    d_type: entry.kind.dirent_type(),
                };
                let name = name_buf.get(..entry.name_len).ok_or(Errno::Einval)?;
                let dst = state.scratch.get_mut(batch_len..).ok_or(Errno::Einval)?;
                let enc = rec.encode_into(name, dst).ok_or(Errno::Einval)?;
                sizes.try_reserve(1).map_err(|_| Errno::Enomem)?;
                sizes.push(enc);
                batch_len = batch_len.saturating_add(enc);
            }

            if batch_len == 0 {
                break;
            }
            let (copied_bytes, copied_entries, faulted) =
                copy_dirents(self.memory, &state.scratch, (addr, batch_len, &sizes))?;
            if copied_bytes > 0 {
                cursor = cursor.saturating_add(copied_entries);
                total = total.saturating_add(copied_bytes);
                if let Ok(d) = state.fds.get_description_mut(fd) {
                    d.dir_cursor = cursor;
                }
            }
            if faulted {
                return partial_or_err(u64::try_from(total).unwrap_or(0), Errno::Efault);
            }
            let Some(next) = addr.checked_add(u64::try_from(copied_bytes).unwrap_or(0)) else {
                break;
            };
            addr = next;
        }
        Ok(u64::try_from(total).unwrap_or(0))
    }

    fn stream_to_sink(
        &mut self,
        (target, mut cursor, mut rem, mut total): (OpenTarget, GuestAddr, u64, u64),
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
                Err(GuestCopyError::Refused) => {
                    return if total > 0 {
                        Ok((total, StreamStop::Stop))
                    } else {
                        Err(Errno::Efault.into())
                    };
                }
            };
            let data = scratch.get(..copied).ok_or(Errno::Efault)?;
            let res = match target {
                OpenTarget::Stdout => self.stdout.write(data),
                OpenTarget::Stderr => self.stderr.write(data),
                OpenTarget::Null | OpenTarget::File(_) | OpenTarget::Directory(_) => {
                    Err(Errno::Ebadf)
                }
            };
            match res {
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
                Err(err) => {
                    return if total > 0 {
                        Ok((total, StreamStop::Stop))
                    } else {
                        Err(err.into())
                    };
                }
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

fn copy_dirents<M: GuestMemory>(
    memory: &mut M,
    scratch: &[u8],
    (mut addr, batch_len, sizes): (GuestAddr, usize, &[usize]),
) -> Result<(usize, usize, bool), StepErr> {
    let batch = scratch.get(..batch_len).ok_or(Errno::Efault)?;
    let b64 = u64::try_from(batch_len).unwrap_or(0);
    if addr.checked_add(b64).is_some() {
        match memory.copy_out(addr, batch) {
            Ok(()) => return Ok((batch_len, sizes.len(), false)),
            Err(GuestCopyError::TargetEnded) => return Err(StepErr::TargetEnded),
            Err(GuestCopyError::CopyBroken) => return Err(StepErr::Abort(AbortReason::CopyBroken)),
            Err(GuestCopyError::Refused) => {}
        }
    }
    let (mut off, mut entries) = (0usize, 0usize);
    for &rec_len in sizes {
        let Some(slice) = scratch.get(off..off.saturating_add(rec_len)) else {
            break;
        };
        let r64 = u64::try_from(rec_len).unwrap_or(0);
        let Some(next) = addr.checked_add(r64) else {
            break;
        };
        match memory.copy_out(addr, slice) {
            Ok(()) => {
                off = off.saturating_add(rec_len);
                entries = entries.saturating_add(1);
                addr = next;
            }
            Err(GuestCopyError::TargetEnded) => return Err(StepErr::TargetEnded),
            Err(GuestCopyError::CopyBroken) => return Err(StepErr::Abort(AbortReason::CopyBroken)),
            Err(GuestCopyError::Refused) => break,
        }
    }
    Ok((off, entries, true))
}

fn handle_fcntl(state: &mut GuestState, (fd, cmd, arg): (i32, i32, u64)) -> Result<u64, StepErr> {
    let (entry, _) = state.fds.get(fd)?;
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
