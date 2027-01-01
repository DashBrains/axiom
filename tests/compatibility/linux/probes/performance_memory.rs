// SPDX-License-Identifier: MPL-2.0

//! Raw Linux mapping calls and checks for the shared memory workloads.

use super::probe::memory::{Memory, PAGE, Range};
use super::{Clock, close, linux, mut_ptr, stamped};

const OPEN: usize = 2;
pub(super) const MMAP: usize = 9;
pub(super) const MUNMAP: usize = 11;
const PREAD64: usize = 17;
pub(super) const MINCORE: usize = 27;
pub(super) const MADVISE: usize = 28;
const FTRUNCATE: usize = 77;
const PRCTL: usize = 157;
const MEMFD_CREATE: usize = 319;
const PR_SET_THP_DISABLE: usize = 41;
pub(super) const MAP_FLAGS: usize = 1 | 0x10_0000; // MAP_SHARED | MAP_FIXED_NOREPLACE
pub(super) const READ_WRITE: usize = 3;
pub(super) const POPULATE_WRITE: usize = 23;

pub(super) struct Linux {
    fd: usize,
    pagemap: usize,
}

impl Linux {
    fn entry(&self, address: usize) -> u64 {
        let mut entry = 0;
        let offset = address / PAGE * size_of::<u64>();
        assert_eq!(
            linux(
                PREAD64,
                [self.pagemap, mut_ptr(&mut entry), 8, offset, 0, 0]
            ),
            8,
            "pagemap entry at {address:#x}",
        );
        entry
    }
}

pub(super) fn memfd(bytes: usize) -> usize {
    let fd = linux(
        MEMFD_CREATE,
        [c"performance".as_ptr().addr(), 0, 0, 0, 0, 0],
    );
    let fd = usize::try_from(fd).expect("create benchmark memfd");
    assert_eq!(linux(FTRUNCATE, [fd, bytes, 0, 0, 0, 0]), 0, "size memfd");
    fd
}

impl Memory for Linux {
    fn create(bytes: usize) -> Self {
        assert_eq!(
            linux(PRCTL, [PR_SET_THP_DISABLE, 1, 0, 0, 0, 0]),
            0,
            "disable THP"
        );
        let fd = memfd(bytes);

        let pagemap = linux(OPEN, [c"/proc/self/pagemap".as_ptr().addr(), 0, 0, 0, 0, 0]);
        let pagemap = usize::try_from(pagemap).expect("open own pagemap");
        Self { fd, pagemap }
    }

    fn close(self) {
        close(self.pagemap);
        close(self.fd);
    }

    fn map(&self, clock: &Clock, range: Range) -> u64 {
        let (address, advised): (isize, isize);
        // SAFETY: Clock checked RDTSCP. The fd and offset name a retained
        // memfd range. Populate runs only after mmap returned the fixed address.
        let (before, after) = unsafe {
            stamped!(clock, [
                "mov eax, {mmap}", "mov edx, {protection}", "syscall",
                "mov {address}, rax", "cmp rax, rdi", "jne 2f",
                "mov eax, {madvise}", "mov edx, {populate}", "syscall",
                "mov r10, rax", "2:",
            ],
                mmap = const MMAP, protection = const READ_WRITE,
                madvise = const MADVISE, populate = const POPULATE_WRITE,
                address = out(reg) address,
                in("rdi") range.start, in("rsi") range.bytes,
                inout("r10") MAP_FLAGS => advised, in("r8") self.fd,
                in("r9") 0_usize, out("r11") _,
            )
        };
        assert_eq!(address, range.start.cast_signed(), "mmap");
        assert_eq!(advised, 0, "MADV_POPULATE_WRITE");
        before.elapsed(after, clock.cpu)
    }

    fn unmap(&self, clock: &Clock, range: Range) -> u64 {
        let result: isize;
        // SAFETY: Clock checked RDTSCP and no live references name the fixed range.
        let (before, after) = unsafe {
            stamped!(clock, ["mov eax, {munmap}", "syscall", "mov {result}, rax"],
                munmap = const MUNMAP, result = lateout(reg) result,
                in("rdi") range.start, in("rsi") range.bytes, out("r11") _,
            )
        };
        assert_eq!(result, 0, "munmap");
        before.elapsed(after, clock.cpu)
    }

    fn check_page(&self, address: usize, alias: Option<usize>) {
        let entry = self.entry(address);
        if let Some(alias) = alias {
            const PRESENT: u64 = 1 << 63;
            const PFN: u64 = (1 << 55) - 1;
            let reference = self.entry(alias);
            assert_ne!(entry & PRESENT, 0, "missing page at {address:#x}");
            assert_ne!(
                reference & PRESENT,
                0,
                "missing reference page at {alias:#x}"
            );
            assert_ne!(reference & PFN, 0, "pagemap must expose underlying frames");
            assert_eq!(entry & PFN, reference & PFN, "wrong frame at {address:#x}");
        } else {
            let mut resident = 0u8;
            assert_eq!(entry, 0, "leaked page at {address:#x}");
            assert_eq!(
                linux(MINCORE, [address, PAGE, mut_ptr(&mut resident), 0, 0, 0]),
                -12,
                "leaked mapping at {address:#x}"
            );
        }
    }
}
