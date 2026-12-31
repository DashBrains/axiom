//! Guest virtual-memory ledger and step-by-step native effect planner.
//!
//! [`MemoryLedger`] models `brk`, `mmap`, `munmap`, and `mprotect` for a
//! single-threaded Linux guest without issuing native syscalls or holding
//! kernel handles. Every mutating operation returns a [`VmStep`] that yields
//! one [`VmEffect`] at a time; the caller executes each effect against the
//! native address space and reports success or failure via
//! [`PendingStep::report`]. The ledger updates its state only for effects that
//! succeeded.
//!
//! # Tracked invariants
//!
//! - Ledger ranges stay sorted, non-overlapping, and never auto-merged,
//!   mirroring Axiom's native address-space range table.
//! - Underlying memory objects track their full committed page count until the
//!   last mapping referencing an object is removed (retained backing).
//! - Private x86-64 four-level page-table frames are accounted monotonically
//!   until teardown.
//! - Write-only promotes to read-write, execute-only promotes to read-execute,
//!   `PROT_NONE` is preserved, and write+execute is always refused with
//!   [`Errno::Eacces`].

use alloc::vec::Vec;

use crate::Errno;

mod page_tables;
#[cfg(test)]
mod tests;
mod types;

use page_tables::PageTableBudget;
pub use types::{
    BackingId, BrkRefusal, BrkResult, ConfigError, ExecPolicy, FileMmapKind, GuestAddr,
    InitialMappingRequest, InitialRecordError, LedgerRegion, LinuxProt, MAP_ANONYMOUS, MAP_FIXED,
    MAP_PRIVATE, MAP_SHARED, MAP_SHARED_VALIDATE, MAP_TYPE_MASK, MappedRegion, MappingOrigin,
    MaxPermissions, MmapBacking, MmapRequest, MprotectRequest, MunmapRequest, NativePermissions,
    NativeVmError, NonZeroPageCount, PAGE_SIZE, PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE,
    PageAddr, PageCount, PageSpan, RegionKind, ReservationKind, VmBudget, VmConfig,
};

/// One native address-space operation planned by [`MemoryLedger`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VmEffect {
    /// Allocate a zeroed anonymous memory object for `span` and map it into
    /// free addresses (`memory_create` + `address_space_map`).
    CreateAndMap {
        span: PageSpan,
        permissions: NativePermissions,
        maximum: MaxPermissions,
    },
    /// Allocate a zeroed anonymous memory object for `span` and map it over a
    /// reserved range (`memory_create` + `address_space_map` with `MAP_IN_RESERVED`).
    CreateAndMapInReserved {
        span: PageSpan,
        permissions: NativePermissions,
        maximum: MaxPermissions,
    },
    /// Reserve free addresses without backing (`address_space_reserve`).
    Reserve { span: PageSpan },
    /// Unmap a contiguous mapped or reserved span to free addresses
    /// (`address_space_unmap`, flags 0).
    Unmap { span: PageSpan },
    /// Replace a mapped span with one reservation (`address_space_unmap`,
    /// `UNMAP_TO_RESERVED`).
    UnmapToReserved { span: PageSpan },
    /// Change permissions on a contiguous mapped span (`address_space_protect`).
    Protect {
        span: PageSpan,
        permissions: NativePermissions,
    },
}

/// Executes native [`VmEffect`]s on behalf of [`VmStep::run`].
pub trait VmExecutor {
    /// Carries out one native VM effect.
    ///
    /// # Errors
    ///
    /// Returns [`NativeVmError`] if the native operation failed without taking
    /// effect.
    fn execute(&mut self, effect: VmEffect) -> Result<(), NativeVmError>;
}

/// One step of a VM operation borrowing [`MemoryLedger`].
///
/// The mutable borrow prevents starting another VM operation until every
/// planned native effect has been reported or the step is dropped.
pub enum VmStep<'a, R: StepOutput> {
    /// The operation completed with result `R`.
    Done(R),
    /// Execute `effect`, then pass its result to `proceed`.
    Effect {
        effect: VmEffect,
        proceed: PendingStep<'a, R>,
    },
}

impl<R: StepOutput> VmStep<'_, R> {
    /// Drives all effects of this operation using `executor` until completion.
    pub fn run<E: VmExecutor>(mut self, executor: &mut E) -> R {
        loop {
            match self {
                Self::Done(result) => return result,
                Self::Effect { effect, proceed } => {
                    let outcome = executor.execute(effect);
                    self = proceed.report(outcome);
                }
            }
        }
    }
}

mod sealed {
    use super::{
        BrkResult, Errno, GuestAddr, MaxPermissions, MemoryLedger, NativePermissions,
        NativeVmError, PageAddr, PageSpan, VmStep,
    };

    pub enum BrkPending {
        Grow {
            span: PageSpan,
            target: GuestAddr,
            maximum: MaxPermissions,
        },
        Shrink {
            current_span: PageSpan,
            remaining_end: PageAddr,
            target: GuestAddr,
        },
    }

    pub enum MmapPending {
        Create {
            span: PageSpan,
            permissions: NativePermissions,
            maximum: MaxPermissions,
        },
        ReserveGuard {
            span: PageSpan,
        },
        ReplaceWithGuard {
            span: PageSpan,
        },
    }

    pub enum UnitPending {
        MunmapSpan {
            current_span: PageSpan,
            remaining_end: PageAddr,
        },
        MprotectMapped {
            span: PageSpan,
            permissions: NativePermissions,
        },
        MprotectEnableGuard {
            span: PageSpan,
            permissions: NativePermissions,
            maximum: MaxPermissions,
        },
    }

    pub trait StepOutput: Sized {
        type State;

        fn advance(
            ledger: &mut MemoryLedger,
            state: Self::State,
            outcome: Result<(), NativeVmError>,
        ) -> VmStep<'_, Self>;
    }

    impl StepOutput for BrkResult {
        type State = BrkPending;

        fn advance(
            ledger: &mut MemoryLedger,
            state: Self::State,
            outcome: Result<(), NativeVmError>,
        ) -> VmStep<'_, Self> {
            ledger.advance_brk(state, outcome)
        }
    }

    impl StepOutput for Result<PageAddr, Errno> {
        type State = MmapPending;

        fn advance(
            ledger: &mut MemoryLedger,
            state: Self::State,
            outcome: Result<(), NativeVmError>,
        ) -> VmStep<'_, Self> {
            ledger.advance_mmap(state, outcome)
        }
    }

    impl StepOutput for Result<(), Errno> {
        type State = UnitPending;

        fn advance(
            ledger: &mut MemoryLedger,
            state: Self::State,
            outcome: Result<(), NativeVmError>,
        ) -> VmStep<'_, Self> {
            ledger.advance_unit(state, outcome)
        }
    }
}

use sealed::{BrkPending, MmapPending, StepOutput, UnitPending};

/// Continuation waiting for the outcome of a single emitted [`VmEffect`].
pub struct PendingStep<'a, R: StepOutput> {
    ledger: &'a mut MemoryLedger,
    state: R::State,
}

impl<'a, R: StepOutput> PendingStep<'a, R> {
    /// Reports whether the emitted native effect succeeded and advances the
    /// operation.
    pub fn report(self, outcome: Result<(), NativeVmError>) -> VmStep<'a, R> {
        R::advance(self.ledger, self.state, outcome)
    }
}

fn map_native_error(error: NativeVmError) -> Errno {
    match error {
        NativeVmError::AccessDenied => Errno::Eacces,
        NativeVmError::OutOfMemory
        | NativeVmError::NotFound
        | NativeVmError::AlreadyExists
        | NativeVmError::InvalidArgument
        | NativeVmError::ProcessEnded => Errno::Enomem,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct BackingRecord {
    id: BackingId,
    committed_pages: NonZeroPageCount,
    ref_count: usize,
}

/// Guest virtual-memory ledger.
#[derive(Clone, Debug)]
pub struct MemoryLedger {
    config: VmConfig,
    brk_current: GuestAddr,
    regions: Vec<LedgerRegion>,
    backings: Vec<BackingRecord>,
    retained_committed_pages: PageCount,
    next_backing_id: u64,
    page_tables: PageTableBudget,
}

impl MemoryLedger {
    /// Creates an empty ledger for a guest address space.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if `mmap_window` or `brk` bounds leave `bounds`,
    /// or any budget limit is zero.
    pub fn new(config: VmConfig) -> Result<Self, ConfigError> {
        if !config.bounds.contains(config.mmap_window) {
            return Err(ConfigError::MmapWindowOutsideBounds);
        }
        if config.brk_base < config.bounds.start()
            || config.brk_limit > config.bounds.end()
            || config.brk_base > config.brk_limit
        {
            return Err(ConfigError::InvalidBrkBounds);
        }
        if config.budget.max_ranges == 0
            || config.budget.max_committed_pages.raw() == 0
            || config.budget.max_objects == 0
            || config.budget.max_page_tables == 0
        {
            return Err(ConfigError::InvalidBudget);
        }

        Ok(Self {
            config,
            brk_current: config.brk_base.as_guest_addr(),
            regions: Vec::new(),
            backings: Vec::new(),
            retained_committed_pages: PageCount::ZERO,
            next_backing_id: 1,
            page_tables: PageTableBudget::new(config.budget.max_page_tables),
        })
    }

    /// Records a pre-mapped segment (such as an ELF load segment or initial
    /// stack) before guest execution begins.
    ///
    /// # Errors
    ///
    /// Returns [`InitialRecordError`] if the span leaves guest bounds, overlaps
    /// an existing range, sets permissions above `maximum`, or exceeds budgets.
    pub fn record_initial_mapping(
        &mut self,
        request: InitialMappingRequest,
    ) -> Result<BackingId, InitialRecordError> {
        if !self.config.bounds.contains(request.span) {
            return Err(InitialRecordError::OutsideBounds);
        }
        if !request.permissions.is_within(request.maximum) {
            return Err(InitialRecordError::AboveMaximum);
        }
        if self.has_overlap(request.span) {
            return Err(InitialRecordError::Overlap);
        }
        if !self.can_add_new_mapping(request.span) {
            return Err(InitialRecordError::BudgetExceeded);
        }
        if self.reserve_ledger_capacity(1, 1).is_err()
            || self.page_tables.reserve_for(request.span).is_err()
        {
            return Err(InitialRecordError::BudgetExceeded);
        }

        self.commit_new_mapping(request)
            .ok_or(InitialRecordError::BudgetExceeded)
    }

    /// Records a pre-reserved guard page (such as the stack guard) before
    /// guest execution begins.
    ///
    /// # Errors
    ///
    /// Returns [`InitialRecordError`] if the span leaves bounds, overlaps an
    /// existing range, or exceeds `max_ranges`.
    pub fn record_initial_reservation(
        &mut self,
        span: PageSpan,
        kind: ReservationKind,
    ) -> Result<(), InitialRecordError> {
        if !self.config.bounds.contains(span) {
            return Err(InitialRecordError::OutsideBounds);
        }
        if self.has_overlap(span) {
            return Err(InitialRecordError::Overlap);
        }
        if self.regions.len() >= self.config.budget.max_ranges {
            return Err(InitialRecordError::BudgetExceeded);
        }
        if self.reserve_ledger_capacity(1, 0).is_err() {
            return Err(InitialRecordError::BudgetExceeded);
        }

        self.commit_reserve(span, kind);
        Ok(())
    }

    /// Current guest byte break.
    pub const fn current_brk(&self) -> GuestAddr {
        self.brk_current
    }

    /// Current number of mapped and reserved ranges in the ledger.
    pub fn range_count(&self) -> usize {
        self.regions.len()
    }

    /// Current number of live backing memory objects referenced by mappings.
    pub fn active_backing_count(&self) -> usize {
        self.backings.len()
    }

    /// Total committed pages retained across all live backing objects
    /// (including unmapped portions of partially unmapped objects).
    pub const fn retained_committed_pages(&self) -> PageCount {
        self.retained_committed_pages
    }

    /// Total pages currently mapped in the address space.
    pub fn mapped_pages(&self) -> PageCount {
        let total = self
            .regions
            .iter()
            .filter(|region| matches!(region.kind, RegionKind::Mapped(_)))
            .map(|region| region.span.pages().raw())
            .sum();
        PageCount::new(total)
    }

    /// Total private page-table frames charged to this address space (including
    /// the root table).
    pub fn page_table_count(&self) -> usize {
        self.page_tables.used()
    }

    /// All non-free ledger ranges in ascending address order.
    pub fn regions(&self) -> &[LedgerRegion] {
        &self.regions
    }

    /// Ledger range containing `addr`, if mapped or reserved.
    pub fn region_at(&self, addr: GuestAddr) -> Option<LedgerRegion> {
        let idx = self
            .regions
            .partition_point(|region| region.span.end().raw() <= addr.raw());
        self.regions
            .get(idx)
            .copied()
            .filter(|region| region.span.contains_addr(addr))
    }

    /// Committed size of a live backing object.
    pub fn backing_pages(&self, id: BackingId) -> Option<NonZeroPageCount> {
        let idx = self
            .backings
            .binary_search_by_key(&id, |record| record.id)
            .ok()?;
        self.backings.get(idx).map(|record| record.committed_pages)
    }

    /// Plans a Linux `brk` call.
    pub fn begin_brk(&mut self, requested: GuestAddr) -> VmStep<'_, BrkResult> {
        let current = self.brk_current;
        if requested.raw() == 0 {
            return VmStep::Done(BrkResult::Unchanged {
                current,
                reason: BrkRefusal::Query,
            });
        }
        if requested.raw() < self.config.brk_base.raw() {
            return VmStep::Done(BrkResult::Unchanged {
                current,
                reason: BrkRefusal::BelowBase,
            });
        }
        if requested.raw() > self.config.brk_limit.raw() {
            return VmStep::Done(BrkResult::Unchanged {
                current,
                reason: BrkRefusal::AboveLimit,
            });
        }

        let Some(old_page_end) = current.checked_page_up() else {
            return VmStep::Done(BrkResult::Unchanged {
                current,
                reason: BrkRefusal::AboveLimit,
            });
        };
        let Some(new_page_end) = requested.checked_page_up() else {
            return VmStep::Done(BrkResult::Unchanged {
                current,
                reason: BrkRefusal::AboveLimit,
            });
        };

        if new_page_end == old_page_end {
            self.brk_current = requested;
            return VmStep::Done(BrkResult::Updated(requested));
        }

        if new_page_end > old_page_end {
            let Some(grow_span) = PageSpan::from_bounds(old_page_end, new_page_end) else {
                return VmStep::Done(BrkResult::Unchanged {
                    current,
                    reason: BrkRefusal::AboveLimit,
                });
            };
            if self.has_overlap(grow_span) {
                return VmStep::Done(BrkResult::Unchanged {
                    current,
                    reason: BrkRefusal::Overlap,
                });
            }
            if !self.can_add_new_mapping(grow_span)
                || self.reserve_ledger_capacity(1, 1).is_err()
                || self.page_tables.reserve_for(grow_span).is_err()
            {
                return VmStep::Done(BrkResult::Unchanged {
                    current,
                    reason: BrkRefusal::BudgetExceeded,
                });
            }

            let maximum = MaxPermissions::ReadWrite;
            return VmStep::Effect {
                effect: VmEffect::CreateAndMap {
                    span: grow_span,
                    permissions: NativePermissions::ReadWrite,
                    maximum,
                },
                proceed: PendingStep {
                    ledger: self,
                    state: BrkPending::Grow {
                        span: grow_span,
                        target: requested,
                        maximum,
                    },
                },
            };
        }

        // Shrinking releases full pages in `[new_page_end, old_page_end)`.
        let Some(shrink_span) = PageSpan::from_bounds(new_page_end, old_page_end) else {
            return VmStep::Done(BrkResult::Unchanged {
                current,
                reason: BrkRefusal::BelowBase,
            });
        };
        if !self.preflight_unmap_splits(shrink_span) || self.reserve_ledger_capacity(2, 0).is_err()
        {
            return VmStep::Done(BrkResult::Unchanged {
                current,
                reason: BrkRefusal::BudgetExceeded,
            });
        }

        if let Some(first_span) = self.next_non_hole_span(shrink_span.start(), shrink_span.end()) {
            VmStep::Effect {
                effect: VmEffect::Unmap { span: first_span },
                proceed: PendingStep {
                    ledger: self,
                    state: BrkPending::Shrink {
                        current_span: first_span,
                        remaining_end: shrink_span.end(),
                        target: requested,
                    },
                },
            }
        } else {
            self.brk_current = requested;
            VmStep::Done(BrkResult::Updated(requested))
        }
    }

    /// Plans a Linux `mmap` call.
    pub fn begin_mmap(&mut self, req: MmapRequest) -> VmStep<'_, Result<PageAddr, Errno>> {
        if req.length == 0 {
            return VmStep::Done(Err(Errno::Einval));
        }
        let Some(pages) = NonZeroPageCount::from_bytes_ceil(req.length) else {
            return VmStep::Done(Err(Errno::Enomem));
        };
        if !req.offset.is_multiple_of(PAGE_SIZE) {
            return VmStep::Done(Err(Errno::Einval));
        }

        let linux_prot = match LinuxProt::from_raw(req.prot) {
            Ok(prot) => prot,
            Err(err) => return VmStep::Done(Err(err)),
        };

        let share_type = req.flags & MAP_TYPE_MASK;
        if !matches!(share_type, MAP_SHARED | MAP_PRIVATE | MAP_SHARED_VALIDATE) {
            return VmStep::Done(Err(Errno::Einval));
        }

        if req.flags & MAP_ANONYMOUS == 0 {
            return match req.backing {
                MmapBacking::File(FileMmapKind::BadFd) => VmStep::Done(Err(Errno::Ebadf)),
                MmapBacking::File(FileMmapKind::UnsupportedDevice) => {
                    VmStep::Done(Err(Errno::Enodev))
                }
                MmapBacking::Anonymous => VmStep::Done(Err(Errno::Einval)),
            };
        }

        // Anonymous mapping: only private anonymous (with optional 1-page fixed none guard).
        let allowed_anon_flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
        if share_type != MAP_PRIVATE || req.flags & !allowed_anon_flags != 0 {
            return VmStep::Done(Err(Errno::Einval));
        }

        let native_perm = match linux_prot.to_native() {
            Ok(perm) => perm,
            Err(err) => return VmStep::Done(Err(err)),
        };

        if req.flags & MAP_FIXED != 0 {
            return self.plan_fixed_guard((req.addr, pages, native_perm));
        }

        if native_perm.is_executable() && self.config.exec_policy == ExecPolicy::RefuseAnonExec {
            return VmStep::Done(Err(Errno::Eacces));
        }

        if !self.can_fit_object_and_pages(pages)
            || self.regions.len() >= self.config.budget.max_ranges
        {
            return VmStep::Done(Err(Errno::Enomem));
        }

        let Some(span) = self.choose_non_fixed_span(req.addr, pages) else {
            return VmStep::Done(Err(Errno::Enomem));
        };

        if self.reserve_ledger_capacity(1, 1).is_err()
            || self.page_tables.reserve_for(span).is_err()
        {
            return VmStep::Done(Err(Errno::Enomem));
        }

        let maximum = self.anon_maximum();
        VmStep::Effect {
            effect: VmEffect::CreateAndMap {
                span,
                permissions: native_perm,
                maximum,
            },
            proceed: PendingStep {
                ledger: self,
                state: MmapPending::Create {
                    span,
                    permissions: native_perm,
                    maximum,
                },
            },
        }
    }

    fn plan_fixed_guard(
        &mut self,
        input: (GuestAddr, NonZeroPageCount, NativePermissions),
    ) -> VmStep<'_, Result<PageAddr, Errno>> {
        let (addr, pages, permissions) = input;
        let Some(page) = PageAddr::new(addr.raw()) else {
            return VmStep::Done(Err(Errno::Einval));
        };
        if pages != NonZeroPageCount::ONE || permissions != NativePermissions::None {
            return VmStep::Done(Err(Errno::Einval));
        }
        let Some(span) = PageSpan::new(page, NonZeroPageCount::ONE) else {
            return VmStep::Done(Err(Errno::Enomem));
        };
        if !self.config.bounds.contains(span) {
            return VmStep::Done(Err(Errno::Enomem));
        }

        match self.region_at(page.as_guest_addr()) {
            None => {
                if self.regions.len() >= self.config.budget.max_ranges
                    || self.reserve_ledger_capacity(1, 0).is_err()
                {
                    return VmStep::Done(Err(Errno::Enomem));
                }
                VmStep::Effect {
                    effect: VmEffect::Reserve { span },
                    proceed: PendingStep {
                        ledger: self,
                        state: MmapPending::ReserveGuard { span },
                    },
                }
            }
            Some(LedgerRegion {
                kind: RegionKind::Reserved(ReservationKind::AnonymousGuard),
                ..
            }) => VmStep::Done(Ok(page)),
            Some(LedgerRegion {
                kind: RegionKind::Reserved(ReservationKind::FixedGuard),
                ..
            }) => VmStep::Done(Err(Errno::Enomem)),
            Some(LedgerRegion {
                span: existing,
                kind: RegionKind::Mapped(_),
            }) => {
                let cut_ends = usize::from(existing.start() < span.start())
                    + usize::from(span.end() < existing.end());
                if self
                    .regions
                    .len()
                    .checked_add(cut_ends)
                    .is_none_or(|total| total > self.config.budget.max_ranges)
                    || self.reserve_ledger_capacity(cut_ends, 0).is_err()
                {
                    return VmStep::Done(Err(Errno::Enomem));
                }
                VmStep::Effect {
                    effect: VmEffect::UnmapToReserved { span },
                    proceed: PendingStep {
                        ledger: self,
                        state: MmapPending::ReplaceWithGuard { span },
                    },
                }
            }
        }
    }

    /// Plans a Linux `munmap` call.
    pub fn begin_munmap(&mut self, req: MunmapRequest) -> VmStep<'_, Result<(), Errno>> {
        let Some(start) = PageAddr::new(req.addr.raw()) else {
            return VmStep::Done(Err(Errno::Einval));
        };
        let Some(pages) = NonZeroPageCount::from_bytes_ceil(req.length) else {
            return VmStep::Done(Err(Errno::Einval));
        };
        let Some(span) = PageSpan::new(start, pages) else {
            return VmStep::Done(Err(Errno::Einval));
        };
        if span.end() > self.config.bounds.end() {
            return VmStep::Done(Err(Errno::Einval));
        }

        if !self.preflight_unmap_splits(span) || self.reserve_ledger_capacity(2, 0).is_err() {
            return VmStep::Done(Err(Errno::Enomem));
        }

        let Some(first_span) = self.next_non_hole_span(span.start(), span.end()) else {
            return VmStep::Done(Ok(()));
        };

        VmStep::Effect {
            effect: VmEffect::Unmap { span: first_span },
            proceed: PendingStep {
                ledger: self,
                state: UnitPending::MunmapSpan {
                    current_span: first_span,
                    remaining_end: span.end(),
                },
            },
        }
    }

    /// Plans a Linux `mprotect` call.
    pub fn begin_mprotect(&mut self, req: MprotectRequest) -> VmStep<'_, Result<(), Errno>> {
        let Some(start) = PageAddr::new(req.addr.raw()) else {
            return VmStep::Done(Err(Errno::Einval));
        };
        let linux_prot = match LinuxProt::from_raw(req.prot) {
            Ok(prot) => prot,
            Err(err) => return VmStep::Done(Err(err)),
        };
        let native_perm = match linux_prot.to_native() {
            Ok(perm) => perm,
            Err(err) => return VmStep::Done(Err(err)),
        };

        if req.length == 0 {
            return VmStep::Done(Ok(()));
        }
        let Some(pages) = NonZeroPageCount::from_bytes_ceil(req.length) else {
            return VmStep::Done(Err(Errno::Enomem));
        };
        let Some(span) = PageSpan::new(start, pages) else {
            return VmStep::Done(Err(Errno::Enomem));
        };
        if !self.config.bounds.contains(span) {
            return VmStep::Done(Err(Errno::Enomem));
        }

        let (first_idx, end_idx) = self.touched_indices(span);
        let touched = self.regions.get(first_idx..end_idx).unwrap_or_default();
        if !covers_completely(touched, span) {
            return VmStep::Done(Err(Errno::Enomem));
        }

        // Case 1: exact whole anonymous guard reservation.
        if let [single] = touched
            && single.span == span
            && matches!(
                single.kind,
                RegionKind::Reserved(ReservationKind::AnonymousGuard)
            )
        {
            if native_perm == NativePermissions::None {
                return VmStep::Done(Ok(()));
            }
            if native_perm.is_executable() && self.config.exec_policy == ExecPolicy::RefuseAnonExec
            {
                return VmStep::Done(Err(Errno::Eacces));
            }
            if !self.can_fit_object_and_pages(span.pages())
                || !self.page_tables.fits(span)
                || self.reserve_ledger_capacity(0, 1).is_err()
                || self.page_tables.reserve_for(span).is_err()
            {
                return VmStep::Done(Err(Errno::Enomem));
            }

            let maximum = self.anon_maximum();
            return VmStep::Effect {
                effect: VmEffect::CreateAndMapInReserved {
                    span,
                    permissions: native_perm,
                    maximum,
                },
                proceed: PendingStep {
                    ledger: self,
                    state: UnitPending::MprotectEnableGuard {
                        span,
                        permissions: native_perm,
                        maximum,
                    },
                },
            };
        }

        // Case 2: mixed or reserved ranges outside whole anonymous guard.
        if touched
            .iter()
            .any(|region| matches!(region.kind, RegionKind::Reserved(_)))
        {
            return VmStep::Done(Err(Errno::Enomem));
        }

        // Case 3: wholly mapped span.
        for region in touched {
            if let RegionKind::Mapped(mapped) = region.kind
                && !native_perm.is_within(mapped.maximum)
            {
                return VmStep::Done(Err(Errno::Eacces));
            }
        }

        let cut_ends = count_cut_ends(touched, span);
        if self
            .regions
            .len()
            .checked_add(cut_ends)
            .is_none_or(|total| total > self.config.budget.max_ranges)
            || self.reserve_ledger_capacity(cut_ends, 0).is_err()
        {
            return VmStep::Done(Err(Errno::Enomem));
        }

        VmStep::Effect {
            effect: VmEffect::Protect {
                span,
                permissions: native_perm,
            },
            proceed: PendingStep {
                ledger: self,
                state: UnitPending::MprotectMapped {
                    span,
                    permissions: native_perm,
                },
            },
        }
    }

    fn advance_brk(
        &mut self,
        state: BrkPending,
        outcome: Result<(), NativeVmError>,
    ) -> VmStep<'_, BrkResult> {
        match state {
            BrkPending::Grow {
                span,
                target,
                maximum,
            } => match outcome {
                Ok(()) => {
                    let _ = self.commit_new_mapping(InitialMappingRequest {
                        span,
                        permissions: NativePermissions::ReadWrite,
                        maximum,
                        origin: MappingOrigin::Heap,
                    });
                    self.brk_current = target;
                    VmStep::Done(BrkResult::Updated(target))
                }
                Err(err) => VmStep::Done(BrkResult::Unchanged {
                    current: self.brk_current,
                    reason: BrkRefusal::NativeFailed(err),
                }),
            },
            BrkPending::Shrink {
                current_span,
                remaining_end,
                target,
            } => match outcome {
                Ok(()) => {
                    self.commit_unmap(current_span);
                    if let Some(next_span) =
                        self.next_non_hole_span(current_span.end(), remaining_end)
                    {
                        VmStep::Effect {
                            effect: VmEffect::Unmap { span: next_span },
                            proceed: PendingStep {
                                ledger: self,
                                state: BrkPending::Shrink {
                                    current_span: next_span,
                                    remaining_end,
                                    target,
                                },
                            },
                        }
                    } else {
                        self.brk_current = target;
                        VmStep::Done(BrkResult::Updated(target))
                    }
                }
                Err(err) => VmStep::Done(BrkResult::Unchanged {
                    current: self.brk_current,
                    reason: BrkRefusal::NativeFailed(err),
                }),
            },
        }
    }

    fn advance_mmap(
        &mut self,
        state: MmapPending,
        outcome: Result<(), NativeVmError>,
    ) -> VmStep<'_, Result<PageAddr, Errno>> {
        match state {
            MmapPending::Create {
                span,
                permissions,
                maximum,
            } => match outcome {
                Ok(()) => {
                    let _ = self.commit_new_mapping(InitialMappingRequest {
                        span,
                        permissions,
                        maximum,
                        origin: MappingOrigin::Anonymous,
                    });
                    VmStep::Done(Ok(span.start()))
                }
                Err(err) => VmStep::Done(Err(map_native_error(err))),
            },
            MmapPending::ReserveGuard { span } => match outcome {
                Ok(()) => {
                    self.commit_reserve(span, ReservationKind::AnonymousGuard);
                    VmStep::Done(Ok(span.start()))
                }
                Err(err) => VmStep::Done(Err(map_native_error(err))),
            },
            MmapPending::ReplaceWithGuard { span } => match outcome {
                Ok(()) => {
                    self.commit_unmap_to_reserved(span, ReservationKind::AnonymousGuard);
                    VmStep::Done(Ok(span.start()))
                }
                Err(err) => VmStep::Done(Err(map_native_error(err))),
            },
        }
    }

    fn advance_unit(
        &mut self,
        state: UnitPending,
        outcome: Result<(), NativeVmError>,
    ) -> VmStep<'_, Result<(), Errno>> {
        match state {
            UnitPending::MunmapSpan {
                current_span,
                remaining_end,
            } => match outcome {
                Ok(()) => {
                    self.commit_unmap(current_span);
                    if let Some(next_span) =
                        self.next_non_hole_span(current_span.end(), remaining_end)
                    {
                        VmStep::Effect {
                            effect: VmEffect::Unmap { span: next_span },
                            proceed: PendingStep {
                                ledger: self,
                                state: UnitPending::MunmapSpan {
                                    current_span: next_span,
                                    remaining_end,
                                },
                            },
                        }
                    } else {
                        VmStep::Done(Ok(()))
                    }
                }
                Err(_) => VmStep::Done(Err(Errno::Enomem)),
            },
            UnitPending::MprotectMapped { span, permissions } => match outcome {
                Ok(()) => {
                    self.commit_protect(span, permissions);
                    VmStep::Done(Ok(()))
                }
                Err(err) => VmStep::Done(Err(map_native_error(err))),
            },
            UnitPending::MprotectEnableGuard {
                span,
                permissions,
                maximum,
            } => match outcome {
                Ok(()) => {
                    let _ = self.commit_enable_guard((span, permissions, maximum));
                    VmStep::Done(Ok(()))
                }
                Err(err) => VmStep::Done(Err(map_native_error(err))),
            },
        }
    }

    const fn anon_maximum(&self) -> MaxPermissions {
        match self.config.exec_policy {
            ExecPolicy::RefuseAnonExec => MaxPermissions::ReadWrite,
            ExecPolicy::AllowAnonExec => MaxPermissions::ReadWriteExecute,
        }
    }

    fn can_fit_object_and_pages(&self, pages: NonZeroPageCount) -> bool {
        if self.backings.len() >= self.config.budget.max_objects {
            return false;
        }
        self.retained_committed_pages
            .checked_add(pages.as_page_count())
            .is_some_and(|total| total <= self.config.budget.max_committed_pages)
    }

    fn can_add_new_mapping(&self, span: PageSpan) -> bool {
        self.regions.len() < self.config.budget.max_ranges
            && self.can_fit_object_and_pages(span.pages())
            && self.page_tables.fits(span)
    }

    fn reserve_ledger_capacity(
        &mut self,
        extra_regions: usize,
        extra_backings: usize,
    ) -> Result<(), Errno> {
        self.regions
            .try_reserve(extra_regions)
            .map_err(|_| Errno::Enomem)?;
        self.backings
            .try_reserve(extra_backings)
            .map_err(|_| Errno::Enomem)?;
        Ok(())
    }

    fn touched_indices(&self, span: PageSpan) -> (usize, usize) {
        let first = self
            .regions
            .partition_point(|region| region.span.end() <= span.start());
        let end = self
            .regions
            .partition_point(|region| region.span.start() < span.end());
        (first, end)
    }

    fn has_overlap(&self, span: PageSpan) -> bool {
        let (first, end) = self.touched_indices(span);
        first < end
    }

    fn choose_non_fixed_span(&self, hint: GuestAddr, pages: NonZeroPageCount) -> Option<PageSpan> {
        if hint.raw() != 0 {
            let hint_page = hint.page_down();
            if let Some(candidate) = PageSpan::new(hint_page, pages)
                && self.config.mmap_window.contains(candidate)
                && !self.has_overlap(candidate)
                && self.page_tables.fits(candidate)
            {
                return Some(candidate);
            }
        }

        let window = self.config.mmap_window;
        let mut cursor = window.start();

        let (first, end) = self.touched_indices(window);
        let in_window = self.regions.get(first..end).unwrap_or_default();

        for region in in_window {
            let gap_end = region.span.start().min(window.end());
            if cursor < gap_end
                && let Some(candidate) = PageSpan::new(cursor, pages)
                && candidate.end() <= gap_end
                && self.page_tables.fits(candidate)
            {
                return Some(candidate);
            }
            if region.span.end() > cursor {
                cursor = region.span.end().min(window.end());
            }
        }

        if cursor < window.end()
            && let Some(candidate) = PageSpan::new(cursor, pages)
            && candidate.end() <= window.end()
            && self.page_tables.fits(candidate)
        {
            return Some(candidate);
        }

        None
    }

    fn next_non_hole_span(&self, from: PageAddr, limit_end: PageAddr) -> Option<PageSpan> {
        if from >= limit_end {
            return None;
        }
        let target = PageSpan::from_bounds(from, limit_end)?;
        let (first, end) = self.touched_indices(target);
        let touched = self.regions.get(first..end)?;
        let first_region = touched.first()?;

        let span_start = first_region.span.start().max(from);
        let mut span_end = first_region.span.end().min(limit_end);

        for region in touched.iter().skip(1) {
            if region.span.start() > span_end {
                break;
            }
            let clipped_end = region.span.end().min(limit_end);
            if clipped_end > span_end {
                span_end = clipped_end;
            }
        }

        PageSpan::from_bounds(span_start, span_end)
    }

    /// Simulates the sequence of native unmap calls for `target` and verifies
    /// that each call's split peak stays within `max_ranges`.
    fn preflight_unmap_splits(&self, target: PageSpan) -> bool {
        let mut sim_count = self.regions.len();
        let mut cursor = target.start();

        while let Some(sub) = self.next_non_hole_span(cursor, target.end()) {
            let (first, end) = self.touched_indices(sub);
            let touched = self.regions.get(first..end).unwrap_or_default();
            let cut_ends = count_cut_ends(touched, sub);

            let Some(peak) = sim_count.checked_add(cut_ends) else {
                return false;
            };
            if peak > self.config.budget.max_ranges {
                return false;
            }
            sim_count = peak.saturating_sub(touched.len());
            cursor = sub.end();
        }

        true
    }

    fn allocate_backing(&mut self, committed_pages: NonZeroPageCount) -> Option<BackingId> {
        let id = BackingId::new(self.next_backing_id)?;
        self.next_backing_id = self.next_backing_id.checked_add(1)?;

        let total = self
            .retained_committed_pages
            .checked_add(committed_pages.as_page_count())?;
        self.retained_committed_pages = total;

        self.backings.push(BackingRecord {
            id,
            committed_pages,
            ref_count: 1,
        });
        Some(id)
    }

    fn inc_backing_ref(&mut self, id: BackingId) {
        if let Ok(idx) = self.backings.binary_search_by_key(&id, |record| record.id)
            && let Some(record) = self.backings.get_mut(idx)
        {
            record.ref_count += 1;
        }
    }

    fn dec_backing_ref(&mut self, id: BackingId) {
        let Ok(idx) = self.backings.binary_search_by_key(&id, |record| record.id) else {
            return;
        };
        let remove = if let Some(record) = self.backings.get_mut(idx) {
            record.ref_count = record.ref_count.saturating_sub(1);
            record.ref_count == 0
        } else {
            false
        };
        if remove {
            let removed = self.backings.remove(idx);
            if let Some(remaining) = self
                .retained_committed_pages
                .checked_sub(removed.committed_pages.as_page_count())
            {
                self.retained_committed_pages = remaining;
            }
        }
    }

    fn commit_new_mapping(&mut self, request: InitialMappingRequest) -> Option<BackingId> {
        let backing = self.allocate_backing(request.span.pages())?;
        self.page_tables.record_reserved(request.span);

        let pos = self
            .regions
            .partition_point(|region| region.span.start() < request.span.start());
        self.regions.insert(
            pos,
            LedgerRegion {
                span: request.span,
                kind: RegionKind::Mapped(MappedRegion {
                    backing,
                    offset_pages: PageCount::ZERO,
                    permissions: request.permissions,
                    maximum: request.maximum,
                    origin: request.origin,
                }),
            },
        );
        Some(backing)
    }

    fn commit_reserve(&mut self, span: PageSpan, kind: ReservationKind) {
        let pos = self
            .regions
            .partition_point(|region| region.span.start() < span.start());
        self.regions.insert(
            pos,
            LedgerRegion {
                span,
                kind: RegionKind::Reserved(kind),
            },
        );
    }

    fn commit_unmap(&mut self, span: PageSpan) {
        self.replace_range(span, None);
    }

    fn commit_unmap_to_reserved(&mut self, span: PageSpan, kind: ReservationKind) {
        self.replace_range(
            span,
            Some(LedgerRegion {
                span,
                kind: RegionKind::Reserved(kind),
            }),
        );
    }

    fn commit_enable_guard(
        &mut self,
        input: (PageSpan, NativePermissions, MaxPermissions),
    ) -> Option<BackingId> {
        let (span, permissions, maximum) = input;
        let backing = self.allocate_backing(span.pages())?;
        self.page_tables.record_reserved(span);

        let (first, end) = self.touched_indices(span);
        if end == first + 1
            && let Some(entry) = self.regions.get_mut(first)
        {
            entry.kind = RegionKind::Mapped(MappedRegion {
                backing,
                offset_pages: PageCount::ZERO,
                permissions,
                maximum,
                origin: MappingOrigin::Anonymous,
            });
        }
        Some(backing)
    }

    fn commit_protect(&mut self, span: PageSpan, permissions: NativePermissions) {
        let (first, end) = self.touched_indices(span);
        let touched = self.regions.get(first..end).unwrap_or_default();
        let (left, right) = split_overhangs(touched, span);

        if let Some(ref left_region) = left
            && let RegionKind::Mapped(mapped) = left_region.kind
        {
            self.inc_backing_ref(mapped.backing);
        }
        if let Some(ref right_region) = right
            && let RegionKind::Mapped(mapped) = right_region.kind
        {
            self.inc_backing_ref(mapped.backing);
        }

        // Update existing touched entries in place (clipping ends to `span`).
        for idx in first..end {
            if let Some(region) = self.regions.get_mut(idx)
                && let Some(clipped) = region.span.intersection(span)
            {
                if let RegionKind::Mapped(ref mut mapped) = region.kind {
                    let delta = region
                        .span
                        .start()
                        .pages_until(clipped.start())
                        .unwrap_or(PageCount::ZERO);
                    mapped.offset_pages = mapped
                        .offset_pages
                        .checked_add(delta)
                        .unwrap_or(mapped.offset_pages);
                    mapped.permissions = permissions;
                }
                region.span = clipped;
            }
        }

        let mut right_insert = end;
        if let Some(left_region) = left {
            self.regions.insert(first, left_region);
            right_insert += 1;
        }
        if let Some(right_region) = right {
            self.regions.insert(right_insert, right_region);
        }
    }

    fn replace_range(&mut self, span: PageSpan, replacement: Option<LedgerRegion>) {
        let (first, end) = self.touched_indices(span);
        let touched = self.regions.get(first..end).unwrap_or_default();
        let (left, right) = split_overhangs(touched, span);

        // Increment backing references for retained split ends before dropping
        // the original entries so live backings never drop to zero in between.
        if let Some(ref left_region) = left
            && let RegionKind::Mapped(mapped) = left_region.kind
        {
            self.inc_backing_ref(mapped.backing);
        }
        if let Some(ref right_region) = right
            && let RegionKind::Mapped(mapped) = right_region.kind
        {
            self.inc_backing_ref(mapped.backing);
        }

        for idx in first..end {
            if let Some(LedgerRegion {
                kind: RegionKind::Mapped(mapped),
                ..
            }) = self.regions.get(idx).copied()
            {
                self.dec_backing_ref(mapped.backing);
            }
        }
        self.regions.drain(first..end);

        let mut insert_at = first;
        if let Some(left_region) = left {
            self.regions.insert(insert_at, left_region);
            insert_at += 1;
        }
        if let Some(middle) = replacement {
            self.regions.insert(insert_at, middle);
            insert_at += 1;
        }
        if let Some(right_region) = right {
            self.regions.insert(insert_at, right_region);
        }
    }
}

fn covers_completely(touched: &[LedgerRegion], span: PageSpan) -> bool {
    let mut cursor = span.start();
    for region in touched {
        if region.span.start() > cursor {
            return false;
        }
        if region.span.end() > cursor {
            cursor = region.span.end();
        }
        if cursor >= span.end() {
            return true;
        }
    }
    cursor >= span.end()
}

fn count_cut_ends(touched: &[LedgerRegion], span: PageSpan) -> usize {
    let left = touched
        .first()
        .is_some_and(|first| first.span.start() < span.start());
    let right = touched
        .last()
        .is_some_and(|last| last.span.end() > span.end());
    usize::from(left) + usize::from(right)
}

fn split_overhangs(
    touched: &[LedgerRegion],
    span: PageSpan,
) -> (Option<LedgerRegion>, Option<LedgerRegion>) {
    let left = touched.first().and_then(|first| {
        let left_span = PageSpan::from_bounds(first.span.start(), span.start())?;
        Some(LedgerRegion {
            span: left_span,
            kind: first.kind,
        })
    });

    let right = touched.last().and_then(|last| {
        let right_span = PageSpan::from_bounds(span.end(), last.span.end())?;
        let kind = match last.kind {
            RegionKind::Reserved(kind) => RegionKind::Reserved(kind),
            RegionKind::Mapped(mapped) => {
                let delta = last
                    .span
                    .start()
                    .pages_until(span.end())
                    .unwrap_or(PageCount::ZERO);
                RegionKind::Mapped(MappedRegion {
                    offset_pages: mapped
                        .offset_pages
                        .checked_add(delta)
                        .unwrap_or(mapped.offset_pages),
                    ..mapped
                })
            }
        };
        Some(LedgerRegion {
            span: right_span,
            kind,
        })
    });

    (left, right)
}
