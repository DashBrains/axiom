use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroU32;

use abi::arch::x86_64::Registers;
use linux_recipe::{FixtureRecipe, RecipeEntryKind};

use super::{
    AbortReason, CallContext, CallOutcome, GuestConfig, GuestState, LinuxCall, SyscallRegs,
    X32_SYSCALL_BIT, decode_syscall, dispatch_syscall, nr,
};
use crate::Errno;
use crate::files::{
    ByteSink, CaptureSinks, Cloexec, DEFAULT_MAX_FDS, DirCursor, DirEntryInfo, FdTable,
    FileProvider, FileRead, FixtureTimes, FixtureTree, NodeId, NodeKind, OutputStream, TreeEntry,
};
use crate::guest_memory::{GuestCopyError, GuestMemory, MAX_GUEST_COPY, NAME_MAX, PATH_MAX};
use crate::lifecycle::{ExitStatus, SyscallAbi};
use crate::memory::{
    ExecPolicy, GuestAddr, MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MemoryLedger, NativePermissions,
    NonZeroPageCount, PAGE_SIZE, PROT_NONE, PROT_READ, PROT_WRITE, PageAddr, PageCount, PageSpan,
    VmBudget, VmConfig, VmEffect, VmExecError, VmExecutor,
};
use crate::records::{
    ARCH_GET_FS, ARCH_SET_FS, DT_DIR, DT_REG, F_GETFD, F_SETFD, FD_CLOEXEC, LinuxDirent64,
    LinuxIovec, LinuxStat, MAX_RW_COUNT, NULL_DEVICE_RDEV, O_APPEND, O_CLOEXEC, O_CREAT,
    O_DIRECTORY, O_EXCL, O_LARGEFILE, O_NOCTTY, O_NOFOLLOW, O_NONBLOCK, O_PATH, O_RDONLY, O_RDWR,
    O_TRUNC, O_WRONLY, S_IFCHR, S_IFDIR, S_IFREG, SSIZE_MAX, TIOCGWINSZ, UIO_MAXIOV,
};

const APPLETS_RECIPE: &[u8] =
    include_bytes!("../../../../../tests/compatibility/linux/applets.recipe");
const APPLETS_FRAMES: &str =
    include_str!("../../../../../tests/compatibility/linux/applets.expected.frames");
const PROBE_RECIPE: &[u8] = include_bytes!("../../../../../tests/compatibility/linux/probe.recipe");
const PROBE_FRAMES: &str =
    include_str!("../../../../../tests/compatibility/linux/probe.expected.frames");

/// Real Axiom x86-64 foreign address-space ceiling (`2^46 - 4096`).
const FOREIGN_LIMIT: u64 = 0x3fff_ffff_f000;

fn build_tree_from_recipe(recipe: &FixtureRecipe, exe_bytes: &[u8]) -> FixtureTree {
    let mut tree = FixtureTree::new().unwrap();
    for entry in &recipe.entries {
        let (kind, data) = match entry.kind {
            RecipeEntryKind::Dir => (NodeKind::Directory, &[][..]),
            RecipeEntryKind::File => (NodeKind::RegularFile, entry.contents.as_slice()),
            RecipeEntryKind::Exe => (NodeKind::RegularFile, exe_bytes),
            RecipeEntryKind::Null => (NodeKind::NullDevice, &[][..]),
        };
        tree.add(TreeEntry {
            kind,
            path: entry.path.as_bytes(),
            mode: entry.mode,
            data,
        })
        .unwrap();
    }
    tree.set_cwd(recipe.cwd.as_bytes()).unwrap();
    tree
}

fn decode_stat(bytes: &[u8; LinuxStat::SIZE]) -> LinuxStat {
    let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
    let i64_at = |o: usize| i64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
    LinuxStat {
        st_dev: u64_at(0),
        st_ino: u64_at(8),
        st_nlink: u64_at(16),
        st_mode: u32_at(24),
        st_uid: u32_at(28),
        st_gid: u32_at(32),
        pad0: u32_at(36),
        st_rdev: u64_at(40),
        st_size: i64_at(48),
        st_blksize: i64_at(56),
        st_blocks: i64_at(64),
        st_atime: i64_at(72),
        st_atime_nsec: i64_at(80),
        st_mtime: i64_at(88),
        st_mtime_nsec: i64_at(96),
        st_ctime: i64_at(104),
        st_ctime_nsec: i64_at(112),
        unused: [i64_at(120), i64_at(128), i64_at(136)],
    }
}

fn encode_iovec(iov: LinuxIovec) -> [u8; LinuxIovec::SIZE] {
    let mut out = [0u8; LinuxIovec::SIZE];
    out[0..8].copy_from_slice(&iov.base.to_le_bytes());
    out[8..16].copy_from_slice(&iov.len.to_le_bytes());
    out
}

fn decode_hex_str(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2));
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    let nib = |b: u8| match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        _ => panic!("bad hex byte {b}"),
    };
    pairs.iter().map(|&[h, l]| (nib(h) << 4) | nib(l)).collect()
}

struct ExpectedCase {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: u8,
}

fn parse_expected_frames(text: &str) -> BTreeMap<String, ExpectedCase> {
    let mut map: BTreeMap<String, ExpectedCase> = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split(' ');
        assert_eq!(fields.next(), Some("LINUX_FRAME"));
        let case_id = fields.next().unwrap().strip_prefix("case=").unwrap();
        let stream = fields.next().unwrap().strip_prefix("stream=").unwrap();
        let _seq = fields.next().unwrap().strip_prefix("seq=").unwrap();
        let hex = fields.next().unwrap().strip_prefix("hex=").unwrap();
        assert!(fields.next().is_none());
        let bytes = decode_hex_str(hex);
        let entry = map
            .entry(String::from(case_id))
            .or_insert_with(|| ExpectedCase {
                stdout: Vec::new(),
                stderr: Vec::new(),
                exit_code: 255,
            });
        match stream {
            "out" => entry.stdout.extend_from_slice(&bytes),
            "err" => entry.stderr.extend_from_slice(&bytes),
            "result" => {
                assert_eq!(bytes.len(), 2);
                assert_eq!(bytes[0], 0);
                entry.exit_code = bytes[1];
            }
            other => panic!("unexpected stream {other}"),
        }
    }
    map
}

/// Byte-array-backed guest memory organized by 4 KiB pages with holes and
/// per-page access permissions.
#[derive(Clone)]
struct SparseGuestMemory {
    pages: BTreeMap<u64, ([u8; 4_096], NativePermissions)>,
    copy_in_calls: usize,
    copy_out_calls: usize,
    inject_error: Option<GuestCopyError>,
    inject_after_copy_out: Option<(usize, GuestCopyError)>,
}

impl SparseGuestMemory {
    fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            copy_in_calls: 0,
            copy_out_calls: 0,
            inject_error: None,
            inject_after_copy_out: None,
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
            let off = usize::try_from(addr & (PAGE_SIZE - 1)).unwrap();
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
            let off = usize::try_from(addr & (PAGE_SIZE - 1)).unwrap();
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
            let off = usize::try_from(addr & (PAGE_SIZE - 1)).unwrap();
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
            let off = usize::try_from(addr & (PAGE_SIZE - 1)).unwrap();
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
            let off = usize::try_from(cur & (PAGE_SIZE - 1)).unwrap();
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
        if let Some((target_call, err)) = self.inject_after_copy_out
            && self.copy_out_calls == target_call
        {
            self.inject_after_copy_out = None;
            return Err(err);
        }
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
            let off = usize::try_from(cur & (PAGE_SIZE - 1)).unwrap();
            let take = rem.len().min(4_096 - off);
            let (head, tail) = rem.split_at(take);
            self.pages.get_mut(&page).unwrap().0[off..off + take].copy_from_slice(head);
            cur += take as u64;
            rem = tail;
        }
        Ok(())
    }
}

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
        PageAddr::new(FOREIGN_LIMIT).unwrap(),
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
    output: CaptureSinks,
}

impl Harness {
    fn from_recipe(recipe_bytes: &[u8]) -> Self {
        let recipe = FixtureRecipe::parse(recipe_bytes).unwrap();
        let tree = build_tree_from_recipe(&recipe, &[]);
        let mut cfg = GuestConfig::new(tree.initial_cwd());
        cfg.tid = NonZeroU32::new(1901).unwrap();
        let state = GuestState::new(cfg).unwrap();
        let mut mem = SparseGuestMemory::new();
        for p in 0..8 {
            mem.map_page(0x0052_0000 + p * PAGE_SIZE, NativePermissions::ReadWrite);
        }
        Self {
            tree,
            state,
            mem,
            ledger: default_ledger(),
            vm: TestVm::new(),
            output: CaptureSinks::new(16_384, 16_384),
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
            output: &mut self.output,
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

/// Decodes a raw `getdents64` buffer, checking alignment, NUL termination, and
/// zeroed padding bytes on every record.
fn parse_and_check_dirents(raw: &[u8]) -> Vec<(u64, i64, u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off < raw.len() {
        let d_ino = u64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
        let d_off = i64::from_le_bytes(raw[off + 8..off + 16].try_into().unwrap());
        let rec_len = usize::from(u16::from_le_bytes(
            raw[off + 16..off + 18].try_into().unwrap(),
        ));
        let d_type = raw[off + 18];
        assert!(rec_len >= 24 && rec_len.is_multiple_of(8));
        assert!(off + rec_len <= raw.len());
        let tail = &raw[off + 19..off + rec_len];
        let nul = tail.iter().position(|&b| b == 0).expect("NUL terminator");
        assert!(
            tail[nul..].iter().all(|&b| b == 0),
            "nonzero alignment padding in dirent at offset {off}: {:?}",
            &tail[nul..]
        );
        out.push((d_ino, d_off, d_type, tail[..nul].to_vec()));
        off += rec_len;
    }
    out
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
    let decoded = decode_stat(&bytes);
    assert_eq!(decoded.st_nlink, 1);
    assert_eq!(decoded.st_mode, S_IFREG | 0o644);
    assert_eq!(decoded.st_size, 23);
    assert_eq!(decoded.st_blocks, 8);
    assert_eq!(decoded.pad0, 0);
    assert_eq!(decoded.unused, [0, 0, 0]);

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
    let parsed = parse_and_check_dirents(&buf[..80]);
    assert_eq!(
        parsed,
        vec![
            (837, 1, DT_DIR, b".".to_vec()),
            (835, 2, DT_DIR, b"..".to_vec()),
            (840, 3, DT_REG, b"hello.txt".to_vec()),
        ]
    );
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
    assert_eq!(LinuxIovec::decode(&encode_iovec(iov)), iov);
}

#[test]
fn replays_four_busybox_applets_and_write_exit_probe_matching_expected_frames() {
    let expected = parse_expected_frames(APPLETS_FRAMES);
    let probe_expected = parse_expected_frames(PROBE_FRAMES);

    // 1. echo axiom (10 calls)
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
                fs_base: Some(0x0052_2278),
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
        let exp = &expected["echo"];
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT_GROUP,
                rdi: 0,
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(exp.exit_code),
                group: true,
            }
        );
        assert_eq!(h.output.stdout.bytes(), exp.stdout.as_slice());
        assert_eq!(h.output.stderr.bytes(), exp.stderr.as_slice());
    }

    // 2. ls -1 /fixtures (21 calls + O_CLOEXEC observation before F_SETFD + decoded dirents)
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
        let _ = h.ret(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ | PROT_WRITE,
            r10: MAP_PRIVATE | MAP_ANONYMOUS,
            r8: u64::MAX,
            r9: 0,
        });

        let root_path = 0x0052_01c0;
        let fixtures_path = 0x0052_0200;
        let stat_buf = 0x0052_0300;
        h.mem.write_cstr(root_path, b"/");
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::STAT,
                rdi: root_path,
                rsi: stat_buf,
                ..Default::default()
            }),
            0
        );
        let st_root = decode_stat(
            &h.mem
                .read_raw(stat_buf, LinuxStat::SIZE)
                .try_into()
                .unwrap(),
        );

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
        let st_fixtures = decode_stat(
            &h.mem
                .read_raw(stat_buf, LinuxStat::SIZE)
                .try_into()
                .unwrap(),
        );
        assert_eq!(st_fixtures.st_mode, S_IFDIR | 0o755);
        assert_eq!(st_fixtures.st_nlink, 2);
        assert_ne!(st_fixtures.st_ino, st_root.st_ino);

        let dir_fd = h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: fixtures_path,
            rsi: u64::from(O_RDONLY | O_LARGEFILE | O_CLOEXEC | O_DIRECTORY),
            ..Default::default()
        });
        assert_eq!(dir_fd, 3);
        // Verify O_CLOEXEC took effect on open() directly, before fcntl(F_SETFD).
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::FCNTL,
                rdi: dir_fd,
                rsi: F_GETFD as u64,
                ..Default::default()
            }),
            FD_CLOEXEC
        );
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
        // Prefill buffer with 0xaa so nonzero alignment padding in getdents64 fails.
        h.mem.write_raw(dir_buf, &[0xaa; 128]);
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
        let dents = parse_and_check_dirents(&h.mem.read_raw(dir_buf, 80));
        assert_eq!(dents.len(), 3);
        assert_eq!(
            (dents[0].0, dents[0].2, dents[0].3.as_slice()),
            (st_fixtures.st_ino, DT_DIR, b".".as_slice())
        );
        assert_eq!(
            (dents[1].0, dents[1].2, dents[1].3.as_slice()),
            (st_root.st_ino, DT_DIR, b"..".as_slice())
        );
        let child_name = dents[2].3.clone();

        let mut full_child = b"/fixtures/".to_vec();
        full_child.extend_from_slice(&child_name);
        let hello_path = 0x0052_0400;
        h.mem.write_cstr(hello_path, &full_child);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::LSTAT,
                rdi: hello_path,
                rsi: stat_buf,
                ..Default::default()
            }),
            0
        );
        let st_hello = decode_stat(
            &h.mem
                .read_raw(stat_buf, LinuxStat::SIZE)
                .try_into()
                .unwrap(),
        );
        assert_eq!(dents[2].0, st_hello.st_ino);
        assert_eq!(dents[2].2, DT_REG);
        assert_eq!(st_hello.st_mode, S_IFREG | 0o644);
        assert_eq!(st_hello.st_size, 23);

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
        h.mem.write_raw(s1, &child_name);
        h.mem.write_raw(s2, b"\n");
        h.mem.write_raw(
            iov,
            &encode_iovec(LinuxIovec {
                base: s1,
                len: child_name.len() as u64,
            }),
        );
        h.mem
            .write_raw(iov + 16, &encode_iovec(LinuxIovec { base: s2, len: 1 }));
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::WRITEV,
                rdi: 1,
                rsi: iov,
                rdx: 2,
                ..Default::default()
            }),
            (child_name.len() + 1) as u64
        );
        let exp = &expected["ls"];
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT_GROUP,
                rdi: 0,
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(exp.exit_code),
                group: true,
            }
        );
        assert_eq!(h.output.stdout.bytes(), exp.stdout.as_slice());
        assert_eq!(h.output.stderr.bytes(), exp.stderr.as_slice());
    }

    // 3. cat /fixtures/hello.txt /dev/null (12 calls)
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
        let exp = &expected["cat"];
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT_GROUP,
                rdi: 0,
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(exp.exit_code),
                group: true,
            }
        );
        assert_eq!(h.output.stdout.bytes(), exp.stdout.as_slice());
        assert_eq!(h.output.stderr.bytes(), exp.stderr.as_slice());
    }

    // 4. cat /fixtures/missing (6 calls)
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
        let exp = &expected["missing"];
        h.mem.write_cstr(p_missing, b"/fixtures/missing");
        h.mem.write_raw(msg_ptr, &exp.stderr);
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
                rdx: exp.stderr.len() as u64,
                ..Default::default()
            }),
            exp.stderr.len() as u64
        );
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT_GROUP,
                rdi: u64::from(exp.exit_code),
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(exp.exit_code),
                group: true,
            }
        );
        assert_eq!(h.output.stdout.bytes(), exp.stdout.as_slice());
        assert_eq!(h.output.stderr.bytes(), exp.stderr.as_slice());
    }

    // 5. Owned write-exit probe against shared probe.recipe & probe.expected.frames.
    {
        let mut h = Harness::from_recipe(PROBE_RECIPE);
        let exp = &probe_expected["write-exit"];
        h.mem.write_raw(0x0052_0100, &exp.stdout);
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::WRITE,
                rdi: 1,
                rsi: 0x0052_0100,
                rdx: exp.stdout.len() as u64,
                ..Default::default()
            }),
            exp.stdout.len() as u64
        );
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::EXIT,
                rdi: 0x100 + u64::from(exp.exit_code),
                ..Default::default()
            }),
            CallOutcome::Exit {
                status: ExitStatus::new(exp.exit_code),
                group: false,
            }
        );
        assert_eq!(h.output.stdout.bytes(), exp.stdout.as_slice());
        assert_eq!(h.output.stderr.bytes(), exp.stderr.as_slice());
    }
}

#[test]
fn decodes_abi_and_widths_and_refuses_int80_x32_and_unknown_numbers() {
    let mut h = Harness::from_recipe(APPLETS_RECIPE);

    // Finding 4: upper 32 bits of rax are ignored on x86-64 syscall.
    let hi_getuid = SyscallRegs {
        number: (1u64 << 32) | nr::GETUID,
        ..Default::default()
    };
    assert_eq!(
        decode_syscall(SyscallAbi::Syscall, hi_getuid),
        LinuxCall::Getuid
    );
    assert_eq!(h.ret(hi_getuid), 0);

    for (abi, num, is_unsupported_abi) in [
        (SyscallAbi::Int80, nr::GETUID, true),
        (SyscallAbi::Int80, nr::EXIT_GROUP, true),
        (SyscallAbi::Other(7), nr::WRITE, true),
        (SyscallAbi::Syscall, X32_SYSCALL_BIT | nr::GETUID, true),
        (
            SyscallAbi::Syscall,
            (1u64 << 32) | X32_SYSCALL_BIT | nr::WRITE,
            true,
        ),
        (SyscallAbi::Syscall, 56, false),
        (SyscallAbi::Syscall, 57, false),
        (SyscallAbi::Syscall, 59, false),
        (SyscallAbi::Syscall, 202, false),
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
                fs_base: None,
            }
        );
    }

    let regs = Registers {
        rax: nr::WRITE,
        rdi: 0xdead_beef_0000_0001,
        rsi: 0x0052_0000,
        rdx: 2,
        ..Default::default()
    };
    assert_eq!(
        decode_syscall(SyscallAbi::Syscall, SyscallRegs::from(&regs)),
        LinuxCall::Write {
            fd: 1,
            buf: GuestAddr::new(0x0052_0000),
            count: 2,
        }
    );
    h.mem.write_raw(0x0052_0000, b"hi");
    assert_eq!(h.ret(SyscallRegs::from(&regs)), 2);
    assert_eq!(h.output.stdout.bytes(), b"hi");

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

    // arch_prctl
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
            fs_base: Some(0x0052_1111),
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
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::ARCH_PRCTL,
            rdi: ARCH_GET_FS as u64,
            rsi: 0x0001_0000,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::ARCH_PRCTL,
            rdi: 0x1001,
            rsi: 0,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );

    // set_tid_address
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SET_TID_ADDRESS,
            rdi: 0xdead_beef,
            ..Default::default()
        }),
        1901
    );
    assert_eq!(h.state.clear_child_tid(), GuestAddr::new(0xdead_beef));

    // Finding 3: open flag validation order, O_CREAT on existing dir, O_PATH, mode 3.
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
    // O_CREAT | O_DIRECTORY beats bad pointer EFAULT.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0001_0000,
            rsi: u64::from(O_CREAT | O_DIRECTORY),
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures", O_CREAT | O_DIRECTORY),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/hello.txt", O_PATH | O_RDWR),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures", 3),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures", O_CREAT | O_RDONLY),
        Errno::Eisdir.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures/", O_CREAT | O_EXCL | O_RDONLY),
        Errno::Eisdir.as_syscall_return()
    );
    assert_eq!(
        check_open(&mut h, b"/fixtures", O_CREAT | O_EXCL | O_RDONLY),
        Errno::Eexist.as_syscall_return()
    );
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
        check_open(&mut h, b"/dev/null", O_DIRECTORY),
        Errno::Enotdir.as_syscall_return()
    );

    let file_fd = check_open(
        &mut h,
        b"/../../fixtures//./hello.txt",
        O_RDONLY | O_LARGEFILE | O_NOCTTY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
    );
    assert_eq!(file_fd, 3);
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: file_fd,
            rsi: F_GETFD as u64,
            ..Default::default()
        }),
        FD_CLOEXEC
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: file_fd,
            rsi: F_SETFD as u64,
            rdx: 0,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: file_fd,
            rsi: F_GETFD as u64,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::FCNTL,
            rdi: file_fd,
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

    let null_wr = check_open(&mut h, b"/dev/null", O_WRONLY | O_TRUNC);
    assert_eq!(null_wr, 4);
    let dir_fd = check_open(&mut h, b"/fixtures/", O_RDONLY | O_DIRECTORY);
    assert_eq!(dir_fd, 5);

    // Finding 2: raw user-range checks on read, write, writev (arithmetic-only, 0 copies).
    let before_in = h.mem.copy_in_calls;
    let before_out = h.mem.copy_out_calls;
    // High pointer EFAULT on null (count 0 and >0), dir before EISDIR, and bad fd EBADF first.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: 0,
            rsi: u64::MAX,
            rdx: 0,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: 0,
            rsi: u64::MAX,
            rdx: 4096,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: dir_fd,
            rsi: u64::MAX,
            rdx: 0,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: 1, // write-only: EBADF before EFAULT
            rsi: u64::MAX,
            rdx: 0,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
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
            rdi: file_fd,
            rsi: 0x0001_0000,
            rdx: 0,
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITE,
            rdi: null_wr,
            rsi: u64::MAX,
            rdx: 0,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITE,
            rdi: 1,
            rsi: u64::MAX,
            rdx: 0,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITE,
            rdi: 0, // read-only: EBADF before EFAULT
            rsi: u64::MAX,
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

    // Readable file at EOF still returns EFAULT for UINT64_MAX pointer.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: file_fd,
            rsi: 0x0052_1000,
            rdx: 100,
            ..Default::default()
        }),
        23
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: file_fd,
            rsi: u64::MAX,
            rdx: 10,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );

    // Finding 2 on writev: high base with len 0 -> EFAULT; high base in vec 1 rejects before
    // writing vec 0; negative len beats high base -> EINVAL; low unmapped base on null succeeds.
    let iov = 0x0052_0800;
    h.mem.write_raw(0x0052_0900, b"abc");
    h.mem.write_raw(
        iov,
        &encode_iovec(LinuxIovec {
            base: u64::MAX,
            len: 0,
        }),
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: null_wr,
            rsi: iov,
            rdx: 1,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    h.mem.write_raw(
        iov,
        &encode_iovec(LinuxIovec {
            base: 0x0052_0900,
            len: 3,
        }),
    );
    h.mem.write_raw(
        iov + 16,
        &encode_iovec(LinuxIovec {
            base: u64::MAX,
            len: 0,
        }),
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: 1,
            rsi: iov,
            rdx: 2,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    assert!(h.output.stdout.bytes().is_empty());

    // Negative length beats high base in another vector -> EINVAL.
    h.mem.write_raw(
        iov,
        &encode_iovec(LinuxIovec {
            base: u64::MAX,
            len: 5,
        }),
    );
    h.mem.write_raw(
        iov + 16,
        &encode_iovec(LinuxIovec {
            base: 0x0052_0900,
            len: u64::MAX,
        }),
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

    // Aggregate > SSIZE_MAX -> EINVAL (zero bytes written).
    h.mem.write_raw(
        iov,
        &encode_iovec(LinuxIovec {
            base: 0x0052_0900,
            len: 3,
        }),
    );
    h.mem.write_raw(
        iov + 16,
        &encode_iovec(LinuxIovec {
            base: 0x0052_0900,
            len: SSIZE_MAX,
        }),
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
    assert!(h.output.stdout.bytes().is_empty());

    // Low unmapped base 0x1 with 2 GiB on /dev/null clamps to MAX_RW_COUNT.
    h.mem.write_raw(
        iov,
        &encode_iovec(LinuxIovec {
            base: 1,
            len: 0x8000_0000,
        }),
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITEV,
            rdi: null_wr,
            rsi: iov,
            rdx: (1u64 << 32) | 1, // upper 32 bits ignored on iovcnt
            ..Default::default()
        }),
        MAX_RW_COUNT
    );

    // Zero-length vector with low unmapped base 0x1 skipped before valid vector on stdout.
    h.mem
        .write_raw(iov, &encode_iovec(LinuxIovec { base: 1, len: 0 }));
    h.mem.write_raw(
        iov + 16,
        &encode_iovec(LinuxIovec {
            base: 0x0052_0900,
            len: 2,
        }),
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
    assert_eq!(h.output.stdout.bytes(), b"ab");

    // Finding 5: getdents64 signed 32-bit budget (UINT32_MAX).
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: 99,
            rsi: 0x0052_0000,
            rdx: u64::from(u32::MAX),
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: file_fd,
            rsi: 0x0052_0000,
            rdx: u64::from(u32::MAX),
            ..Default::default()
        }),
        Errno::Enotdir.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: dir_fd,
            rsi: 0x0052_1000,
            rdx: u64::from(u32::MAX),
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(h.state.fds().get(5).unwrap().desc.dir_cursor, 0);
    // Drain dir_fd to EOF, then UINT32_MAX returns 0 at EOF!
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: dir_fd,
            rsi: 0x0052_1000,
            rdx: 2048,
            ..Default::default()
        }),
        80
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::GETDENTS64,
            rdi: dir_fd,
            rsi: 0x0052_1000,
            rdx: u64::from(u32::MAX),
            ..Default::default()
        }),
        0
    );

    // Finding 6: sendfile signed count check after in_fd and before out_fd.
    let fresh_file = check_open(&mut h, b"/fixtures/hello.txt", O_RDONLY);
    assert_eq!(fresh_file, 6);
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 1,
            rsi: 99,
            rdx: 0,
            r10: u64::MAX,
            ..Default::default()
        }),
        Errno::Ebadf.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 99, // invalid out_fd, but huge count EINVAL comes first
            rsi: fresh_file,
            rdx: 0,
            r10: u64::MAX,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 1,
            rsi: fresh_file,
            rdx: 0,
            r10: u64::MAX,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(h.state.fds().get(6).unwrap().desc.offset, 0);
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::SENDFILE,
            rdi: 0, // read-only out_fd
            rsi: fresh_file,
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
            rsi: fresh_file,
            rdx: 0x0052_0000,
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
            rsi: fresh_file,
            rdx: 0,
            r10: 10,
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );

    // stat error order + /dev/null S_IFCHR
    h.mem.write_cstr(p, b"/fixtures/nope");
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::STAT,
            rdi: p,
            rsi: 0x0001_0000,
            ..Default::default()
        }),
        Errno::Enoent.as_syscall_return()
    );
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
    let st_null = decode_stat(
        &h.mem
            .read_raw(0x0052_0a00, LinuxStat::SIZE)
            .try_into()
            .unwrap(),
    );
    assert_eq!(st_null.st_mode, S_IFCHR | 0o666);
    assert_eq!(st_null.st_rdev, NULL_DEVICE_RDEV);

    // ioctl + file mmap policy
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
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::MMAP,
            rdi: 0,
            rsi: 4096,
            rdx: PROT_READ,
            r10: MAP_PRIVATE,
            r8: 1,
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
            r8: fresh_file,
            r9: 0,
        }),
        Errno::Enodev.as_syscall_return()
    );
}

#[test]
fn partial_transfers_and_fatal_fallback_commit_cursor() {
    let recipe = FixtureRecipe::parse(APPLETS_RECIPE).unwrap();
    let payload: Vec<u8> = (0..6_000usize)
        .map(|i| u8::try_from((i * 31 + 7) & 0xff).unwrap())
        .collect();
    let tree = build_tree_from_recipe(&recipe, &payload);
    let state = GuestState::new(GuestConfig::new(tree.initial_cwd())).unwrap();
    let mut mem = SparseGuestMemory::new();
    mem.map_page(0x0060_0000, NativePermissions::ReadWrite);
    mem.map_page(0x0060_1000, NativePermissions::ReadWrite);
    let mut h = Harness {
        tree,
        state,
        mem,
        ledger: default_ledger(),
        vm: TestVm::new(),
        output: CaptureSinks::new(16_384, 16_384),
    };

    let path_addr = 0x0060_1ff0;
    h.mem.write_cstr(path_addr, b"/bin/busybox");
    let fd = h.ret(SyscallRegs {
        number: nr::OPEN,
        rdi: path_addr,
        rsi: u64::from(O_RDONLY),
        ..Default::default()
    });
    assert_eq!(fd, 3);

    // 16 bytes on page 0 + 4,096 bytes on page 1 before hole at page 2 = 4,112.
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::READ,
            rdi: fd,
            rsi: 0x0060_0ff0,
            rdx: 5_000,
            ..Default::default()
        }),
        4_112
    );
    assert_eq!(h.mem.read_raw(0x0060_0ff0, 4_112), payload[..4_112]);
    assert_eq!(h.state.fds().get(3).unwrap().desc.offset, 4_112);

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
    assert_eq!(h.state.fds().get(3).unwrap().desc.offset, 4_112);

    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::WRITE,
            rdi: 1,
            rsi: 0x0060_0ff0,
            rdx: 5_000,
            ..Default::default()
        }),
        4_112
    );
    assert_eq!(h.output.stdout.bytes(), &payload[..4_112]);

    h.output = CaptureSinks::new(16_384, 16_384);
    let iov = 0x0060_0100;
    h.mem.write_raw(0x0060_0200, b"12345678");
    h.mem.write_raw(0x0060_1ff0, b"abcdefghijklmnop");
    h.mem.write_raw(0x0060_0300, b"NEVER");
    h.mem.write_raw(
        iov,
        &encode_iovec(LinuxIovec {
            base: 0x0060_0200,
            len: 8,
        }),
    );
    h.mem.write_raw(
        iov + 16,
        &encode_iovec(LinuxIovec {
            base: 0x0060_1ff0,
            len: 32,
        }),
    );
    h.mem.write_raw(
        iov + 32,
        &encode_iovec(LinuxIovec {
            base: 0x0060_0300,
            len: 5,
        }),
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
    assert_eq!(h.output.stdout.bytes(), b"12345678abcdefghijklmnop");

    // Partial getdents64 at hole commits record 0 only.
    h.mem.write_cstr(0x0060_0400, b"/fixtures");
    let dir_fd = h.ret(SyscallRegs {
        number: nr::OPEN,
        rdi: 0x0060_0400,
        rsi: u64::from(O_RDONLY | O_DIRECTORY),
        ..Default::default()
    });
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
    assert_eq!(h.state.fds().get(4).unwrap().desc.dir_cursor, 1);

    // Finding 7: fatal error on second record during fallback still commits cursor = 1!
    for (injected, expected_outcome) in [
        (GuestCopyError::TargetEnded, CallOutcome::TargetEnded),
        (
            GuestCopyError::CopyBroken,
            CallOutcome::Abort(AbortReason::CopyBroken),
        ),
    ] {
        let dir2 = h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0060_0400,
            rsi: u64::from(O_RDONLY | O_DIRECTORY),
            ..Default::default()
        });
        let cur_out = h.mem.copy_out_calls;
        // Call cur_out+1 = batch copy (Refused at hole), cur_out+2 = "." (Ok), cur_out+3 = ".." (injected!).
        h.mem.inject_after_copy_out = Some((cur_out + 3, injected));
        assert_eq!(
            h.syscall(SyscallRegs {
                number: nr::GETDENTS64,
                rdi: dir2,
                rsi: 0x0060_1fe0,
                rdx: 2048,
                ..Default::default()
            }),
            expected_outcome
        );
        assert_eq!(
            h.state
                .fds()
                .get(i32::try_from(dir2).unwrap())
                .unwrap()
                .desc
                .dir_cursor,
            1
        );
        assert_eq!(
            h.ret(SyscallRegs {
                number: nr::CLOSE,
                rdi: dir2,
                ..Default::default()
            }),
            0
        );
    }
}

struct BadProvider;
impl FileProvider for BadProvider {
    fn root(&self) -> NodeId {
        NodeId::new(1).unwrap()
    }
    fn kind(&self, node: NodeId) -> Result<NodeKind, Errno> {
        Ok(if node.raw() == 1 {
            NodeKind::Directory
        } else {
            NodeKind::RegularFile
        })
    }
    fn lookup_child(&self, _dir: NodeId, name: &[u8]) -> Result<NodeId, Errno> {
        if name == b"f" {
            Ok(NodeId::new(2).unwrap())
        } else {
            Err(Errno::Enoent)
        }
    }
    fn parent(&self, _dir: NodeId) -> Result<NodeId, Errno> {
        Ok(NodeId::new(1).unwrap())
    }
    fn stat(&self, _node: NodeId) -> Result<LinuxStat, Errno> {
        Ok(LinuxStat::default())
    }
    fn read_at(&self, _req: FileRead, dst: &mut [u8]) -> Result<usize, Errno> {
        // Deliberately violates contract: returns more than dst.len().
        Ok(dst.len() + 1)
    }
    fn dir_entry(
        &self,
        _at: DirCursor,
        _name_buf: &mut [u8; NAME_MAX],
    ) -> Result<Option<DirEntryInfo>, Errno> {
        Ok(None)
    }
}

struct BadSink;
impl ByteSink for BadSink {
    fn write(&mut self, _stream: OutputStream, data: &[u8]) -> Result<usize, Errno> {
        // Deliberately violates contract: reports more bytes accepted than offered.
        Ok(data.len() + 1)
    }
}

#[test]
fn enforces_table_limits_and_trait_contracts() {
    assert_eq!(FdTable::new_stdio(2, 3).unwrap_err(), Errno::Einval);
    assert_eq!(FdTable::new_stdio(3, 2).unwrap_err(), Errno::Einval);

    let recipe = FixtureRecipe::parse(APPLETS_RECIPE).unwrap();
    let tree = build_tree_from_recipe(&recipe, &[]);

    // Full fd table precedence (Finding 3): O_CREAT|O_DIRECTORY -> EINVAL, bad ptr -> EFAULT,
    // empty path -> ENOENT, nonempty missing path -> EMFILE.
    let mut cfg = GuestConfig::new(tree.initial_cwd());
    cfg.max_fds = 5;
    cfg.max_open_files = 5;
    let mut h = Harness {
        tree: tree.clone(),
        state: GuestState::new(cfg).unwrap(),
        mem: SparseGuestMemory::new(),
        ledger: default_ledger(),
        vm: TestVm::new(),
        output: CaptureSinks::new(10, 10),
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
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0001_0000,
            rsi: u64::from(O_CREAT | O_DIRECTORY),
            ..Default::default()
        }),
        Errno::Einval.as_syscall_return()
    );
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0001_0000,
            ..Default::default()
        }),
        Errno::Efault.as_syscall_return()
    );
    h.mem.write_cstr(0x0052_0080, b"");
    assert_eq!(
        h.ret(SyscallRegs {
            number: nr::OPEN,
            rdi: 0x0052_0080,
            ..Default::default()
        }),
        Errno::Enoent.as_syscall_return()
    );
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

    // BoundedSink cap (10 bytes): sendfile advances offset by 10, next gives ENOSPC.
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
    assert_eq!(h.output.stdout.bytes(), b"hello from");
    assert_eq!(h.state.fds().get(3).unwrap().desc.offset, 10);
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

    // ENFILE when max_open_files < max_fds.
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

    // UIO_MAXIOV (1,024) fits in 2 guest copies; 1,025 -> EINVAL.
    let mut h2 = Harness::from_recipe(APPLETS_RECIPE);
    for p in 0..5 {
        h2.mem
            .map_page(0x0070_0000 + p * PAGE_SIZE, NativePermissions::ReadWrite);
    }
    for i in 0..UIO_MAXIOV {
        h2.mem.write_raw(
            0x0070_0000 + (i * LinuxIovec::SIZE) as u64,
            &encode_iovec(LinuxIovec { base: 0, len: 0 }),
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

    // PATH_MAX and NAME_MAX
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

    // Trait contract enforcement: BadProvider and BadSink return EIO instead of corrupting state.
    let bad_provider = BadProvider;
    let mut bad_sink = BadSink;
    let mut state = GuestState::new(GuestConfig::new(bad_provider.root())).unwrap();
    let mut mem = SparseGuestMemory::new();
    mem.map_page(0x0052_0000, NativePermissions::ReadWrite);
    mem.write_cstr(0x0052_0000, b"/f");
    let mut ledger = default_ledger();
    let mut vm = TestVm::new();
    let mut ctx = CallContext {
        files: &bad_provider,
        memory: &mut mem,
        ledger: &mut ledger,
        vm: &mut vm,
        output: &mut bad_sink,
    };
    let open_res = dispatch_syscall(
        &mut state,
        LinuxCall::Open {
            path: GuestAddr::new(0x0052_0000),
            flags: O_RDONLY,
            mode: 0,
        },
        &mut ctx,
    );
    assert_eq!(
        open_res,
        CallOutcome::Return {
            rax: 3,
            fs_base: None
        }
    );
    let read_res = dispatch_syscall(
        &mut state,
        LinuxCall::Read {
            fd: 3,
            buf: GuestAddr::new(0x0052_0100),
            count: 8,
        },
        &mut ctx,
    );
    assert_eq!(
        read_res,
        CallOutcome::Return {
            rax: Errno::Eio.as_syscall_return(),
            fs_base: None,
        }
    );
    assert_eq!(state.fds().get(3).unwrap().desc.offset, 0);
    let write_res = dispatch_syscall(
        &mut state,
        LinuxCall::Write {
            fd: 1,
            buf: GuestAddr::new(0x0052_0000),
            count: 4,
        },
        &mut ctx,
    );
    assert_eq!(
        write_res,
        CallOutcome::Return {
            rax: Errno::Eio.as_syscall_return(),
            fs_base: None,
        }
    );
}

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

/// Independent dirent64 encoder for the oracle (does not share `LinuxDirent64::encode_into`).
fn oracle_encode_dirent64((ino, off, dtype): (u64, i64, u8), name: &[u8]) -> Vec<u8> {
    let rec_len = (19 + name.len() + 1).next_multiple_of(8);
    let mut bytes = vec![0u8; rec_len];
    bytes[0..8].copy_from_slice(&ino.to_le_bytes());
    bytes[8..16].copy_from_slice(&off.to_le_bytes());
    bytes[16..18].copy_from_slice(&u16::try_from(rec_len).unwrap().to_le_bytes());
    bytes[18] = dtype;
    bytes[19..19 + name.len()].copy_from_slice(name);
    bytes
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

struct SimpleIoModel {
    fds: Vec<Option<RefKind>>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    sink_cap: usize,
    user_limit: u64,
    mem: SparseGuestMemory,
}

impl SimpleIoModel {
    fn in_range(&self, addr: u64, len: u64) -> bool {
        addr < self.user_limit && len <= self.user_limit - addr
    }

    fn read_simple(&mut self, (fd, addr, count): (i32, u64, u64)) -> i64 {
        let user_limit = self.user_limit;
        let Some(Some(entry)) = usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)) else {
            return Errno::Ebadf.negated();
        };
        let readable = matches!(
            entry,
            RefKind::Null { readable: true, .. } | RefKind::Dir { .. } | RefKind::File { .. }
        );
        if !readable {
            return Errno::Ebadf.negated();
        }
        if !(addr < user_limit && count <= user_limit - addr) {
            return Errno::Efault.negated();
        }
        let (data, offset) = match entry {
            RefKind::Null { .. } => return 0,
            RefKind::Dir { .. } => return Errno::Eisdir.negated(),
            RefKind::File { data, offset } => (data, offset),
            RefKind::Stdout | RefKind::Stderr => return Errno::Ebadf.negated(),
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
            let page_rem = 4_096 - usize::try_from(a & (PAGE_SIZE - 1)).unwrap();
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

    fn write_simple(&mut self, (fd, addr, count): (i32, u64, u64)) -> i64 {
        let Some(Some(entry)) = usize::try_from(fd).ok().and_then(|i| self.fds.get(i)) else {
            return Errno::Ebadf.negated();
        };
        let writable = matches!(
            entry,
            RefKind::Null { writable: true, .. } | RefKind::Stdout | RefKind::Stderr
        );
        if !writable {
            return Errno::Ebadf.negated();
        }
        if !self.in_range(addr, count) {
            return Errno::Efault.negated();
        }
        let is_stdout = match entry {
            RefKind::Null { .. } => return count.min(MAX_RW_COUNT).cast_signed(),
            RefKind::Stdout => true,
            RefKind::Stderr => false,
            RefKind::File { .. } | RefKind::Dir { .. } => return Errno::Ebadf.negated(),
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
            let page_rem = 4_096 - usize::try_from(a & (PAGE_SIZE - 1)).unwrap();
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
            | RefKind::Dir { .. } => return Errno::Ebadf.negated(),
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
        for v in &vecs {
            if !self.in_range(v.base, v.len) {
                return Errno::Efault.negated();
            }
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
            let r = self.write_simple((fd, v.base, piece));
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
        if count > SSIZE_MAX {
            return Errno::Einval.negated();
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
        let cap = usize::try_from(count.cast_signed())
            .unwrap_or(0)
            .min(MAX_GUEST_COPY);
        let mut written = 0usize;
        while *cursor < entries.len() {
            let (ino, dtype, ref name) = entries[*cursor];
            let rec = oracle_encode_dirent64((ino, as_i64(*cursor + 1), dtype), name);
            if written + rec.len() > cap {
                return if written == 0 {
                    Errno::Einval.negated()
                } else {
                    as_i64(written)
                };
            }
            if !self.mem.can_write(addr, rec.len()) {
                return if written == 0 {
                    Errno::Efault.negated()
                } else {
                    as_i64(written)
                };
            }
            self.mem.write_raw(addr, &rec);
            addr += rec.len() as u64;
            written += rec.len();
            *cursor += 1;
        }
        as_i64(written)
    }
}

#[test]
fn random_io_operations_match_independent_simple_model() {
    let mut rng = XorShift64(0x4304_c0de_cafe_babe);
    let big_file: Vec<u8> = (0..5_100usize)
        .map(|i| u8::try_from((i * 17 + 3) & 0xff).unwrap())
        .collect();

    // Build FixtureTree directly and track independent node identities in the oracle!
    let mut tree = FixtureTree::new().unwrap();
    let root_ino = tree.root().raw(); // 1
    let _bin = tree
        .add(TreeEntry {
            kind: NodeKind::Directory,
            path: b"/bin",
            mode: 0o755,
            data: &[],
        })
        .unwrap();
    let _dev = tree
        .add(TreeEntry {
            kind: NodeKind::Directory,
            path: b"/dev",
            mode: 0o755,
            data: &[],
        })
        .unwrap();
    let d_ino = tree
        .add(TreeEntry {
            kind: NodeKind::Directory,
            path: b"/d",
            mode: 0o755,
            data: &[],
        })
        .unwrap()
        .raw();
    let _app = tree
        .add(TreeEntry {
            kind: NodeKind::RegularFile,
            path: b"/bin/app",
            mode: 0o755,
            data: &big_file,
        })
        .unwrap();
    let _null = tree
        .add(TreeEntry {
            kind: NodeKind::NullDevice,
            path: b"/dev/null",
            mode: 0o666,
            data: &[],
        })
        .unwrap();
    let a_ino = tree
        .add(TreeEntry {
            kind: NodeKind::RegularFile,
            path: b"/d/a.txt",
            mode: 0o644,
            data: b"abc",
        })
        .unwrap()
        .raw();
    let l_ino = tree
        .add(TreeEntry {
            kind: NodeKind::RegularFile,
            path: b"/d/longer_name.bin",
            mode: 0o644,
            data: &[1, 2, 3, 4, 5],
        })
        .unwrap()
        .raw();
    let z_ino = tree
        .add(TreeEntry {
            kind: NodeKind::RegularFile,
            path: b"/d/z",
            mode: 0o644,
            data: &[],
        })
        .unwrap()
        .raw();

    // Independent oracle directory entries (never calling tree.dir_entry).
    assert_ne!(d_ino, root_ino);
    let ref_entries = vec![
        (d_ino, DT_DIR, b".".to_vec()),
        (root_ino, DT_DIR, b"..".to_vec()),
        (a_ino, DT_REG, b"a.txt".to_vec()),
        (l_ino, DT_REG, b"longer_name.bin".to_vec()),
        (z_ino, DT_REG, b"z".to_vec()),
    ];

    let rounds = if cfg!(miri) { 3 } else { 20 };
    let ops_per_round = if cfg!(miri) { 25 } else { 120 };

    for _ in 0..rounds {
        let sink_cap = 256 + rng.range(2_048);
        let mut mem = SparseGuestMemory::new();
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
        let path_page = 0x0091_0000u64;
        mem.map_page(path_page, NativePermissions::ReadWrite);

        let mut h = Harness {
            tree: tree.clone(),
            state: GuestState::new(GuestConfig::new(tree.initial_cwd())).unwrap(),
            mem: mem.clone(),
            ledger: default_ledger(),
            vm: TestVm::new(),
            output: CaptureSinks::new(sink_cap, sink_cap),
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
            user_limit: FOREIGN_LIMIT,
            mem,
        };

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
        model.mem.write_cstr(path_page, b"/dev/null");

        for _ in 0..ops_per_round {
            let pick_addr = |rng: &mut XorShift64| -> u64 {
                if rng.range(16) == 0 {
                    return u64::MAX;
                }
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
                    let exp = model.read_simple((fd, addr, count));
                    assert_eq!(got, exp, "read(fd={fd}, addr={addr:#x}, count={count})");
                }
                1 => {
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
                    let exp = model.write_simple((fd, addr, count));
                    assert_eq!(got, exp, "write(fd={fd}, addr={addr:#x}, count={count})");
                }
                2 => {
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
                            let enc = encode_iovec(LinuxIovec { base, len });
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
                    let out_fd = match rng.range(5) {
                        0 => 0,
                        1 => 1,
                        2 => 2,
                        3 => 5,
                        _ => 9,
                    };
                    let offset_ptr = if rng.range(5) == 0 { 0x1000 } else { 0 };
                    let count = match rng.range(4) {
                        0 => 0,
                        1 => rng.range(100) as u64,
                        2 => u64::MAX,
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
                    let addr = pick_addr(&mut rng);
                    let count = match rng.range(5) {
                        0 => 10,
                        1 => 24,
                        2 => 64,
                        3 => u32::MAX,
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

            assert_eq!(h.output.stdout.bytes(), model.stdout.as_slice());
            assert_eq!(h.output.stderr.bytes(), model.stderr.as_slice());
            assert_eq!(h.mem.pages, model.mem.pages);
        }
    }
}

#[test]
fn non_root_cwd_and_fixture_times_work_for_relative_paths() {
    let mut tree = FixtureTree::new().unwrap();
    tree.add(TreeEntry {
        kind: NodeKind::Directory,
        path: b"/dev",
        mode: 0o755,
        data: &[],
    })
    .unwrap();
    tree.add(TreeEntry {
        kind: NodeKind::Directory,
        path: b"/fixtures",
        mode: 0o755,
        data: &[],
    })
    .unwrap();
    tree.add(TreeEntry {
        kind: NodeKind::NullDevice,
        path: b"/dev/null",
        mode: 0o666,
        data: &[],
    })
    .unwrap();
    tree.add(TreeEntry {
        kind: NodeKind::RegularFile,
        path: b"/fixtures/hello.txt",
        mode: 0o644,
        data: b"hi",
    })
    .unwrap();
    tree.set_cwd(b"/fixtures").unwrap();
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
        output: CaptureSinks::new(1024, 1024),
    };
    assert_eq!(h.state.fds().max_fds(), DEFAULT_MAX_FDS);
    assert_eq!(h.state.fds().open_fd_count(), 3);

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
    let st = decode_stat(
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
    assert_eq!(h.state.fds().get(3).unwrap().cloexec, Cloexec::Clear);
    assert_eq!(
        h.tree
            .read_at(
                FileRead {
                    node: NodeId::new(1).unwrap(),
                    offset: 0,
                },
                &mut [0u8; 4],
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
