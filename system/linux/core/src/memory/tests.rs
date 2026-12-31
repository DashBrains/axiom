use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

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

/// Simple executor that records every emitted effect and fails the configured
/// 0-based effect index when requested.
struct ScriptedExecutor {
    effects: Vec<VmEffect>,
    fail_on_call: Option<(usize, NativeVmError)>,
}

impl ScriptedExecutor {
    fn succeed_all() -> Self {
        Self {
            effects: Vec::new(),
            fail_on_call: None,
        }
    }

    fn fail_at(index: usize, error: NativeVmError) -> Self {
        Self {
            effects: Vec::new(),
            fail_on_call: Some((index, error)),
        }
    }
}

impl VmExecutor for ScriptedExecutor {
    fn execute(&mut self, effect: VmEffect) -> Result<(), NativeVmError> {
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
    let text = span_pages(0, 4);
    let _ = ledger
        .record_initial_mapping(InitialMappingRequest {
            span: text,
            permissions: NativePermissions::ReadExecute,
            maximum: MaxPermissions::ReadExecute,
            origin: MappingOrigin::Image,
        })
        .expect("record text");

    // Overlapping initial mapping fails.
    assert_eq!(
        ledger.record_initial_mapping(InitialMappingRequest {
            span: span_pages(2, 2),
            permissions: NativePermissions::Read,
            maximum: MaxPermissions::Read,
            origin: MappingOrigin::Image,
        }),
        Err(InitialRecordError::Overlap)
    );
    // Above maximum fails.
    assert_eq!(
        ledger.record_initial_mapping(InitialMappingRequest {
            span: span_pages(6, 2),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::Read,
            origin: MappingOrigin::Image,
        }),
        Err(InitialRecordError::AboveMaximum)
    );
    // Outside bounds fails.
    assert_eq!(
        ledger.record_initial_reservation(span_pages(600, 1), ReservationKind::FixedGuard),
        Err(InitialRecordError::OutsideBounds)
    );
}

#[test]
fn brk_growth_subpage_retention_guard_and_shrink() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();
    let base = page(16).as_guest_addr();

    // Query returns base with no effects.
    let q = ledger.begin_brk(GuestAddr::new(0)).run(&mut exec);
    assert_eq!(
        q,
        BrkResult::Unchanged {
            current: base,
            reason: BrkRefusal::Query,
        }
    );
    assert!(exec.effects.is_empty());

    // Below base or above limit returns previous break.
    assert_eq!(
        ledger
            .begin_brk(GuestAddr::new(base.raw() - 1))
            .run(&mut exec)
            .returned_addr(),
        base
    );
    assert_eq!(
        ledger
            .begin_brk(GuestAddr::new(page(48).raw() + 1))
            .run(&mut exec)
            .returned_addr(),
        base
    );

    // Grow by 8,192 bytes (2 pages), matching BusyBox echo/ls.
    let grown = GuestAddr::new(base.raw() + 2 * PAGE_SIZE);
    let r = ledger.begin_brk(grown).run(&mut exec);
    assert_eq!(r, BrkResult::Updated(grown));
    assert_eq!(
        exec.effects,
        [VmEffect::CreateAndMap {
            span: span_pages(16, 2),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::ReadWrite,
        }]
    );

    // Place a 1-page fixed PROT_NONE guard on the first heap page (BusyBox pattern).
    exec.effects.clear();
    let guard = ledger
        .begin_mmap(MmapRequest {
            addr: base,
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec);
    assert_eq!(guard, Ok(page(16)));
    assert_eq!(
        exec.effects,
        [VmEffect::UnmapToReserved {
            span: span_pages(16, 1),
        }]
    );
    // Backing is still 2 pages because page 17 still references the heap object!
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(2));
    assert_eq!(ledger.mapped_pages(), PageCount::new(1));

    // Sub-page growth on a new page (byte +100 into page 18), then sub-page move within page 18.
    exec.effects.clear();
    let brk_p18a = GuestAddr::new(page(18).raw() + 100);
    assert_eq!(
        ledger.begin_brk(brk_p18a).run(&mut exec),
        BrkResult::Updated(brk_p18a)
    );
    assert_eq!(exec.effects.len(), 1);

    exec.effects.clear();
    let brk_p18b = GuestAddr::new(page(18).raw() + 250);
    assert_eq!(
        ledger.begin_brk(brk_p18b).run(&mut exec),
        BrkResult::Updated(brk_p18b)
    );
    assert!(exec.effects.is_empty());

    // Sub-page shrink within page 18 retains page 18 and emits no unmap.
    let brk_p18c = GuestAddr::new(page(18).raw() + 50);
    assert_eq!(
        ledger.begin_brk(brk_p18c).run(&mut exec),
        BrkResult::Updated(brk_p18c)
    );
    assert!(exec.effects.is_empty());

    // Shrink back to base releases all pages (guard + page 17 + page 18) and frees both backings.
    exec.effects.clear();
    assert_eq!(
        ledger.begin_brk(base).run(&mut exec),
        BrkResult::Updated(base)
    );
    assert_eq!(
        exec.effects,
        [VmEffect::Unmap {
            span: span_pages(16, 3),
        }]
    );
    assert_eq!(ledger.retained_committed_pages(), PageCount::ZERO);
    assert_eq!(ledger.active_backing_count(), 0);
    assert_eq!(ledger.range_count(), 0);

    // Failed native grow keeps previous break and ledger unchanged.
    let mut failing = ScriptedExecutor::fail_at(0, NativeVmError::OutOfMemory);
    let failed = ledger.begin_brk(grown).run(&mut failing);
    assert_eq!(
        failed,
        BrkResult::Unchanged {
            current: base,
            reason: BrkRefusal::NativeFailed(NativeVmError::OutOfMemory),
        }
    );
    assert_eq!(ledger.current_brk(), base);
    assert_eq!(ledger.range_count(), 0);

    // Multi-span brk shrink with a hole and partial native failure on span 2:
    // span 1 stays removed while brk remains at the previous break.
    let four_pages = GuestAddr::new(base.raw() + 4 * PAGE_SIZE);
    assert_eq!(
        ledger.begin_brk(four_pages).run(&mut exec),
        BrkResult::Updated(four_pages)
    );
    // Punch hole at page 17, leaving [16..17) and [18..20).
    ledger
        .begin_munmap(MunmapRequest {
            addr: page(17).as_guest_addr(),
            length: PAGE_SIZE,
        })
        .run(&mut exec)
        .expect("punch hole in heap");

    let mut partial_shrink = ScriptedExecutor::fail_at(1, NativeVmError::OutOfMemory);
    let shrink_res = ledger.begin_brk(base).run(&mut partial_shrink);
    assert_eq!(
        shrink_res,
        BrkResult::Unchanged {
            current: four_pages,
            reason: BrkRefusal::NativeFailed(NativeVmError::OutOfMemory),
        }
    );
    assert!(ledger.region_at(page(16).as_guest_addr()).is_none());
    assert!(ledger.region_at(page(18).as_guest_addr()).is_some());
    assert_eq!(ledger.current_brk(), four_pages);
}

#[test]
fn mmap_errors_advisory_hints_and_fixed_guards() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    // Record a stack guard so we can verify fixed anonymous guard cannot replace it.
    ledger
        .record_initial_reservation(span_pages(10, 1), ReservationKind::FixedGuard)
        .expect("stack guard");

    let error_cases = [
        // Zero length -> EINVAL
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
        // Rounding overflow -> ENOMEM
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
        // Unaligned offset -> EINVAL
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
        // Bad fd for file map -> EBADF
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
        // Fixture file without mapping support -> ENODEV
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
        // Shared anonymous unsupported -> EINVAL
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
        // Missing sharing type -> EINVAL
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Einval,
        ),
        // Unknown flag -> EINVAL
        (
            MmapRequest {
                addr: GuestAddr::new(0),
                length: PAGE_SIZE,
                prot: PROT_READ,
                flags: MAP_PRIVATE | MAP_ANONYMOUS | 0x4000,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Einval,
        ),
        // W+X refused -> EACCES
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
        // PROT_EXEC under RefuseAnonExec -> EACCES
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
        // Multi-page fixed none unsupported -> EINVAL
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
        // One-page fixed RW unsupported -> EINVAL
        (
            MmapRequest {
                addr: page(80).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ | PROT_WRITE,
                flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Einval,
        ),
        // Unaligned fixed address -> EINVAL
        (
            MmapRequest {
                addr: GuestAddr::new(page(80).raw() + 16),
                length: PAGE_SIZE,
                prot: PROT_NONE,
                flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                backing: MmapBacking::Anonymous,
                offset: 0,
            },
            Errno::Einval,
        ),
        // Fixed guard over stack guard -> ENOMEM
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
        assert_eq!(ledger.begin_mmap(req).run(&mut exec), Err(expected));
    }
    assert!(exec.effects.is_empty());

    // Advisory hint inside mmap_window is honored when free (length rounds up: 1 -> 1 page).
    let hint = page(100);
    let mapped = ledger
        .begin_mmap(MmapRequest {
            addr: GuestAddr::new(hint.raw() + 17),
            length: 1,
            prot: PROT_WRITE, // promotes to RW
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec);
    assert_eq!(mapped, Ok(hint));
    assert_eq!(
        exec.effects,
        [VmEffect::CreateAndMap {
            span: span_pages(100, 1),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::ReadWrite,
        }]
    );

    // Same hint now busy -> falls back to start of mmap_window (page 64).
    exec.effects.clear();
    let fallback = ledger
        .begin_mmap(MmapRequest {
            addr: hint.as_guest_addr(),
            length: PAGE_SIZE + 1, // rounds up to 2 pages
            prot: PROT_READ,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec);
    assert_eq!(fallback, Ok(page(64)));

    // Fixed 1-page PROT_NONE guard on a free page uses Reserve; repeating it is a no-op!
    exec.effects.clear();
    let free_guard = ledger
        .begin_mmap(MmapRequest {
            addr: page(120).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec);
    assert_eq!(free_guard, Ok(page(120)));
    assert_eq!(
        exec.effects,
        [VmEffect::Reserve {
            span: span_pages(120, 1),
        }]
    );

    exec.effects.clear();
    let repeat_guard = ledger
        .begin_mmap(MmapRequest {
            addr: page(120).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec);
    assert_eq!(repeat_guard, Ok(page(120)));
    assert!(exec.effects.is_empty());
}

#[test]
fn munmap_holes_retained_backing_and_partial_native_failure() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    // Map 10 pages at page 64..74, leave hole 74..76, map 4 pages at 76..80.
    let first = ledger
        .begin_mmap(MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 10 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("map first");
    assert_eq!(first, page(64));

    let second = ledger
        .begin_mmap(MmapRequest {
            addr: page(76).as_guest_addr(),
            length: 4 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("map second");
    assert_eq!(second, page(76));
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(14));

    // Punch a 4-page hole in the middle of the 10-page mapping: retained backing stays 14!
    exec.effects.clear();
    ledger
        .begin_munmap(MunmapRequest {
            addr: page(66).as_guest_addr(),
            length: 4 * PAGE_SIZE,
        })
        .run(&mut exec)
        .expect("middle punch");
    assert_eq!(ledger.mapped_pages(), PageCount::new(10));
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(14));
    assert_eq!(ledger.active_backing_count(), 2);

    // Unmapping a pure hole succeeds with 0 effects.
    exec.effects.clear();
    ledger
        .begin_munmap(MunmapRequest {
            addr: page(67).as_guest_addr(),
            length: 2 * PAGE_SIZE,
        })
        .run(&mut exec)
        .expect("pure hole");
    assert!(exec.effects.is_empty());

    // Unmap across [70..80) covers two spans separated by hole 74..76:
    // fail the second native Unmap call -> first removal is retained, second stays mapped!
    let mut partial = ScriptedExecutor::fail_at(1, NativeVmError::OutOfMemory);
    let err = ledger
        .begin_munmap(MunmapRequest {
            addr: page(70).as_guest_addr(),
            length: 10 * PAGE_SIZE,
        })
        .run(&mut partial);
    assert_eq!(err, Err(Errno::Enomem));
    assert_eq!(
        partial.effects,
        [
            VmEffect::Unmap {
                span: span_pages(70, 4),
            },
            VmEffect::Unmap {
                span: span_pages(76, 4),
            },
        ]
    );
    // Span 70..74 is gone, span 76..80 is still mapped, and backing 1 still retained by 64..66!
    assert!(ledger.region_at(page(70).as_guest_addr()).is_none());
    assert!(ledger.region_at(page(76).as_guest_addr()).is_some());
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(14));

    // Removing the final tail 64..66 releases the entire 10-page backing object!
    ledger
        .begin_munmap(MunmapRequest {
            addr: page(64).as_guest_addr(),
            length: 2 * PAGE_SIZE,
        })
        .run(&mut exec)
        .expect("drop final piece");
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(4));
    assert_eq!(ledger.active_backing_count(), 1);
}

#[test]
fn mprotect_guards_maximums_mixed_ranges_and_splits() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::AllowAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    // Record .text (RX max RX) and stack guard (FixedGuard).
    ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span_pages(0, 2),
            permissions: NativePermissions::ReadExecute,
            maximum: MaxPermissions::ReadExecute,
            origin: MappingOrigin::Image,
        })
        .expect("text");
    ledger
        .record_initial_reservation(span_pages(4, 1), ReservationKind::FixedGuard)
        .expect("stack guard");

    // Create a 3-page anonymous mapping and a 1-page fixed anonymous guard right after it.
    let base = ledger
        .begin_mmap(MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 3 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("anon 3 pages");
    assert_eq!(base, page(64));

    let guard = ledger
        .begin_mmap(MmapRequest {
            addr: page(67).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("anon guard");
    assert_eq!(guard, page(67));

    // Error table for mprotect.
    let err_cases = [
        // Unaligned address -> EINVAL
        (
            MprotectRequest {
                addr: GuestAddr::new(page(64).raw() + 1),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            Errno::Einval,
        ),
        // Unknown prot -> EINVAL
        (
            MprotectRequest {
                addr: page(64).as_guest_addr(),
                length: PAGE_SIZE,
                prot: 0x10,
            },
            Errno::Einval,
        ),
        // W+X -> EACCES
        (
            MprotectRequest {
                addr: page(64).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_WRITE | PROT_EXEC,
            },
            Errno::Eacces,
        ),
        // Writing to .text (above max RX) -> EACCES
        (
            MprotectRequest {
                addr: page(0).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ | PROT_WRITE,
            },
            Errno::Eacces,
        ),
        // Hole -> ENOMEM
        (
            MprotectRequest {
                addr: page(2).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            },
            Errno::Enomem,
        ),
        // Stack guard -> ENOMEM
        (
            MprotectRequest {
                addr: page(4).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ | PROT_WRITE,
            },
            Errno::Enomem,
        ),
        // Mixed mapped + anonymous guard -> ENOMEM
        (
            MprotectRequest {
                addr: page(66).as_guest_addr(),
                length: 2 * PAGE_SIZE,
                prot: PROT_READ,
            },
            Errno::Enomem,
        ),
    ];

    exec.effects.clear();
    for (req, expected) in err_cases {
        assert_eq!(ledger.begin_mprotect(req).run(&mut exec), Err(expected));
    }
    assert!(exec.effects.is_empty());

    // Zero-length mprotect on valid aligned address and non-W+X prot is a no-op.
    assert_eq!(
        ledger
            .begin_mprotect(MprotectRequest {
                addr: page(200).as_guest_addr(),
                length: 0,
                prot: PROT_READ,
            })
            .run(&mut exec),
        Ok(())
    );
    assert!(exec.effects.is_empty());

    // Protecting middle page of 3-page mapping to PROT_EXEC (promoted to RX) splits into 3 ranges!
    exec.effects.clear();
    assert_eq!(
        ledger
            .begin_mprotect(MprotectRequest {
                addr: page(65).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_EXEC,
            })
            .run(&mut exec),
        Ok(())
    );
    assert_eq!(
        exec.effects,
        [VmEffect::Protect {
            span: span_pages(65, 1),
            permissions: NativePermissions::ReadExecute,
        }]
    );
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(5)); // 2 (.text) + 3 (anon)

    // PROT_NONE on anonymous guard is a no-op.
    exec.effects.clear();
    assert_eq!(
        ledger
            .begin_mprotect(MprotectRequest {
                addr: page(67).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_NONE,
            })
            .run(&mut exec),
        Ok(())
    );
    assert!(exec.effects.is_empty());

    // Enabling the whole anonymous guard allocates a new zeroed backing via CreateAndMapInReserved.
    assert_eq!(
        ledger
            .begin_mprotect(MprotectRequest {
                addr: page(67).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_WRITE, // promotes to RW
            })
            .run(&mut exec),
        Ok(())
    );
    assert_eq!(
        exec.effects,
        [VmEffect::CreateAndMapInReserved {
            span: span_pages(67, 1),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::ReadWriteExecute,
        }]
    );
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(6));
}

#[test]
fn budgets_enforce_ranges_splits_and_monotone_page_tables() {
    // Test range split preflight: max_ranges = 2, 1 mapping of 3 pages,
    // middle protect needs +2 ranges (total 3 > 2) -> ENOMEM before any native call!
    let mut split_ledger = MemoryLedger::new(VmConfig {
        budget: VmBudget {
            max_ranges: 2,
            max_committed_pages: PageCount::new(16),
            max_objects: 8,
            max_page_tables: 16,
        },
        ..default_config(ExecPolicy::RefuseAnonExec)
    })
    .expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();
    let _ = split_ledger
        .begin_mmap(MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 3 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("map 3");

    exec.effects.clear();
    assert_eq!(
        split_ledger
            .begin_mprotect(MprotectRequest {
                addr: page(65).as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            })
            .run(&mut exec),
        Err(Errno::Enomem)
    );
    assert!(exec.effects.is_empty());

    // Monotone page-table accounting:
    // Root L4 (1) + L3 (1) + L2 (1) + first L1 (1) = 4 tables for first 2 MiB chunk.
    // A second 2 MiB chunk in the same 1 GiB needs 1 more L1 = 5 tables.
    // Set max_page_tables = 4 -> second 2 MiB chunk fails even AFTER unmapping the first!
    let chunk0 = PageAddr::new(0x0020_0000).expect("2 MiB aligned");
    let chunk1 = PageAddr::new(0x0040_0000).expect("4 MiB aligned");
    let wide_bounds = PageSpan::from_bounds(
        PageAddr::new(0x0020_0000).expect("aligned"),
        PageAddr::new(0x0080_0000).expect("aligned"),
    )
    .expect("span");
    let mut pt_ledger = MemoryLedger::new(VmConfig {
        bounds: wide_bounds,
        mmap_window: wide_bounds,
        brk_base: chunk0,
        brk_limit: chunk0,
        budget: VmBudget {
            max_ranges: 16,
            max_committed_pages: PageCount::new(16),
            max_objects: 16,
            max_page_tables: 4,
        },
        exec_policy: ExecPolicy::RefuseAnonExec,
    })
    .expect("pt ledger");

    assert_eq!(pt_ledger.page_table_count(), 1); // root only
    let first = pt_ledger
        .begin_mmap(MmapRequest {
            addr: chunk0.as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("chunk0 fits in 4 tables");
    assert_eq!(first, chunk0);
    assert_eq!(pt_ledger.page_table_count(), 4);

    // Unmap chunk0: tables stay charged!
    pt_ledger
        .begin_munmap(MunmapRequest {
            addr: chunk0.as_guest_addr(),
            length: PAGE_SIZE,
        })
        .run(&mut exec)
        .expect("unmap chunk0");
    assert_eq!(pt_ledger.page_table_count(), 4);

    // Mapping in chunk1 via fixed guard + enable requires a 5th table -> refused with ENOMEM!
    pt_ledger
        .begin_mmap(MmapRequest {
            addr: chunk1.as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("reserve needs no page tables");
    assert_eq!(pt_ledger.page_table_count(), 4);

    assert_eq!(
        pt_ledger
            .begin_mprotect(MprotectRequest {
                addr: chunk1.as_guest_addr(),
                length: PAGE_SIZE,
                prot: PROT_READ,
            })
            .run(&mut exec),
        Err(Errno::Enomem)
    );
}

#[test]
fn fixed_guard_middle_split_and_multi_mapping_mprotect() {
    let mut ledger = MemoryLedger::new(default_config(ExecPolicy::RefuseAnonExec)).expect("ledger");
    let mut exec = ScriptedExecutor::succeed_all();

    // Map 3 pages at [64..67), then place a fixed guard in the middle page 65.
    let base = ledger
        .begin_mmap(MmapRequest {
            addr: page(64).as_guest_addr(),
            length: 3 * PAGE_SIZE,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("map 3");
    assert_eq!(base, page(64));

    let guard = ledger
        .begin_mmap(MmapRequest {
            addr: page(65).as_guest_addr(),
            length: PAGE_SIZE,
            prot: PROT_NONE,
            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            backing: MmapBacking::Anonymous,
            offset: 0,
        })
        .run(&mut exec)
        .expect("middle guard");
    assert_eq!(guard, page(65));

    // Left [64..65) offset 0, middle [65..66) AnonymousGuard, right [66..67) offset 2.
    assert_eq!(ledger.range_count(), 3);
    assert_eq!(ledger.retained_committed_pages(), PageCount::new(3));
    assert_eq!(ledger.mapped_pages(), PageCount::new(2));
    if let Some(LedgerRegion {
        kind: RegionKind::Mapped(right),
        ..
    }) = ledger.region_at(page(66).as_guest_addr())
    {
        assert_eq!(right.offset_pages, PageCount::new(2));
    } else {
        panic!("expected mapped right split at page 66");
    }

    // Two adjacent mappings with different maximums: [70..72) RW and [72..74) R-only.
    let _ = ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span_pages(70, 2),
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::ReadWrite,
            origin: MappingOrigin::Image,
        })
        .expect("rw seg");
    let _ = ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span_pages(72, 2),
            permissions: NativePermissions::Read,
            maximum: MaxPermissions::Read,
            origin: MappingOrigin::Image,
        })
        .expect("ro seg");

    // Protecting [71..73) to RW fails because [72..74) has max Read.
    assert_eq!(
        ledger
            .begin_mprotect(MprotectRequest {
                addr: page(71).as_guest_addr(),
                length: 2 * PAGE_SIZE,
                prot: PROT_READ | PROT_WRITE,
            })
            .run(&mut exec),
        Err(Errno::Eacces)
    );

    // Protecting [71..73) to Read succeeds and splits both ends accurately.
    assert_eq!(
        ledger
            .begin_mprotect(MprotectRequest {
                addr: page(71).as_guest_addr(),
                length: 2 * PAGE_SIZE,
                prot: PROT_READ,
            })
            .run(&mut exec),
        Ok(())
    );
    assert_eq!(
        ledger
            .region_at(page(70).as_guest_addr())
            .map(|r| (r.span, r.kind)),
        ledger
            .region_at(page(70).as_guest_addr())
            .map(|r| (span_pages(70, 1), r.kind))
    );
    if let Some(LedgerRegion {
        span,
        kind: RegionKind::Mapped(mid_left),
    }) = ledger.region_at(page(71).as_guest_addr())
    {
        assert_eq!(span, span_pages(71, 1));
        assert_eq!(mid_left.permissions, NativePermissions::Read);
        assert_eq!(mid_left.offset_pages, PageCount::new(1));
    } else {
        panic!("expected mapped split at page 71");
    }
    if let Some(LedgerRegion {
        span,
        kind: RegionKind::Mapped(right_tail),
    }) = ledger.region_at(page(73).as_guest_addr())
    {
        assert_eq!(span, span_pages(73, 1));
        assert_eq!(right_tail.offset_pages, PageCount::new(1));
    } else {
        panic!("expected mapped split at page 73");
    }
}

/// Simple page-array model + fake native executor for differential testing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ModelPage {
    Free,
    Reserved(ReservationKind),
    Mapped {
        permissions: NativePermissions,
        maximum: MaxPermissions,
    },
}

struct PageArrayExecutor {
    base: u64,
    pages: Vec<ModelPage>,
    inject_failure: Option<NativeVmError>,
    fail_after_effects: usize,
    seen_in_op: usize,
}

impl PageArrayExecutor {
    fn new(base: PageAddr, num_pages: usize) -> Self {
        Self {
            base: base.raw(),
            pages: vec![ModelPage::Free; num_pages],
            inject_failure: None,
            fail_after_effects: 0,
            seen_in_op: 0,
        }
    }

    fn arm_failure(&mut self, after_effects: usize, error: Option<NativeVmError>) {
        self.fail_after_effects = after_effects;
        self.inject_failure = error;
        self.seen_in_op = 0;
    }

    fn index(&self, addr: PageAddr) -> usize {
        let diff = addr.raw() - self.base;
        usize::try_from(diff / PAGE_SIZE).expect("index fits usize")
    }
}

impl VmExecutor for PageArrayExecutor {
    fn execute(&mut self, effect: VmEffect) -> Result<(), NativeVmError> {
        let step = self.seen_in_op;
        self.seen_in_op += 1;
        if let Some(err) = self.inject_failure
            && step == self.fail_after_effects
        {
            return Err(err);
        }

        match effect {
            VmEffect::CreateAndMap {
                span,
                permissions,
                maximum,
            } => {
                let start = self.index(span.start());
                let end = self.index(span.end());
                for slot in &self.pages[start..end] {
                    assert_eq!(
                        *slot,
                        ModelPage::Free,
                        "CreateAndMap must target free pages"
                    );
                }
                for slot in &mut self.pages[start..end] {
                    *slot = ModelPage::Mapped {
                        permissions,
                        maximum,
                    };
                }
                Ok(())
            }
            VmEffect::CreateAndMapInReserved {
                span,
                permissions,
                maximum,
            } => {
                let start = self.index(span.start());
                let end = self.index(span.end());
                for slot in &self.pages[start..end] {
                    assert_eq!(
                        *slot,
                        ModelPage::Reserved(ReservationKind::AnonymousGuard),
                        "CreateAndMapInReserved must target anonymous guard"
                    );
                }
                for slot in &mut self.pages[start..end] {
                    *slot = ModelPage::Mapped {
                        permissions,
                        maximum,
                    };
                }
                Ok(())
            }
            VmEffect::Reserve { span } => {
                let start = self.index(span.start());
                let end = self.index(span.end());
                for slot in &self.pages[start..end] {
                    assert_eq!(*slot, ModelPage::Free, "Reserve must target free pages");
                }
                for slot in &mut self.pages[start..end] {
                    *slot = ModelPage::Reserved(ReservationKind::AnonymousGuard);
                }
                Ok(())
            }
            VmEffect::Unmap { span } => {
                let start = self.index(span.start());
                let end = self.index(span.end());
                for slot in &self.pages[start..end] {
                    assert_ne!(*slot, ModelPage::Free, "Unmap must never cross a hole");
                }
                for slot in &mut self.pages[start..end] {
                    *slot = ModelPage::Free;
                }
                Ok(())
            }
            VmEffect::UnmapToReserved { span } => {
                let start = self.index(span.start());
                let end = self.index(span.end());
                for slot in &self.pages[start..end] {
                    assert_ne!(
                        *slot,
                        ModelPage::Free,
                        "UnmapToReserved must not target free pages"
                    );
                }
                for slot in &mut self.pages[start..end] {
                    *slot = ModelPage::Reserved(ReservationKind::AnonymousGuard);
                }
                Ok(())
            }
            VmEffect::Protect { span, permissions } => {
                let start = self.index(span.start());
                let end = self.index(span.end());
                for slot in &mut self.pages[start..end] {
                    match slot {
                        ModelPage::Mapped {
                            permissions: cur,
                            maximum,
                        } => {
                            assert!(
                                permissions.is_within(*maximum),
                                "Protect must stay within maximum"
                            );
                            *cur = permissions;
                        }
                        ModelPage::Free | ModelPage::Reserved(_) => {
                            panic!("Protect must only target mapped pages");
                        }
                    }
                }
                Ok(())
            }
        }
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

fn assert_ledger_matches_model(ledger: &MemoryLedger, model: &PageArrayExecutor, budget: VmBudget) {
    // 1. Check sorted, non-overlapping, bounded, and budget invariants.
    let regions = ledger.regions();
    assert!(regions.len() <= budget.max_ranges);
    assert!(ledger.active_backing_count() <= budget.max_objects);
    assert!(ledger.retained_committed_pages() <= budget.max_committed_pages);
    assert!(ledger.page_table_count() <= budget.max_page_tables);

    let mut prev_end: Option<PageAddr> = None;
    let mut backing_refs: BTreeMap<BackingId, usize> = BTreeMap::new();
    let mut counted_mapped: u64 = 0;

    for region in regions {
        if let Some(end) = prev_end {
            assert!(
                end <= region.span.start(),
                "regions out of order or overlapping"
            );
        }
        prev_end = Some(region.span.end());
        if let RegionKind::Mapped(mapped) = region.kind {
            *backing_refs.entry(mapped.backing).or_insert(0) += 1;
            counted_mapped += region.span.pages().raw();
            let backing_size = ledger
                .backing_pages(mapped.backing)
                .expect("mapped region references live backing");
            assert!(
                mapped.offset_pages.raw() + region.span.pages().raw() <= backing_size.raw(),
                "mapping offset+len exceeds backing object size"
            );
        }
    }

    assert_eq!(ledger.mapped_pages().raw(), counted_mapped);
    assert_eq!(ledger.active_backing_count(), backing_refs.len());
    let expected_retained: u64 = backing_refs
        .keys()
        .map(|&id| ledger.backing_pages(id).expect("live").raw())
        .sum();
    assert_eq!(ledger.retained_committed_pages().raw(), expected_retained);
    assert!(ledger.retained_committed_pages().raw() >= counted_mapped);

    // 2. Compare every single page with the simple page-array model.
    for (idx, expected_page) in model.pages.iter().enumerate() {
        let addr = PageAddr::new(model.base + u64::try_from(idx).expect("u64") * PAGE_SIZE)
            .expect("aligned");
        let actual_page = match ledger.region_at(addr.as_guest_addr()) {
            None => ModelPage::Free,
            Some(LedgerRegion {
                kind: RegionKind::Reserved(kind),
                ..
            }) => ModelPage::Reserved(kind),
            Some(LedgerRegion {
                kind: RegionKind::Mapped(mapped),
                ..
            }) => ModelPage::Mapped {
                permissions: mapped.permissions,
                maximum: mapped.maximum,
            },
        };
        assert_eq!(
            actual_page, *expected_page,
            "page {idx} mismatch between ledger and page-array model"
        );
    }
}

#[test]
fn random_operations_match_page_array_model() {
    const SEEDS: [u64; 10] = [1, 7, 13, 42, 99, 256, 1337, 4096, 0xabcd_1234, 0x9876_5432];
    const NUM_PAGES: usize = 64;
    let ops_per_seed: usize = if cfg!(miri) { 20 } else { 200 };
    let seed_count: usize = if cfg!(miri) { 4 } else { SEEDS.len() };

    for &seed in &SEEDS[..seed_count] {
        let mut rng = Rng::new(seed);
        let exec_policy = if seed % 2 == 0 {
            ExecPolicy::AllowAnonExec
        } else {
            ExecPolicy::RefuseAnonExec
        };
        let budget = VmBudget {
            max_ranges: 24,
            max_committed_pages: PageCount::new(40),
            max_objects: 20,
            max_page_tables: 16,
        };
        let config = VmConfig {
            bounds: span_pages(0, u64::try_from(NUM_PAGES).expect("u64")),
            mmap_window: span_pages(24, 36),
            brk_base: page(8),
            brk_limit: page(22),
            budget,
            exec_policy,
        };

        let mut ledger = MemoryLedger::new(config).expect("valid config");
        let mut model = PageArrayExecutor::new(page(0), NUM_PAGES);

        // Seed initial .text, .data, and stack guard so mprotect tests real maximums.
        ledger
            .record_initial_mapping(InitialMappingRequest {
                span: span_pages(0, 3),
                permissions: NativePermissions::ReadExecute,
                maximum: MaxPermissions::ReadExecute,
                origin: MappingOrigin::Image,
            })
            .expect("text");
        for slot in &mut model.pages[0..3] {
            *slot = ModelPage::Mapped {
                permissions: NativePermissions::ReadExecute,
                maximum: MaxPermissions::ReadExecute,
            };
        }
        ledger
            .record_initial_reservation(span_pages(60, 1), ReservationKind::FixedGuard)
            .expect("stack guard");
        model.pages[60] = ModelPage::Reserved(ReservationKind::FixedGuard);

        let mut prev_tables = ledger.page_table_count();

        for _ in 0..ops_per_seed {
            // 15% chance of injecting a native failure (either on first effect or second effect).
            if rng.next_usize(20) < 3 {
                let step = rng.next_usize(2);
                model.arm_failure(step, Some(NativeVmError::OutOfMemory));
            } else {
                model.arm_failure(0, None);
            }

            let op = rng.next_usize(10);
            match op {
                // brk
                0..=1 => {
                    let target = if rng.next_usize(8) == 0 {
                        GuestAddr::new(0)
                    } else {
                        let page_idx = 6 + rng.next_usize(18);
                        let sub_offset = rng.next_u64() % PAGE_SIZE;
                        GuestAddr::new(
                            page(u64::try_from(page_idx).expect("u64")).raw() + sub_offset,
                        )
                    };
                    let _ = ledger.begin_brk(target).run(&mut model);
                }
                // non-fixed anonymous mmap
                2..=4 => {
                    let pages = 1 + rng.next_usize(6);
                    let len = u64::try_from(pages).expect("u64") * PAGE_SIZE
                        - (rng.next_u64() % PAGE_SIZE);
                    let prot = rng.next_u64() & 0x7;
                    let hint = if rng.next_usize(2) == 0 {
                        GuestAddr::new(0)
                    } else {
                        let hint_page = 24 + rng.next_usize(36);
                        page(u64::try_from(hint_page).expect("u64")).as_guest_addr()
                    };
                    let res = ledger
                        .begin_mmap(MmapRequest {
                            addr: hint,
                            length: len.max(1),
                            prot,
                            flags: MAP_PRIVATE | MAP_ANONYMOUS,
                            backing: MmapBacking::Anonymous,
                            offset: 0,
                        })
                        .run(&mut model);
                    assert!(matches!(res, Ok(_) | Err(Errno::Enomem | Errno::Eacces)));
                }
                // fixed 1-page PROT_NONE guard
                5 => {
                    let idx = rng.next_usize(NUM_PAGES);
                    let res = ledger
                        .begin_mmap(MmapRequest {
                            addr: page(u64::try_from(idx).expect("u64")).as_guest_addr(),
                            length: PAGE_SIZE,
                            prot: PROT_NONE,
                            flags: MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
                            backing: MmapBacking::Anonymous,
                            offset: 0,
                        })
                        .run(&mut model);
                    assert!(matches!(res, Ok(_) | Err(Errno::Enomem)));
                }
                // munmap
                6..=7 => {
                    let start = rng.next_usize(NUM_PAGES);
                    let len_pages = 1 + rng.next_usize((NUM_PAGES - start).min(12));
                    let res = ledger
                        .begin_munmap(MunmapRequest {
                            addr: page(u64::try_from(start).expect("u64")).as_guest_addr(),
                            length: u64::try_from(len_pages).expect("u64") * PAGE_SIZE,
                        })
                        .run(&mut model);
                    assert!(matches!(res, Ok(()) | Err(Errno::Enomem)));
                }
                // mprotect
                _ => {
                    let start = rng.next_usize(NUM_PAGES);
                    let len_pages = 1 + rng.next_usize((NUM_PAGES - start).min(6));
                    let prot = rng.next_u64() & 0x7;
                    let res = ledger
                        .begin_mprotect(MprotectRequest {
                            addr: page(u64::try_from(start).expect("u64")).as_guest_addr(),
                            length: u64::try_from(len_pages).expect("u64") * PAGE_SIZE,
                            prot,
                        })
                        .run(&mut model);
                    assert!(matches!(res, Ok(()) | Err(Errno::Enomem | Errno::Eacces)));
                }
            }

            assert!(
                ledger.page_table_count() >= prev_tables,
                "page table count must be monotone"
            );
            prev_tables = ledger.page_table_count();
            assert_ledger_matches_model(&ledger, &model, budget);
        }
    }
}
