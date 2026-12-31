//! Guest virtual-memory ledger and synchronous native effect executor.
//!
//! # Synchronous worker contract
//!
//! One worker thread owns [`MemoryLedger`] and runs each Linux VM call (`brk`,
//! `mmap`, `munmap`, `mprotect`) synchronously through [`VmExecutor`]. The
//! ledger validates the request, invokes [`VmExecutor::execute`] for one native
//! [`VmEffect`] at a time, and updates ledger state only after that effect
//! returns `Ok(())`.
//!
//! If [`VmExecutor::execute`] returns [`VmExecError::TargetGone`], the target
//! address space ended or drifted out of sync with the ledger. The ledger
//! transitions to closed ([`MemoryLedger::is_closed`]), performs no further
//! native calls, and returns [`VmOutcome::TargetGone`]; the worker must skip
//! answering the Linux call and proceed to terminal settlement.
//!
//! # Tracked invariants
//!
//! - Ledger ranges stay sorted, non-overlapping, and never auto-merged,
//!   mirroring Axiom's native address-space range table.
//! - Underlying memory objects charge their full committed page count until
//!   the last mapping referencing the object is removed (retained backing).
//! - Private x86-64 four-level page-table frames are charged only when access
//!   is first granted (accessible maps and accessible `mprotect`s) and stay
//!   charged until process teardown.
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
    BackingId, ConfigError, ExecPolicy, FileMmapKind, GuestAddr, InitialMappingRequest,
    InitialRecordError, LinuxProt, MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED,
    MAP_SHARED_VALIDATE, MAP_TYPE_MASK, MaxPermissions, MmapBacking, MmapRequest, MprotectRequest,
    MunmapRequest, NativePermissions, NativeRefusal, NonZeroPageCount, PAGE_SIZE, PROT_EXEC,
    PROT_NONE, PROT_READ, PROT_WRITE, PageAddr, PageCount, PageSpan, ReservationKind, VmBudget,
    VmConfig, VmExecError, VmOutcome,
};
use types::{LedgerRegion, MappedRegion, RegionKind};

/// One native address-space operation requested by [`MemoryLedger`].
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

/// Executes native [`VmEffect`]s synchronously on behalf of [`MemoryLedger`].
pub trait VmExecutor {
    /// Carries out one native VM effect.
    ///
    /// # Errors
    ///
    /// Returns [`VmExecError::Refused`] if the live target refused the effect
    /// without changing mappings, or [`VmExecError::TargetGone`] if the target
    /// address space ended or drifted from the ledger.
    fn execute(&mut self, effect: VmEffect) -> Result<(), VmExecError>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LedgerState {
    Live,
    Closed,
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
    state: LedgerState,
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
            state: LedgerState::Live,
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
        if !self.can_add_new_mapping(request.span, request.permissions)
            || self.reserve_ledger_capacity(1, 1).is_err()
        {
            return Err(InitialRecordError::BudgetExceeded);
        }
        if request.permissions.is_accessible()
            && self.page_tables.reserve_for(request.span).is_err()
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
        if self.regions.len() >= self.config.budget.max_ranges
            || self.reserve_ledger_capacity(1, 0).is_err()
        {
            return Err(InitialRecordError::BudgetExceeded);
        }

        self.commit_reserve(span, kind);
        Ok(())
    }

    /// Whether the ledger closed after a native [`VmExecError::TargetGone`].
    pub const fn is_closed(&self) -> bool {
        matches!(self.state, LedgerState::Closed)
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

    fn find_region_at(&self, addr: GuestAddr) -> Option<LedgerRegion> {
        let idx = self
            .regions
            .partition_point(|region| region.span.end().raw() <= addr.raw());
        self.regions
            .get(idx)
            .copied()
            .filter(|region| region.span.contains_addr(addr))
    }

    /// Executes a Linux `brk` call and returns the resulting break address, or
    /// [`VmOutcome::TargetGone`] if the target address space ended.
    pub fn brk<E: VmExecutor>(
        &mut self,
        requested: GuestAddr,
        executor: &mut E,
    ) -> VmOutcome<GuestAddr> {
        if self.is_closed() {
            return VmOutcome::TargetGone;
        }

        let current = self.brk_current;
        if requested.raw() == 0
            || requested.raw() < self.config.brk_base.raw()
            || requested.raw() > self.config.brk_limit.raw()
        {
            return VmOutcome::Guest(current);
        }

        let (Some(old_page_end), Some(new_page_end)) =
            (current.checked_page_up(), requested.checked_page_up())
        else {
            return VmOutcome::Guest(current);
        };

        if new_page_end == old_page_end {
            self.brk_current = requested;
            return VmOutcome::Guest(requested);
        }

        if new_page_end > old_page_end {
            let Some(grow_span) = PageSpan::from_bounds(old_page_end, new_page_end) else {
                return VmOutcome::Guest(current);
            };
            if self.has_overlap(grow_span)
                || !self.can_add_new_mapping(grow_span, NativePermissions::ReadWrite)
                || self.reserve_ledger_capacity(1, 1).is_err()
                || self.page_tables.reserve_for(grow_span).is_err()
            {
                return VmOutcome::Guest(current);
            }

            let maximum = MaxPermissions::ReadWrite;
            let effect = VmEffect::CreateAndMap {
                span: grow_span,
                permissions: NativePermissions::ReadWrite,
                maximum,
            };
            return match self.run_effect(effect, executor) {
                VmOutcome::Guest(Ok(())) => {
                    let _ = self.commit_new_mapping(InitialMappingRequest {
                        span: grow_span,
                        permissions: NativePermissions::ReadWrite,
                        maximum,
                    });
                    self.brk_current = requested;
                    VmOutcome::Guest(requested)
                }
                VmOutcome::Guest(Err(_)) => VmOutcome::Guest(current),
                VmOutcome::TargetGone => VmOutcome::TargetGone,
            };
        }

        let Some(shrink_span) = PageSpan::from_bounds(new_page_end, old_page_end) else {
            return VmOutcome::Guest(current);
        };
        match self.unmap_span_range(shrink_span, executor) {
            VmOutcome::Guest(Ok(())) => {
                self.brk_current = requested;
                VmOutcome::Guest(requested)
            }
            VmOutcome::Guest(Err(_)) => VmOutcome::Guest(current),
            VmOutcome::TargetGone => VmOutcome::TargetGone,
        }
    }

    /// Executes a Linux `mmap` call.
    ///
    /// Validation order:
    /// 1. `length == 0` (`EINVAL`) and page-rounding overflow (`ENOMEM`).
    /// 2. Unaligned `offset` (`EINVAL`) and unknown `prot` bits (`EINVAL`).
    /// 3. Unsupported sharing type or unknown flags (`EINVAL`).
    /// 4. W+X protection refusal (`EACCES`).
    /// 5. Fixed-form checks (`MAP_FIXED` requires page alignment, one page,
    ///    `PROT_NONE`, and `MAP_ANONYMOUS`, otherwise `EINVAL`).
    /// 6. File-backed requests (`EBADF` or `ENODEV`, or `EINVAL` if missing
    ///    `MAP_ANONYMOUS` with anonymous backing).
    /// 7. Anonymous execution policy (`EACCES`), address bounds, and VM budgets
    ///    (`ENOMEM`).
    pub fn mmap<E: VmExecutor>(
        &mut self,
        req: MmapRequest,
        executor: &mut E,
    ) -> VmOutcome<Result<PageAddr, Errno>> {
        if self.is_closed() {
            return VmOutcome::TargetGone;
        }
        if req.length == 0 {
            return VmOutcome::Guest(Err(Errno::Einval));
        }
        let Some(pages) = NonZeroPageCount::from_bytes_ceil(req.length) else {
            return VmOutcome::Guest(Err(Errno::Enomem));
        };
        if !req.offset.is_multiple_of(PAGE_SIZE) {
            return VmOutcome::Guest(Err(Errno::Einval));
        }

        let linux_prot = match LinuxProt::from_raw(req.prot) {
            Ok(prot) => prot,
            Err(err) => return VmOutcome::Guest(Err(err)),
        };

        let share_type = req.flags & MAP_TYPE_MASK;
        let allowed_flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
        if share_type != MAP_PRIVATE || req.flags & !allowed_flags != 0 {
            return VmOutcome::Guest(Err(Errno::Einval));
        }

        let native_perm = match linux_prot.to_native() {
            Ok(perm) => perm,
            Err(err) => return VmOutcome::Guest(Err(err)),
        };

        if req.flags & MAP_FIXED != 0 {
            if req.flags & MAP_ANONYMOUS == 0 {
                return VmOutcome::Guest(Err(Errno::Einval));
            }
            return self.mmap_fixed_guard((req.addr, pages, native_perm), executor);
        }

        if req.flags & MAP_ANONYMOUS == 0 {
            return match req.backing {
                MmapBacking::File(FileMmapKind::BadFd) => VmOutcome::Guest(Err(Errno::Ebadf)),
                MmapBacking::File(FileMmapKind::UnsupportedDevice) => {
                    VmOutcome::Guest(Err(Errno::Enodev))
                }
                MmapBacking::Anonymous => VmOutcome::Guest(Err(Errno::Einval)),
            };
        }

        if native_perm.is_executable() && self.config.exec_policy == ExecPolicy::RefuseAnonExec {
            return VmOutcome::Guest(Err(Errno::Eacces));
        }

        if !self.can_fit_object_and_pages(pages)
            || self.regions.len() >= self.config.budget.max_ranges
        {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        let Some(span) = self.choose_non_fixed_span((req.addr, pages), native_perm) else {
            return VmOutcome::Guest(Err(Errno::Enomem));
        };

        if self.reserve_ledger_capacity(1, 1).is_err() {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }
        if native_perm.is_accessible() && self.page_tables.reserve_for(span).is_err() {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        let maximum = self.anon_maximum();
        let effect = VmEffect::CreateAndMap {
            span,
            permissions: native_perm,
            maximum,
        };
        match self.run_effect(effect, executor) {
            VmOutcome::Guest(Ok(())) => {
                let _ = self.commit_new_mapping(InitialMappingRequest {
                    span,
                    permissions: native_perm,
                    maximum,
                });
                VmOutcome::Guest(Ok(span.start()))
            }
            VmOutcome::Guest(Err(err)) => VmOutcome::Guest(Err(err)),
            VmOutcome::TargetGone => VmOutcome::TargetGone,
        }
    }

    fn mmap_fixed_guard<E: VmExecutor>(
        &mut self,
        input: (GuestAddr, NonZeroPageCount, NativePermissions),
        executor: &mut E,
    ) -> VmOutcome<Result<PageAddr, Errno>> {
        let (addr, pages, permissions) = input;
        let Some(page) = PageAddr::new(addr.raw()) else {
            return VmOutcome::Guest(Err(Errno::Einval));
        };
        if pages != NonZeroPageCount::ONE || permissions != NativePermissions::None {
            return VmOutcome::Guest(Err(Errno::Einval));
        }
        let Some(span) = PageSpan::new(page, NonZeroPageCount::ONE) else {
            return VmOutcome::Guest(Err(Errno::Enomem));
        };
        if !self.config.bounds.contains(span) {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        match self.find_region_at(page.as_guest_addr()) {
            None => {
                if self.regions.len() >= self.config.budget.max_ranges
                    || self.reserve_ledger_capacity(1, 0).is_err()
                {
                    return VmOutcome::Guest(Err(Errno::Enomem));
                }
                match self.run_effect(VmEffect::Reserve { span }, executor) {
                    VmOutcome::Guest(Ok(())) => {
                        self.commit_reserve(span, ReservationKind::AnonymousGuard);
                        VmOutcome::Guest(Ok(page))
                    }
                    VmOutcome::Guest(Err(err)) => VmOutcome::Guest(Err(err)),
                    VmOutcome::TargetGone => VmOutcome::TargetGone,
                }
            }
            Some(LedgerRegion {
                kind: RegionKind::Reserved(ReservationKind::AnonymousGuard),
                ..
            }) => VmOutcome::Guest(Ok(page)),
            Some(LedgerRegion {
                kind: RegionKind::Reserved(ReservationKind::FixedGuard),
                ..
            }) => VmOutcome::Guest(Err(Errno::Enomem)),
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
                {
                    return VmOutcome::Guest(Err(Errno::Enomem));
                }
                if cut_ends > 0 && self.reserve_ledger_capacity(cut_ends, 0).is_err() {
                    return VmOutcome::Guest(Err(Errno::Enomem));
                }
                match self.run_effect(VmEffect::UnmapToReserved { span }, executor) {
                    VmOutcome::Guest(Ok(())) => {
                        self.replace_range(
                            span,
                            Some(LedgerRegion {
                                span,
                                kind: RegionKind::Reserved(ReservationKind::AnonymousGuard),
                            }),
                        );
                        VmOutcome::Guest(Ok(page))
                    }
                    VmOutcome::Guest(Err(err)) => VmOutcome::Guest(Err(err)),
                    VmOutcome::TargetGone => VmOutcome::TargetGone,
                }
            }
        }
    }

    /// Executes a Linux `munmap` call.
    pub fn munmap<E: VmExecutor>(
        &mut self,
        req: MunmapRequest,
        executor: &mut E,
    ) -> VmOutcome<Result<(), Errno>> {
        if self.is_closed() {
            return VmOutcome::TargetGone;
        }
        let Some(start) = PageAddr::new(req.addr.raw()) else {
            return VmOutcome::Guest(Err(Errno::Einval));
        };
        let Some(pages) = NonZeroPageCount::from_bytes_ceil(req.length) else {
            return VmOutcome::Guest(Err(Errno::Einval));
        };
        let Some(span) = PageSpan::new(start, pages) else {
            return VmOutcome::Guest(Err(Errno::Einval));
        };
        if span.end() > self.config.bounds.end() {
            return VmOutcome::Guest(Err(Errno::Einval));
        }

        self.unmap_span_range(span, executor)
    }

    /// Shared unmap walk for `munmap` and shrinking `brk`. Skips holes without
    /// allocating, preflights split peaks, reserves only exact split growth,
    /// commits each contiguous unmap immediately, and preserves prior removals
    /// on a later live-target refusal.
    fn unmap_span_range<E: VmExecutor>(
        &mut self,
        target: PageSpan,
        executor: &mut E,
    ) -> VmOutcome<Result<(), Errno>> {
        let Some(first_span) = self.next_non_hole_span(target.start(), target.end()) else {
            return VmOutcome::Guest(Ok(()));
        };

        let Some(extra_capacity) = self.preflight_unmap_splits(target) else {
            return VmOutcome::Guest(Err(Errno::Enomem));
        };
        if extra_capacity > 0 && self.reserve_ledger_capacity(extra_capacity, 0).is_err() {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        let mut current = first_span;
        loop {
            match self.run_effect(VmEffect::Unmap { span: current }, executor) {
                VmOutcome::Guest(Ok(())) => {
                    self.replace_range(current, None);
                    let Some(next) = self.next_non_hole_span(current.end(), target.end()) else {
                        return VmOutcome::Guest(Ok(()));
                    };
                    current = next;
                }
                VmOutcome::Guest(Err(_)) => return VmOutcome::Guest(Err(Errno::Enomem)),
                VmOutcome::TargetGone => return VmOutcome::TargetGone,
            }
        }
    }

    /// Executes a Linux `mprotect` call.
    pub fn mprotect<E: VmExecutor>(
        &mut self,
        req: MprotectRequest,
        executor: &mut E,
    ) -> VmOutcome<Result<(), Errno>> {
        if self.is_closed() {
            return VmOutcome::TargetGone;
        }
        let Some(start) = PageAddr::new(req.addr.raw()) else {
            return VmOutcome::Guest(Err(Errno::Einval));
        };
        let linux_prot = match LinuxProt::from_raw(req.prot) {
            Ok(prot) => prot,
            Err(err) => return VmOutcome::Guest(Err(err)),
        };
        let native_perm = match linux_prot.to_native() {
            Ok(perm) => perm,
            Err(err) => return VmOutcome::Guest(Err(err)),
        };

        if req.length == 0 {
            return VmOutcome::Guest(Ok(()));
        }
        let Some(pages) = NonZeroPageCount::from_bytes_ceil(req.length) else {
            return VmOutcome::Guest(Err(Errno::Enomem));
        };
        let Some(span) = PageSpan::new(start, pages) else {
            return VmOutcome::Guest(Err(Errno::Enomem));
        };
        if !self.config.bounds.contains(span) {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        let (first_idx, end_idx) = self.touched_indices(span);
        let touched = self.regions.get(first_idx..end_idx).unwrap_or_default();
        if !covers_completely(touched, span) {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        // Case 1: whole anonymous guard reservation.
        if let [single] = touched
            && single.span == span
            && matches!(
                single.kind,
                RegionKind::Reserved(ReservationKind::AnonymousGuard)
            )
        {
            if !native_perm.is_accessible() {
                return VmOutcome::Guest(Ok(()));
            }
            if native_perm.is_executable() && self.config.exec_policy == ExecPolicy::RefuseAnonExec
            {
                return VmOutcome::Guest(Err(Errno::Eacces));
            }
            if !self.can_fit_object_and_pages(span.pages())
                || !self.page_tables.fits(span)
                || self.reserve_ledger_capacity(0, 1).is_err()
                || self.page_tables.reserve_for(span).is_err()
            {
                return VmOutcome::Guest(Err(Errno::Enomem));
            }

            let maximum = self.anon_maximum();
            let effect = VmEffect::CreateAndMapInReserved {
                span,
                permissions: native_perm,
                maximum,
            };
            return match self.run_effect(effect, executor) {
                VmOutcome::Guest(Ok(())) => {
                    let _ = self.commit_enable_guard(InitialMappingRequest {
                        span,
                        permissions: native_perm,
                        maximum,
                    });
                    VmOutcome::Guest(Ok(()))
                }
                VmOutcome::Guest(Err(err)) => VmOutcome::Guest(Err(err)),
                VmOutcome::TargetGone => VmOutcome::TargetGone,
            };
        }

        // Case 2: mixed or non-guard reserved ranges.
        if touched
            .iter()
            .any(|region| matches!(region.kind, RegionKind::Reserved(_)))
        {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        // Case 3: wholly mapped span.
        for region in touched {
            if let RegionKind::Mapped(mapped) = region.kind
                && !native_perm.is_within(mapped.maximum)
            {
                return VmOutcome::Guest(Err(Errno::Eacces));
            }
        }

        let cut_ends = count_cut_ends(touched, span);
        if self
            .regions
            .len()
            .checked_add(cut_ends)
            .is_none_or(|total| total > self.config.budget.max_ranges)
        {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }
        if native_perm.is_accessible() && !self.page_tables.fits(span) {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }
        if cut_ends > 0 && self.reserve_ledger_capacity(cut_ends, 0).is_err() {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }
        if native_perm.is_accessible() && self.page_tables.reserve_for(span).is_err() {
            return VmOutcome::Guest(Err(Errno::Enomem));
        }

        let effect = VmEffect::Protect {
            span,
            permissions: native_perm,
        };
        match self.run_effect(effect, executor) {
            VmOutcome::Guest(Ok(())) => {
                self.commit_protect(span, native_perm);
                VmOutcome::Guest(Ok(()))
            }
            VmOutcome::Guest(Err(err)) => VmOutcome::Guest(Err(err)),
            VmOutcome::TargetGone => VmOutcome::TargetGone,
        }
    }

    fn run_effect<E: VmExecutor>(
        &mut self,
        effect: VmEffect,
        executor: &mut E,
    ) -> VmOutcome<Result<(), Errno>> {
        match executor.execute(effect) {
            Ok(()) => VmOutcome::Guest(Ok(())),
            Err(VmExecError::Refused(NativeRefusal::OutOfMemory)) => {
                VmOutcome::Guest(Err(Errno::Enomem))
            }
            Err(VmExecError::Refused(NativeRefusal::AccessDenied)) => {
                VmOutcome::Guest(Err(Errno::Eacces))
            }
            Err(VmExecError::TargetGone) => {
                self.state = LedgerState::Closed;
                VmOutcome::TargetGone
            }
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

    fn tables_allow(&self, span: PageSpan, permissions: NativePermissions) -> bool {
        !permissions.is_accessible() || self.page_tables.fits(span)
    }

    fn can_add_new_mapping(&self, span: PageSpan, permissions: NativePermissions) -> bool {
        self.regions.len() < self.config.budget.max_ranges
            && self.can_fit_object_and_pages(span.pages())
            && self.tables_allow(span, permissions)
    }

    fn reserve_ledger_capacity(
        &mut self,
        extra_regions: usize,
        extra_backings: usize,
    ) -> Result<(), Errno> {
        if extra_regions > 0 {
            self.regions
                .try_reserve(extra_regions)
                .map_err(|_| Errno::Enomem)?;
        }
        if extra_backings > 0 {
            self.backings
                .try_reserve(extra_backings)
                .map_err(|_| Errno::Enomem)?;
        }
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

    fn choose_non_fixed_span(
        &self,
        request: (GuestAddr, NonZeroPageCount),
        permissions: NativePermissions,
    ) -> Option<PageSpan> {
        let (hint, pages) = request;
        let window = self.config.mmap_window;
        let fits_gap = |start: PageAddr, limit: PageAddr| -> Option<PageSpan> {
            let candidate = PageSpan::new(start, pages)?;
            (start < limit && candidate.end() <= limit && self.tables_allow(candidate, permissions))
                .then_some(candidate)
        };

        if hint.raw() != 0 {
            let hint_page = hint.page_down();
            if let Some(candidate) = fits_gap(hint_page, window.end())
                && window.contains(candidate)
                && !self.has_overlap(candidate)
            {
                return Some(candidate);
            }
        }

        let mut cursor = window.start();
        let (first, end) = self.touched_indices(window);
        for region in self.regions.get(first..end).unwrap_or_default() {
            let gap_end = region.span.start().min(window.end());
            if let Some(candidate) = fits_gap(cursor, gap_end) {
                return Some(candidate);
            }
            cursor = cursor.max(region.span.end().min(window.end()));
        }

        fits_gap(cursor, window.end())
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

    /// Simulates the sequence of native unmap calls for `target`. Returns the
    /// exact additional vector capacity needed by `self.regions`, or `None` if
    /// any native split peak exceeds `max_ranges`.
    fn preflight_unmap_splits(&self, target: PageSpan) -> Option<usize> {
        let initial_len = self.regions.len();
        let mut sim_count = initial_len;
        let mut max_post_len = initial_len;
        let mut cursor = target.start();

        while let Some(sub) = self.next_non_hole_span(cursor, target.end()) {
            let (first, end) = self.touched_indices(sub);
            let touched = self.regions.get(first..end).unwrap_or_default();
            let cut_ends = count_cut_ends(touched, sub);

            let peak = sim_count.checked_add(cut_ends)?;
            if peak > self.config.budget.max_ranges {
                return None;
            }
            sim_count = peak.saturating_sub(touched.len());
            if sim_count > max_post_len {
                max_post_len = sim_count;
            }
            cursor = sub.end();
        }

        Some(max_post_len.saturating_sub(initial_len))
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

    fn prepare_mapped_region(&mut self, request: InitialMappingRequest) -> Option<MappedRegion> {
        let backing = self.allocate_backing(request.span.pages())?;
        if request.permissions.is_accessible() {
            self.page_tables.record_reserved(request.span);
        }
        Some(MappedRegion {
            backing,
            offset_pages: PageCount::ZERO,
            permissions: request.permissions,
            maximum: request.maximum,
        })
    }

    fn commit_new_mapping(&mut self, request: InitialMappingRequest) -> Option<BackingId> {
        let mapped = self.prepare_mapped_region(request)?;
        let pos = self
            .regions
            .partition_point(|region| region.span.start() < request.span.start());
        self.regions.insert(
            pos,
            LedgerRegion {
                span: request.span,
                kind: RegionKind::Mapped(mapped),
            },
        );
        Some(mapped.backing)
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

    fn commit_enable_guard(&mut self, request: InitialMappingRequest) -> Option<BackingId> {
        let mapped = self.prepare_mapped_region(request)?;
        let (first, end) = self.touched_indices(request.span);
        if end == first + 1
            && let Some(entry) = self.regions.get_mut(first)
        {
            entry.kind = RegionKind::Mapped(mapped);
        }
        Some(mapped.backing)
    }

    fn bump_overhang_refs(&mut self, left: Option<LedgerRegion>, right: Option<LedgerRegion>) {
        for region in [left, right].into_iter().flatten() {
            if let RegionKind::Mapped(mapped) = region.kind {
                self.inc_backing_ref(mapped.backing);
            }
        }
    }

    fn commit_protect(&mut self, span: PageSpan, permissions: NativePermissions) {
        if permissions.is_accessible() {
            self.page_tables.record_reserved(span);
        }

        let (first, end) = self.touched_indices(span);
        let touched = self.regions.get(first..end).unwrap_or_default();
        let (left, right) = split_overhangs(touched, span);
        self.bump_overhang_refs(left, right);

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
        self.bump_overhang_refs(left, right);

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
