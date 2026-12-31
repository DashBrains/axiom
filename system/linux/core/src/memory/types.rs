//! Typed addresses, page counts, spans, permissions, and VM request records.

use core::fmt;
use core::num::NonZeroU64;

use abi::memory::Permissions;
use abi::user::PAGE_SIZE as ABI_PAGE_SIZE;
use abi::{AxiomError, Rights};

use crate::Errno;

/// Guest and native page size in bytes (4 KiB).
pub const PAGE_SIZE: u64 = ABI_PAGE_SIZE;

/// Linux `PROT_NONE` bit value.
pub const PROT_NONE: u64 = 0;
/// Linux `PROT_READ` bit value.
pub const PROT_READ: u64 = 1;
/// Linux `PROT_WRITE` bit value.
pub const PROT_WRITE: u64 = 2;
/// Linux `PROT_EXEC` bit value.
pub const PROT_EXEC: u64 = 4;

/// Linux `MAP_SHARED` flag.
pub const MAP_SHARED: u64 = 0x01;
/// Linux `MAP_PRIVATE` flag.
pub const MAP_PRIVATE: u64 = 0x02;
/// Linux `MAP_SHARED_VALIDATE` flag.
pub const MAP_SHARED_VALIDATE: u64 = 0x03;
/// Mask for the sharing type bits in Linux `mmap` flags.
pub const MAP_TYPE_MASK: u64 = 0x0f;
/// Linux `MAP_FIXED` flag.
pub const MAP_FIXED: u64 = 0x10;
/// Linux `MAP_ANONYMOUS` flag.
pub const MAP_ANONYMOUS: u64 = 0x20;

/// An arbitrary byte address in the guest address space.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct GuestAddr(u64);

impl GuestAddr {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }
    pub const fn raw(self) -> u64 {
        self.0
    }
    pub const fn is_page_aligned(self) -> bool {
        self.0.is_multiple_of(PAGE_SIZE)
    }
    pub const fn page_down(self) -> PageAddr {
        PageAddr(self.0 & !(PAGE_SIZE - 1))
    }
    pub const fn checked_page_up(self) -> Option<PageAddr> {
        let Some(rounded) = self.0.checked_add(PAGE_SIZE - 1) else {
            return None;
        };
        Some(PageAddr(rounded & !(PAGE_SIZE - 1)))
    }
    pub const fn checked_add(self, bytes: u64) -> Option<Self> {
        match self.0.checked_add(bytes) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

/// A page-aligned guest virtual address (always a multiple of [`PAGE_SIZE`]).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct PageAddr(u64);

impl PageAddr {
    pub const fn new(raw: u64) -> Option<Self> {
        if raw.is_multiple_of(PAGE_SIZE) {
            Some(Self(raw))
        } else {
            None
        }
    }
    pub const fn raw(self) -> u64 {
        self.0
    }
    pub const fn as_guest_addr(self) -> GuestAddr {
        GuestAddr(self.0)
    }
    pub const fn checked_add_pages(self, pages: PageCount) -> Option<Self> {
        let Some(bytes) = pages.checked_bytes() else {
            return None;
        };
        let Some(end) = self.0.checked_add(bytes) else {
            return None;
        };
        Some(Self(end))
    }
    pub const fn checked_add_nonzero(self, pages: NonZeroPageCount) -> Option<Self> {
        self.checked_add_pages(pages.as_page_count())
    }
    pub const fn pages_until(self, end: Self) -> Option<PageCount> {
        let Some(diff) = end.0.checked_sub(self.0) else {
            return None;
        };
        Some(PageCount(diff / PAGE_SIZE))
    }
}

/// A count of 4 KiB pages (possibly zero).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct PageCount(u64);

impl PageCount {
    pub const ZERO: Self = Self(0);
    pub const fn new(pages: u64) -> Self {
        Self(pages)
    }
    pub const fn raw(self) -> u64 {
        self.0
    }
    pub const fn from_bytes_ceil(bytes: u64) -> Option<Self> {
        let Some(rounded) = bytes.checked_add(PAGE_SIZE - 1) else {
            return None;
        };
        Some(Self(rounded / PAGE_SIZE))
    }
    pub const fn checked_bytes(self) -> Option<u64> {
        self.0.checked_mul(PAGE_SIZE)
    }
    pub const fn checked_add(self, other: Self) -> Option<Self> {
        match self.0.checked_add(other.0) {
            Some(total) => Some(Self(total)),
            None => None,
        }
    }
    pub const fn checked_sub(self, other: Self) -> Option<Self> {
        match self.0.checked_sub(other.0) {
            Some(rem) => Some(Self(rem)),
            None => None,
        }
    }
}

/// A strictly positive count of 4 KiB pages.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct NonZeroPageCount(NonZeroU64);

impl NonZeroPageCount {
    pub const ONE: Self = Self(NonZeroU64::MIN);
    pub const fn new(pages: u64) -> Option<Self> {
        match NonZeroU64::new(pages) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
    pub const fn raw(self) -> u64 {
        self.0.get()
    }
    pub const fn as_page_count(self) -> PageCount {
        PageCount(self.0.get())
    }
    pub const fn from_bytes_ceil(bytes: u64) -> Option<Self> {
        if bytes == 0 {
            return None;
        }
        let Some(count) = PageCount::from_bytes_ceil(bytes) else {
            return None;
        };
        Self::new(count.raw())
    }
    pub const fn checked_bytes(self) -> Option<u64> {
        self.as_page_count().checked_bytes()
    }
}

/// A non-empty, non-wrapping half-open range of whole pages `[start, end)`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PageSpan {
    start: PageAddr,
    end: PageAddr,
}

impl PageSpan {
    pub const fn new(start: PageAddr, pages: NonZeroPageCount) -> Option<Self> {
        let Some(end) = start.checked_add_nonzero(pages) else {
            return None;
        };
        Some(Self { start, end })
    }
    pub const fn from_bounds(start: PageAddr, end: PageAddr) -> Option<Self> {
        if end.raw() <= start.raw() {
            return None;
        }
        Some(Self { start, end })
    }
    pub const fn start(self) -> PageAddr {
        self.start
    }
    pub const fn end(self) -> PageAddr {
        self.end
    }
    pub const fn pages(self) -> NonZeroPageCount {
        match NonZeroPageCount::new((self.end.raw() - self.start.raw()) / PAGE_SIZE) {
            Some(pages) => pages,
            None => NonZeroPageCount::ONE,
        }
    }
    pub const fn byte_len(self) -> u64 {
        self.end.raw() - self.start.raw()
    }
    pub const fn contains(self, other: Self) -> bool {
        self.start.raw() <= other.start.raw() && other.end.raw() <= self.end.raw()
    }
    pub const fn contains_addr(self, addr: GuestAddr) -> bool {
        self.start.raw() <= addr.raw() && addr.raw() < self.end.raw()
    }
    pub const fn overlaps(self, other: Self) -> bool {
        self.start.raw() < other.end.raw() && other.start.raw() < self.end.raw()
    }
    pub const fn intersection(self, other: Self) -> Option<Self> {
        let start = if self.start.raw() >= other.start.raw() {
            self.start
        } else {
            other.start
        };
        let end = if self.end.raw() <= other.end.raw() {
            self.end
        } else {
            other.end
        };
        Self::from_bounds(start, end)
    }
}

/// Validated Linux `PROT_*` bitmask (`PROT_NONE` through `PROT_READ | PROT_WRITE | PROT_EXEC`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct LinuxProt(u8);

impl LinuxProt {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1);
    pub const WRITE: Self = Self(2);
    pub const EXEC: Self = Self(4);

    /// Validates raw Linux protection bits.
    ///
    /// # Errors
    ///
    /// Returns [`Errno::Einval`] if any bit outside `PROT_READ | PROT_WRITE | PROT_EXEC`
    /// is set.
    pub const fn from_raw(raw: u64) -> Result<Self, Errno> {
        let valid = PROT_READ | PROT_WRITE | PROT_EXEC;
        if raw & !valid != 0 {
            return Err(Errno::Einval);
        }
        let [low, ..] = raw.to_le_bytes();
        Ok(Self(low))
    }

    /// Translates Linux protection bits to Axiom's x86-64 page-table profile:
    /// preserves `PROT_NONE`, promotes write-only to read-write and
    /// execute-only to read-execute, and refuses write+execute with `EACCES`.
    ///
    /// # Errors
    ///
    /// Returns [`Errno::Eacces`] when both `PROT_WRITE` and `PROT_EXEC` are set.
    pub const fn to_native(self) -> Result<NativePermissions, Errno> {
        match self.0 {
            0 => Ok(NativePermissions::None),
            1 => Ok(NativePermissions::Read),
            2 | 3 => Ok(NativePermissions::ReadWrite),
            4 | 5 => Ok(NativePermissions::ReadExecute),
            _ => Err(Errno::Eacces),
        }
    }
}

/// Legal Axiom page permissions. Writable+executable is unrepresentable.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum NativePermissions {
    None,
    Read,
    ReadWrite,
    ReadExecute,
}

impl NativePermissions {
    pub const fn to_abi(self) -> Permissions {
        match self {
            Self::None => Permissions::NONE,
            Self::Read => Permissions::READ,
            Self::ReadWrite => Permissions::READ_WRITE,
            Self::ReadExecute => Permissions::READ_EXECUTE,
        }
    }
    pub const fn is_accessible(self) -> bool {
        !matches!(self, Self::None)
    }
    pub const fn is_executable(self) -> bool {
        matches!(self, Self::ReadExecute)
    }
    pub const fn is_within(self, maximum: MaxPermissions) -> bool {
        maximum.to_abi().contains(self.to_abi())
    }
}

/// Legal Axiom mapping maximum permissions.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MaxPermissions {
    None,
    Read,
    ReadWrite,
    ReadExecute,
    ReadWriteExecute,
}

impl MaxPermissions {
    pub const fn to_abi(self) -> Permissions {
        match self {
            Self::None => Permissions::NONE,
            Self::Read => Permissions::READ,
            Self::ReadWrite => Permissions::READ_WRITE,
            Self::ReadExecute => Permissions::READ_EXECUTE,
            Self::ReadWriteExecute => match Permissions::from_bits(1 | 2 | 4) {
                Some(all) => all,
                None => Permissions::NONE,
            },
        }
    }
    pub const fn rights(self) -> Rights {
        self.to_abi().rights()
    }
}

/// Policy for executable anonymous mappings and enabled anonymous guards.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExecPolicy {
    /// Refuse `PROT_EXEC` on anonymous mappings and guards (`EACCES`).
    RefuseAnonExec,
    /// Permit `PROT_EXEC` on anonymous mappings and guards (never W+X).
    AllowAnonExec,
}

/// Result of looking up the file descriptor for a non-anonymous `mmap`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileMmapKind {
    /// Invalid or unreadable descriptor (`EBADF`).
    BadFd,
    /// Open descriptor in the fixture tree without mapping support (`ENODEV`).
    UnsupportedDevice,
}

/// Backing classification supplied by the syscall layer to `mmap`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MmapBacking {
    Anonymous,
    File(FileMmapKind),
}

/// Arguments of a Linux `mmap` request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MmapRequest {
    pub addr: GuestAddr,
    pub length: u64,
    pub prot: u64,
    pub flags: u64,
    pub backing: MmapBacking,
    pub offset: u64,
}

/// Arguments of a Linux `munmap` request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MunmapRequest {
    pub addr: GuestAddr,
    pub length: u64,
}

/// Arguments of a Linux `mprotect` request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MprotectRequest {
    pub addr: GuestAddr,
    pub length: u64,
    pub prot: u64,
}

/// Kind of reserved (unbacked) address range.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReservationKind {
    /// One-page `PROT_NONE` anonymous guard that `mprotect` may enable.
    AnonymousGuard,
    /// Non-anonymous guard (such as the stack guard) that `mprotect` cannot enable.
    FixedGuard,
}

/// Monotonic identifier for one underlying native memory object in the ledger.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct BackingId(NonZeroU64);

impl BackingId {
    pub(crate) const fn new(raw: u64) -> Option<Self> {
        match NonZeroU64::new(raw) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Raw identifier value.
    pub const fn raw(self) -> u64 {
        self.0.get()
    }
}

/// Details of a mapped address range in the ledger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct MappedRegion {
    pub(crate) backing: BackingId,
    pub(crate) offset_pages: PageCount,
    pub(crate) permissions: NativePermissions,
    pub(crate) maximum: MaxPermissions,
}

/// State of one non-free ledger range.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RegionKind {
    Reserved(ReservationKind),
    Mapped(MappedRegion),
}

/// One contiguous range recorded in the VM ledger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct LedgerRegion {
    pub(crate) span: PageSpan,
    pub(crate) kind: RegionKind,
}

/// Initial pre-mapped segment recorded before guest execution begins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct InitialMappingRequest {
    pub span: PageSpan,
    pub permissions: NativePermissions,
    pub maximum: MaxPermissions,
}

/// Live-target refusal from a native VM call whose effect did not take place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeRefusal {
    OutOfMemory,
    AccessDenied,
}

/// Failure reported by [`super::VmExecutor::execute`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VmExecError {
    /// Live target refused the effect cleanly without changing mappings.
    Refused(NativeRefusal),
    /// Target address space is confirmed ended; the kernel already owns
    /// teardown. Close the ledger and proceed to settlement.
    TargetEnded,
    /// Ledger drifted from the live address space or target liveness could not
    /// be confirmed. Close the ledger and abort the handler so the service ends
    /// the guest before waiting for settlement.
    LedgerBroken,
}

impl From<AxiomError> for VmExecError {
    fn from(error: AxiomError) -> Self {
        if matches!(error, AxiomError::OutOfMemory | AxiomError::NoSpace) {
            Self::Refused(NativeRefusal::OutOfMemory)
        } else if matches!(error, AxiomError::AccessDenied) {
            Self::Refused(NativeRefusal::AccessDenied)
        } else {
            // An unexpected native error (such as NotFound on unmap/protect)
            // cannot by itself distinguish an ended target from ledger drift;
            // reporting LedgerBroken triggers an idempotent process_end.
            Self::LedgerBroken
        }
    }
}

/// Outcome of a synchronous VM operation on [`super::MemoryLedger`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VmOutcome<T> {
    /// Live guest result to return in `rax`.
    Guest(T),
    /// Target address space is confirmed ended; the ledger is closed and the
    /// worker feeds `LifecycleEvent::TargetEnded` to proceed to settlement.
    TargetEnded,
    /// Ledger drifted or target liveness is unknown; the ledger is closed and
    /// the worker feeds `Disposition::Abort` so the service ends the guest
    /// before waiting for settlement.
    LedgerBroken,
}

/// Resource limits enforced by [`super::MemoryLedger`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct VmBudget {
    /// Maximum ranges in the address space (mapped and reserved together).
    pub max_ranges: usize,
    /// Maximum retained committed pages across all live backing objects.
    pub max_committed_pages: PageCount,
    /// Maximum simultaneous backing memory objects.
    pub max_objects: usize,
    /// Maximum private page-table frames, including the root table.
    pub max_page_tables: usize,
}

/// Configuration for creating a [`super::MemoryLedger`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct VmConfig {
    /// Valid guest virtual address bounds from `address_space_info`.
    pub bounds: PageSpan,
    /// Compact placement window for non-fixed `mmap` allocations.
    pub mmap_window: PageSpan,
    /// Page-rounded initial program break.
    pub brk_base: PageAddr,
    /// Exclusive upper bound for `brk` growth.
    pub brk_limit: PageAddr,
    /// Service VM resource budget.
    pub budget: VmBudget,
    /// Policy for executable anonymous mappings and guards.
    pub exec_policy: ExecPolicy,
}

/// Why a [`VmConfig`] was rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConfigError {
    /// `mmap_window` leaves `bounds`.
    MmapWindowOutsideBounds,
    /// `brk_base` or `brk_limit` is invalid or leaves `bounds`.
    InvalidBrkBounds,
    /// A budget limit is zero (or `max_page_tables < 1`).
    InvalidBudget,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MmapWindowOutsideBounds => f.write_str("mmap window lies outside guest bounds"),
            Self::InvalidBrkBounds => f.write_str("invalid brk bounds"),
            Self::InvalidBudget => f.write_str("VM budget limit must be positive"),
        }
    }
}

impl core::error::Error for ConfigError {}

/// Why an initial pre-start mapping or reservation could not be recorded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InitialRecordError {
    /// Span lies outside `bounds`.
    OutsideBounds,
    /// Span overlaps an already recorded range.
    Overlap,
    /// Initial permissions exceed the recorded maximum.
    AboveMaximum,
    /// Recording would exceed `VmBudget`.
    BudgetExceeded,
}

impl fmt::Display for InitialRecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsideBounds => f.write_str("initial range lies outside guest bounds"),
            Self::Overlap => f.write_str("initial range overlaps an existing range"),
            Self::AboveMaximum => f.write_str("initial permissions exceed maximum"),
            Self::BudgetExceeded => f.write_str("initial range exceeds VM budget"),
        }
    }
}

impl core::error::Error for InitialRecordError {}
