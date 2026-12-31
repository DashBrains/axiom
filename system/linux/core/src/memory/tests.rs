use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;

use abi::AxiomError;

use super::*;

fn page(index: u64) -> PageAddr {
    PageAddr::new(0x10000 + index * PAGE_SIZE).expect("aligned")
}

fn span_pages(start_index: u64, count: u64) -> PageSpan {
    PageSpan::new(
        page(start_index),
        NonZeroPageCount::new(count).expect("non-zero"),
    )
    .expect("valid span")
}

fn default_config(exec_policy: ExecPolicy) -> VmConfig {
    VmConfig {
        bounds: span_pages(0, 512),
        mmap_window: span_pages(64, 256),
        brk_base: page(16),
        brk_limit: page(48),
        budget: VmBudget {
            max_ranges: 64,
            max_committed_pages: PageCount::new(128),
            max_objects: 64,
            max_page_tables: 32,
        },
        exec_policy,
    }
}

fn region_at(ledger: &MemoryLedger, addr: GuestAddr) -> Option<LedgerRegion> {
    ledger.find_region_at(addr)
}

struct ScriptedExecutor {
    effects: Vec<VmEffect>,
    fail_on_call: Option<(usize, VmExecError)>,
}

impl ScriptedExecutor {
    fn succeed_all() -> Self {
        Self {
            effects: Vec::new(),
            fail_on_call: None,
        }
    }

    fn fail_at(index: usize, error: VmExecError) -> Self {
        Self {
            effects: Vec::new(),
            fail_on_call: Some((index, error)),
        }
    }
}

impl VmExecutor for ScriptedExecutor {
    fn execute(&mut self, effect: VmEffect) -> Result<(), VmExecError> {
        let index = self.effects.len();
        self.effects.push(effect);
        if let Some((target, err)) = self.fail_on_call
            && target == index
        {
            return Err(err);
        }
        Ok(())
    }
}

#[test]
fn linux_prot_promotion_and_wx_refusal() {
    let cases = [
        (PROT_NONE, Ok(NativePermissions::None)),
        (PROT_READ, Ok(NativePermissions::Read)),
        (PROT_WRITE, Ok(NativePermissions::ReadWrite)),
        (PROT_READ | PROT_WRITE, Ok(NativePermissions::ReadWrite)),
        (PROT_EXEC, Ok(NativePermissions::ReadExecute)),
        (PROT_READ | PROT_EXEC, Ok(NativePermissions::ReadExecute)),
        (PROT_WRITE | PROT_EXEC, Err(Errno::Eacces)),
        (PROT_READ | PROT_WRITE | PROT_EXEC, Err(Errno::Eacces)),
        (0x8, Err(Errno::Einval)),
        (u64::MAX, Err(Errno::Einval)),
    ];

    for (raw, expected) in cases {
        let result = LinuxProt::from_raw(raw).and_then(LinuxProt::to_native);
        assert_eq!(result, expected, "prot {raw:#x}");
    }
}

#[test]
fn config_and_initial_recording_validation() {
    let valid = default_config(ExecPolicy::RefuseAnonExec);
    assert!(MemoryLedger::new(valid).is_ok());

    assert_eq!(
        MemoryLedger::new(VmConfig {
            mmap_window: span_pages(500, 32),
            ..valid
        })
        .expect_err("window leaves bounds"),
        ConfigError::MmapWindowOutsideBounds
    );
    assert_eq!(
        MemoryLedger::new(VmConfig {
            brk_base: page(50),
            brk_limit: page(40),
            ..valid
        })
        .expect_err("inverted brk"),
        ConfigError::InvalidBrkBounds
    );
    assert_eq!(
        MemoryLedger::new(VmConfig {
            budget: VmBudget {
                max_page_tables: 0,
                ..valid.budget
            },
            ..valid
        })
        .expect_err("zero tables"),
        ConfigError::InvalidBudget
    );

    let mut ledger = MemoryLedger::new(valid).expect("valid");
    let _ = ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span_pages(0, 4),
            permissions: NativePermissions::ReadExecute,
            maximum: MaxPermissions::ReadExecute,
        })
        .expect("record text");

    assert_eq!(
        ledger.record_initial_mapping(InitialMappingRequest {
            span: span_pages(2, 2),
            permissions: NativePermissions::Read,
            maximum: MaxPermissions::Read,
        }),
        Err(InitialRecordError::Overlap)
    );
    assert_eq!(
        ledger.record_initial_mapping(InitialMappingRequest {
            span: span_pages(6, 2),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::Read,
        }),
        Err(InitialRecordError::AboveMaximum)
    );
    assert_eq!(
        ledger.record_initial_reservation(span_pages(600, 1), ReservationKind::FixedGuard),
        Err(InitialRecordError::OutsideBounds)
    );
}

#[test]
fn prot_none_mapping_defers_page_tables_until_accessible_mprotect() {
    // Crossing the 2 MiB boundary at 0x0020_0000:
    // left page = 0x001f_f000 (chunk 0), right page = 0x0020_0000 (chunk 1).
    let left_page = PageAddr::new(0x001f_f000).expect("aligned");
    let right_page = PageAddr::new(0x0020_0000).expect("aligned");
    let cross_bounds = PageSpan::from_bounds(
        PageAddr::new(0x001f_0000).expect("aligned"),
        PageAddr::new(0x0021_0000).expect("aligned"),
    )
    .expect("bounds");

    // 1. With max_page_tables = 1 (root only), both initial and mmap PROT_NONE succeed!
    let mut tight = MemoryLedger::new(VmConfig {
        bounds: cross_bounds,
        mmap_window: cross_bounds,
        brk_base: PageAddr::new(0x001f_0000).expect("aligned"),
        brk_limit: PageAddr::new(0x001f_0000).expect("aligned"),
        budget: VmBudget {
            max_ranges: 8,
            max_committed_pages: PageCount::new(8),
            max_objects: 8,
            max_page_tables: 1,
        },
        exec_policy: ExecPolicy::RefuseAnonExec,
    })
    .expect("tight ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    let _ = tight
        .record_initial_mapping(InitialMappingRequest {
            span: PageSpan::new(
                PageAddr::new(0x001f_0000).expect("aligned"),
                NonZeroPageCount::ONE,
            )
            .expect("span"),
            permissions: NativePermissions::None,
            maximum: MaxPermissions::ReadWrite,
        })
        .expect("initial PROT_NONE needs no tables");
    assert_eq!(tight.page_table_count(), 1);

    let mapped = tight.mmap(
        MmapRequest {
            addr: left_page.as_guest_addr(),
            length: 2 * PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    assert_eq!(mapped, VmOutcome::Guest(Ok(left_page)));
    assert_eq!(tight.page_table_count(), 1);

    // 2. With max_page_tables = 4 (L4 + L3 + L2 + one L1):
    //    - PROT_NONE across the 2 MiB boundary charges 0 new tables.
    //    - Protecting left page to PROT_READ allocates 3 tables (total 4).
    //    - Protecting right page to PROT_READ needs a 5th table -> ENOMEM with 0 native effects!
    //    - Protecting left page back to PROT_NONE keeps all 4 tables charged.
    let mut ledger = MemoryLedger::new(VmConfig {
        bounds: cross_bounds,
        mmap_window: cross_bounds,
        brk_base: PageAddr::new(0x001f_0000).expect("aligned"),
        brk_limit: PageAddr::new(0x001f_0000).expect("aligned"),
        budget: VmBudget {
            max_ranges: 8,
            max_committed_pages: PageCount::new(8),
            max_objects: 8,
            max_page_tables: 4,
        },
        exec_policy: ExecPolicy::RefuseAnonExec,
    })
    .expect("ledger");

    assert_eq!(
        ledger.mmap(
            MmapRequest {
                addr: left_page.as_guest_addr(),
                length: 2 * PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(left_page))
    );
    assert_eq!(ledger.page_table_count(), 1);

    // Failed native accessible mprotect must NOT charge page tables.
    let mut failing =
        ScriptedExecutor::fail_at(0, VmExecError::Refused(NativeRefusal::OutOfMemory));
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: left_page.as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            &mut failing,
        ),
        VmOutcome::Guest(Err(Errno::Enomem))
    );
    assert_eq!(ledger.page_table_count(), 1);

    // Succeeding protect on left side charges chunk 0's L3+L2+L1 (total 4).
    exec.effects.clear();
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: left_page.as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(ledger.page_table_count(), 4);

    // Protecting right side needs chunk 1's L1 (total 5 > 4) -> refused before executor!
    exec.effects.clear();
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: right_page.as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Err(Errno::Enomem))
    );
    assert!(exec.effects.is_empty());
    assert_eq!(ledger.page_table_count(), 4);

    // Dropping access back to PROT_NONE keeps empty tables charged.
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: left_page.as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_NONE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(ledger.page_table_count(), 4);
}

#[test]
fn target_ended_and_ledger_broken_close_ledger_and_stop_further_effects() {
    assert_eq!(
        VmExecError::from(AxiomError::OutOfMemory),
        VmExecError::Refused(NativeRefusal::OutOfMemory)
    );
    assert_eq!(
        VmExecError::from(AxiomError::AccessDenied),
        VmExecError::Refused(NativeRefusal::AccessDenied)
    );
    // Unexpected native errors (including NotFound on live drift) map to
    // LedgerBroken so the service ends a live guest before awaiting settlement.
    assert_eq!(
        VmExecError::from(AxiomError::NotFound),
        VmExecError::LedgerBroken
    );
    assert_eq!(
        VmExecError::from(AxiomError::PeerClosed),
        VmExecError::LedgerBroken
    );

    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut ok_exec = ScriptedExecutor::succeed_all();

    let _ = ledger.mmap(
        MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 2 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut ok_exec,
    );
    let _ = ledger.mmap(
        MmapRequest {
            addr: page(68).as_guest_addr(),
            length: 2 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut ok_exec,
    );

    // 1. Confirmed target end mid-unmap closes with TargetEnded.
    let mut dying = ScriptedExecutor::fail_at(1, VmExecError::TargetEnded);
    let outcome = ledger.munmap(
        MunmapRequest {
            addr: page(64).as_guest_addr(),
            length: 6 * PAGE_SIZE,
        },
        &mut dying,
    );
    assert_eq!(outcome, VmOutcome::TargetEnded);
    assert!(ledger.is_closed());

    // Every subsequent VM call returns TargetEnded with zero native effects.
    ok_exec.effects.clear();
    assert_eq!(
        ledger.brk(GuestAddr::new(0), &mut ok_exec),
        VmOutcome::TargetEnded
    );
    assert_eq!(
        ledger.mmap(
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            &mut ok_exec,
        ),
        VmOutcome::TargetEnded
    );
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(64).as_guest_addr(),
                length: PAGE_SIZE,
            },
            &mut ok_exec,
        ),
        VmOutcome::TargetEnded
    );
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: page(68).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            &mut ok_exec,
        ),
        VmOutcome::TargetEnded
    );
    assert!(ok_exec.effects.is_empty());

    // 2. Live ledger drift (NotFound -> LedgerBroken) closes with LedgerBroken
    //    so the worker feeds Disposition::Abort instead of passive TargetEnded.
    let mut drifted =
        MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let _ = drifted.mmap(
        MmapRequest {
            addr: page(64).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut ok_exec,
    );
    let mut drift_exec = ScriptedExecutor::fail_at(0, VmExecError::from(AxiomError::NotFound));
    assert_eq!(
        drifted.mprotect(
            MprotectRequest {
                addr: page(64).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            &mut drift_exec,
        ),
        VmOutcome::LedgerBroken
    );
    assert!(drifted.is_closed());
    ok_exec.effects.clear();
    assert_eq!(
        drifted.brk(GuestAddr::new(0), &mut ok_exec),
        VmOutcome::LedgerBroken
    );
    assert!(ok_exec.effects.is_empty());
}

#[test]
fn hole_and_whole_range_unmap_do_not_grow_ledger_capacity() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    let base = page(16).as_guest_addr();
    let _ = ledger.brk(GuestAddr::new(base.raw() + 2 * PAGE_SIZE), &mut exec);
    let _ = ledger.mmap(
        MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 2 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );

    // Shrink Vec capacity to exact current length so any try_reserve(> 0) would grow it.
    ledger.regions.shrink_to_fit();
    let cap_before = ledger.regions.capacity();
    assert_eq!(cap_before, ledger.range_count());

    // 1. Pure hole munmap must not grow capacity.
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(100).as_guest_addr(),
                length: 4 * PAGE_SIZE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(ledger.regions.capacity(), cap_before);

    // 2. Edge-trim munmap (2 pages -> 1 page) must not grow capacity.
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(65).as_guest_addr(),
                length: PAGE_SIZE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(ledger.regions.capacity(), cap_before);

    // 3. Whole-range munmap must not grow capacity.
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(64).as_guest_addr(),
                length: PAGE_SIZE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(ledger.regions.capacity(), cap_before);

    // 4. Shrinking brk over already-unmapped heap holes must not grow capacity.
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(16).as_guest_addr(),
                length: 2 * PAGE_SIZE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    ledger.regions.shrink_to_fit();
    let empty_cap = ledger.regions.capacity();
    assert_eq!(ledger.brk(base, &mut exec), VmOutcome::Guest(base));
    assert_eq!(ledger.regions.capacity(), empty_cap);
}

#[test]
fn brk_growth_subpage_retention_guard_and_shrink() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();
    let base = page(16).as_guest_addr();

    assert_eq!(
        ledger.brk(GuestAddr::new(0), &mut exec),
        VmOutcome::Guest(base)
    );
    assert_eq!(
        ledger.brk(GuestAddr::new(base.raw() - 1), &mut exec),
        VmOutcome::Guest(base)
    );
    assert_eq!(
        ledger.brk(GuestAddr::new(page(48).raw() + 1), &mut exec),
        VmOutcome::Guest(base)
    );
    assert!(exec.effects.is_empty());

    // Grow by 8,192 bytes (BusyBox pattern), then place fixed guard on first page.
    let grown = GuestAddr::new(base.raw() + 2 * PAGE_SIZE);
    assert_eq!(ledger.brk(grown, &mut exec), VmOutcome::Guest(grown));
    assert_eq!(
        exec.effects,
        [VmEffect::CreateAndMap {
            span: span_pages(16, 2),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::ReadWrite,
        }]
    );

    exec.effects.clear();
    assert_eq!(
        ledger.mmap(
            MmapRequest {
                addr: base,
                length: PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(page(16)))
    );
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(2));
    assert_eq!(ledger.mapped_pages(), PageCount::new(1));

    // Sub-page growth and shrink retain the page without native effects.
    exec.effects.clear();
    let p18a = GuestAddr::new(page(18).raw() + 100);
    assert_eq!(ledger.brk(p18a, &mut exec), VmOutcome::Guest(p18a));
    assert_eq!(exec.effects.len(), 1);
    exec.effects.clear();
    let p18b = GuestAddr::new(page(18).raw() + 250);
    assert_eq!(ledger.brk(p18b, &mut exec), VmOutcome::Guest(p18b));
    let p18c = GuestAddr::new(page(18).raw() + 50);
    assert_eq!(ledger.brk(p18c, &mut exec), VmOutcome::Guest(p18c));
    assert!(exec.effects.is_empty());

    // Shrink back to base frees all 3 pages and both backings.
    assert_eq!(ledger.brk(base, &mut exec), VmOutcome::Guest(base));
    assert_eq!(
        exec.effects,
        [VmEffect::Unmap {
            span: span_pages(16, 3),
        }]
    );
    assert_eq!(ledger.retained_committed_pages(), PageCount::ZERO);
    assert_eq!(ledger.active_backing_count(), 0);

    // Failed native grow returns previous break unchanged.
    let mut failing =
        ScriptedExecutor::fail_at(0, VmExecError::Refused(NativeRefusal::OutOfMemory));
    assert_eq!(ledger.brk(grown, &mut failing), VmOutcome::Guest(base));
    assert_eq!(ledger.current_brk(), base);

    // Multi-span shrink with hole and partial native failure on span 2.
    let four = GuestAddr::new(base.raw() + 4 * PAGE_SIZE);
    assert_eq!(ledger.brk(four, &mut exec), VmOutcome::Guest(four));
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(17).as_guest_addr(),
                length: PAGE_SIZE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    let mut partial =
        ScriptedExecutor::fail_at(1, VmExecError::Refused(NativeRefusal::OutOfMemory));
    assert_eq!(ledger.brk(base, &mut partial), VmOutcome::Guest(four));
    assert!(region_at(&ledger, page(16).as_guest_addr()).is_none());
    assert!(region_at(&ledger, page(18).as_guest_addr()).is_some());
    assert_eq!(ledger.current_brk(), four);
}

#[test]
fn mmap_file_policy_validation_order_and_fixed_guards() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();
    ledger
        .record_initial_reservation(span_pages(10, 1), ReservationKind::FixedGuard)
        .expect("stack guard");

    let error_cases = [
        // Basic alignment, length, and flag errors
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: 0,
                prot: PROT_READ,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Einval,
        ),
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: u64::MAX,
                prot: PROT_READ,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Enomem,
        ),
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 123,
            },
            Errno::Einval,
        ),
        // Combined file-backed policy checks (Finding 5): flags, W+X, and fixed precede EBADF/ENODEV!
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_SHARED,
                backing: MmapBacking::File(FileMmapKind::UnsupportedDevice),
                offset: 0,
            },
            Errno::Einval,
        ),
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_SHARED,
                backing: MmapBacking::File(FileMmapKind::BadFd),
                offset: 0,
            },
            Errno::Einval,
        ),
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_PRIVATE | 0x4000,
                backing: MmapBacking::File(FileMmapKind::UnsupportedDevice),
                offset: 0,
            },
            Errno::Einval,
        ),
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_WRITE | PROT_EXEC,
                flags: MAP_PRIVATE,
                backing: MmapBacking::File(FileMmapKind::UnsupportedDevice),
                offset: 0,
            },
            Errno::Eacces,
        ),
        (
            MmapRequest {
                addr: page(80).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_FIXED | MAP_PRIVATE,
                backing: MmapBacking::File(FileMmapKind::UnsupportedDevice),
                offset: 0,
            },
            Errno::Einval,
        ),
        // Valid file-backed request shapes return EBADF / ENODEV.
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_PRIVATE,
                backing: MmapBacking::File(FileMmapKind::BadFd),
                offset: 0,
            },
            Errno::Ebadf,
        ),
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_PRIVATE,
                backing: MmapBacking::File(FileMmapKind::UnsupportedDevice),
                offset: 0,
            },
            Errno::Enodev,
        ),
        // Anonymous refusals
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_SHARED | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Einval,
        ),
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_WRITE | PROT_EXEC,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Eacces,
        ),
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_EXEC,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Eacces,
        ),
        (
            MmapRequest {
                addr: page(80).as_guest_addr(),
                length: 2 * PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Einval,
        ),
        (
            MmapRequest {
                addr: page(10).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Enomem,
        ),
    ];

    for (req, expected) in error_cases {
        assert_eq!(ledger.mmap(req, &mut exec), VmOutcome::Guest(Err(expected)));
    }
    assert!(exec.effects.is_empty());

    // Advisory hint honored when free, fallback when busy.
    let hint = page(100);
    assert_eq!(
        ledger.mmap(
            MmapRequest {
                addr: GuestAddr::new(hint.raw() + 17),
                length: 1,
                prot: PROT_WRITE,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(hint))
    );
    assert_eq!(
        ledger.mmap(
            MmapRequest {
                addr: hint.as_guest_addr(),
                length: PAGE_SIZE + 1,
                prot: PROT_READ,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(page(64)))
    );

    // Fixed guard on free page uses Reserve; repeating is a no-op.
    exec.effects.clear();
    assert_eq!(
        ledger.mmap(
            MmapRequest {
                addr: page(120).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(page(120)))
    );
    assert_eq!(
        exec.effects,
        [VmEffect::Reserve {
            span: span_pages(120, 1),
        }]
    );
    exec.effects.clear();
    assert_eq!(
        ledger.mmap(
            MmapRequest {
                addr: page(120).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(page(120)))
    );
    assert!(exec.effects.is_empty());
}

#[test]
fn munmap_holes_retained_backing_and_partial_native_failure() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    let _ = ledger.mmap(
        MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 10 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    let _ = ledger.mmap(
        MmapRequest {
            addr: page(76).as_guest_addr(),
            length: 4 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );

    // Punch middle hole -> retained backing stays 14.
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(66).as_guest_addr(),
                length: 4 * PAGE_SIZE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(ledger.mapped_pages(), PageCount::new(10));
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(14));

    // Partial native failure on span 2 retains span 1 removal.
    let mut partial =
        ScriptedExecutor::fail_at(1, VmExecError::Refused(NativeRefusal::OutOfMemory));
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(70).as_guest_addr(),
                length: 10 * PAGE_SIZE,
            },
            &mut partial,
        ),
        VmOutcome::Guest(Err(Errno::Enomem))
    );
    assert!(region_at(&ledger, page(70).as_guest_addr()).is_none());
    assert!(region_at(&ledger, page(76).as_guest_addr()).is_some());
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(14));

    // Dropping final piece [64..66) releases the entire 10-page backing object.
    assert_eq!(
        ledger.munmap(
            MunmapRequest {
                addr: page(64).as_guest_addr(),
                length: 2 * PAGE_SIZE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(4));
    assert_eq!(ledger.active_backing_count(), 1);
}

#[test]
fn mprotect_guards_maximums_mixed_ranges_and_splits() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::AllowAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span_pages(0, 2),
            permissions: NativePermissions::ReadExecute,
            maximum: MaxPermissions::ReadExecute,
        })
        .expect("text");
    ledger
        .record_initial_reservation(span_pages(4, 1), ReservationKind::FixedGuard)
        .expect("stack guard");

    let _ = ledger.mmap(
        MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 3 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    let _ = ledger.mmap(
        MmapRequest {
            addr: page(67).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );

    exec.effects.clear();
    for (req, expected) in [
        (
            MprotectRequest {
                addr: GuestAddr::new(page(64).raw() + 1),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            Errno::Einval,
        ),
        (
            MprotectRequest {
                addr: page(64).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_WRITE | PROT_EXEC,
            },
            Errno::Eacces,
        ),
        (
            MprotectRequest {
                addr: page(0).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ | PROT_WRITE,
            },
            Errno::Eacces,
        ),
        (
            MprotectRequest {
                addr: page(2).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            Errno::Enomem,
        ),
        (
            MprotectRequest {
                addr: page(4).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ | PROT_WRITE,
            },
            Errno::Enomem,
        ),
        (
            MprotectRequest {
                addr: page(66).as_guest_addr(),
                length: 2 * PAGE_SIZE,
                prot: PROT_READ,
            },
            Errno::Enomem,
        ),
    ] {
        assert_eq!(
            ledger.mprotect(req, &mut exec),
            VmOutcome::Guest(Err(expected))
        );
    }
    assert!(exec.effects.is_empty());

    // Zero length is a no-op; middle split promotes PROT_EXEC -> RX; guard enables to RW.
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: page(200).as_guest_addr(),
                length: 0,
                prot: PROT_READ,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: page(65).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_EXEC,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: page(67).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_WRITE,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(()))
    );
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(6));
}

#[test]
fn fixed_guard_middle_split_and_split_budget_preflight() {
    // Middle split preserves right-piece object offset and rejects when max_ranges is tight.
    let mut ledger = MemoryLedger::new(VmConfig {
        budget: VmBudget {
            max_ranges: 3,
            max_committed_pages: PageCount::new(16),
            max_objects: 8,
            max_page_tables: 16,
        },
        ..default_config(ExecPolicy::RefuseAnonExec)
    })
    .expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    let _ = ledger.mmap(
        MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 3 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    assert_eq!(
        ledger.mmap(
            MmapRequest {
                addr: page(65).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Ok(page(65)))
    );
    assert_eq!(ledger.range_count(), 3);
    if let Some(LedgerRegion {
        kind: RegionKind::Mapped(right),
        ..
    }) = region_at(&ledger, page(66).as_guest_addr())
    {
        assert_eq!(right.offset_pages, PageCount::new(2));
    } else {
        panic!("expected right split at page 66");
    }

    // Now max_ranges = 3 is full; a split mprotect must fail preflight with 0 effects.
    exec.effects.clear();
    let _ = ledger.munmap(
        MunmapRequest {
            addr: page(64).as_guest_addr(),
            length: 3 * PAGE_SIZE,
        },
        &mut exec,
    );
    let _ = ledger.mmap(
        MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 3 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    let _ = ledger.mmap(
        MmapRequest {
            addr: page(70).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_READ,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        },
        &mut exec,
    );
    // 2 ranges in use; middle mprotect needs +2 -> 4 > 3 -> ENOMEM!
    exec.effects.clear();
    assert_eq!(
        ledger.mprotect(
            MprotectRequest {
                addr: page(65).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            &mut exec,
        ),
        VmOutcome::Guest(Err(Errno::Enomem))
    );
    assert!(exec.effects.is_empty());
}

/// Independent page-array oracle that computes expected Linux outcomes and
/// resulting page, backing, range, and page-table state directly from raw
/// requests without inspecting `VmEffect`s.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OraclePage {
    Free,
    Reserved {
        range_id: u64,
        kind: ReservationKind,
    },
    Mapped {
        range_id: u64,
        obj_id: u64,
        obj_offset: u64,
        permissions: NativePermissions,
        maximum: MaxPermissions,
    },
}

impl OraclePage {
    fn range_id(self) -> Option<u64> {
        match self {
            Self::Free => None,
            Self::Reserved { range_id, .. } | Self::Mapped { range_id, .. } => Some(range_id),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FaultPlan {
    None,
    RefuseAt(usize),
    TargetEndedAt(usize),
    LedgerBrokenAt(usize),
}

struct ArmedExecutor {
    plan: FaultPlan,
    step: usize,
    recorded: Vec<VmEffect>,
}

impl ArmedExecutor {
    fn new(plan: FaultPlan) -> Self {
        Self {
            plan,
            step: 0,
            recorded: Vec::new(),
        }
    }
}

impl VmExecutor for ArmedExecutor {
    fn execute(&mut self, effect: VmEffect) -> Result<(), VmExecError> {
        self.recorded.push(effect);
        let cur = self.step;
        self.step += 1;
        match self.plan {
            FaultPlan::None => Ok(()),
            FaultPlan::RefuseAt(at) if at == cur => {
                Err(VmExecError::Refused(NativeRefusal::OutOfMemory))
            }
            FaultPlan::TargetEndedAt(at) if at == cur => Err(VmExecError::TargetEnded),
            FaultPlan::LedgerBrokenAt(at) if at == cur => Err(VmExecError::LedgerBroken),
            FaultPlan::RefuseAt(_) | FaultPlan::TargetEndedAt(_) | FaultPlan::LedgerBrokenAt(_) => {
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OracleClosed {
    Ended,
    Broken,
}

struct IndependentVmOracle {
    base: u64,
    config: VmConfig,
    closed: Option<OracleClosed>,
    brk_current: GuestAddr,
    pages: Vec<OraclePage>,
    objects: BTreeMap<u64, u64>,
    tables: BTreeSet<u32>,
    next_range: u64,
    next_obj: u64,
    last_effects: Vec<VmEffect>,
}

impl IndependentVmOracle {
    fn new(base: PageAddr, num_pages: usize, config: VmConfig) -> Self {
        Self {
            base: base.raw(),
            config,
            closed: None,
            brk_current: config.brk_base.as_guest_addr(),
            pages: vec![OraclePage::Free; num_pages],
            objects: BTreeMap::new(),
            tables: BTreeSet::new(),
            next_range: 1,
            next_obj: 1,
            last_effects: Vec::new(),
        }
    }

    fn closed_outcome<T>(&self) -> Option<VmOutcome<T>> {
        match self.closed {
            None => None,
            Some(OracleClosed::Ended) => Some(VmOutcome::TargetEnded),
            Some(OracleClosed::Broken) => Some(VmOutcome::LedgerBroken),
        }
    }

    fn run_effect(&mut self, effect: VmEffect, plan: FaultPlan) -> VmOutcome<Result<(), Errno>> {
        let step = self.last_effects.len();
        self.last_effects.push(effect);
        match plan {
            FaultPlan::RefuseAt(at) if at == step => VmOutcome::Guest(Err(Errno::Enomem)),
            FaultPlan::TargetEndedAt(at) if at == step => {
                self.closed = Some(OracleClosed::Ended);
                VmOutcome::TargetEnded
            }
            FaultPlan::LedgerBrokenAt(at) if at == step => {
                self.closed = Some(OracleClosed::Broken);
                VmOutcome::LedgerBroken
            }
            FaultPlan::None
            | FaultPlan::RefuseAt(_)
            | FaultPlan::TargetEndedAt(_)
            | FaultPlan::LedgerBrokenAt(_) => VmOutcome::Guest(Ok(())),
        }
    }

    fn page_at(&self, index: usize) -> PageAddr {
        PageAddr::new(self.base + u64::try_from(index).expect("u64") * PAGE_SIZE).expect("aligned")
    }

    fn idx(&self, addr: PageAddr) -> usize {
        usize::try_from((addr.raw() - self.base) / PAGE_SIZE).expect("idx")
    }

    fn range_count(&self) -> usize {
        let mut seen = BTreeSet::new();
        for &p in &self.pages {
            if let Some(id) = p.range_id() {
                seen.insert(id);
            }
        }
        seen.len()
    }

    fn retained_pages(&self) -> u64 {
        self.objects.values().sum()
    }

    fn page_table_count(&self) -> usize {
        1 + self.tables.len()
    }

    fn table_keys_for(span: PageSpan) -> BTreeSet<u32> {
        let mut keys = BTreeSet::new();
        let mut addr = span.start().raw();
        while addr < span.end().raw() {
            let l4 = u32::try_from((addr >> 39) & 0xff).expect("u32");
            let l3 = u32::try_from((addr >> 30) & 0x1ff).expect("u32");
            let l2 = u32::try_from((addr >> 21) & 0x1ff).expect("u32");
            keys.insert((3 << 30) | l4);
            keys.insert((2 << 30) | (l4 << 9) | l3);
            keys.insert((1 << 30) | (l4 << 18) | (l3 << 9) | l2);
            addr += PAGE_SIZE;
        }
        keys
    }

    fn tables_fit(&self, span: PageSpan, perm: NativePermissions) -> bool {
        if !perm.is_accessible() {
            return true;
        }
        let needed = Self::table_keys_for(span)
            .into_iter()
            .filter(|k| !self.tables.contains(k))
            .count();
        self.page_table_count() + needed <= self.config.budget.max_page_tables
    }

    fn charge_tables(&mut self, span: PageSpan, perm: NativePermissions) {
        if perm.is_accessible() {
            for k in Self::table_keys_for(span) {
                self.tables.insert(k);
            }
        }
    }

    fn gc_objects(&mut self) {
        let mut live = BTreeSet::new();
        for &p in &self.pages {
            if let OraclePage::Mapped { obj_id, .. } = p {
                live.insert(obj_id);
            }
        }
        self.objects.retain(|id, _| live.contains(id));
    }

    fn record_initial_mapping(&mut self, req: InitialMappingRequest) {
        let obj = self.next_obj;
        self.next_obj += 1;
        let rid = self.next_range;
        self.next_range += 1;
        self.objects.insert(obj, req.span.pages().raw());
        self.charge_tables(req.span, req.permissions);
        let s = self.idx(req.span.start());
        let e = self.idx(req.span.end());
        for (off, slot) in self.pages[s..e].iter_mut().enumerate() {
            *slot = OraclePage::Mapped {
                range_id: rid,
                obj_id: obj,
                obj_offset: u64::try_from(off).expect("u64"),
                permissions: req.permissions,
                maximum: req.maximum,
            };
        }
    }

    fn record_initial_reservation(&mut self, span: PageSpan, kind: ReservationKind) {
        let rid = self.next_range;
        self.next_range += 1;
        let s = self.idx(span.start());
        let e = self.idx(span.end());
        for slot in &mut self.pages[s..e] {
            *slot = OraclePage::Reserved {
                range_id: rid,
                kind,
            };
        }
    }

    fn split_cut_ends_for_range(&self, s: usize, e: usize) -> usize {
        let left_cut = s > 0
            && self.pages[s].range_id().is_some()
            && self.pages[s - 1].range_id() == self.pages[s].range_id();
        let right_cut = e < self.pages.len()
            && self.pages[e - 1].range_id().is_some()
            && self.pages[e].range_id() == self.pages[e - 1].range_id();
        usize::from(left_cut) + usize::from(right_cut)
    }

    fn reassign_right_overhang(&mut self, e: usize) {
        if e == 0 || e >= self.pages.len() {
            return;
        }
        let Some(old_id) = self.pages[e].range_id() else {
            return;
        };
        if self.pages[e - 1].range_id() != Some(old_id) {
            return;
        }
        let new_id = self.next_range;
        self.next_range += 1;
        for slot in &mut self.pages[e..] {
            match slot {
                OraclePage::Reserved { range_id, .. } | OraclePage::Mapped { range_id, .. }
                    if *range_id == old_id =>
                {
                    *range_id = new_id;
                }
                OraclePage::Free | OraclePage::Reserved { .. } | OraclePage::Mapped { .. } => break,
            }
        }
    }

    fn unmap_range(
        &mut self,
        span: PageSpan,
        plan: FaultPlan,
    ) -> (VmOutcome<Result<(), Errno>>, usize) {
        let s = self.idx(span.start());
        let e = self.idx(span.end());
        // Find contiguous non-free sub-ranges.
        let mut subs: Vec<(usize, usize)> = Vec::new();
        let mut cur = s;
        while cur < e {
            while cur < e && matches!(self.pages[cur], OraclePage::Free) {
                cur += 1;
            }
            if cur >= e {
                break;
            }
            let sub_s = cur;
            while cur < e && !matches!(self.pages[cur], OraclePage::Free) {
                cur += 1;
            }
            subs.push((sub_s, cur));
        }
        if subs.is_empty() {
            return (VmOutcome::Guest(Ok(())), 0);
        }

        // Preflight split peaks across subs.
        let mut sim_ranges = self.range_count();
        for &(sub_s, sub_e) in &subs {
            let cut = self.split_cut_ends_for_range(sub_s, sub_e);
            let mut touched_ids = BTreeSet::new();
            for &p in &self.pages[sub_s..sub_e] {
                if let Some(id) = p.range_id() {
                    touched_ids.insert(id);
                }
            }
            if sim_ranges + cut > self.config.budget.max_ranges {
                return (VmOutcome::Guest(Err(Errno::Enomem)), 0);
            }
            sim_ranges = sim_ranges + cut - touched_ids.len();
        }

        let mut committed = 0usize;
        for &(sub_s, sub_e) in &subs {
            let sub_span = PageSpan::from_bounds(self.page_at(sub_s), self.page_at(sub_e))
                .expect("non-empty sub");
            match self.run_effect(VmEffect::Unmap { span: sub_span }, plan) {
                VmOutcome::Guest(Ok(())) => {}
                VmOutcome::Guest(Err(err)) => return (VmOutcome::Guest(Err(err)), committed),
                VmOutcome::TargetEnded => return (VmOutcome::TargetEnded, committed),
                VmOutcome::LedgerBroken => return (VmOutcome::LedgerBroken, committed),
            }
            self.reassign_right_overhang(sub_e);
            for slot in &mut self.pages[sub_s..sub_e] {
                *slot = OraclePage::Free;
            }
            self.gc_objects();
            committed += 1;
        }
        (VmOutcome::Guest(Ok(())), committed)
    }

    fn munmap(&mut self, span: PageSpan, plan: FaultPlan) -> (VmOutcome<Result<(), Errno>>, usize) {
        self.last_effects.clear();
        if let Some(closed) = self.closed_outcome() {
            return (closed, 0);
        }
        self.unmap_range(span, plan)
    }

    fn brk(&mut self, requested: GuestAddr, plan: FaultPlan) -> VmOutcome<GuestAddr> {
        self.last_effects.clear();
        if let Some(closed) = self.closed_outcome() {
            return closed;
        }
        let current = self.brk_current;
        if requested.raw() == 0
            || requested.raw() < self.config.brk_base.raw()
            || requested.raw() > self.config.brk_limit.raw()
        {
            return VmOutcome::Guest(current);
        }
        let old_p = current.checked_page_up().expect("old_p");
        let new_p = requested.checked_page_up().expect("new_p");
        if new_p == old_p {
            self.brk_current = requested;
            return VmOutcome::Guest(requested);
        }
        if new_p > old_p {
            let span = PageSpan::from_bounds(old_p, new_p).expect("span");
            let s = self.idx(span.start());
            let e = self.idx(span.end());
            if self.pages[s..e]
                .iter()
                .any(|p| !matches!(p, OraclePage::Free))
                || self.range_count() >= self.config.budget.max_ranges
                || self.objects.len() >= self.config.budget.max_objects
                || self.retained_pages() + span.pages().raw()
                    > self.config.budget.max_committed_pages.raw()
                || !self.tables_fit(span, NativePermissions::ReadWrite)
            {
                return VmOutcome::Guest(current);
            }
            let effect = VmEffect::CreateAndMap {
                span,
                permissions: NativePermissions::ReadWrite,
                maximum: MaxPermissions::ReadWrite,
            };
            match self.run_effect(effect, plan) {
                VmOutcome::Guest(Ok(())) => {}
                VmOutcome::Guest(Err(_)) => return VmOutcome::Guest(current),
                VmOutcome::TargetEnded => return VmOutcome::TargetEnded,
                VmOutcome::LedgerBroken => return VmOutcome::LedgerBroken,
            }
            self.record_initial_mapping(InitialMappingRequest {
                span,
                permissions: NativePermissions::ReadWrite,
                maximum: MaxPermissions::ReadWrite,
            });
            self.brk_current = requested;
            return VmOutcome::Guest(requested);
        }

        let shrink = PageSpan::from_bounds(new_p, old_p).expect("shrink");
        match self.unmap_range(shrink, plan).0 {
            VmOutcome::Guest(Ok(())) => {
                self.brk_current = requested;
                VmOutcome::Guest(requested)
            }
            VmOutcome::Guest(Err(_)) => VmOutcome::Guest(current),
            VmOutcome::TargetEnded => VmOutcome::TargetEnded,
            VmOutcome::LedgerBroken => VmOutcome::LedgerBroken,
        }
    }

    fn mmap(&mut self, req: MmapRequest, plan: FaultPlan) -> VmOutcome<Result<PageAddr, Errno>> {
        self.last_effects.clear();
        if let Some(closed) = self.closed_outcome() {
            return closed;
        }
        let Some(pages) = NonZeroPageCount::from_bytes_ceil(req.length) else {
            return VmOutcome::Guest(Err(if req.length == 0 {
                Errno::Einval
            } else {
                Errno::Enomem
            }));
        };
        let Ok(lp) = LinuxProt::from_raw(req.prot) else {
            return VmOutcome::Guest(Err(Errno::Einval));
        };
        let perm = match lp.to_native() {
            Ok(p) => p,
            Err(e) => return VmOutcome::Guest(Err(e)),
        };

        if req.flags & MAP_FIXED != 0 {
            let page_addr = PageAddr::new(req.addr.raw()).expect("aligned");
            let span = PageSpan::new(page_addr, NonZeroPageCount::ONE).expect("1p");
            let i = self.idx(page_addr);
            match self.pages[i] {
                OraclePage::Free => {
                    if self.range_count() >= self.config.budget.max_ranges {
                        return VmOutcome::Guest(Err(Errno::Enomem));
                    }
                    match self.run_effect(VmEffect::Reserve { span }, plan) {
                        VmOutcome::Guest(Ok(())) => {}
                        VmOutcome::Guest(Err(err)) => return VmOutcome::Guest(Err(err)),
                        VmOutcome::TargetEnded => return VmOutcome::TargetEnded,
                        VmOutcome::LedgerBroken => return VmOutcome::LedgerBroken,
                    }
                    self.record_initial_reservation(span, ReservationKind::AnonymousGuard);
                    return VmOutcome::Guest(Ok(page_addr));
                }
                OraclePage::Reserved {
                    kind: ReservationKind::AnonymousGuard,
                    ..
                } => return VmOutcome::Guest(Ok(page_addr)),
                OraclePage::Reserved {
                    kind: ReservationKind::FixedGuard,
                    ..
                } => return VmOutcome::Guest(Err(Errno::Enomem)),
                OraclePage::Mapped { .. } => {
                    let cut = self.split_cut_ends_for_range(i, i + 1);
                    if self.range_count() + cut > self.config.budget.max_ranges {
                        return VmOutcome::Guest(Err(Errno::Enomem));
                    }
                    match self.run_effect(VmEffect::UnmapToReserved { span }, plan) {
                        VmOutcome::Guest(Ok(())) => {}
                        VmOutcome::Guest(Err(err)) => return VmOutcome::Guest(Err(err)),
                        VmOutcome::TargetEnded => return VmOutcome::TargetEnded,
                        VmOutcome::LedgerBroken => return VmOutcome::LedgerBroken,
                    }
                    self.reassign_right_overhang(i + 1);
                    let rid = self.next_range;
                    self.next_range += 1;
                    self.pages[i] = OraclePage::Reserved {
                        range_id: rid,
                        kind: ReservationKind::AnonymousGuard,
                    };
                    self.gc_objects();
                    return VmOutcome::Guest(Ok(page_addr));
                }
            }
        }

        if perm.is_executable() && self.config.exec_policy == ExecPolicy::RefuseAnonExec {
            return VmOutcome::Guest(Err(Errno::Eacces));
        }
        if self.range_count() >= self.config.budget.max_ranges
            || self.objects.len() >= self.config.budget.max_objects
            || self.retained_pages() + pages.raw() > self.config.budget.max_committed_pages.raw()
        {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        let win_s = self.idx(self.config.mmap_window.start());
        let win_e = self.idx(self.config.mmap_window.end());
        let len_p = usize::try_from(pages.raw()).expect("usize");

        let mut chosen: Option<PageSpan> = None;
        if req.addr.raw() != 0 {
            let hp = req.addr.page_down();
            if let Some(cand) = PageSpan::new(hp, pages)
                && self.config.mmap_window.contains(cand)
                && self.tables_fit(cand, perm)
            {
                let s = self.idx(cand.start());
                let e = self.idx(cand.end());
                if self.pages[s..e]
                    .iter()
                    .all(|p| matches!(p, OraclePage::Free))
                {
                    chosen = Some(cand);
                }
            }
        }
        if chosen.is_none() {
            let mut cur = win_s;
            while cur < win_e {
                while cur < win_e && !matches!(self.pages[cur], OraclePage::Free) {
                    cur += 1;
                }
                let gap_s = cur;
                while cur < win_e && matches!(self.pages[cur], OraclePage::Free) {
                    cur += 1;
                }
                if cur - gap_s >= len_p {
                    let start = self.page_at(gap_s);
                    let cand = PageSpan::new(start, pages).expect("span");
                    if self.tables_fit(cand, perm) {
                        chosen = Some(cand);
                        break;
                    }
                }
            }
        }

        let Some(span) = chosen else {
            return VmOutcome::Guest(Err(Errno::Enomem));
        };
        let max = match self.config.exec_policy {
            ExecPolicy::RefuseAnonExec => MaxPermissions::ReadWrite,
            ExecPolicy::AllowAnonExec => MaxPermissions::ReadWriteExecute,
        };
        let effect = VmEffect::CreateAndMap {
            span,
            permissions: perm,
            maximum: max,
        };
        match self.run_effect(effect, plan) {
            VmOutcome::Guest(Ok(())) => {}
            VmOutcome::Guest(Err(err)) => return VmOutcome::Guest(Err(err)),
            VmOutcome::TargetEnded => return VmOutcome::TargetEnded,
            VmOutcome::LedgerBroken => return VmOutcome::LedgerBroken,
        }
        self.record_initial_mapping(InitialMappingRequest {
            span,
            permissions: perm,
            maximum: max,
        });
        VmOutcome::Guest(Ok(span.start()))
    }

    fn mprotect(&mut self, req: MprotectRequest, plan: FaultPlan) -> VmOutcome<Result<(), Errno>> {
        self.last_effects.clear();
        if let Some(closed) = self.closed_outcome() {
            return closed;
        }
        let Ok(lp) = LinuxProt::from_raw(req.prot) else {
            return VmOutcome::Guest(Err(Errno::Einval));
        };
        let perm = match lp.to_native() {
            Ok(p) => p,
            Err(e) => return VmOutcome::Guest(Err(e)),
        };
        let start = PageAddr::new(req.addr.raw()).expect("aligned");
        let pages = NonZeroPageCount::from_bytes_ceil(req.length).expect("non-zero");
        let span = PageSpan::new(start, pages).expect("span");
        let s = self.idx(span.start());
        let e = self.idx(span.end());

        if self.pages[s..e]
            .iter()
            .any(|p| matches!(p, OraclePage::Free))
        {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        // Whole single anonymous guard?
        if let OraclePage::Reserved {
            range_id,
            kind: ReservationKind::AnonymousGuard,
        } = self.pages[s]
        {
            let all_same = self.pages[s..e]
                .iter()
                .all(|p| p.range_id() == Some(range_id));
            let no_left = s == 0 || self.pages[s - 1].range_id() != Some(range_id);
            let no_right = e >= self.pages.len() || self.pages[e].range_id() != Some(range_id);
            if all_same && no_left && no_right {
                if !perm.is_accessible() {
                    return VmOutcome::Guest(Ok(()));
                }
                if perm.is_executable() && self.config.exec_policy == ExecPolicy::RefuseAnonExec {
                    return VmOutcome::Guest(Err(Errno::Eacces));
                }
                if self.objects.len() >= self.config.budget.max_objects
                    || self.retained_pages() + span.pages().raw()
                        > self.config.budget.max_committed_pages.raw()
                    || !self.tables_fit(span, perm)
                {
                    return VmOutcome::Guest(Err(Errno::Enomem));
                }
                let max = match self.config.exec_policy {
                    ExecPolicy::RefuseAnonExec => MaxPermissions::ReadWrite,
                    ExecPolicy::AllowAnonExec => MaxPermissions::ReadWriteExecute,
                };
                let effect = VmEffect::CreateAndMapInReserved {
                    span,
                    permissions: perm,
                    maximum: max,
                };
                match self.run_effect(effect, plan) {
                    VmOutcome::Guest(Ok(())) => {}
                    VmOutcome::Guest(Err(err)) => return VmOutcome::Guest(Err(err)),
                    VmOutcome::TargetEnded => return VmOutcome::TargetEnded,
                    VmOutcome::LedgerBroken => return VmOutcome::LedgerBroken,
                }
                self.record_initial_mapping(InitialMappingRequest {
                    span,
                    permissions: perm,
                    maximum: max,
                });
                return VmOutcome::Guest(Ok(()));
            }
        }

        if self.pages[s..e]
            .iter()
            .any(|p| matches!(p, OraclePage::Reserved { .. }))
        {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        for &p in &self.pages[s..e] {
            if let OraclePage::Mapped { maximum, .. } = p
                && !perm.is_within(maximum)
            {
                return VmOutcome::Guest(Err(Errno::Eacces));
            }
        }

        let cut = self.split_cut_ends_for_range(s, e);
        if self.range_count() + cut > self.config.budget.max_ranges || !self.tables_fit(span, perm)
        {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }
        let effect = VmEffect::Protect {
            span,
            permissions: perm,
        };
        match self.run_effect(effect, plan) {
            VmOutcome::Guest(Ok(())) => {}
            VmOutcome::Guest(Err(err)) => return VmOutcome::Guest(Err(err)),
            VmOutcome::TargetEnded => return VmOutcome::TargetEnded,
            VmOutcome::LedgerBroken => return VmOutcome::LedgerBroken,
        }

        self.charge_tables(span, perm);
        let left_cut = s > 0 && self.pages[s - 1].range_id() == self.pages[s].range_id();
        self.reassign_right_overhang(e);
        if left_cut {
            let old_left = self.pages[s].range_id();
            let new_mid = self.next_range;
            self.next_range += 1;
            for slot in &mut self.pages[s..e] {
                if slot.range_id() == old_left {
                    if let OraclePage::Mapped { range_id, .. } = slot {
                        *range_id = new_mid;
                    }
                } else {
                    break;
                }
            }
        }
        for slot in &mut self.pages[s..e] {
            if let OraclePage::Mapped { permissions, .. } = slot {
                *permissions = perm;
            }
        }
        VmOutcome::Guest(Ok(()))
    }
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        let raw = self.next_u64() % u64::try_from(bound).expect("non-zero");
        usize::try_from(raw).expect("fits usize")
    }
}

fn assert_ledger_equals_oracle(ledger: &MemoryLedger, oracle: &IndependentVmOracle) {
    assert_eq!(ledger.is_closed(), oracle.closed.is_some());
    if oracle.closed.is_some() {
        return;
    }
    assert_eq!(ledger.current_brk(), oracle.brk_current);
    assert_eq!(ledger.range_count(), oracle.range_count());
    assert_eq!(ledger.active_backing_count(), oracle.objects.len());
    assert_eq!(
        ledger.retained_committed_pages().raw(),
        oracle.retained_pages()
    );
    assert_eq!(ledger.page_table_count(), oracle.page_table_count());

    let mut backing_to_oracle: BTreeMap<BackingId, u64> = BTreeMap::new();
    let mut oracle_to_backing: BTreeMap<u64, BackingId> = BTreeMap::new();
    for (idx, &expected) in oracle.pages.iter().enumerate() {
        let addr = oracle.page_at(idx);
        let actual = region_at(ledger, addr.as_guest_addr());
        match (actual, expected) {
            (None, OraclePage::Free) => {}
            (
                Some(LedgerRegion {
                    kind: RegionKind::Reserved(ak),
                    ..
                }),
                OraclePage::Reserved { kind: ek, .. },
            ) => assert_eq!(ak, ek, "page {idx} reservation kind"),
            (
                Some(LedgerRegion {
                    span,
                    kind: RegionKind::Mapped(am),
                }),
                OraclePage::Mapped {
                    obj_id,
                    obj_offset,
                    permissions,
                    maximum,
                    ..
                },
            ) => {
                assert_eq!(am.permissions, permissions, "page {idx} perm");
                assert_eq!(am.maximum, maximum, "page {idx} max");
                let page_off = am.offset_pages.raw()
                    + span.start().pages_until(addr).expect("within span").raw();
                assert_eq!(page_off, obj_offset, "page {idx} object offset");
                let expected_id = *backing_to_oracle.entry(am.backing).or_insert(obj_id);
                assert_eq!(expected_id, obj_id, "page {idx} backing->oracle identity");
                let expected_backing = *oracle_to_backing.entry(obj_id).or_insert(am.backing);
                assert_eq!(
                    expected_backing, am.backing,
                    "page {idx} oracle->backing identity"
                );
                let actual_backing_pages = ledger
                    .backings
                    .binary_search_by_key(&am.backing, |r| r.id)
                    .ok()
                    .and_then(|pos| ledger.backings.get(pos))
                    .expect("live backing")
                    .committed_pages
                    .raw();
                assert_eq!(
                    actual_backing_pages,
                    *oracle.objects.get(&obj_id).expect("oracle object"),
                    "page {idx} backing size"
                );
            }
            (a, e) => panic!("page {idx} mismatch: actual={a:?}, expected={e:?}"),
        }
    }
}

#[test]
fn random_requests_match_independent_page_oracle() {
    const SEEDS: [u64; 10] = [1, 7, 13, 42, 99, 256, 1337, 4096, 0xabcd_1234, 0x9876_5432];
    const NUM_PAGES: usize = 64;
    // Arena straddles the 2 MiB L1 boundary at 0x0020_0000:
    // pages 0..32 lie in chunk 0, pages 32..64 lie in chunk 1.
    let base = PageAddr::new(0x001e_0000).expect("aligned");
    let arena_page = |idx: usize| -> PageAddr {
        PageAddr::new(base.raw() + u64::try_from(idx).expect("u64") * PAGE_SIZE).expect("aligned")
    };
    let ops_per_seed: usize = if cfg!(miri) { 25 } else { 220 };
    let seed_count: usize = if cfg!(miri) { 4 } else { SEEDS.len() };

    let mut partial_unmap_failures = 0usize;
    let mut target_ended_hits = 0usize;
    let mut ledger_broken_hits = 0usize;
    let mut deferred_table_allocs = 0usize;
    let mut retained_exceeded_mapped = 0usize;

    for &seed in &SEEDS[..seed_count] {
        let mut rng = Rng::new(seed);
        let exec_policy = if seed % 2 == 0 {
            ExecPolicy::AllowAnonExec
        } else {
            ExecPolicy::RefuseAnonExec
        };
        let config = VmConfig {
            bounds: PageSpan::new(base, NonZeroPageCount::new(64).expect("64")).expect("bounds"),
            mmap_window: PageSpan::new(arena_page(20), NonZeroPageCount::new(40).expect("40"))
                .expect("window"),
            brk_base: arena_page(4),
            brk_limit: arena_page(18),
            budget: VmBudget {
                max_ranges: 24,
                max_committed_pages: PageCount::new(40),
                max_objects: 20,
                max_page_tables: 5, // Root + L3 + L2 + both L1s = 5 max
            },
            exec_policy,
        };

        let mut ledger = MemoryLedger::new(config).expect("ledger");
        let mut oracle = IndependentVmOracle::new(base, NUM_PAGES, config);

        // Initial .text in chunk 0 (pages 0..2) and stack guard in chunk 1 (page 62).
        let text = InitialMappingRequest {
            span: PageSpan::new(arena_page(0), NonZeroPageCount::new(2).expect("2")).expect("span"),
            permissions: NativePermissions::ReadExecute,
            maximum: MaxPermissions::ReadExecute,
        };
        ledger.record_initial_mapping(text).expect("text");
        oracle.record_initial_mapping(text);

        let guard = PageSpan::new(arena_page(62), NonZeroPageCount::ONE).expect("guard");
        ledger
            .record_initial_reservation(guard, ReservationKind::FixedGuard)
            .expect("guard");
        oracle.record_initial_reservation(guard, ReservationKind::FixedGuard);

        // Seed one PROT_NONE mapping in chunk 1 (page 36) so random mprotect
        // exercises deferred page-table allocation across the 2 MiB boundary.
        let deferred = MmapRequest {
            addr: arena_page(36).as_guest_addr(),
            length: 2 * PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        };
        let mut init_exec = ArmedExecutor::new(FaultPlan::None);
        assert_eq!(
            ledger.mmap(deferred, &mut init_exec),
            oracle.mmap(deferred, FaultPlan::None)
        );
        assert_eq!(init_exec.recorded, oracle.last_effects);
        assert_eq!(ledger.page_table_count(), 4);

        for op_idx in 0..ops_per_seed {
            let plan = if op_idx >= ops_per_seed - 5 && oracle.closed.is_none() {
                if seed % 2 == 0 {
                    FaultPlan::TargetEndedAt(0)
                } else {
                    FaultPlan::LedgerBrokenAt(0)
                }
            } else if rng.next_usize(10) == 0 {
                FaultPlan::RefuseAt(1)
            } else if rng.next_usize(10) == 0 {
                FaultPlan::RefuseAt(0)
            } else {
                FaultPlan::None
            };
            let mut exec = ArmedExecutor::new(plan);

            let prev_tables = ledger.page_table_count();
            match rng.next_usize(10) {
                // brk
                0..=1 => {
                    let target = if rng.next_usize(8) == 0 {
                        GuestAddr::new(0)
                    } else {
                        let p = 2 + rng.next_usize(18);
                        GuestAddr::new(arena_page(p).raw() + (rng.next_u64() % PAGE_SIZE))
                    };
                    let actual = ledger.brk(target, &mut exec);
                    let expected = oracle.brk(target, plan);
                    assert_eq!(actual, expected, "seed {seed} op {op_idx} brk");
                    if matches!(actual, VmOutcome::TargetEnded) {
                        target_ended_hits += 1;
                    } else if matches!(actual, VmOutcome::LedgerBroken) {
                        ledger_broken_hits += 1;
                    }
                }
                // non-fixed anonymous mmap (including PROT_NONE in chunk 1!)
                2..=4 => {
                    let pages = 1 + rng.next_usize(5);
                    let len = u64::try_from(pages).expect("u64") * PAGE_SIZE
                        - (rng.next_u64() % PAGE_SIZE);
                    let prot = if op_idx < 10 || rng.next_usize(3) == 0 {
                        PROT_NONE
                    } else {
                        rng.next_u64() & 0x7
                    };
                    let hint = if rng.next_usize(2) == 0 {
                        GuestAddr::new(0)
                    } else {
                        arena_page(20 + rng.next_usize(40)).as_guest_addr()
                    };
                    let req = MmapRequest {
                        addr: hint,
                        length: len.max(1),
                        prot,
                        flags: MAP_PRIVATE | MAP_ANONYMOUS,
                        backing: MmapBacking::Anonymous,
                        offset: 0,
                    };
                    let actual = ledger.mmap(req, &mut exec);
                    let expected = oracle.mmap(req, plan);
                    assert_eq!(actual, expected, "seed {seed} op {op_idx} mmap");
                    if matches!(actual, VmOutcome::TargetEnded) {
                        target_ended_hits += 1;
                    } else if matches!(actual, VmOutcome::LedgerBroken) {
                        ledger_broken_hits += 1;
                    }
                }
                // fixed 1-page PROT_NONE guard
                5 => {
                    let idx = rng.next_usize(NUM_PAGES);
                    let req = MmapRequest {
                        addr: arena_page(idx).as_guest_addr(),
                        length: PAGE_SIZE,
                        prot: PROT_NONE,
                        flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                        backing: MmapBacking::Anonymous,
                        offset: 0,
                    };
                    let actual = ledger.mmap(req, &mut exec);
                    let expected = oracle.mmap(req, plan);
                    assert_eq!(actual, expected, "seed {seed} op {op_idx} fixed guard");
                    if matches!(actual, VmOutcome::TargetEnded) {
                        target_ended_hits += 1;
                    } else if matches!(actual, VmOutcome::LedgerBroken) {
                        ledger_broken_hits += 1;
                    }
                }
                // munmap
                6..=7 => {
                    let start = rng.next_usize(NUM_PAGES);
                    let len_pages = 1 + rng.next_usize((NUM_PAGES - start).min(18));
                    let req = MunmapRequest {
                        addr: arena_page(start).as_guest_addr(),
                        length: u64::try_from(len_pages).expect("u64") * PAGE_SIZE,
                    };
                    let actual = ledger.munmap(req, &mut exec);
                    let span = PageSpan::new(
                        arena_page(start),
                        NonZeroPageCount::new(u64::try_from(len_pages).expect("u64")).expect("nz"),
                    )
                    .expect("span");
                    let (expected, committed) = oracle.munmap(span, plan);
                    assert_eq!(actual, expected, "seed {seed} op {op_idx} munmap");
                    if matches!(actual, VmOutcome::Guest(Err(Errno::Enomem))) && committed > 0 {
                        partial_unmap_failures += 1;
                    }
                    if matches!(actual, VmOutcome::TargetEnded) {
                        target_ended_hits += 1;
                    } else if matches!(actual, VmOutcome::LedgerBroken) {
                        ledger_broken_hits += 1;
                    }
                }
                // mprotect
                _ => {
                    let start = rng.next_usize(NUM_PAGES);
                    let len_pages = 1 + rng.next_usize((NUM_PAGES - start).min(6));
                    let prot = rng.next_u64() & 0x7;
                    let req = MprotectRequest {
                        addr: arena_page(start).as_guest_addr(),
                        length: u64::try_from(len_pages).expect("u64") * PAGE_SIZE,
                        prot,
                    };
                    let actual = ledger.mprotect(req, &mut exec);
                    let expected = oracle.mprotect(req, plan);
                    assert_eq!(actual, expected, "seed {seed} op {op_idx} mprotect");
                    if ledger.page_table_count() > prev_tables {
                        deferred_table_allocs += 1;
                    }
                    if matches!(actual, VmOutcome::TargetEnded) {
                        target_ended_hits += 1;
                    } else if matches!(actual, VmOutcome::LedgerBroken) {
                        ledger_broken_hits += 1;
                    }
                }
            }

            assert_eq!(
                exec.recorded, oracle.last_effects,
                "seed {seed} op {op_idx} native effects"
            );
            if !ledger.is_closed() && ledger.retained_committed_pages() > ledger.mapped_pages() {
                retained_exceeded_mapped += 1;
            }
            assert_ledger_equals_oracle(&ledger, &oracle);
        }
    }

    if !cfg!(miri) {
        assert!(
            partial_unmap_failures > 0,
            "random runs must reach a failure after a committed unmap span"
        );
        assert!(
            target_ended_hits > 0,
            "random runs must exercise TargetEnded closure"
        );
        assert!(
            ledger_broken_hits > 0,
            "random runs must exercise LedgerBroken closure"
        );
        assert!(
            deferred_table_allocs > 0,
            "random runs must allocate page tables on accessible mprotect"
        );
        assert!(
            retained_exceeded_mapped > 0,
            "random runs must exercise retained backing > mapped pages"
        );
    }
}
