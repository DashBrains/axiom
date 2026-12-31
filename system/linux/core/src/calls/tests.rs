use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroU32;

use abi::arch::x86_64::Registers;

use super::{
    AbortReason, CallContext, CallOutcome, GuestConfig, GuestState, LinuxCall, SyscallRegs,
    X32_SYSCALL_BIT, decode_syscall, dispatch_syscall, nr,
};
use crate::Errno;
use crate::files::{
    BoundedSink, Cloexec, DEFAULT_MAX_FDS, DirCursor, FdTable, FileProvider, FileRead,
    FixtureTimes, FixtureTree, NodeId, NodeKind,
};
use crate::guest_memory::{GuestCopyError, GuestMemory, MAX_GUEST_COPY, NAME_MAX, PATH_MAX};
use crate::lifecycle::{ExitStatus, SyscallAbi};
use crate::memory::{
    ExecPolicy, GuestAddr, MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MemoryLedger, NativePermissions,
    NonZeroPageCount, PAGE_SIZE, PROT_NONE, PROT_READ, PROT_WRITE, PageAddr, PageCount, PageSpan,
    VmBudget, VmConfig, VmEffect, VmExecError, VmExecutor,
};
use crate::recipe::FixtureRecipe;
use crate::records::{
    ARCH_GET_FS, ARCH_SET_FS, DT_DIR, DT_REG, F_GETFD, F_SETFD, FD_CLOEXEC, LinuxDirent64,
    LinuxIovec, LinuxStat, MAX_RW_COUNT, NULL_DEVICE_RDEV, O_APPEND, O_CLOEXEC, O_CREAT,
    O_DIRECTORY, O_EXCL, O_LARGEFILE, O_NOCTTY, O_NOFOLLOW, O_NONBLOCK, O_RDONLY, O_RDWR, O_TRUNC,
    O_WRONLY, S_IFCHR, S_IFDIR, S_IFREG, SSIZE_MAX, TIOCGWINSZ, UIO_MAXIOV,
};

const APPLETS_RECIPE: &[u8] = concat!(
    "linux-fixture-v1\n",
    "cwd\t/\n",
    "umask\t022\n",
    "env\tLC_ALL=C\n",
    "env\tTZ=UTC\n",
    "env\tPATH=/bin\n",
    "dir\t0755\t/bin\n",
    "dir\t0755\t/dev\n",
    "dir\t0755\t/fixtures\n",
    "exe\t0755\t/bin/busybox\n",
    "null\t0666\t/dev/null\n",
    "file\t0644\t/fixtures/hello.txt\t68656c6c6f2066726f6d2074686520666978747572650a\n",
    "case\techo\techo\taxiom\n",
    "case\tls\tls\t-1\t/fixtures\n",
    "case\tcat\tcat\t/fixtures/hello.txt\t/dev/null\n",
    "case\tmissing\tcat\t/fixtures/missing\n",
)
.as_bytes();

/// Byte-array-backed guest memory organized by 4 KiB pages with holes and
/// per-page access permissions.
#[derive(Clone)]
struct SparseGuestMemory {
    pages: BTreeMap<u64, ([u8; 4_096], NativePermissions)>,
    copy_in_calls: usize,
    copy_out_calls: usize,
    inject_error: Option<GuestCopyError>,
}

impl SparseGuestMemory {
    fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            copy_in_calls: 0,
            copy_out_calls: 0,
            inject_error: None,
        }
    }

    fn map_page(&mut self, page_addr: u64, perm: NativePermissions) {
        assert_eq!(page_addr % PAGE_SIZE, 0);
        self.pages.insert(page_addr, ([0u8; 4_096], perm));
    }

    fn unmap_page(&mut self, page_addr: u64) {
        assert_eq!(page_addr % PAGE_SIZE, 0);
        self.pages.remove(&page_addr);
    }

    fn set_perm(&mut self, page_addr: u64, perm: NativePermissions) {
        assert_eq!(page_addr % PAGE_SIZE, 0);
        if let Some((_, p)) = self.pages.get_mut(&page_addr) {
            *p = perm;
        }
    }

    fn write_raw(&mut self, mut addr: u64, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let page = addr & !(PAGE_SIZE - 1);
            let off = (addr & (PAGE_SIZE - 1)) as usize;
            let take = bytes.len().min(4_096 - off);
            let entry = self
                .pages
                .get_mut(&page)
                .unwrap_or_else(|| panic!("page {page:#x} not mapped for test setup"));
            entry.0[off..off + take].copy_from_slice(&bytes[..take]);
            addr += take as u64;
            bytes = &bytes[take..];
        }
    }

    fn read_raw(&self, mut addr: u64, mut len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while len > 0 {
            let page = addr & !(PAGE_SIZE - 1);
            let off = (addr & (PAGE_SIZE - 1)) as usize;
            let take = len.min(4_096 - off);
            let entry = self
                .pages
                .get(&page)
                .unwrap_or_else(|| panic!("page {page:#x} not mapped for test read"));
            out.extend_from_slice(&entry.0[off..off + take]);
            addr += take as u64;
            len -= take;
        }
        out
    }

    fn write_cstr(&mut self, addr: u64, s: &[u8]) {
        self.write_raw(addr, s);
        self.write_raw(addr + s.len() as u64, &[0]);
    }

    fn can_read(&self, mut addr: u64, mut len: usize) -> bool {
        while len > 0 {
            let page = addr & !(PAGE_SIZE - 1);
            let off = (addr & (PAGE_SIZE - 1)) as usize;
            let take = len.min(4_096 - off);
            match self.pages.get(&page) {
                Some((
                    _,
                    NativePermissions::Read
                    | NativePermissions::ReadWrite
                    | NativePermissions::ReadExecute,
                )) => {}
                _ => return false,
            }
            let Some(next) = addr.checked_add(take as u64) else {
                return false;
            };
            addr = next;
            len -= take;
        }
        true
    }

    fn can_write(&self, mut addr: u64, mut len: usize) -> bool {
        while len > 0 {
            let page = addr & !(PAGE_SIZE - 1);
            let off = (addr & (PAGE_SIZE - 1)) as usize;
            let take = len.min(4_096 - off);
            match self.pages.get(&page) {
                Some((_, NativePermissions::ReadWrite)) => {}
                _ => return false,
            }
            let Some(next) = addr.checked_add(take as u64) else {
                return false;
            };
            addr = next;
            len -= take;
        }
        true
    }
}

impl GuestMemory for SparseGuestMemory {
    fn copy_in(&mut self, addr: GuestAddr, dst: &mut [u8]) -> Result<(), GuestCopyError> {
        assert!(!dst.is_empty() && dst.len() <= MAX_GUEST_COPY);
        self.copy_in_calls += 1;
        if let Some(err) = self.inject_error.take() {
            return Err(err);
        }
        if !self.can_read(addr.raw(), dst.len()) {
            return Err(GuestCopyError::Refused);
        }
        let mut cur = addr.raw();
        let mut out = dst;
        while !out.is_empty() {
            let page = cur & !(PAGE_SIZE - 1);
            let off = (cur & (PAGE_SIZE - 1)) as usize;
            let take = out.len().min(4_096 - off);
            let (head, tail) = out.split_at_mut(take);
            head.copy_from_slice(&self.pages[&page].0[off..off + take]);
            cur += take as u64;
            out = tail;
        }
        Ok(())
    }

    fn copy_out(&mut self, addr: GuestAddr, src: &[u8]) -> Result<(), GuestCopyError> {
        assert!(!src.is_empty() && src.len() <= MAX_GUEST_COPY);
        self.copy_out_calls += 1;
        if let Some(err) = self.inject_error.take() {
            return Err(err);
        }
        if !self.can_write(addr.raw(), src.len()) {
            return Err(GuestCopyError::Refused);
        }
        let mut cur = addr.raw();
        let mut rem = src;
        while !rem.is_empty() {
            let page = cur & !(PAGE_SIZE - 1);
            let off = (cur & (PAGE_SIZE - 1)) as usize;
            let take = rem.len().min(4_096 - off);
            let (head, tail) = rem.split_at(take);
            self.pages.get_mut(&page).unwrap().0[off..off + take].copy_from_slice(head);
            cur += take as u64;
            rem = tail;
        }
        Ok(())
    }
}

/// VM executor recording effects and optionally failing with a configured error.
struct TestVm {
    effects: Vec<VmEffect>,
    inject_error: Option<VmExecError>,
}

impl TestVm {
    fn new() -> Self {
        Self {
            effects: Vec::new(),
            inject_error: None,
        }
    }
}

impl VmExecutor for TestVm {
    fn execute(&mut self, effect: VmEffect) -> Result<(), VmExecError> {
        if let Some(err) = self.inject_error.take() {
            return Err(err);
        }
        self.effects.push(effect);
        Ok(())
    }
}

fn sync_effects(vm: &mut TestVm, mem: &mut SparseGuestMemory) {
    for effect in vm.effects.drain(..) {
        match effect {
            VmEffect::CreateAndMap {
                span, permissions, ..
            }
            | VmEffect::CreateAndMapInReserved {
                span, permissions, ..
            } => {
                let mut a = span.start().raw();
                while a < span.end().raw() {
                    mem.map_page(a, permissions);
                    a += PAGE_SIZE;
                }
            }
            VmEffect::Reserve { span }
            | VmEffect::Unmap { span }
            | VmEffect::UnmapToReserved { span } => {
                let mut a = span.start().raw();
                while a < span.end().raw() {
                    mem.unmap_page(a);
                    a += PAGE_SIZE;
                }
            }
            VmEffect::Protect { span, permissions } => {
                let mut a = span.start().raw();
                while a < span.end().raw() {
                    mem.set_perm(a, permissions);
                    a += PAGE_SIZE;
                }
            }
        }
    }
}

fn default_ledger() -> MemoryLedger {
    let bounds = PageSpan::from_bounds(
        PageAddr::new(0x0001_0000).unwrap(),
        PageAddr::new(0x4000_0000).unwrap(),
    )
    .unwrap();
    let mmap_window = PageSpan::from_bounds(
        PageAddr::new(0x2000_0000).unwrap(),
        PageAddr::new(0x3000_0000).unwrap(),
    )
    .unwrap();
    let config = VmConfig {
        bounds,
        mmap_window,
        brk_base: PageAddr::new(0x0857_b000).unwrap(),
        brk_limit: PageAddr::new(0x0900_0000).unwrap(),
        budget: VmBudget {
            max_ranges: 64,
            max_committed_pages: PageCount::new(512),
            max_objects: 64,
            max_page_tables: 64,
        },
        exec_policy: ExecPolicy::RefuseAnonExec,
    };
    MemoryLedger::new(config).unwrap()
}

struct Harness {
    tree: FixtureTree,
    state: GuestState,
    mem: SparseGuestMemory,
    ledger: MemoryLedger,
    vm: TestVm,
    stdout: BoundedSink,
    stderr: BoundedSink,
}

impl Harness {
    fn from_recipe(recipe_bytes: &[u8]) -> Self {
        let recipe = FixtureRecipe::parse(recipe_bytes).unwrap();
        let tree = FixtureTree::from_recipe(&recipe).unwrap();
        let mut cfg = GuestConfig::new(tree.initial_cwd());
        cfg.tid = NonZeroU32::new(1901).unwrap();
        let state = GuestState::new(cfg).unwrap();
        let mut mem = SparseGuestMemory::new();
        // Scratch data pages at 0x0052_0000..0x0052_8000 for paths/strings/buffers.
        for p in 0..8 {
            mem.map_page(0x0052_0000 + p * PAGE_SIZE, NativePermissions::ReadWrite);
        }
        Self {
            tree,
            state,
            mem,
            ledger: default_ledger(),
            vm: TestVm::new(),
            stdout: BoundedSink::new(16_384),
            stderr: BoundedSink::new(16_384),
        }
    }

    fn syscall(&mut self, regs: SyscallRegs) -> CallOutcome {
        self.syscall_with_abi(SyscallAbi::Syscall, regs)
    }

    fn syscall_with_abi(&mut self, abi: SyscallAbi, regs: SyscallRegs) -> CallOutcome {
        let call = decode_syscall(abi, regs);
        let mut ctx = CallContext {
            files: &self.tree,
            memory: &mut self.mem,
            ledger: &mut self.ledger,
            vm: &mut self.vm,
            stdout: &mut self.stdout,
            stderr: &mut self.stderr,
        };
        let out = dispatch_syscall(&mut self.state, call, &mut ctx);
        sync_effects(&mut self.vm, &mut self.mem);
        out
    }

    fn ret(&mut self, regs: SyscallRegs) -> u64 {
        match self.syscall(regs) {
            CallOutcome::Return { rax, .. } => rax,
            other @ (CallOutcome::Exit { .. }
            | CallOutcome::TargetEnded
            | CallOutcome::Abort(_)) => panic!("expected Return, got {other:?}"),
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[test]
fn wire_records_match_x86_64_linux_layouts_and_zero_padding() {
    let dirty_stat = LinuxStat {
        st_dev: 0x19,
        st_ino: 840,
        st_nlink: 1,
        st_mode: S_IFREG | 0o644,
        st_uid: 0,
        st_gid: 0,
        pad0: 0xdead_beef,
        st_rdev: 0,
        st_size: 23,
        st_blksize: 4096,
        st_blocks: 8,
        st_atime: 100,
        st_atime_nsec: 200,
        st_mtime: 300,
        st_mtime_nsec: 400,
        st_ctime: 500,
        st_ctime_nsec: 600,
        unused: [1, 2, 3],
    };
    let bytes = dirty_stat.encode();
    assert_eq!(bytes.len(), 144);
    assert_eq!(&bytes[36..40], &[0, 0, 0, 0]);
    assert_eq!(&bytes[120..144], &[0; 24]);
    let decoded = LinuxStat::decode(&bytes);
    assert_eq!(decoded.st_nlink, 1);
    assert_eq!(decoded.st_mode, S_IFREG | 0o644);
    assert_eq!(decoded.st_size, 23);
    assert_eq!(decoded.st_blocks, 8);
    assert_eq!(decoded.pad0, 0);
    assert_eq!(decoded.unused, [0, 0, 0]);

    // Exact 80-byte linux_dirent64 sequence observed in BusyBox ls on /fixtures:
    // "." (24) + ".." (24) + "hello.txt" (32) = 80 bytes with zeroed padding.
    let mut buf = [0xffu8; 96];
    let n1 = LinuxDirent64 {
        d_ino: 837,
        d_off: 1,
        d_type: DT_DIR,
    }
    .encode_into(b".", &mut buf[0..])
    .unwrap();
    let n2 = LinuxDirent64 {
        d_ino: 835,
        d_off: 2,
        d_type: DT_DIR,
    }
    .encode_into(b"..", &mut buf[n1..])
    .unwrap();
    let n3 = LinuxDirent64 {
        d_ino: 840,
        d_off: 3,
        d_type: DT_REG,
    }
    .encode_into(b"hello.txt", &mut buf[n1 + n2..])
    .unwrap();
    assert_eq!((n1, n2, n3), (24, 24, 32));
    assert_eq!(n1 + n2 + n3, 80);
    // Check NUL terminators and zeroed alignment padding.
    assert_eq!(&buf[19..24], b".\0\0\0\0");
    assert_eq!(&buf[24 + 19..48], b"..\0\0\0");
    assert_eq!(&buf[48 + 19..80], b"hello.txt\0\0\0\0");
    assert_eq!(u16::from_le_bytes([buf[16], buf[17]]), 24);
    assert_eq!(u16::from_le_bytes([buf[40], buf[41]]), 24);
    assert_eq!(u16::from_le_bytes([buf[64], buf[65]]), 32);

    // Reject NUL inside dirent name.
    assert_eq!(
        LinuxDirent64 {
            d_ino: 1,
            d_off: 1,
            d_type: DT_REG,
        }
        .encode_into(b"a\0b", &mut buf),
        None
    );

    let iov = LinuxIovec {
        base: 0x0052_1234,
        len: 9,
    };
    assert_eq!(LinuxIovec::decode(&iov.encode()), iov);
}

#[test]
fn replays_four_busybox_applets_and_write_exit_probe_matching_expected_frames() {
    // 1. echo axiom (10 calls) -> stdout 6178696f6d0a, stderr empty, exit 0.
    {
        let mut h = Harness::from_recipe(APPLETS_RECIPE);
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::ARCH_PRCTL,
                rdi: ARCH_SET_FS as u64,
                rsi: 0x0052_2278,
                ..Default::default()
            }),
            CallOutcome::Return {
                rax: 0,
                fs_base: Some(0x0052_2278)
            }
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::SET_TID_ADDRESS,
                rdi: 0x0052_2bf8,
                ..Default::default()
            }),
            1901
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::GETUID,
                ..Default::default()
            }),
            0
        );
        let old_brk = h.ret(SyscallRegs {
            number: nr::BRK,
            rdi: 0,
            ..Default::default()
        });
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::BRK,
                rdi: old_brk + 8192,
                ..Default::default()
            }),
            old_brk + 8192
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::MMAP,
                rdi: old_brk,
                rsi: 4096,
                rdx: PROT_NONE,
                r10: MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS,
                r8: u64::MAX,
                r9: 0,
            }),
            old_brk
        );
        let buf = h.ret(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ | PROT_WRITE,
            r10: MAP_PRIVATE | MAP_ANONYMOUS,
            r8: u64::MAX,
            r9: 0,
        });
        h.mem.write_raw(buf, b"axiom\n");
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::WRITE,
                rdi: 1,
                rsi: buf,
                rdx: 6,
                ..Default::default()
            }),
            6
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::MUNMAP,
                rdi: buf,
                rsi: 4096,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT_GROUP,
                rdi: 0,
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(0),
                group: true
            }
        );
        assert_eq!(hex_encode(h.stdout.bytes()), "6178696f6d0a");
        assert!(h.stderr.bytes().is_empty());
    }

    // 2. ls -1 /fixtures (21 calls) -> stdout 68656c6c6f2e7478740a, stderr empty, exit 0.
    {
        let mut h = Harness::from_recipe(APPLETS_RECIPE);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::ARCH_PRCTL,
                rdi: ARCH_SET_FS as u64,
                rsi: 0x0052_2278,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::SET_TID_ADDRESS,
                rdi: 0x0052_2bf8,
                ..Default::default()
            }),
            1901
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::GETUID,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::IOCTL,
                rdi: 0,
                rsi: u64::from(TIOCGWINSZ),
                rdx: 0x0052_0100,
                ..Default::default()
            }),
            Errno::Enotty.as_syscall_return()
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::IOCTL,
                rdi: 1,
                rsi: u64::from(TIOCGWINSZ),
                rdx: 0x0052_0140,
                ..Default::default()
            }),
            Errno::Enotty.as_syscall_return()
        );
        let old_brk = h.ret(SyscallRegs {
            number: nr::BRK,
            rdi: 0,
            ..Default::default()
        });
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::BRK,
                rdi: old_brk + 8192,
                ..Default::default()
            }),
            old_brk + 8192
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::MMAP,
                rdi: old_brk,
                rsi: 4096,
                rdx: PROT_NONE,
                r10: MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS,
                r8: u64::MAX,
                r9: 0,
            }),
            old_brk
        );
        let scratch_map = h.ret(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ | PROT_WRITE,
            r10: MAP_PRIVATE | MAP_ANONYMOUS,
            r8: u64::MAX,
            r9: 0,
        });
        assert_ne!(scratch_map, 0);
        let fixtures_path = 0x0052_0200;
        let stat_buf = 0x0052_0300;
        h.mem.write_cstr(fixtures_path, b"/fixtures");
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::STAT,
                rdi: fixtures_path,
                rsi: stat_buf,
                ..Default::default()
            }),
            0
        );
        let st = LinuxStat::decode(
            &h.mem
                .read_raw(stat_buf, LinuxStat::SIZE)
                .try_into()
                .unwrap(),
        );
        assert_eq!(st.st_mode, S_IFDIR | 0o755);
        assert_eq!(st.st_nlink, 2);
        assert_eq!(st.st_uid, 0);
        assert_eq!(st.st_gid, 0);

        let dir_fd = h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: fixtures_path,
            rsi: u64::from(O_RDONLY | O_LARGEFILE | O_CLOEXEC | O_DIRECTORY),
            ..Default::default()
        });
        assert_eq!(dir_fd, 3);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::FCNTL,
                rdi: dir_fd,
                rsi: F_SETFD as u64,
                rdx: FD_CLOEXEC,
                ..Default::default()
            }),
            0
        );
        let dir_buf = h.ret(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 8192,
            rdx: PROT_READ | PROT_WRITE,
            r10: MAP_PRIVATE | MAP_ANONYMOUS,
            r8: u64::MAX,
            r9: 0,
        });
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::GETDENTS64,
                rdi: dir_fd,
                rsi: dir_buf,
                rdx: 2048,
                ..Default::default()
            }),
            80
        );
        let raw_dents = h.mem.read_raw(dir_buf, 80);
        assert_eq!(&raw_dents[48 + 19..48 + 28], b"hello.txt");

        let hello_path = 0x0052_0400;
        h.mem.write_cstr(hello_path, b"/fixtures/hello.txt");
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::LSTAT,
                rdi: hello_path,
                rsi: stat_buf,
                ..Default::default()
            }),
            0
        );
        let st_hello = LinuxStat::decode(
            &h.mem
                .read_raw(stat_buf, LinuxStat::SIZE)
                .try_into()
                .unwrap(),
        );
        assert_eq!(st_hello.st_mode, S_IFREG | 0o644);
        assert_eq!(st_hello.st_size, 23);
        assert_eq!(st_hello.st_blocks, 8);

        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::GETDENTS64,
                rdi: dir_fd,
                rsi: dir_buf,
                rdx: 2048,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::CLOSE,
                rdi: dir_fd,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::MUNMAP,
                rdi: dir_buf,
                rsi: 8192,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::IOCTL,
                rdi: 1,
                rsi: u64::from(TIOCGWINSZ),
                rdx: 0x0052_0180,
                ..Default::default()
            }),
            Errno::Enotty.as_syscall_return()
        );
        let s1 = 0x0052_0500;
        let s2 = 0x0052_0520;
        let iov = 0x0052_0600;
        h.mem.write_raw(s1, b"hello.txt");
        h.mem.write_raw(s2, b"\n");
        h.mem
            .write_raw(iov, &LinuxIovec { base: s1, len: 9 }.encode());
        h.mem
            .write_raw(iov + 16, &LinuxIovec { base: s2, len: 1 }.encode());
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::WRITEV,
                rdi: 1,
                rsi: iov,
                rdx: 2,
                ..Default::default()
            }),
            10
        );
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT_GROUP,
                rdi: 0,
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(0),
                group: true
            }
        );
        assert_eq!(hex_encode(h.stdout.bytes()), "68656c6c6f2e7478740a");
        assert!(h.stderr.bytes().is_empty());
    }

    // 3. cat /fixtures/hello.txt /dev/null (12 calls) -> stdout 23 bytes, exit 0.
    {
        let mut h = Harness::from_recipe(APPLETS_RECIPE);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::ARCH_PRCTL,
                rdi: ARCH_SET_FS as u64,
                rsi: 0x0052_2278,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::SET_TID_ADDRESS,
                rdi: 0x0052_2bf8,
                ..Default::default()
            }),
            1901
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::GETUID,
                ..Default::default()
            }),
            0
        );
        let p_hello = 0x0052_0200;
        let p_null = 0x0052_0300;
        h.mem.write_cstr(p_hello, b"/fixtures/hello.txt");
        h.mem.write_cstr(p_null, b"/dev/null");
        let fd = h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: p_hello,
            rsi: u64::from(O_RDONLY | O_LARGEFILE),
            ..Default::default()
        });
        assert_eq!(fd, 3);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::SENDFILE,
                rdi: 1,
                rsi: fd,
                rdx: 0,
                r10: 16_777_216,
                ..Default::default()
            }),
            23
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::SENDFILE,
                rdi: 1,
                rsi: fd,
                rdx: 0,
                r10: 16_777_216,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::CLOSE,
                rdi: fd,
                ..Default::default()
            }),
            0
        );
        let null_fd = h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: p_null,
            rsi: u64::from(O_RDONLY | O_LARGEFILE),
            ..Default::default()
        });
        assert_eq!(null_fd, 3);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::SENDFILE,
                rdi: 1,
                rsi: null_fd,
                rdx: 0,
                r10: 16_777_216,
                ..Default::default()
            }),
            Errno::Einval.as_syscall_return()
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::READ,
                rdi: null_fd,
                rsi: 0x0052_1000,
                rdx: 4096,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::CLOSE,
                rdi: null_fd,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT_GROUP,
                rdi: 0,
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(0),
                group: true
            }
        );
        assert_eq!(
            hex_encode(h.stdout.bytes()),
            "68656c6c6f2066726f6d2074686520666978747572650a"
        );
        assert!(h.stderr.bytes().is_empty());
    }

    // 4. cat /fixtures/missing (6 calls) -> stderr 63 bytes, exit 1.
    {
        let mut h = Harness::from_recipe(APPLETS_RECIPE);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::ARCH_PRCTL,
                rdi: ARCH_SET_FS as u64,
                rsi: 0x0052_2278,
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::SET_TID_ADDRESS,
                rdi: 0x0052_2bf8,
                ..Default::default()
            }),
            1901
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::GETUID,
                ..Default::default()
            }),
            0
        );
        let p_missing = 0x0052_0200;
        let msg_ptr = 0x0052_0300;
        let msg = b"cat: can't open '/fixtures/missing': No such file or directory\n";
        h.mem.write_cstr(p_missing, b"/fixtures/missing");
        h.mem.write_raw(msg_ptr, msg);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::OPEN,
                rdi: p_missing,
                rsi: u64::from(O_RDONLY | O_LARGEFILE),
                ..Default::default()
            }),
            Errno::Enoent.as_syscall_return()
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::WRITE,
                rdi: 2,
                rsi: msg_ptr,
                rdx: msg.len() as u64,
                ..Default::default()
            }),
            63
        );
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT_GROUP,
                rdi: 1,
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(1),
                group: true
            }
        );
        assert!(h.stdout.bytes().is_empty());
        assert_eq!(
            hex_encode(h.stderr.bytes()),
            "6361743a2063616e2774206f70656e20272f66697874757265732f6d697373696e67273a204e6f20737563682066696c65206f72206469726563746f72790a"
        );
    }

    // 5. Owned write-exit probe: write stdout + raw exit(37).
    {
        let mut h = Harness::from_recipe(APPLETS_RECIPE);
        let msg = b"axiom probe\n";
        h.mem.write_raw(0x0052_0100, msg);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::WRITE,
                rdi: 1,
                rsi: 0x0052_0100,
                rdx: msg.len() as u64,
                ..Default::default()
            }),
            12
        );
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT,
                rdi: 0x100 + 37,
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(37),
                group: false
            }
        );
        assert_eq!(h.stdout.bytes(), b"axiom probe\n");
    }
}

#[test]
fn decodes_abi_and_widths_and_refuses_int80_x32_and_unknown_numbers() {
    let mut h = Harness::from_recipe(APPLETS_RECIPE);

    // int 0x80 and x32 bit decode as UnsupportedAbi; unassigned x86-64 decode as Unknown; all return ENOSYS.
    for (abi, num, is_unsupported_abi) in [
        (SyscallAbi::Int80, nr::GETUID, true),
        (SyscallAbi::Int80, nr::EXIT_GROUP, true),
        (SyscallAbi::Other(7), nr::WRITE, true),
        (SyscallAbi::Syscall, X32_SYSCALL_BIT | nr::GETUID, true),
        (SyscallAbi::Syscall, X32_SYSCALL_BIT | nr::WRITE, true),
        (SyscallAbi::Syscall, 56, false),  // clone
        (SyscallAbi::Syscall, 57, false),  // fork
        (SyscallAbi::Syscall, 59, false),  // execve
        (SyscallAbi::Syscall, 202, false), // futex
    ] {
        let regs = SyscallRegs {
            number: num,
            ..Default::default()
        };
        let expected_call = if is_unsupported_abi {
            LinuxCall::UnsupportedAbi { abi, number: num }
        } else {
            LinuxCall::Unknown(num)
        };
        assert_eq!(decode_syscall(abi, regs), expected_call);
        assert_eq!(
            h.syscall_with_abi(abi, regs),
            CallOutcome::Return {
                rax: Errno::Enosys.as_syscall_return(),
                fs_base: None
            }
        );
    }

    // Registers conversion preserves x86-64 syscall registers.
    let regs = Registers {
        rax: nr::WRITE,
        rdi: 0xdead_beef_0000_0001, // upper 32 bits ignored for int fd
        rsi: 0x0052_0000,
        rdx: 2,
        ..Default::default()
    };
    assert_eq!(
        decode_syscall(SyscallAbi::Syscall, SyscallRegs::from(&regs)),
        LinuxCall::Write {
            fd: 1,
            buf: GuestAddr::new(0x0052_0000),
            count: 2
        }
    );
    h.mem.write_raw(0x0052_0000, b"hi");
    assert_eq!(h.ret(SyscallRegs::from(&regs)), 2);
    assert_eq!(h.stdout.bytes(), b"hi");

    // Low-32 -1 (0x0000_0000_ffff_ffff) decodes as fd = -1 -> EBADF.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::CLOSE,
            rdi: 0x0000_0000_ffff_ffff,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
}

#[test]
fn covers_every_first_call_error_precedence_and_edge_behavior() {
    let mut h = Harness::from_recipe(APPLETS_RECIPE);

    // arch_prctl: ARCH_SET_FS valid (0 and below limit), EPERM at/above limit, ARCH_GET_FS + EFAULT, EINVAL.
    let limit = h.ledger.bounds().end().raw();
    assert_eq!(
        h.syscall(SyscallRegs {
            number: nr::ARCH_PRCTL,
            rdi: ARCH_SET_FS as u64,
            rsi: 0x0052_1111,
            ..Default::default()
        }),
        CallOutcome::Return {
            rax: 0,
            fs_base: Some(0x0052_1111)
        }
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::ARCH_PRCTL,
            rdi: ARCH_GET_FS as u64,
            rsi: 0x0052_0000,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        u64::from_le_bytes(h.mem.read_raw(0x0052_0000, 8).try_into().unwrap()),
        0x0052_1111
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::ARCH_PRCTL,
            rdi: ARCH_SET_FS as u64,
            rsi: limit,
            ..Default::default()
        }),
        Errno::Eperm.as_syscall_return()
    );
    assert_eq!(h.state.fs_base(), 0x0052_1111);
    assert_eq!(
        h.syscall(SyscallRegs {
            number: nr::ARCH_PRCTL,
            rdi: ARCH_SET_FS as u64,
            rsi: 0,
            ..Default::default()
        }),
        CallOutcome::Return {
            rax: 0,
            fs_base: Some(0)
        }
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::ARCH_PRCTL,
            rdi: ARCH_GET_FS as u64,
            rsi: 0x0001_0000, // unmapped
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::ARCH_PRCTL,
            rdi: 0x1001, // ARCH_SET_GS unsupported
            rsi: 0,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );

    // set_tid_address stores bad pointer without dereferencing.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SET_TID_ADDRESS,
            rdi: 0xdead_beef,
            ..Default::default()
        }),
        1901
    );
    assert_eq!(h.state.clear_child_tid(), GuestAddr::new(0xdead_beef));

    // open path resolution, rooted .., trailing slashes, flags, and error precedence.
    let p = 0x0052_0100;
    let check_open = |h: &mut Harness, path: &[u8], flags: u32| -> u64 {
        h.mem.write_cstr(p, path);
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: p,
            rsi: u64::from(flags),
            ..Default::default()
        })
    };

    assert_eq!(
        check_open(&mut h, b"", O_RDONLY),
        Errno::Enoent.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/missing/../fixtures", O_RDONLY),
        Errno::Enoent.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/hello.txt/..", O_RDONLY),
        Errno::Enotdir.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/hello.txt/", O_RDONLY | O_CREAT | O_EXCL),
        Errno::Enotdir.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/hello.txt", O_RDONLY | O_CREAT | O_EXCL),
        Errno::Eexist.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/hello.txt", O_WRONLY | O_DIRECTORY),
        Errno::Enotdir.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/hello.txt", O_WRONLY),
        Errno::Erofs.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/hello.txt", O_RDONLY | O_TRUNC),
        Errno::Erofs.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/newfile", O_CREAT | O_WRONLY),
        Errno::Erofs.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/newdir/", O_CREAT | O_WRONLY),
        Errno::Eisdir.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/missing/newfile", O_CREAT | O_WRONLY),
        Errno::Enoent.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures", O_WRONLY),
        Errno::Eisdir.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures", O_RDONLY | O_TRUNC),
        Errno::Eisdir.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/dev/null", O_DIRECTORY),
        Errno::Enotdir.as_syscall_return()
    );

    // Rooted .. and inert flags succeed.
    let fd_root_dotdot = check_open(
        &mut h,
        b"/../../fixtures//./hello.txt",
        O_RDONLY | O_LARGEFILE | O_NOCTTY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
    );
    assert_eq!(fd_root_dotdot, 3);
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: 3,
            rsi: F_GETFD as u64,
            ..Default::default()
        }),
        FD_CLOEXEC
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: 3,
            rsi: F_SETFD as u64,
            rdx: 0,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: 3,
            rsi: F_GETFD as u64,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: 3,
            rsi: 99,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: 99,
            rsi: F_GETFD as u64,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );

    // Open /dev/null writable and /fixtures directory.
    let null_wr = check_open(&mut h, b"/dev/null", O_WRONLY | O_TRUNC);
    assert_eq!(null_wr, 4);
    let dir_fd = check_open(&mut h, b"/fixtures/", O_RDONLY | O_DIRECTORY);
    assert_eq!(dir_fd, 5);

    // Zero-length I/O checks fd, mode, and EISDIR with zero guest copies.
    let before_in = h.mem.copy_in_calls;
    let before_out = h.mem.copy_out_calls;
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: dir_fd,
            rsi: 0x0001_0000,
            rdx: 0,
            ..Default::default()
        }),
        Errno::Eisdir.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: 3,
            rsi: 0x0001_0000,
            rdx: 0,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: 1,
            rsi: 0x0052_0000,
            rdx: 0,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITE,
            rdi: null_wr,
            rsi: 0x0001_0000,
            rdx: 0,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITE,
            rdi: 0,
            rsi: 0x0052_0000,
            rdx: 0,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: u64::MAX,
            rsi: 0,
            rdx: u64::MAX,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: null_wr,
            rsi: 0x0001_0000,
            rdx: 0,
            ..Default::default()
        }),
        0
    );
    assert_eq!(h.mem.copy_in_calls, before_in);
    assert_eq!(h.mem.copy_out_calls, before_out);

    // Linux edge-trace checks on writev: negative iov_len -> EINVAL, 2 GiB to null -> 0x7ffff000.
    let iov = 0x0052_0800;
    h.mem.write_raw(
        iov,
        &LinuxIovec {
            base: 1,
            len: u64::MAX,
        }
        .encode(),
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: null_wr,
            rsi: iov,
            rdx: 1,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    // Aggregate > SSIZE_MAX -> EINVAL (writes zero bytes even though first iovec is valid).
    h.mem.write_raw(0x0052_0900, b"nope");
    h.mem.write_raw(
        iov,
        &LinuxIovec {
            base: 0x0052_0900,
            len: 4,
        }
        .encode(),
    );
    h.mem.write_raw(
        iov + 16,
        &LinuxIovec {
            base: 0x0052_0900,
            len: SSIZE_MAX,
        }
        .encode(),
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: 1,
            rsi: iov,
            rdx: 2,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    assert!(h.stdout.bytes().is_empty());

    // 2 GiB writev to /dev/null with unmapped base 0x1 clamps to MAX_RW_COUNT (0x7ffff000).
    h.mem.write_raw(
        iov,
        &LinuxIovec {
            base: 1,
            len: 0x8000_0000,
        }
        .encode(),
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: null_wr,
            rsi: iov,
            rdx: 1,
            ..Default::default()
        }),
        MAX_RW_COUNT
    );

    // Zero-length vector with bad base 0x1 skipped before valid second vector on stdout.
    h.mem.write_raw(0x0052_0900, b"ok");
    h.mem
        .write_raw(iov, &LinuxIovec { base: 1, len: 0 }.encode());
    h.mem.write_raw(
        iov + 16,
        &LinuxIovec {
            base: 0x0052_0900,
            len: 2,
        }
        .encode(),
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: 1,
            rsi: iov,
            rdx: 2,
            ..Default::default()
        }),
        2
    );
    assert_eq!(h.stdout.bytes(), b"ok");

    // stat error order: missing path gives ENOENT before bad statbuf EFAULT; bad path gives EFAULT.
    h.mem.write_cstr(p, b"/fixtures/nope");
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::STAT,
            rdi: p,
            rsi: 0x0001_0000, // unmapped statbuf
            ..Default::default()
        }),
        Errno::Enoent.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::STAT,
            rdi: 0x0001_0000,
            rsi: 0x0052_0000,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    // stat /dev/null checks S_IFCHR and makedev(1, 3).
    h.mem.write_cstr(p, b"/dev/null");
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::STAT,
            rdi: p,
            rsi: 0x0052_0a00,
            ..Default::default()
        }),
        0
    );
    let st_null = LinuxStat::decode(
        &h.mem
            .read_raw(0x0052_0a00, LinuxStat::SIZE)
            .try_into()
            .unwrap(),
    );
    assert_eq!(st_null.st_mode, S_IFCHR | 0o666);
    assert_eq!(st_null.st_rdev, NULL_DEVICE_RDEV);

    // sendfile error precedence: EBADF beats explicit-offset EINVAL; O_APPEND -> EINVAL; dir -> EINVAL.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 1,
            rsi: 99,
            rdx: 0x0052_0000,
            r10: 10,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 0,
            rsi: 3,
            rdx: 0,
            r10: 10,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 1,
            rsi: 3,
            rdx: 0x0052_0000,
            r10: 10,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 1,
            rsi: dir_fd,
            rdx: 0,
            r10: 10,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    let null_append = check_open(&mut h, b"/dev/null", O_WRONLY | O_APPEND);
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: null_append,
            rsi: 3,
            rdx: 0,
            r10: 10,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );

    // getdents64 errors: EBADF, ENOTDIR, EINVAL (too small beats EFAULT).
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: 99,
            rsi: 0x0052_0000,
            rdx: 2048,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: 3,
            rsi: 0x0052_0000,
            rdx: 2048,
            ..Default::default()
        }),
        Errno::Enotdir.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: dir_fd,
            rsi: 0x0001_0000, // unmapped, but count 16 is too small for first 24-byte entry
            rdx: 16,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );

    // ioctl on bad fd -> EBADF.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::IOCTL,
            rdi: 99,
            rsi: u64::from(TIOCGWINSZ),
            rdx: 0,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );

    // File-backed mmap: unreadable/bad fd -> EBADF; readable fixture fd -> ENODEV.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ,
            r10: MAP_PRIVATE,
            r8: 99,
            r9: 0,
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ,
            r10: MAP_PRIVATE,
            r8: 1, // write-only stdout
            r9: 0,
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ,
            r10: MAP_PRIVATE,
            r8: 3, // readable /fixtures/hello.txt
            r9: 0,
        }),
        Errno::Enodev.as_syscall_return()
    );
}

#[test]
fn partial_transfers_stop_cleanly_at_missing_pages_and_commit_only_transferred_bytes() {
    // Build a 6,000-byte regular file via exe_bytes on /bin/busybox so reads span 3 pages.
    let recipe = FixtureRecipe::parse(APPLETS_RECIPE).unwrap();
    let payload: Vec<u8> = (0..6_000usize)
        .map(|i| u8::try_from((i * 31 + 7) & 0xff).unwrap())
        .collect();
    let tree = FixtureTree::from_recipe_with_exe(&recipe, &payload).unwrap();
    let state = GuestState::new(GuestConfig::new(tree.initial_cwd())).unwrap();
    let mut mem = SparseGuestMemory::new();
    // Map pages 0x0060_0000 and 0x0060_1000, leave 0x0060_2000 MISSING (hole).
    mem.map_page(0x0060_0000, NativePermissions::ReadWrite);
    mem.map_page(0x0060_1000, NativePermissions::ReadWrite);
    let mut h = Harness {
        tree,
        state,
        mem,
        ledger: default_ledger(),
        vm: TestVm::new(),
        stdout: BoundedSink::new(16_384),
        stderr: BoundedSink::new(16_384),
    };

    // Path near end of page 0x0060_1000 with 0x0060_2000 unmapped succeeds without faulting.
    let path_addr = 0x0060_1ff0;
    h.mem.write_cstr(path_addr, b"/bin/busybox");
    let fd = h.ret(SyscallRegs {
        number: nr::OPEN,
        rdi: path_addr,
        rsi: u64::from(O_RDONLY),
        ..Default::default()
    });
    assert_eq!(fd, 3);

    // read 5,000 bytes starting at 0x0060_0ff0: 16 bytes on page 0 + 4,096 on page 1 = 4,112!
    let n = h.ret(SyscallRegs {
        number: nr::READ,
        rdi: fd,
        rsi: 0x0060_0ff0,
        rdx: 5_000,
        ..Default::default()
    });
    assert_eq!(n, 4_112);
    assert_eq!(h.mem.read_raw(0x0060_0ff0, 4_112), payload[..4_112]);
    assert_eq!(h.state.fds().get(3).unwrap().1.offset, 4_112);

    // Next read directly into missing page 0x0060_2000 -> EFAULT, offset unchanged.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: fd,
            rsi: 0x0060_2000,
            rdx: 100,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(h.state.fds().get(3).unwrap().1.offset, 4_112);

    // write 5,000 bytes starting at 0x0060_0ff0 -> commits exactly 4,112 bytes to stdout.
    let written = h.ret(SyscallRegs {
        number: nr::WRITE,
        rdi: 1,
        rsi: 0x0060_0ff0,
        rdx: 5_000,
        ..Default::default()
    });
    assert_eq!(written, 4_112);
    assert_eq!(h.stdout.bytes(), &payload[..4_112]);

    // writev: vec 0 valid 8 bytes, vec 1 spans mapped->missing (16 bytes left), vec 2 valid (unreached).
    h.stdout = BoundedSink::new(16_384);
    let iov = 0x0060_0100;
    h.mem.write_raw(0x0060_0200, b"12345678");
    h.mem.write_raw(0x0060_1ff0, b"abcdefghijklmnop");
    h.mem.write_raw(0x0060_0300, b"NEVER");
    h.mem.write_raw(
        iov,
        &LinuxIovec {
            base: 0x0060_0200,
            len: 8,
        }
        .encode(),
    );
    h.mem.write_raw(
        iov + 16,
        &LinuxIovec {
            base: 0x0060_1ff0,
            len: 32,
        }
        .encode(),
    );
    h.mem.write_raw(
        iov + 32,
        &LinuxIovec {
            base: 0x0060_0300,
            len: 5,
        }
        .encode(),
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: 1,
            rsi: iov,
            rdx: 3,
            ..Default::default()
        }),
        24
    );
    assert_eq!(h.stdout.bytes(), b"12345678abcdefghijklmnop");

    // getdents64 at 0x0060_1fe0 (32 bytes left before hole): entry 0 "." (24 B) fits,
    // entry 1 ".." (24 B) crosses hole -> commits 24 bytes, advances cursor to 1!
    h.mem.write_cstr(0x0060_0400, b"/fixtures");
    let dir_fd = h.ret(SyscallRegs {
        number: nr::OPEN,
        rdi: 0x0060_0400,
        rsi: u64::from(O_RDONLY | O_DIRECTORY),
        ..Default::default()
    });
    assert_eq!(dir_fd, 4);
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: dir_fd,
            rsi: 0x0060_1fe0,
            rdx: 2048,
            ..Default::default()
        }),
        24
    );
    assert_eq!(h.state.fds().get(4).unwrap().1.dir_cursor, 1);
    assert_eq!(&h.mem.read_raw(0x0060_1fe0, 24)[19..24], b".\0\0\0\0");
    // Remaining two entries (".." + "hello.txt" = 56 bytes) read cleanly into mapped page.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: dir_fd,
            rsi: 0x0060_0500,
            rdx: 2048,
            ..Default::default()
        }),
        56
    );
    assert_eq!(h.state.fds().get(4).unwrap().1.dir_cursor, 3);
}

#[test]
fn enforces_table_limits_and_distinguishes_target_ended_from_abort() {
    // FdTable limits: EMFILE when slots full, ENFILE when descriptions < slots, EINVAL < 3.
    assert_eq!(FdTable::new_stdio(2, 3).unwrap_err(), Errno::Einval);
    assert_eq!(FdTable::new_stdio(3, 2).unwrap_err(), Errno::Einval);

    let recipe = FixtureRecipe::parse(APPLETS_RECIPE).unwrap();
    let tree = FixtureTree::from_recipe(&recipe).unwrap();

    // Test EMFILE at max_fds = 5 (3 stdio + 2 opened).
    let mut cfg = GuestConfig::new(tree.initial_cwd());
    cfg.max_fds = 5;
    cfg.max_open_files = 5;
    let mut h = Harness {
        tree: tree.clone(),
        state: GuestState::new(cfg).unwrap(),
        mem: SparseGuestMemory::new(),
        ledger: default_ledger(),
        vm: TestVm::new(),
        stdout: BoundedSink::new(10),
        stderr: BoundedSink::new(10),
    };
    h.mem.map_page(0x0052_0000, NativePermissions::ReadWrite);
    h.mem.write_cstr(0x0052_0000, b"/fixtures/hello.txt");
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0052_0000,
            ..Default::default()
        }),
        3
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0052_0000,
            ..Default::default()
        }),
        4
    );
    // Slot exhaustion beats missing-path ENOENT, while bad path EFAULT beats EMFILE.
    h.mem.write_cstr(0x0052_0100, b"/no-such-file");
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0052_0100,
            ..Default::default()
        }),
        Errno::Emfile.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0001_0000,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::CLOSE,
            rdi: 3,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0052_0000,
            ..Default::default()
        }),
        3
    );

    // BoundedSink cap (10 bytes): sendfile advances input offset by ONLY 10, next gives ENOSPC.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 1,
            rsi: 3,
            rdx: 0,
            r10: 100,
            ..Default::default()
        }),
        10
    );
    assert_eq!(h.stdout.bytes(), b"hello from");
    assert_eq!(h.state.fds().get(3).unwrap().1.offset, 10);
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 1,
            rsi: 3,
            rdx: 0,
            r10: 100,
            ..Default::default()
        }),
        Errno::Enospc.as_syscall_return()
    );

    // ENFILE when open_files limit < max_fds.
    cfg.max_fds = 6;
    cfg.max_open_files = 4;
    h.state = GuestState::new(cfg).unwrap();
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0052_0000,
            ..Default::default()
        }),
        3
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0052_0000,
            ..Default::default()
        }),
        Errno::Enfile.as_syscall_return()
    );

    // UIO_MAXIOV (1,024) fits in at most 2 guest copies; 1,025 gives EINVAL.
    let mut h2 = Harness::from_recipe(APPLETS_RECIPE);
    for p in 0..5 {
        h2.mem
            .map_page(0x0070_0000 + p * PAGE_SIZE, NativePermissions::ReadWrite);
    }
    for i in 0..UIO_MAXIOV {
        h2.mem.write_raw(
            0x0070_0000 + (i * LinuxIovec::SIZE) as u64,
            &LinuxIovec { base: 0, len: 0 }.encode(),
        );
    }
    let before = h2.mem.copy_in_calls;
    assert_eq!(
        h2.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: 1,
            rsi: 0x0070_0000,
            rdx: UIO_MAXIOV as u64,
            ..Default::default()
        }),
        0
    );
    assert_eq!(h2.mem.copy_in_calls - before, 2);
    assert_eq!(
        h2.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: 1,
            rsi: 0x0070_0000,
            rdx: (UIO_MAXIOV + 1) as u64,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );

    // PATH_MAX (4,096 without NUL -> ENAMETOOLONG) and NAME_MAX (256 -> ENAMETOOLONG).
    h2.mem.write_raw(0x0070_0000, &vec![b'a'; PATH_MAX]);
    assert_eq!(
        h2.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0070_0000,
            ..Default::default()
        }),
        Errno::Enametoolong.as_syscall_return()
    );
    let mut long_name = vec![b'/'];
    long_name.extend(vec![b'x'; NAME_MAX + 1]);
    h2.mem.write_cstr(0x0070_0000, &long_name);
    assert_eq!(
        h2.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0070_0000,
            ..Default::default()
        }),
        Errno::Enametoolong.as_syscall_return()
    );

    // TargetEnded vs Abort(CopyBroken) vs Abort(LedgerBroken).
    h2.mem.inject_error = Some(GuestCopyError::TargetEnded);
    assert_eq!(
        h2.syscall(SyscallRegs {
            number: nr::WRITE,
            rdi: 1,
            rsi: 0x0052_0000,
            rdx: 4,
            ..Default::default()
        }),
        CallOutcome::TargetEnded
    );
    h2.mem.inject_error = Some(GuestCopyError::CopyBroken);
    assert_eq!(
        h2.syscall(SyscallRegs {
            number: nr::WRITE,
            rdi: 1,
            rsi: 0x0052_0000,
            rdx: 4,
            ..Default::default()
        }),
        CallOutcome::Abort(AbortReason::CopyBroken)
    );
    h2.vm.inject_error = Some(VmExecError::LedgerBroken);
    assert_eq!(
        h2.syscall(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ | PROT_WRITE,
            r10: MAP_PRIVATE | MAP_ANONYMOUS,
            r8: u64::MAX,
            r9: 0,
        }),
        CallOutcome::Abort(AbortReason::LedgerBroken)
    );
    // Once ledger is closed as broken, subsequent VM calls stay Abort(LedgerBroken).
    assert_eq!(
        h2.syscall(SyscallRegs {
            number: nr::BRK,
            rdi: 0,
            ..Default::default()
        }),
        CallOutcome::Abort(AbortReason::LedgerBroken)
    );
    let mut h3 = Harness::from_recipe(APPLETS_RECIPE);
    h3.vm.inject_error = Some(VmExecError::TargetEnded);
    assert_eq!(
        h3.syscall(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ | PROT_WRITE,
            r10: MAP_PRIVATE | MAP_ANONYMOUS,
            r8: u64::MAX,
            r9: 0,
        }),
        CallOutcome::TargetEnded
    );
}

/// Simple deterministic PRNG for differential tests.
struct XorShift64(u64);
impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, upper: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(upper).unwrap()).unwrap()
    }
}

fn reg_i32(v: i32) -> u64 {
    u64::from(v.cast_unsigned())
}

fn as_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap()
}

#[derive(Clone)]
enum RefKind {
    Null {
        readable: bool,
        writable: bool,
    },
    Stdout,
    Stderr,
    File {
        data: Vec<u8>,
        offset: usize,
    },
    Dir {
        entries: Vec<(u64, u8, Vec<u8>)>,
        cursor: usize,
    },
}

/// Independent simple model for randomized differential testing of
/// `read`, `write`, `writev`, `sendfile`, and `getdents64`.
struct SimpleIoModel {
    fds: Vec<Option<RefKind>>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    sink_cap: usize,
    mem: SparseGuestMemory,
}

impl SimpleIoModel {
    fn read_byte_by_byte(&mut self, (fd, addr, count): (i32, u64, u64)) -> i64 {
        let Some(Some(entry)) = usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)) else {
            return Errno::Ebadf.negated();
        };
        let (data, offset) = match entry {
            RefKind::Null { readable: true, .. } => return 0,
            RefKind::Null {
                readable: false, ..
            }
            | RefKind::Stdout
            | RefKind::Stderr => {
                return Errno::Ebadf.negated();
            }
            RefKind::Dir { .. } => return Errno::Eisdir.negated(),
            RefKind::File { data, offset } => (data, offset),
        };
        if count == 0 || *offset >= data.len() {
            return 0;
        }
        let max = usize::try_from(count.min(MAX_RW_COUNT))
            .unwrap()
            .min(data.len() - *offset);
        let mut copied = 0usize;
        while copied < max {
            let Some(a) = addr.checked_add(copied as u64) else {
                break;
            };
            let page_rem = 4_096 - ((a & (PAGE_SIZE - 1)) as usize);
            let step = (max - copied).min(page_rem);
            if !self.mem.can_write(a, step) {
                break;
            }
            self.mem
                .write_raw(a, &data[*offset + copied..*offset + copied + step]);
            copied += step;
        }
        if copied == 0 {
            Errno::Efault.negated()
        } else {
            *offset += copied;
            as_i64(copied)
        }
    }

    fn write_byte_by_byte(&mut self, (fd, addr, count): (i32, u64, u64)) -> i64 {
        let Some(Some(entry)) = usize::try_from(fd).ok().and_then(|i| self.fds.get(i)) else {
            return Errno::Ebadf.negated();
        };
        let is_stdout = match entry {
            RefKind::Null { writable: true, .. } => {
                return count.min(MAX_RW_COUNT).cast_signed();
            }
            RefKind::Stdout => true,
            RefKind::Stderr => false,
            RefKind::Null {
                writable: false, ..
            }
            | RefKind::File { .. }
            | RefKind::Dir { .. } => {
                return Errno::Ebadf.negated();
            }
        };
        if count == 0 {
            return 0;
        }
        let cap = usize::try_from(count.min(MAX_RW_COUNT)).unwrap();
        let sink = if is_stdout {
            &mut self.stdout
        } else {
            &mut self.stderr
        };
        let mut copied = 0usize;
        while copied < cap {
            let Some(a) = addr.checked_add(copied as u64) else {
                break;
            };
            let page_rem = 4_096 - ((a & (PAGE_SIZE - 1)) as usize);
            let step = (cap - copied).min(page_rem);
            if !self.mem.can_read(a, step) {
                return if copied > 0 {
                    as_i64(copied)
                } else {
                    Errno::Efault.negated()
                };
            }
            let space = self.sink_cap.saturating_sub(sink.len());
            if space == 0 {
                return if copied > 0 {
                    as_i64(copied)
                } else {
                    Errno::Enospc.negated()
                };
            }
            let take = step.min(space);
            let chunk = self.mem.read_raw(a, take);
            sink.extend_from_slice(&chunk);
            copied += take;
            if take < step {
                break;
            }
        }
        as_i64(copied)
    }

    fn writev_simple(&mut self, (fd, iov_addr, iovcnt): (i32, u64, i32)) -> i64 {
        let Some(Some(entry)) = usize::try_from(fd).ok().and_then(|i| self.fds.get(i)) else {
            return Errno::Ebadf.negated();
        };
        let is_null = match entry {
            RefKind::Null { writable: true, .. } => true,
            RefKind::Stdout | RefKind::Stderr => false,
            RefKind::Null {
                writable: false, ..
            }
            | RefKind::File { .. }
            | RefKind::Dir { .. } => {
                return Errno::Ebadf.negated();
            }
        };
        let Ok(cnt) = usize::try_from(iovcnt) else {
            return Errno::Einval.negated();
        };
        if cnt > UIO_MAXIOV {
            return Errno::Einval.negated();
        }
        if cnt == 0 {
            return 0;
        }
        let total_bytes = cnt * LinuxIovec::SIZE;
        if !self.mem.can_read(iov_addr, total_bytes) {
            return Errno::Efault.negated();
        }
        let raw = self.mem.read_raw(iov_addr, total_bytes);
        let mut vecs = Vec::with_capacity(cnt);
        let mut agg = 0u64;
        let (chunks, _) = raw.as_chunks::<{ LinuxIovec::SIZE }>();
        for chunk in chunks {
            let v = LinuxIovec::decode(chunk);
            let Some(next) = agg.checked_add(v.len) else {
                return Errno::Einval.negated();
            };
            if v.len > SSIZE_MAX || next > SSIZE_MAX {
                return Errno::Einval.negated();
            }
            agg = next;
            vecs.push(v);
        }
        let mut rem = agg.min(MAX_RW_COUNT);
        if is_null {
            return rem.cast_signed();
        }
        let mut total = 0i64;
        for v in vecs {
            if rem == 0 {
                break;
            }
            if v.len == 0 {
                continue;
            }
            let piece = v.len.min(rem);
            let r = self.write_byte_by_byte((fd, v.base, piece));
            if r < 0 {
                return if total > 0 { total } else { r };
            }
            let r_u64 = u64::try_from(r).unwrap();
            total += r;
            rem -= r_u64;
            if r_u64 < piece {
                break;
            }
        }
        total
    }

    fn sendfile_simple(&mut self, (out_fd, in_fd, offset_ptr, count): (i32, i32, u64, u64)) -> i64 {
        let Some(Some(in_ref)) = usize::try_from(in_fd)
            .ok()
            .and_then(|i| self.fds.get(i))
            .cloned()
        else {
            return Errno::Ebadf.negated();
        };
        let in_readable = matches!(
            in_ref,
            RefKind::Null { readable: true, .. } | RefKind::File { .. } | RefKind::Dir { .. }
        );
        if !in_readable {
            return Errno::Ebadf.negated();
        }
        let Some(Some(out_ref)) = usize::try_from(out_fd)
            .ok()
            .and_then(|i| self.fds.get(i))
            .cloned()
        else {
            return Errno::Ebadf.negated();
        };
        let out_writable = matches!(
            out_ref,
            RefKind::Null { writable: true, .. } | RefKind::Stdout | RefKind::Stderr
        );
        if !out_writable {
            return Errno::Ebadf.negated();
        }
        if offset_ptr != 0 {
            return Errno::Einval.negated();
        }
        let RefKind::File { data, offset } = in_ref else {
            return Errno::Einval.negated();
        };
        if count == 0 || offset >= data.len() {
            return 0;
        }
        let want = usize::try_from(count.min(MAX_RW_COUNT))
            .unwrap()
            .min(data.len() - offset);
        let accepted = match out_ref {
            RefKind::Null { .. } => want,
            RefKind::Stdout => {
                let space = self.sink_cap - self.stdout.len();
                if space == 0 {
                    return Errno::Enospc.negated();
                }
                let take = want.min(space);
                self.stdout.extend_from_slice(&data[offset..offset + take]);
                take
            }
            RefKind::Stderr => {
                let space = self.sink_cap - self.stderr.len();
                if space == 0 {
                    return Errno::Enospc.negated();
                }
                let take = want.min(space);
                self.stderr.extend_from_slice(&data[offset..offset + take]);
                take
            }
            RefKind::File { .. } | RefKind::Dir { .. } => return Errno::Einval.negated(),
        };
        if let Some(Some(RefKind::File { offset: off, .. })) = usize::try_from(in_fd)
            .ok()
            .and_then(|i| self.fds.get_mut(i))
        {
            *off += accepted;
        }
        as_i64(accepted)
    }

    fn getdents64_simple(&mut self, (fd, mut addr, count): (i32, u64, u32)) -> i64 {
        let Some(Some(entry)) = usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)) else {
            return Errno::Ebadf.negated();
        };
        let RefKind::Dir { entries, cursor } = entry else {
            return Errno::Enotdir.negated();
        };
        let cap = count as usize;
        let mut written = 0usize;
        while *cursor < entries.len() {
            let (ino, dtype, ref name) = entries[*cursor];
            let rec_len = LinuxDirent64::record_len(name.len()).unwrap();
            if written + rec_len > cap {
                return if written == 0 {
                    Errno::Einval.negated()
                } else {
                    as_i64(written)
                };
            }
            let mut tmp = vec![0u8; rec_len];
            LinuxDirent64 {
                d_ino: ino,
                d_off: as_i64(*cursor + 1),
                d_type: dtype,
            }
            .encode_into(name, &mut tmp)
            .unwrap();
            if !self.mem.can_write(addr, rec_len) {
                return if written == 0 {
                    Errno::Efault.negated()
                } else {
                    as_i64(written)
                };
            }
            self.mem.write_raw(addr, &tmp);
            addr += rec_len as u64;
            written += rec_len;
            *cursor += 1;
        }
        as_i64(written)
    }
}

#[test]
fn random_io_operations_match_independent_simple_model() {
    let mut rng = XorShift64(0x4304_c0de_cafe_babe);
    let recipe = FixtureRecipe::parse(
        concat!(
            "linux-fixture-v1\n",
            "cwd\t/\n",
            "umask\t022\n",
            "dir\t0755\t/bin\n",
            "dir\t0755\t/dev\n",
            "dir\t0755\t/d\n",
            "exe\t0755\t/bin/app\n",
            "null\t0666\t/dev/null\n",
            "file\t0644\t/d/a.txt\t616263\n",
            "file\t0644\t/d/longer_name.bin\t0102030405060708090a\n",
            "file\t0644\t/d/z\t\n",
            "case\tc\n",
        )
        .as_bytes(),
    )
    .unwrap();
    let big_file: Vec<u8> = (0..5_100usize)
        .map(|i| u8::try_from((i * 17 + 3) & 0xff).unwrap())
        .collect();
    let tree = FixtureTree::from_recipe_with_exe(&recipe, &big_file).unwrap();

    // Collect reference directory entries for /d directly from FixtureTree.
    let d_node = tree.lookup_child(tree.root(), b"d").unwrap();
    let mut ref_entries = Vec::new();
    let mut nbuf = [0u8; NAME_MAX];
    for idx in 0.. {
        match tree
            .dir_entry(
                DirCursor {
                    dir: d_node,
                    index: idx,
                },
                &mut nbuf,
            )
            .unwrap()
        {
            Some(info) => ref_entries.push((
                info.ino,
                info.kind.dirent_type(),
                nbuf[..info.name_len].to_vec(),
            )),
            None => break,
        }
    }

    let rounds = if cfg!(miri) { 3 } else { 20 };
    let ops_per_round = if cfg!(miri) { 25 } else { 120 };

    for _ in 0..rounds {
        let sink_cap = 256 + rng.range(2_048);
        let mut mem = SparseGuestMemory::new();
        // 8-page region at 0x0080_0000 with random holes (pages 0..8), plus 1 fixed RW page for iovecs.
        let base_region = 0x0080_0000u64;
        let iov_page = 0x0090_0000u64;
        mem.map_page(iov_page, NativePermissions::ReadWrite);
        for p in 0..8u64 {
            if rng.range(4) != 0 {
                let page_addr = base_region + p * PAGE_SIZE;
                mem.map_page(page_addr, NativePermissions::ReadWrite);
                let fill: Vec<u8> = (0..256).map(|_| rng.next().to_le_bytes()[0]).collect();
                for off in (0..4096).step_by(256) {
                    mem.write_raw(page_addr + off, &fill);
                }
            }
        }
        // Scratch page for open paths.
        let path_page = 0x0091_0000u64;
        mem.map_page(path_page, NativePermissions::ReadWrite);

        let mut h = Harness {
            tree: tree.clone(),
            state: GuestState::new(GuestConfig::new(tree.initial_cwd())).unwrap(),
            mem: mem.clone(),
            ledger: default_ledger(),
            vm: TestVm::new(),
            stdout: BoundedSink::new(sink_cap),
            stderr: BoundedSink::new(sink_cap),
        };
        let mut model = SimpleIoModel {
            fds: vec![
                Some(RefKind::Null {
                    readable: true,
                    writable: false,
                }),
                Some(RefKind::Stdout),
                Some(RefKind::Stderr),
            ],
            stdout: Vec::new(),
            stderr: Vec::new(),
            sink_cap,
            mem,
        };

        // Open fd 3 = /bin/app (5,100 bytes), fd 4 = /d (dir), fd 5 = /dev/null (RDWR).
        h.mem.write_cstr(path_page, b"/bin/app");
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::OPEN,
                rdi: path_page,
                ..Default::default()
            }),
            3
        );
        model.fds.push(Some(RefKind::File {
            data: big_file.clone(),
            offset: 0,
        }));

        h.mem.write_cstr(path_page, b"/d");
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::OPEN,
                rdi: path_page,
                rsi: u64::from(O_RDONLY | O_DIRECTORY),
                ..Default::default()
            }),
            4
        );
        model.fds.push(Some(RefKind::Dir {
            entries: ref_entries.clone(),
            cursor: 0,
        }));

        h.mem.write_cstr(path_page, b"/dev/null");
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::OPEN,
                rdi: path_page,
                rsi: u64::from(O_RDWR),
                ..Default::default()
            }),
            5
        );
        model.fds.push(Some(RefKind::Null {
            readable: true,
            writable: true,
        }));
        // Keep path_page identical in both memories.
        model.mem.write_cstr(path_page, b"/dev/null");

        for _ in 0..ops_per_round {
            let pick_addr = |rng: &mut XorShift64| -> u64 {
                let page = rng.range(8) as u64;
                let off = match rng.range(4) {
                    0 => 0,
                    1 => 4096 - 1 - (rng.range(64) as u64),
                    2 => 4096 - 24,
                    _ => rng.range(4096) as u64,
                };
                base_region + page * PAGE_SIZE + off
            };
            let fd = match rng.range(8) {
                0 => -1,
                7 => 9,
                k => i32::try_from(k - 1).unwrap(),
            };

            match rng.range(5) {
                0 => {
                    // read
                    let addr = pick_addr(&mut rng);
                    let count = match rng.range(4) {
                        0 => 0,
                        1 => rng.range(64) as u64,
                        2 => (4096 + rng.range(2000)) as u64,
                        _ => rng.range(9000) as u64,
                    };
                    let got = h
                        .ret(SyscallRegs {
                            number: nr::READ,
                            rdi: reg_i32(fd),
                            rsi: addr,
                            rdx: count,
                            ..Default::default()
                        })
                        .cast_signed();
                    let exp = model.read_byte_by_byte((fd, addr, count));
                    assert_eq!(got, exp, "read(fd={fd}, addr={addr:#x}, count={count})");
                }
                1 => {
                    // write
                    let addr = pick_addr(&mut rng);
                    let count = match rng.range(4) {
                        0 => 0,
                        1 => rng.range(64) as u64,
                        2 => (4096 + rng.range(1000)) as u64,
                        _ => rng.range(6000) as u64,
                    };
                    let got = h
                        .ret(SyscallRegs {
                            number: nr::WRITE,
                            rdi: reg_i32(fd),
                            rsi: addr,
                            rdx: count,
                            ..Default::default()
                        })
                        .cast_signed();
                    let exp = model.write_byte_by_byte((fd, addr, count));
                    assert_eq!(got, exp, "write(fd={fd}, addr={addr:#x}, count={count})");
                }
                2 => {
                    // writev
                    let iovcnt = match rng.range(5) {
                        0 => -1,
                        1 => 0,
                        _ => 1 + i32::try_from(rng.range(5)).unwrap(),
                    };
                    if let Ok(cnt) = usize::try_from(iovcnt) {
                        for i in 0..cnt {
                            let base = pick_addr(&mut rng);
                            let len = match rng.range(5) {
                                0 => 0,
                                1 => u64::MAX,
                                _ => rng.range(128) as u64,
                            };
                            let enc = LinuxIovec { base, len }.encode();
                            h.mem.write_raw(iov_page + (i * 16) as u64, &enc);
                            model.mem.write_raw(iov_page + (i * 16) as u64, &enc);
                        }
                    }
                    let got = h
                        .ret(SyscallRegs {
                            number: nr::WRITEV,
                            rdi: reg_i32(fd),
                            rsi: iov_page,
                            rdx: reg_i32(iovcnt),
                            ..Default::default()
                        })
                        .cast_signed();
                    let exp = model.writev_simple((fd, iov_page, iovcnt));
                    assert_eq!(got, exp, "writev(fd={fd}, iovcnt={iovcnt})");
                }
                3 => {
                    // sendfile
                    let out_fd = match rng.range(5) {
                        0 => 0,
                        1 => 1,
                        2 => 2,
                        3 => 5,
                        _ => 9,
                    };
                    let offset_ptr = if rng.range(5) == 0 { 0x1000 } else { 0 };
                    let count = match rng.range(3) {
                        0 => 0,
                        1 => rng.range(100) as u64,
                        _ => 10_000,
                    };
                    let got = h
                        .ret(SyscallRegs {
                            number: nr::SENDFILE,
                            rdi: reg_i32(out_fd),
                            rsi: reg_i32(fd),
                            rdx: offset_ptr,
                            r10: count,
                            ..Default::default()
                        })
                        .cast_signed();
                    let exp = model.sendfile_simple((out_fd, fd, offset_ptr, count));
                    assert_eq!(
                        got, exp,
                        "sendfile(out={out_fd}, in={fd}, off={offset_ptr}, count={count})"
                    );
                }
                _ => {
                    // getdents64
                    let addr = pick_addr(&mut rng);
                    let count = match rng.range(4) {
                        0 => 10,
                        1 => 24,
                        2 => 64,
                        _ => 512,
                    };
                    let got = h
                        .ret(SyscallRegs {
                            number: nr::GETDENTS64,
                            rdi: reg_i32(fd),
                            rsi: addr,
                            rdx: u64::from(count),
                            ..Default::default()
                        })
                        .cast_signed();
                    let exp = model.getdents64_simple((fd, addr, count));
                    assert_eq!(
                        got, exp,
                        "getdents64(fd={fd}, addr={addr:#x}, count={count})"
                    );
                }
            }

            assert_eq!(h.stdout.bytes(), model.stdout.as_slice());
            assert_eq!(h.stderr.bytes(), model.stderr.as_slice());
            assert_eq!(h.mem.pages, model.mem.pages);
        }
    }
}

#[test]
fn non_root_cwd_and_fixture_times_work_for_relative_paths() {
    let recipe = FixtureRecipe::parse(
        concat!(
            "linux-fixture-v1\n",
            "cwd\t/fixtures\n",
            "umask\t022\n",
            "dir\t0755\t/bin\n",
            "dir\t0755\t/dev\n",
            "dir\t0755\t/fixtures\n",
            "exe\t0755\t/bin/busybox\n",
            "null\t0666\t/dev/null\n",
            "file\t0644\t/fixtures/hello.txt\t6869\n",
            "case\tc\n",
        )
        .as_bytes(),
    )
    .unwrap();
    let mut tree = FixtureTree::from_recipe(&recipe).unwrap();
    tree.set_times(FixtureTimes {
        sec: 1_700_000_000,
        nsec: 123_456,
    });
    let mut mem = SparseGuestMemory::new();
    mem.map_page(0x0052_0000, NativePermissions::ReadWrite);
    let mut h = Harness {
        state: GuestState::new(GuestConfig::new(tree.initial_cwd())).unwrap(),
        tree,
        mem,
        ledger: default_ledger(),
        vm: TestVm::new(),
        stdout: BoundedSink::new(1024),
        stderr: BoundedSink::new(1024),
    };
    assert_eq!(h.state.fds().max_fds(), DEFAULT_MAX_FDS);
    assert_eq!(h.state.fds().open_fd_count(), 3);
    assert_eq!(h.state.fds().open_description_count(), 3);

    h.mem.write_cstr(0x0052_0000, b"hello.txt");
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::STAT,
            rdi: 0x0052_0000,
            rsi: 0x0052_0100,
            ..Default::default()
        }),
        0
    );
    let st = LinuxStat::decode(
        &h.mem
            .read_raw(0x0052_0100, LinuxStat::SIZE)
            .try_into()
            .unwrap(),
    );
    assert_eq!(st.st_size, 2);
    assert_eq!(st.st_mtime, 1_700_000_000);
    assert_eq!(st.st_mtime_nsec, 123_456);

    h.mem.write_cstr(0x0052_0000, b"../dev/null");
    let fd = h.ret(SyscallRegs {
        number: nr::OPEN,
        rdi: 0x0052_0000,
        rsi: u64::from(O_WRONLY),
        ..Default::default()
    });
    assert_eq!(fd, 3);
    assert_eq!(h.state.fds().get(3).unwrap().0.cloexec, Cloexec::Clear);
    assert_eq!(
        h.tree
            .read_at(
                FileRead {
                    node: NodeId::new(1).unwrap(),
                    offset: 0
                },
                &mut [0u8; 4]
            )
            .unwrap_err(),
        Errno::Eisdir
    );
    assert_eq!(
        h.tree.kind(NodeId::new(999).unwrap()).unwrap_err(),
        Errno::Enoent
    );
    assert_eq!(h.tree.kind(h.tree.root()).unwrap(), NodeKind::Directory);
    let _ = NonZeroPageCount::ONE;
}
