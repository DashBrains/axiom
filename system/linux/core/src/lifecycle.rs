//! Single-thread guest lifecycle and stop-hold arbitration.
//!
//! # Ownership and control/worker contract
//!
//! Until the service accepts the guest, the launcher keeps a process handle
//! with `ADMIN` and `READ` and sends a duplicate with the rights the service
//! needs. If handoff fails, the launcher ends the guest and waits for
//! settlement; on acceptance it drops its handle so the service holds the only
//! one and last-close cleanup ends the guest if the whole service dies.
//!
//! If the launcher dies before sending a process handle and the handoff
//! channel is drained and closed with no handle received, feeding
//! [`LifecycleEvent::LauncherLost`] finalizes the run at once (keeping any
//! earlier cause) without claiming a guest existed or settled. That is safe
//! because the kernel ends a process on the drop of its last handle, and
//! [`LifecycleEffect::ReleaseResources`] closes the guest's fault port, which
//! ends every guest bound to it so nothing can run on. The service's own
//! settlement waits for its foreign children, and that is what a supervisor
//! waits for.
//!
//! The control thread and worker apply transitions under one lock on
//! [`GuestLifecycle`]. They run all native calls, handler code and notification
//! sends after unlocking. The control thread owns the process handle, stop
//! replies, revocations, process end and settlement. The worker owns delivered
//! tickets and registers. Only setup, a held report and effects that need the
//! other thread require a notification.
//!
//! - [`LifecycleEffect::RequestStop`]: control calls `fault_stop`; on
//!   `NotFound`, feed [`LifecycleEvent::StopRequestFailed`].
//! - [`LifecycleEffect::DispatchEvent`]: worker runs the handler (including VM
//!   effects and guest copies), then feeds [`LifecycleEvent::Disposition`],
//!   [`LifecycleEvent::TicketVoid`], or [`LifecycleEvent::TargetEnded`]. Feed
//!   [`Disposition::Abort`] when the VM ledger returns `LedgerBroken` so the
//!   control thread ends a live guest.
//! - [`LifecycleEffect::Answer`]: worker calls `fault_answer` and feeds
//!   [`LifecycleEvent::AnswerResult`] before reading the next port report.
//!
//! While a handler or an answer is in flight, control can end the guest
//! administratively. Its late response cannot resume the guest. Settlement
//! can arrive before the worker's response or loss. The service joins the
//! worker after settlement. Axiom ends the whole process when any of its
//! threads faults or panics because that thread could hold a shared lock
//! (ADR 0059). A worker may return an error outside the lock and control
//! feeds [`LifecycleEvent::WorkerLost`]. The staged `EndThread` status survives
//! worker loss, administrative end and settlement. Native reason 1 code 0
//! can confirm the exit before the worker publishes an answer result.
//!
//! # Guarantees
//!
//! - Each accepted [`LifecycleEvent::StopRequested`] gets one
//!   [`LifecycleEffect::StopReply`], and each pending hold cycle emits one
//!   [`LifecycleEffect::RequestStop`].
//! - A marked report with active callers holds its event until all callers
//!   release or cancel, or a terminal event revokes the hold.
//! - Any delivered ticket receives at most one [`LifecycleEffect::Answer`].
//! - Final effects ([`LifecycleEffect::ReleaseResources`] and
//!   [`LifecycleEffect::ReportOutcome`]) fire once, only after settlement,
//!   confirmation that no guest was created, or [`LifecycleEvent::LauncherLost`].

use alloc::collections::VecDeque;
use core::fmt;
use core::num::NonZeroU64;

use abi::fault::{
    ADDRESS_VALID, END_THREAD, EVENT_FAULT, EVENT_START, EVENT_STOPPED, EVENT_SYSCALL, FaultReport,
    PROCESS_FOREIGN, RESUME, SATISFIES_REQUEST, SYSCALL_INSTRUCTION, SYSCALL_INT80,
};
use abi::process::{ExitFault, ExitInfo};

#[cfg(test)]
mod tests;

/// Maximum concurrent stop callers tracked across active holds.
pub const MAX_STOP_CALLERS: usize = 16;

/// Maximum effects one [`GuestLifecycle::step`] call can emit.
pub const MAX_EFFECTS: usize = MAX_STOP_CALLERS + 4;

macro_rules! nonzero_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
        pub struct $name(NonZeroU64);

        impl $name {
            /// Wraps a non-zero kernel identifier.
            pub const fn new(raw: u64) -> Option<Self> {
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
    };
}

nonzero_id!(
    /// Non-zero kernel label identifying a foreign guest process.
    ProcessLabel
);
nonzero_id!(
    /// Non-zero kernel label identifying a foreign guest thread.
    ThreadLabel
);
nonzero_id!(
    /// Non-zero kernel ticket identifying one fault-port delivery.
    Ticket
);

/// Caller-supplied identifier for one stop request.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct RequestId(u64);

impl RequestId {
    /// Wraps a raw request identifier.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Raw request identifier value.
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Linux exit status byte staged from `exit` or `exit_group`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ExitStatus(u8);

impl ExitStatus {
    /// Wraps a Linux exit byte.
    pub const fn new(code: u8) -> Self {
        Self(code)
    }

    /// Extracts the low eight bits of a raw Linux exit status word.
    pub const fn from_linux_code(raw: i64) -> Self {
        let [low, ..] = raw.to_le_bytes();
        Self(low)
    }

    /// The staged exit byte.
    pub const fn code(self) -> u8 {
        self.0
    }
}

/// Architecture-independent fault details from a report or exit record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FaultDetails {
    pub address: Option<u64>,
    pub instruction: u64,
    pub detail: u64,
    pub class: u32,
    pub cause: u32,
    pub access: u32,
}

impl From<ExitFault> for FaultDetails {
    fn from(value: ExitFault) -> Self {
        Self {
            address: value.address,
            instruction: value.instruction,
            detail: value.detail,
            class: value.class,
            cause: value.cause,
            access: value.access,
        }
    }
}

/// Whether a fault report carries flag 4 (`SATISFIES_REQUEST`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StopMark {
    Unmarked,
    SatisfiesRequest,
}

/// System-call entry instruction reported by the kernel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SyscallAbi {
    Syscall,
    Int80,
    Other(u64),
}

impl SyscallAbi {
    /// Decodes the `detail` field of a kernel syscall report.
    pub const fn from_detail(detail: u64) -> Self {
        match detail {
            SYSCALL_INSTRUCTION => Self::Syscall,
            SYSCALL_INT80 => Self::Int80,
            other => Self::Other(other),
        }
    }
}

/// Underlying event carried by a delivered fault-port report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReportKind {
    Start,
    Syscall { instruction: u64, abi: SyscallAbi },
    Fault(FaultDetails),
    Stopped,
}

/// Validated fault-port report delivered for a foreign thread.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DeliveredReport {
    pub ticket: Ticket,
    pub process: ProcessLabel,
    pub thread: ThreadLabel,
    pub kind: ReportKind,
    pub mark: StopMark,
}

/// Why a raw kernel [`FaultReport`] could not be decoded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReportDecodeError {
    ZeroTicket,
    ZeroProcessLabel,
    ZeroThreadLabel,
    NotForeign,
    UnknownFlags(u32),
    UnknownEvent(u32),
}

impl fmt::Display for ReportDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroTicket => f.write_str("zero fault ticket"),
            Self::ZeroProcessLabel => f.write_str("zero process label"),
            Self::ZeroThreadLabel => f.write_str("zero thread label"),
            Self::NotForeign => f.write_str("report does not mark a foreign process"),
            Self::UnknownFlags(flags) => write!(f, "unknown report flags {flags:#x}"),
            Self::UnknownEvent(event) => write!(f, "unknown report event {event}"),
        }
    }
}

impl core::error::Error for ReportDecodeError {}

impl DeliveredReport {
    /// Validates and decodes a kernel [`FaultReport`].
    ///
    /// # Errors
    ///
    /// Returns [`ReportDecodeError`] if any label or ticket is zero, the
    /// foreign flag is absent, unknown flags are set, or the event code is
    /// unrecognized.
    pub fn from_abi(raw: &FaultReport) -> Result<Self, ReportDecodeError> {
        let ticket = Ticket::new(raw.ticket).ok_or(ReportDecodeError::ZeroTicket)?;
        let process = ProcessLabel::new(raw.process).ok_or(ReportDecodeError::ZeroProcessLabel)?;
        let thread = ThreadLabel::new(raw.thread).ok_or(ReportDecodeError::ZeroThreadLabel)?;

        let known_flags = ADDRESS_VALID | PROCESS_FOREIGN | SATISFIES_REQUEST;
        if raw.flags & !known_flags != 0 {
            return Err(ReportDecodeError::UnknownFlags(raw.flags));
        }
        if raw.flags & PROCESS_FOREIGN == 0 {
            return Err(ReportDecodeError::NotForeign);
        }

        let mark = if raw.flags & SATISFIES_REQUEST != 0 {
            StopMark::SatisfiesRequest
        } else {
            StopMark::Unmarked
        };

        let kind = match raw.event {
            EVENT_FAULT => ReportKind::Fault(FaultDetails {
                address: (raw.flags & ADDRESS_VALID != 0).then_some(raw.address),
                instruction: raw.instruction,
                detail: raw.detail,
                class: raw.class,
                cause: raw.cause,
                access: raw.access,
            }),
            EVENT_SYSCALL => ReportKind::Syscall {
                instruction: raw.instruction,
                abi: SyscallAbi::from_detail(raw.detail),
            },
            EVENT_START => ReportKind::Start,
            EVENT_STOPPED => ReportKind::Stopped,
            other => return Err(ReportDecodeError::UnknownEvent(other)),
        };

        Ok(Self {
            ticket,
            process,
            thread,
            kind,
            mark,
        })
    }
}

/// Whether the launcher already created a guest process when handoff failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GuestPresence {
    /// No foreign process was created; no settlement is pending.
    NoGuest,
    /// A foreign process exists and must settle before releasing resources.
    GuestExists,
}

/// Event dispatched to the Linux handler once no stop caller holds the report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DispatchableEvent {
    Start,
    Syscall { instruction: u64, abi: SyscallAbi },
}

/// Administrative reason a service owner ends a guest.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AdminEndCause {
    Timeout,
    Cancelled,
}

/// Handler decision after processing a [`DispatchableEvent`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Disposition {
    /// Resume guest execution with action 1.
    Resume,
    /// Stage the exit byte and end the guest thread with action 3.
    Exit(ExitStatus),
    /// Abort the guest after an unrecoverable handler error.
    Abort,
}

/// Native fault-answer action emitted by the state machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnswerAction {
    /// Action 1: resume thread.
    Resume,
    /// Action 3: end foreign thread.
    EndThread,
}

impl AnswerAction {
    /// Raw kernel `FaultAnswer::action` value.
    pub const fn to_abi(self) -> u32 {
        match self {
            Self::Resume => RESUME,
            Self::EndThread => END_THREAD,
        }
    }
}

/// Outcome of the native `fault_answer` call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnswerOutcome {
    /// Kernel accepted the answer and consumed the ticket.
    Committed,
    /// Kernel reported `NotFound` because the ticket became void.
    TicketVoid,
    /// Kernel rejected the answer payload (for example, invalid registers).
    Rejected,
}

/// End reason reported by the kernel when the guest process settles.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KernelEnd {
    /// Native reason 1 with exit code (0 for foreign action 3).
    Exited(u64),
    /// Native reason 2 with fault details (including CPU-refused return).
    Faulted(FaultDetails),
    /// Native reason 3 (ended by a process handle).
    EndedByHandle,
    /// Native reason 4 (ended by a job).
    JobEnded,
    /// Native reason 5 (fault port closed or serving process ended).
    PortClosed,
}

impl From<ExitInfo> for KernelEnd {
    fn from(info: ExitInfo) -> Self {
        match info {
            ExitInfo::Exited(code) => Self::Exited(code),
            ExitInfo::Faulted(fault) => Self::Faulted(FaultDetails::from(fault)),
            ExitInfo::Ended => Self::EndedByHandle,
            ExitInfo::JobEnded => Self::JobEnded,
            ExitInfo::FaultPortClosed => Self::PortClosed,
        }
    }
}

/// Origin of a guest fault outcome.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FaultSource {
    /// Fault delivered on the fault port before ending the process.
    Reported,
    /// Native reason 2 at settlement (for example, a CPU-refused return).
    KernelReturn,
}

/// Reason a guest ended without a normal exit or fault.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EndCause {
    Timeout,
    Cancelled,
    External,
    Job,
}

/// Service or transport failure preventing normal guest completion.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TransportFailure {
    IncompleteHandoff,
    LauncherLost,
    WorkerLost,
    LabelMismatch,
    ProtocolError,
    AnswerRejected,
    HandlerAbort,
    UnexpectedNativeExit(u64),
}

/// Final outcome reported once for a guest run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GuestOutcome {
    Exited(ExitStatus),
    Faulted {
        fault: FaultDetails,
        source: FaultSource,
    },
    Ended(EndCause),
    PortClosed,
    TransportFailed(TransportFailure),
}

/// Why a stop request failed or an active hold was revoked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StopFailure {
    BeforeHandoff,
    CapacityReached,
    GuestEnding,
    PortClosed,
    WorkerLost,
    AlreadySettled,
}

/// Single answer delivered for an accepted stop request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StopOutcome {
    /// The thread stopped at a marked report and is held for this caller.
    Held(Ticket),
    /// The caller cancelled before the marked report arrived.
    Cancelled,
    /// The stop could not be established.
    Failed(StopFailure),
}

/// Inputs fed into [`GuestLifecycle::step`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LifecycleEvent {
    /// Launcher completed handoff and transferred ownership to the worker.
    HandoffCompleted {
        process: ProcessLabel,
        thread: ThreadLabel,
    },
    /// Launcher failed or closed before completing handoff.
    HandoffIncomplete(GuestPresence),
    /// Surviving launcher confirms no guest was created after a pre-handoff end.
    NoGuestToSettle,
    /// Handoff channel drained and closed with no process handle received
    /// (launcher died before completing handoff; creation is unconfirmed).
    LauncherLost,
    /// Worker thread died or disconnected (reported by the control thread).
    WorkerLost,
    /// A stop caller asks to hold the guest at a marked boundary.
    StopRequested(RequestId),
    /// A stop caller cancels its request (pending or already held).
    CancelStop(RequestId),
    /// The stop controller disconnected and owns no remaining holds.
    CancelAllStops,
    /// A held caller releases its hold so the underlying event may proceed.
    ReleaseStop(RequestId),
    /// Native `fault_stop` returned `NotFound` because the thread or port ended.
    StopRequestFailed,
    /// A fault-port report was received for the guest.
    ReportReceived(DeliveredReport),
    /// The Linux handler finished processing a dispatched event.
    Disposition {
        ticket: Ticket,
        disposition: Disposition,
    },
    /// Result of an earlier [`LifecycleEffect::Answer`].
    AnswerResult {
        ticket: Ticket,
        outcome: AnswerOutcome,
    },
    /// A ticket operation (such as a memory copy) observed `NotFound`.
    TicketVoid(Ticket),
    /// A VM operation observed that the target address space ended.
    TargetEnded,
    /// Administrative request to terminate the guest.
    AdminEnd(AdminEndCause),
    /// Wait set observed fault-port closure.
    PortClosed,
    /// Wait set observed process settlement with kernel exit info.
    ProcessSettled(KernelEnd),
}

/// Effects returned by [`GuestLifecycle::step`]: control-thread effects
/// always precede at most one worker-thread effect (`RequestStop`,
/// `DispatchEvent`, or `Answer`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LifecycleEffect {
    /// Issue one native `fault_stop` for the guest thread.
    RequestStop,
    /// Single reply to an accepted stop caller.
    StopReply { id: RequestId, outcome: StopOutcome },
    /// Revocation notice for a caller that previously received `StopOutcome::Held`.
    HoldRevoked { id: RequestId, reason: StopFailure },
    /// Dispatch a non-held event to the Linux handler.
    DispatchEvent {
        ticket: Ticket,
        event: DispatchableEvent,
    },
    /// Answer the delivered ticket with `action`.
    Answer {
        ticket: Ticket,
        action: AnswerAction,
    },
    /// Issue native `process_end` through the surviving administrative owner.
    EndProcess,
    /// Settlement finished (or no guest existed); release handles and worker.
    ReleaseResources,
    /// Final guest outcome, emitted once per run.
    ReportOutcome(GuestOutcome),
}

/// Contract violations rejected by [`GuestLifecycle::step`] without mutating state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LifecycleError {
    UnexpectedHandoff,
    DuplicateRequestId(RequestId),
    NotYetHeld(RequestId),
    HandlerInFlight,
    AnswerInFlight,
    UnexpectedReport,
    UnexpectedDisposition,
    UnexpectedAnswerResult,
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedHandoff => f.write_str("unexpected handoff event"),
            Self::DuplicateRequestId(id) => write!(f, "duplicate stop request id {}", id.raw()),
            Self::NotYetHeld(id) => write!(f, "release for pending request id {}", id.raw()),
            Self::HandlerInFlight => f.write_str("event arrived while handler is in flight"),
            Self::AnswerInFlight => f.write_str("event arrived while native answer is in flight"),
            Self::UnexpectedReport => f.write_str("unexpected fault report"),
            Self::UnexpectedDisposition => f.write_str("unexpected handler disposition"),
            Self::UnexpectedAnswerResult => f.write_str("unexpected answer result"),
        }
    }
}

impl core::error::Error for LifecycleError {}

/// Bounded, allocation-free list of effects emitted by one transition.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Effects {
    items: [Option<LifecycleEffect>; MAX_EFFECTS],
    len: usize,
}

impl Effects {
    const fn new() -> Self {
        Self {
            items: [None; MAX_EFFECTS],
            len: 0,
        }
    }

    fn push(&mut self, effect: LifecycleEffect) {
        if let Some(slot) = self.items.get_mut(self.len) {
            *slot = Some(effect);
            self.len += 1;
        }
    }

    /// Number of emitted effects.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether no effects were emitted.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Iterates over emitted effects in emission order.
    pub fn iter(&self) -> impl Iterator<Item = LifecycleEffect> + '_ {
        self.items.iter().take(self.len).flatten().copied()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct CallerSet {
    ids: [RequestId; MAX_STOP_CALLERS],
    len: u8,
}

impl CallerSet {
    const fn new() -> Self {
        Self {
            ids: [RequestId::new(0); MAX_STOP_CALLERS],
            len: 0,
        }
    }

    const fn len(&self) -> usize {
        self.len as usize
    }

    const fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn contains(&self, id: RequestId) -> bool {
        self.ids.iter().take(self.len()).any(|&x| x == id)
    }

    fn push(&mut self, id: RequestId) -> Option<()> {
        let len = self.len();
        let slot = self.ids.get_mut(len)?;
        *slot = id;
        self.len = u8::try_from(len + 1).ok()?;
        Some(())
    }

    fn remove(&mut self, id: RequestId) -> Option<RequestId> {
        let len = self.len();
        let pos = self.ids.iter().take(len).position(|&x| x == id)?;
        if let Some(slice) = self.ids.get_mut(pos..len) {
            slice.rotate_left(1);
        }
        let last = len - 1;
        if let Some(slot) = self.ids.get_mut(last) {
            *slot = RequestId::new(0);
        }
        self.len = u8::try_from(last).ok()?;
        Some(id)
    }

    fn iter(&self) -> impl Iterator<Item = RequestId> + '_ {
        self.ids.iter().take(self.len()).copied()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PendingAnswer {
    Resume,
    EndThread(ExitStatus),
}

impl PendingAnswer {
    const fn native(self) -> AnswerAction {
        match self {
            Self::Resume => AnswerAction::Resume,
            Self::EndThread(_) => AnswerAction::EndThread,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ThreadPhase {
    Running,
    HeldReport {
        report: DeliveredReport,
        holders: CallerSet,
    },
    InHandler {
        ticket: Ticket,
        event: DispatchableEvent,
    },
    Answering {
        ticket: Ticket,
        action: PendingAnswer,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ActiveState {
    process: ProcessLabel,
    thread: ThreadLabel,
    thread_phase: ThreadPhase,
    pending_hold: Option<CallerSet>,
}

impl ActiveState {
    fn external_cause(self) -> EndingCause {
        if let ThreadPhase::Answering {
            action: PendingAnswer::EndThread(status),
            ..
        } = self.thread_phase
        {
            EndingCause::ConfirmedExit {
                status,
                fallback: Some(GuestOutcome::Ended(EndCause::External)),
            }
        } else {
            EndingCause::External
        }
    }

    fn held_callers(&self) -> Option<&CallerSet> {
        match self.thread_phase {
            ThreadPhase::HeldReport { ref holders, .. } => Some(holders),
            ThreadPhase::Running
            | ThreadPhase::InHandler { .. }
            | ThreadPhase::Answering { .. } => None,
        }
    }

    fn active_caller_count(&self) -> usize {
        self.pending_hold.map_or(0, |h| h.len()) + self.held_callers().map_or(0, |h| h.len())
    }

    fn contains_caller(&self, id: RequestId) -> bool {
        self.pending_hold.is_some_and(|h| h.contains(id))
            || self.held_callers().is_some_and(|h| h.contains(id))
    }

    fn fail_pending_hold(&mut self, reason: StopFailure, effects: &mut Effects) {
        if let Some(hold) = self.pending_hold.take() {
            for id in hold.iter() {
                effects.push(LifecycleEffect::StopReply {
                    id,
                    outcome: StopOutcome::Failed(reason),
                });
            }
        }
    }

    fn teardown_all_holds(&mut self, reason: StopFailure, effects: &mut Effects) {
        if let Some(holders) = self.held_callers().copied() {
            for id in holders.iter() {
                effects.push(LifecycleEffect::HoldRevoked { id, reason });
            }
        }
        self.fail_pending_hold(reason, effects);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EndingCause {
    ConfirmedExit {
        status: ExitStatus,
        fallback: Option<GuestOutcome>,
    },
    RecordedFault(FaultDetails),
    Ended(EndCause),
    Transport(TransportFailure),
    PortClosed,
    External,
}

impl EndingCause {
    const fn to_outcome(self) -> GuestOutcome {
        match self {
            Self::ConfirmedExit { status, .. } => GuestOutcome::Exited(status),
            Self::RecordedFault(fault) => GuestOutcome::Faulted {
                fault,
                source: FaultSource::Reported,
            },
            Self::Ended(cause) => GuestOutcome::Ended(cause),
            Self::Transport(failure) => GuestOutcome::TransportFailed(failure),
            Self::PortClosed => GuestOutcome::PortClosed,
            Self::External => GuestOutcome::Ended(EndCause::External),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EndingTarget {
    /// Guest creation has not yet reported whether a process exists.
    AwaitingCreation { end_when_created: bool },
    /// A guest exists and must settle; tracks whether `EndProcess` was emitted.
    MustSettle { end_sent: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct EndingState {
    cause: EndingCause,
    target: EndingTarget,
}

impl EndingState {
    const fn must_settle(cause: EndingCause) -> Self {
        Self {
            cause,
            target: EndingTarget::MustSettle { end_sent: true },
        }
    }

    const fn passive(cause: EndingCause) -> Self {
        Self {
            cause,
            target: EndingTarget::MustSettle { end_sent: false },
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "allocation-free Copy state machine; Active is the steady-state phase"
)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    AwaitingHandoff,
    Active(ActiveState),
    Ending(EndingState),
    Settled(GuestOutcome),
}

/// Pure state machine for one single-threaded foreign Linux guest.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GuestLifecycle {
    phase: Phase,
}

impl Default for GuestLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl GuestLifecycle {
    /// Creates a lifecycle state machine reserved before launcher handoff.
    pub const fn new() -> Self {
        Self {
            phase: Phase::AwaitingHandoff,
        }
    }

    /// Whether the lifecycle reached a final outcome (settled, confirmed no
    /// guest, or launcher lost).
    pub const fn is_settled(&self) -> bool {
        matches!(self.phase, Phase::Settled(_))
    }

    /// Final outcome once settled.
    pub const fn outcome(&self) -> Option<GuestOutcome> {
        match self.phase {
            Phase::Settled(outcome) => Some(outcome),
            Phase::AwaitingHandoff | Phase::Active(_) | Phase::Ending(_) => None,
        }
    }

    /// The worker's current ticket work. Only the worker performs it.
    pub const fn ticket_work(&self) -> Option<LifecycleEffect> {
        let Phase::Active(active) = self.phase else {
            return None;
        };
        match active.thread_phase {
            ThreadPhase::InHandler { ticket, event } => {
                Some(LifecycleEffect::DispatchEvent { ticket, event })
            }
            ThreadPhase::Answering { ticket, action } => Some(LifecycleEffect::Answer {
                ticket,
                action: action.native(),
            }),
            ThreadPhase::Running | ThreadPhase::HeldReport { .. } => None,
        }
    }

    /// A delivered report is waiting for the last caller to release it.
    pub const fn has_held_report(&self) -> bool {
        matches!(
            self.phase,
            Phase::Active(ActiveState {
                thread_phase: ThreadPhase::HeldReport { .. },
                ..
            })
        )
    }

    /// The thread whose pending hold needs a marked report, even if all callers cancelled.
    pub const fn pending_stop_thread(&self) -> Option<ThreadLabel> {
        match self.phase {
            Phase::Active(active) if active.pending_hold.is_some() => Some(active.thread),
            Phase::AwaitingHandoff | Phase::Active(_) | Phase::Ending(_) | Phase::Settled(_) => {
                None
            }
        }
    }

    /// Advances a control event once earlier worker effects have been sent.
    /// Check the queue and advance the lifecycle under the same lock.
    /// `Ok(None)` leaves the event pending while control drains the queue.
    ///
    /// # Errors
    ///
    /// Returns the same transition errors as [`Self::step`].
    pub fn step_control(
        &mut self,
        event: LifecycleEvent,
        notices: &VecDeque<LifecycleEffect>,
    ) -> Result<Option<Effects>, LifecycleError> {
        if !notices.is_empty() {
            return Ok(None);
        }
        self.step(event).map(Some)
    }

    /// Advances the state machine by one [`LifecycleEvent`].
    ///
    /// # Errors
    ///
    /// Returns [`LifecycleError`] without modifying state if the event
    /// arrives out of order for the current lifecycle phase.
    pub fn step(&mut self, event: LifecycleEvent) -> Result<Effects, LifecycleError> {
        self.check_event_order(event)?;
        let mut effects = Effects::new();

        match event {
            LifecycleEvent::HandoffCompleted { process, thread } => {
                self.on_handoff_completed((process, thread), &mut effects)?;
            }
            LifecycleEvent::HandoffIncomplete(presence) => {
                self.on_handoff_incomplete(presence, &mut effects)?;
            }
            LifecycleEvent::NoGuestToSettle => self.on_no_guest_to_settle(&mut effects)?,
            LifecycleEvent::LauncherLost => self.on_launcher_lost(&mut effects)?,
            LifecycleEvent::WorkerLost => {
                self.on_owner_end(
                    EndingCause::Transport(TransportFailure::WorkerLost),
                    &mut effects,
                );
            }
            LifecycleEvent::AdminEnd(cause) => {
                let end_cause = match cause {
                    AdminEndCause::Timeout => EndCause::Timeout,
                    AdminEndCause::Cancelled => EndCause::Cancelled,
                };
                self.on_owner_end(EndingCause::Ended(end_cause), &mut effects);
            }
            LifecycleEvent::StopRequested(id) => self.on_stop_requested(id, &mut effects)?,
            LifecycleEvent::CancelStop(id) => self.on_cancel_stop(id, &mut effects),
            LifecycleEvent::CancelAllStops => self.on_cancel_all_stops(&mut effects),
            LifecycleEvent::ReleaseStop(id) => self.on_release_stop(id, &mut effects)?,
            LifecycleEvent::StopRequestFailed | LifecycleEvent::TargetEnded => {
                self.enter_external_end(&mut effects);
            }
            LifecycleEvent::ReportReceived(report) => {
                self.on_report_received(report, &mut effects)?;
            }
            LifecycleEvent::Disposition {
                ticket,
                disposition,
            } => self.on_disposition((ticket, disposition), &mut effects)?,
            LifecycleEvent::AnswerResult { ticket, outcome } => {
                self.on_answer_result((ticket, outcome), &mut effects)?;
            }
            LifecycleEvent::TicketVoid(ticket) => {
                if let Phase::Active(active) = self.phase
                    && matches!(active.thread_phase, ThreadPhase::InHandler { ticket: t, .. } if t == ticket)
                {
                    self.enter_external_end(&mut effects);
                }
            }
            LifecycleEvent::PortClosed => self.on_port_closed(&mut effects),
            LifecycleEvent::ProcessSettled(kernel_end) => {
                self.on_process_settled(kernel_end, &mut effects);
            }
        }

        Ok(effects)
    }

    fn check_event_order(&self, event: LifecycleEvent) -> Result<(), LifecycleError> {
        let Phase::Active(active) = self.phase else {
            return Ok(());
        };
        if matches!(
            event,
            LifecycleEvent::StopRequested(_)
                | LifecycleEvent::CancelStop(_)
                | LifecycleEvent::CancelAllStops
                | LifecycleEvent::ReleaseStop(_)
                | LifecycleEvent::StopRequestFailed
                | LifecycleEvent::ProcessSettled(_)
        ) {
            return Ok(());
        }
        match active.thread_phase {
            ThreadPhase::Running | ThreadPhase::HeldReport { .. } => Ok(()),
            ThreadPhase::InHandler { .. }
                if matches!(
                    event,
                    LifecycleEvent::Disposition { .. }
                        | LifecycleEvent::TicketVoid(_)
                        | LifecycleEvent::TargetEnded
                        | LifecycleEvent::AdminEnd(_)
                        | LifecycleEvent::WorkerLost
                ) =>
            {
                Ok(())
            }
            ThreadPhase::InHandler { .. } => Err(LifecycleError::HandlerInFlight),
            ThreadPhase::Answering { .. }
                if matches!(
                    event,
                    LifecycleEvent::AnswerResult { .. }
                        | LifecycleEvent::AdminEnd(_)
                        | LifecycleEvent::WorkerLost
                ) =>
            {
                Ok(())
            }
            ThreadPhase::Answering { .. } => Err(LifecycleError::AnswerInFlight),
        }
    }

    fn confirm_created_guest(&mut self, ending: EndingState, effects: &mut Effects) {
        let end_sent = matches!(
            ending.target,
            EndingTarget::AwaitingCreation {
                end_when_created: true
            }
        );
        if end_sent {
            effects.push(LifecycleEffect::EndProcess);
        }
        self.phase = Phase::Ending(EndingState {
            cause: ending.cause,
            target: EndingTarget::MustSettle { end_sent },
        });
    }

    fn on_handoff_completed(
        &mut self,
        labels: (ProcessLabel, ThreadLabel),
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let (process, thread) = labels;
        match self.phase {
            Phase::AwaitingHandoff => {
                self.phase = Phase::Active(ActiveState {
                    process,
                    thread,
                    thread_phase: ThreadPhase::Running,
                    pending_hold: None,
                });
                Ok(())
            }
            Phase::Ending(ending)
                if matches!(ending.target, EndingTarget::AwaitingCreation { .. }) =>
            {
                self.confirm_created_guest(ending, effects);
                Ok(())
            }
            Phase::Active(_) | Phase::Ending(_) | Phase::Settled(_) => {
                Err(LifecycleError::UnexpectedHandoff)
            }
        }
    }

    fn on_handoff_incomplete(
        &mut self,
        presence: GuestPresence,
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        match (self.phase, presence) {
            (Phase::AwaitingHandoff, GuestPresence::NoGuest) => self.settle(
                GuestOutcome::TransportFailed(TransportFailure::IncompleteHandoff),
                effects,
            ),
            (Phase::AwaitingHandoff, GuestPresence::GuestExists) => {
                effects.push(LifecycleEffect::EndProcess);
                self.phase = Phase::Ending(EndingState::must_settle(EndingCause::Transport(
                    TransportFailure::IncompleteHandoff,
                )));
            }
            (Phase::Ending(ending), GuestPresence::NoGuest)
                if matches!(ending.target, EndingTarget::AwaitingCreation { .. }) =>
            {
                self.settle(ending.cause.to_outcome(), effects);
            }
            (Phase::Ending(ending), GuestPresence::GuestExists)
                if matches!(ending.target, EndingTarget::AwaitingCreation { .. }) =>
            {
                self.confirm_created_guest(ending, effects);
            }
            (
                Phase::Active(_) | Phase::Ending(_) | Phase::Settled(_),
                GuestPresence::NoGuest | GuestPresence::GuestExists,
            ) => {
                return Err(LifecycleError::UnexpectedHandoff);
            }
        }
        Ok(())
    }

    fn on_no_guest_to_settle(&mut self, effects: &mut Effects) -> Result<(), LifecycleError> {
        let Phase::Ending(EndingState {
            cause,
            target: EndingTarget::AwaitingCreation { .. },
        }) = self.phase
        else {
            return Err(LifecycleError::UnexpectedHandoff);
        };
        self.settle(cause.to_outcome(), effects);
        Ok(())
    }

    fn on_launcher_lost(&mut self, effects: &mut Effects) -> Result<(), LifecycleError> {
        let outcome = match self.phase {
            Phase::AwaitingHandoff => GuestOutcome::TransportFailed(TransportFailure::LauncherLost),
            Phase::Ending(EndingState {
                cause,
                target: EndingTarget::AwaitingCreation { .. },
            }) => cause.to_outcome(),
            Phase::Active(_) | Phase::Ending(_) | Phase::Settled(_) => {
                return Err(LifecycleError::UnexpectedHandoff);
            }
        };
        self.settle(outcome, effects);
        Ok(())
    }

    fn on_owner_end(&mut self, cause: EndingCause, effects: &mut Effects) {
        let is_worker_loss = matches!(cause, EndingCause::Transport(TransportFailure::WorkerLost));
        let stop_reason = if is_worker_loss {
            StopFailure::WorkerLost
        } else {
            StopFailure::GuestEnding
        };

        match self.phase {
            Phase::AwaitingHandoff => {
                self.phase = Phase::Ending(EndingState {
                    cause,
                    target: EndingTarget::AwaitingCreation {
                        end_when_created: true,
                    },
                });
            }
            Phase::Active(mut active) => {
                active.teardown_all_holds(stop_reason, effects);
                effects.push(LifecycleEffect::EndProcess);
                let ending_cause = if let ThreadPhase::Answering {
                    action: PendingAnswer::EndThread(status),
                    ..
                } = active.thread_phase
                {
                    EndingCause::ConfirmedExit {
                        status,
                        fallback: Some(cause.to_outcome()),
                    }
                } else {
                    cause
                };
                self.phase = Phase::Ending(EndingState::must_settle(ending_cause));
            }
            Phase::Ending(mut ending) => {
                match &mut ending.target {
                    EndingTarget::AwaitingCreation { end_when_created } => {
                        *end_when_created = true;
                    }
                    EndingTarget::MustSettle { end_sent } => {
                        if is_worker_loss || !*end_sent {
                            effects.push(LifecycleEffect::EndProcess);
                            *end_sent = true;
                        }
                    }
                }
                if let EndingCause::ConfirmedExit {
                    ref mut fallback, ..
                } = ending.cause
                    && fallback.is_none()
                {
                    *fallback = Some(cause.to_outcome());
                }
                self.phase = Phase::Ending(ending);
            }
            Phase::Settled(_) => {}
        }
    }

    fn on_stop_requested(
        &mut self,
        id: RequestId,
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let failure = match &mut self.phase {
            Phase::AwaitingHandoff => Some(StopFailure::BeforeHandoff),
            Phase::Ending(_) => Some(StopFailure::GuestEnding),
            Phase::Settled(_) => Some(StopFailure::AlreadySettled),
            Phase::Active(active)
                if matches!(
                    active.thread_phase,
                    ThreadPhase::Answering {
                        action: PendingAnswer::EndThread(_),
                        ..
                    }
                ) =>
            {
                Some(StopFailure::GuestEnding)
            }
            Phase::Active(active) => {
                if active.contains_caller(id) {
                    return Err(LifecycleError::DuplicateRequestId(id));
                }
                if active.active_caller_count() >= MAX_STOP_CALLERS {
                    Some(StopFailure::CapacityReached)
                } else {
                    if let Some(hold) = &mut active.pending_hold {
                        let _ = hold.push(id);
                    } else {
                        let mut hold = CallerSet::new();
                        let _ = hold.push(id);
                        active.pending_hold = Some(hold);
                        effects.push(LifecycleEffect::RequestStop);
                    }
                    None
                }
            }
        };
        if let Some(reason) = failure {
            effects.push(LifecycleEffect::StopReply {
                id,
                outcome: StopOutcome::Failed(reason),
            });
        }
        Ok(())
    }

    fn on_cancel_stop(&mut self, id: RequestId, effects: &mut Effects) {
        let Phase::Active(mut active) = self.phase else {
            return;
        };
        if let Some(hold) = &mut active.pending_hold
            && hold.remove(id).is_some()
        {
            effects.push(LifecycleEffect::StopReply {
                id,
                outcome: StopOutcome::Cancelled,
            });
            self.phase = Phase::Active(active);
            return;
        }
        self.remove_held_caller((active, id), effects);
    }

    fn on_cancel_all_stops(&mut self, effects: &mut Effects) {
        let Phase::Active(mut active) = self.phase else {
            return;
        };
        if let Some(hold) = &mut active.pending_hold {
            for id in hold.iter() {
                effects.push(LifecycleEffect::StopReply {
                    id,
                    outcome: StopOutcome::Cancelled,
                });
            }
            *hold = CallerSet::new();
        }

        if let ThreadPhase::HeldReport { report, .. } = active.thread_phase {
            self.dispatch_report_event((active, report), effects);
        } else {
            self.phase = Phase::Active(active);
        }
    }

    fn on_release_stop(
        &mut self,
        id: RequestId,
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let Phase::Active(active) = self.phase else {
            return Ok(());
        };
        if active.pending_hold.is_some_and(|hold| hold.contains(id)) {
            return Err(LifecycleError::NotYetHeld(id));
        }
        self.remove_held_caller((active, id), effects);
        Ok(())
    }

    fn remove_held_caller(&mut self, input: (ActiveState, RequestId), effects: &mut Effects) {
        let (mut active, id) = input;
        if let ThreadPhase::HeldReport {
            report,
            mut holders,
        } = active.thread_phase
            && holders.remove(id).is_some()
        {
            if holders.is_empty() {
                self.dispatch_report_event((active, report), effects);
            } else {
                active.thread_phase = ThreadPhase::HeldReport { report, holders };
                self.phase = Phase::Active(active);
            }
            return;
        }
        self.phase = Phase::Active(active);
    }

    fn enter_external_end(&mut self, effects: &mut Effects) {
        let Phase::Active(active) = self.phase else {
            return;
        };
        self.record_external_end((active, active.external_cause()), effects);
    }

    fn record_external_end(
        &mut self,
        (mut active, cause): (ActiveState, EndingCause),
        effects: &mut Effects,
    ) {
        active.teardown_all_holds(StopFailure::GuestEnding, effects);
        self.phase = Phase::Ending(EndingState::passive(cause));
    }

    fn abort_active_protocol(
        &mut self,
        input: (ActiveState, TransportFailure),
        effects: &mut Effects,
    ) {
        let (mut active, failure) = input;
        active.teardown_all_holds(StopFailure::GuestEnding, effects);
        effects.push(LifecycleEffect::EndProcess);
        self.phase = Phase::Ending(EndingState::must_settle(EndingCause::Transport(failure)));
    }

    fn active_or_done(&self, err: LifecycleError) -> Result<Option<ActiveState>, LifecycleError> {
        match self.phase {
            Phase::Active(active) => Ok(Some(active)),
            Phase::Ending(_) | Phase::Settled(_) => Ok(None),
            Phase::AwaitingHandoff => Err(err),
        }
    }

    fn start_answer(&mut self, input: (ActiveState, Ticket, PendingAnswer), effects: &mut Effects) {
        let (mut active, ticket, pending) = input;
        active.thread_phase = ThreadPhase::Answering {
            ticket,
            action: pending,
        };
        self.phase = Phase::Active(active);
        effects.push(LifecycleEffect::Answer {
            ticket,
            action: pending.native(),
        });
    }

    fn on_report_received(
        &mut self,
        report: DeliveredReport,
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let Some(mut active) = self.active_or_done(LifecycleError::UnexpectedReport)? else {
            return Ok(());
        };
        if !matches!(active.thread_phase, ThreadPhase::Running) {
            return Err(LifecycleError::UnexpectedReport);
        }
        if report.process != active.process || report.thread != active.thread {
            self.abort_active_protocol((active, TransportFailure::LabelMismatch), effects);
            return Ok(());
        }

        match report.mark {
            StopMark::Unmarked if matches!(report.kind, ReportKind::Stopped) => {
                self.abort_active_protocol((active, TransportFailure::ProtocolError), effects);
            }
            StopMark::Unmarked => self.dispatch_report_event((active, report), effects),
            StopMark::SatisfiesRequest => {
                let Some(hold) = active.pending_hold.take() else {
                    self.abort_active_protocol((active, TransportFailure::ProtocolError), effects);
                    return Ok(());
                };
                if hold.is_empty() {
                    self.dispatch_report_event((active, report), effects);
                } else {
                    for id in hold.iter() {
                        effects.push(LifecycleEffect::StopReply {
                            id,
                            outcome: StopOutcome::Held(report.ticket),
                        });
                    }
                    active.thread_phase = ThreadPhase::HeldReport {
                        report,
                        holders: hold,
                    };
                    self.phase = Phase::Active(active);
                }
            }
        }
        Ok(())
    }

    fn dispatch_report_event(
        &mut self,
        input: (ActiveState, DeliveredReport),
        effects: &mut Effects,
    ) {
        let (mut active, report) = input;
        match report.kind {
            ReportKind::Start | ReportKind::Syscall { .. } => {
                let event = match report.kind {
                    ReportKind::Start => DispatchableEvent::Start,
                    ReportKind::Syscall { instruction, abi } => {
                        DispatchableEvent::Syscall { instruction, abi }
                    }
                    ReportKind::Stopped | ReportKind::Fault(_) => return,
                };
                active.thread_phase = ThreadPhase::InHandler {
                    ticket: report.ticket,
                    event,
                };
                self.phase = Phase::Active(active);
                effects.push(LifecycleEffect::DispatchEvent {
                    ticket: report.ticket,
                    event,
                });
            }
            ReportKind::Stopped => {
                self.start_answer((active, report.ticket, PendingAnswer::Resume), effects);
            }
            ReportKind::Fault(fault) => {
                active.fail_pending_hold(StopFailure::GuestEnding, effects);
                effects.push(LifecycleEffect::EndProcess);
                self.phase =
                    Phase::Ending(EndingState::must_settle(EndingCause::RecordedFault(fault)));
            }
        }
    }

    fn on_disposition(
        &mut self,
        input: (Ticket, Disposition),
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let (ticket, disposition) = input;
        let Some(mut active) = self.active_or_done(LifecycleError::UnexpectedDisposition)? else {
            return Ok(());
        };
        if !matches!(active.thread_phase, ThreadPhase::InHandler { ticket: t, .. } if t == ticket) {
            return Err(LifecycleError::UnexpectedDisposition);
        }

        match disposition {
            Disposition::Resume => {
                self.start_answer((active, ticket, PendingAnswer::Resume), effects);
            }
            Disposition::Exit(status) => {
                active.fail_pending_hold(StopFailure::GuestEnding, effects);
                self.start_answer((active, ticket, PendingAnswer::EndThread(status)), effects);
            }
            Disposition::Abort => {
                self.abort_active_protocol((active, TransportFailure::HandlerAbort), effects);
            }
        }
        Ok(())
    }

    fn on_answer_result(
        &mut self,
        input: (Ticket, AnswerOutcome),
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let (ticket, outcome) = input;
        let Some(mut active) = self.active_or_done(LifecycleError::UnexpectedAnswerResult)? else {
            return Ok(());
        };
        let ThreadPhase::Answering {
            ticket: expected,
            action,
        } = active.thread_phase
        else {
            return Err(LifecycleError::UnexpectedAnswerResult);
        };
        if ticket != expected {
            return Err(LifecycleError::UnexpectedAnswerResult);
        }

        match outcome {
            AnswerOutcome::Committed => match action {
                PendingAnswer::Resume => {
                    active.thread_phase = ThreadPhase::Running;
                    self.phase = Phase::Active(active);
                }
                PendingAnswer::EndThread(status) => {
                    active.fail_pending_hold(StopFailure::GuestEnding, effects);
                    self.phase = Phase::Ending(EndingState::passive(EndingCause::ConfirmedExit {
                        status,
                        fallback: None,
                    }));
                }
            },
            AnswerOutcome::TicketVoid => {
                self.record_external_end((active, EndingCause::External), effects);
            }
            AnswerOutcome::Rejected => {
                self.abort_active_protocol((active, TransportFailure::AnswerRejected), effects);
            }
        }
        Ok(())
    }

    fn on_port_closed(&mut self, effects: &mut Effects) {
        match self.phase {
            Phase::AwaitingHandoff => {
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::PortClosed,
                    target: EndingTarget::AwaitingCreation {
                        end_when_created: false,
                    },
                });
            }
            Phase::Active(mut active) => {
                active.teardown_all_holds(StopFailure::PortClosed, effects);
                self.phase = Phase::Ending(EndingState::passive(EndingCause::PortClosed));
            }
            Phase::Ending(_) | Phase::Settled(_) => {}
        }
    }

    fn on_process_settled(&mut self, kernel_end: KernelEnd, effects: &mut Effects) {
        let cause = match self.phase {
            Phase::Settled(_) => return,
            Phase::AwaitingHandoff => EndingCause::External,
            Phase::Active(mut active) => {
                let stop_reason = if matches!(kernel_end, KernelEnd::PortClosed) {
                    StopFailure::PortClosed
                } else {
                    StopFailure::GuestEnding
                };
                active.teardown_all_holds(stop_reason, effects);
                active.external_cause()
            }
            Phase::Ending(ending) => ending.cause,
        };
        self.settle(resolve_ending(cause, kernel_end), effects);
    }

    fn settle(&mut self, outcome: GuestOutcome, effects: &mut Effects) {
        self.phase = Phase::Settled(outcome);
        effects.push(LifecycleEffect::ReleaseResources);
        effects.push(LifecycleEffect::ReportOutcome(outcome));
    }
}

fn resolve_ending(cause: EndingCause, kernel_end: KernelEnd) -> GuestOutcome {
    match kernel_end {
        KernelEnd::PortClosed => GuestOutcome::PortClosed,
        KernelEnd::Faulted(fault) => GuestOutcome::Faulted {
            fault,
            source: FaultSource::KernelReturn,
        },
        KernelEnd::JobEnded => match cause {
            EndingCause::RecordedFault(_) => cause.to_outcome(),
            EndingCause::ConfirmedExit { .. }
            | EndingCause::Ended(_)
            | EndingCause::Transport(_)
            | EndingCause::PortClosed
            | EndingCause::External => GuestOutcome::Ended(EndCause::Job),
        },
        KernelEnd::Exited(code) => match (code, cause) {
            (0, EndingCause::ConfirmedExit { status, .. }) => GuestOutcome::Exited(status),
            (_, EndingCause::RecordedFault(_)) => cause.to_outcome(),
            (_, EndingCause::ConfirmedExit { .. })
            | (_, EndingCause::Ended(_))
            | (_, EndingCause::Transport(_))
            | (_, EndingCause::PortClosed)
            | (_, EndingCause::External) => {
                GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(code))
            }
        },
        KernelEnd::EndedByHandle => match cause {
            EndingCause::ConfirmedExit {
                fallback: Some(outcome),
                ..
            } => outcome,
            EndingCause::ConfirmedExit { fallback: None, .. } | EndingCause::PortClosed => {
                GuestOutcome::Ended(EndCause::External)
            }
            EndingCause::RecordedFault(_)
            | EndingCause::Ended(_)
            | EndingCause::Transport(_)
            | EndingCause::External => cause.to_outcome(),
        },
    }
}
