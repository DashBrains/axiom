//! Counting-allocator verification that `MemoryLedger` performs zero heap
//! allocations between native `VmExecutor::execute` success and the end of the
//! ledger commit for every VM operation, including middle splits and fixed
//! guards with trailing ranges.

#![expect(unsafe_code, reason = "counting global allocator for commit check")]
#![expect(
    clippy::too_many_arguments,
    reason = "`#[global_allocator]` generates a 4-parameter realloc shim"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use linux_core::memory::{
    ExecPolicy, GuestAddr, InitialMappingRequest, MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE,
    MaxPermissions, MemoryLedger, MmapBacking, MmapRequest, MprotectRequest, MunmapRequest,
    NativePermissions, NonZeroPageCount, PAGE_SIZE, PROT_NONE, PROT_READ, PROT_WRITE, PageAddr,
    PageCount, PageSpan, VmBudget, VmConfig, VmEffect, VmExecError, VmExecutor, VmOutcome,
};

struct CountingAllocator;

thread_local! {
    static ALLOC_CALLS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates every allocation and deallocation unchanged to `System`.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.set(ALLOC_CALLS.get() + 1);
        // SAFETY: Caller upholds `GlobalAlloc::alloc` requirements.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was returned by `System::alloc` for `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn alloc_calls() -> usize {
    ALLOC_CALLS.get()
}

struct AckCountingExecutor {
    calls_at_last_ack: usize,
    ack_count: usize,
}

impl AckCountingExecutor {
    fn new() -> Self {
        Self {
            calls_at_last_ack: 0,
            ack_count: 0,
        }
    }

    fn assert_no_alloc_after_ack(&self, label: &str) {
        assert!(self.ack_count > 0, "{label}: expected a native effect");
        let after = alloc_calls();
        assert_eq!(
            after,
            self.calls_at_last_ack,
            "{label}: allocated {} time(s) after native success",
            after - self.calls_at_last_ack
        );
    }
}

impl VmExecutor for AckCountingExecutor {
    fn execute(&mut self, _effect: VmEffect) -> Result<(), VmExecError> {
        self.ack_count += 1;
        self.calls_at_last_ack = alloc_calls();
        Ok(())
    }
}

#[cfg(test)]
fn page(index: u64) -> PageAddr {
    PageAddr::new(index * PAGE_SIZE).expect("page-aligned")
}

#[cfg(test)]
fn span(start_page: u64, count: u64) -> PageSpan {
    PageSpan::new(
        page(start_page),
        NonZeroPageCount::new(count).expect("non-zero"),
    )
    .expect("valid span")
}

#[cfg(test)]
fn test_config() -> VmConfig {
    VmConfig {
        bounds: span(16, 2048),
        mmap_window: span(256, 1024),
        brk_base: page(64),
        brk_limit: page(128),
        budget: VmBudget {
            max_ranges: 64,
            max_committed_pages: PageCount::new(512),
            max_objects: 32,
            max_page_tables: 32,
        },
        exec_policy: ExecPolicy::RefuseAnonExec,
    }
}

#[test]
fn middle_split_unmap_does_not_allocate_after_native_ack() {
    // 3-page mapping at pages 256..259 followed by a trailing range at 300..301
    // so a replacement larger than the removed slice shifts a live tail.
    let mut ledger = MemoryLedger::new(test_config()).expect("ledger");
    ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span(256, 3),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::ReadWrite,
        })
        .expect("initial 3-page mapping");
    ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span(300, 1),
            permissions: NativePermissions::Read,
            maximum: MaxPermissions::Read,
        })
        .expect("trailing mapping");

    let mut exec = AckCountingExecutor::new();
    let outcome = ledger.munmap(
        MunmapRequest {
            addr: page(257).as_guest_addr(),
            length: PAGE_SIZE,
        },
        &mut exec,
    );
    exec.assert_no_alloc_after_ack("middle-split munmap");
    assert_eq!(outcome, VmOutcome::Guest(Ok(())));
    assert_eq!(ledger.range_count(), 3);
}

#[test]
fn middle_split_fixed_guard_does_not_allocate_after_native_ack() {
    // 3-page mapping at pages 256..259 followed by a trailing range at 300..301;
    // replacing page 257 with a fixed PROT_NONE guard turns 1 range into 3
    // (left overhang, guard, right overhang) ahead of the trailing range.
    let mut ledger = MemoryLedger::new(test_config()).expect("ledger");
    ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span(256, 3),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::ReadWrite,
        })
        .expect("initial 3-page mapping");
    ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span(300, 1),
            permissions: NativePermissions::Read,
            maximum: MaxPermissions::Read,
        })
        .expect("trailing mapping");

    let mut exec = AckCountingExecutor::new();
    let outcome = ledger.mmap(
        MmapRequest {
            addr: page(257).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    exec.assert_no_alloc_after_ack("middle-split fixed guard");
    assert_eq!(outcome, VmOutcome::Guest(Ok(page(257))));
    assert_eq!(ledger.range_count(), 4);
}

#[test]
fn brk_mmap_and_mprotect_commits_do_not_allocate_after_native_ack() {
    let mut ledger = MemoryLedger::new(test_config()).expect("ledger");

    // 1. brk growth (new backing + new page tables + new region).
    let mut exec = AckCountingExecutor::new();
    let grew = ledger.brk(page(68).as_guest_addr(), &mut exec);
    exec.assert_no_alloc_after_ack("brk grow");
    assert_eq!(grew, VmOutcome::Guest(page(68).as_guest_addr()));

    // 2. Non-fixed PROT_NONE mmap spanning a 2 MiB boundary (pages 510..515),
    //    with a trailing mapping at page 600.
    let mut exec = AckCountingExecutor::new();
    let mapped = ledger.mmap(
        MmapRequest {
            addr: page(510).as_guest_addr(),
            length: 5 * PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    exec.assert_no_alloc_after_ack("non-fixed PROT_NONE mmap");
    assert_eq!(mapped, VmOutcome::Guest(Ok(page(510))));

    let mut exec = AckCountingExecutor::new();
    let trailing = ledger.mmap(
        MmapRequest {
            addr: page(600).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_READ,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    exec.assert_no_alloc_after_ack("non-fixed accessible trailing mmap");
    assert_eq!(trailing, VmOutcome::Guest(Ok(page(600))));

    // 3. Middle-split mprotect turning PROT_NONE pages 511..514 accessible
    //    across the 2 MiB L1 boundary (allocates page tables + 2 overhangs).
    let mut exec = AckCountingExecutor::new();
    let prot = ledger.mprotect(
        MprotectRequest {
            addr: page(511).as_guest_addr(),
            length: 3 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
        },
        &mut exec,
    );
    exec.assert_no_alloc_after_ack("middle-split accessible mprotect");
    assert_eq!(prot, VmOutcome::Guest(Ok(())));

    // 4. Free-address fixed guard reserve, then mprotect to enable it
    //    (allocates backing + page table on enable).
    let mut exec = AckCountingExecutor::new();
    let guard = ledger.mmap(
        MmapRequest {
            addr: page(700).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    exec.assert_no_alloc_after_ack("free fixed guard reserve");
    assert_eq!(guard, VmOutcome::Guest(Ok(page(700))));

    let mut exec = AckCountingExecutor::new();
    let enabled = ledger.mprotect(
        MprotectRequest {
            addr: page(700).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
        },
        &mut exec,
    );
    exec.assert_no_alloc_after_ack("enable anonymous guard");
    assert_eq!(enabled, VmOutcome::Guest(Ok(())));

    // 5. brk shrink removing trailing pages of heap.
    let mut exec = AckCountingExecutor::new();
    let shrunk = ledger.brk(GuestAddr::new(page(65).raw() + 64), &mut exec);
    exec.assert_no_alloc_after_ack("brk shrink");
    assert_eq!(
        shrunk,
        VmOutcome::Guest(GuestAddr::new(page(65).raw() + 64))
    );
}
