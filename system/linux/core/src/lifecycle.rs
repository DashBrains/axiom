//! Single-thread guest lifecycle and stop-hold arbitration.
//!
//! [`GuestLifecycle`] models one foreign guest thread and its owning process
//! from worker reservation through handoff, stop holds, event dispatch,
//! staged exit confirmation, and kernel settlement. It receives typed
//! [`LifecycleEvent`]s and returns bounded [`Effects`] without holding native
//! handles, allocating heap memory, or issuing syscalls.
//!
//! # Guarantees
//!
//! - Every accepted [`LifecycleEvent::StopRequested`] receives at most and
//!   at least one [`LifecycleEffect::StopReply`] (`Held`, `Cancelled`, or
//!   `Failed`).
//! - One [`LifecycleEffect::RequestStop`] is issued per pending hold cycle;
//!   additional callers join until a marked report (`SATISFIES_REQUEST`) is
//!   classified. An empty pending hold remains pending until its marked report
//!   arrives.
//! - A marked report with active callers holds its underlying event until all
//!   of those callers release or cancel (or a terminal event tears down the
//!   guest).
//! - Any delivered ticket receives at most one [`LifecycleEffect::Answer`].
//! - Administrative ends are serialized so at most one
//!   [`LifecycleEffect::EndProcess`] is emitted.
//! - A staged Linux exit status confirms only after `EndThread` (action 3)
//!   commits and the kernel settles with native reason 1, code 0.
//! - Every run emits at most one [`LifecycleEffect::ReportOutcome`], and once
//!   settled no callers, holds, or delivered tickets remain.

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

/// Non-zero kernel label identifying a foreign guest process.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ProcessLabel(NonZeroU64);

impl ProcessLabel {
    /// Creates a process label from a non-zero kernel label.
    pub const fn new(raw: u64) -> Option<Self> {
        match NonZeroU64::new(raw) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Raw kernel label value.
    pub const fn raw(self) -> u64 {
        self.0.get()
    }
}

/// Non-zero kernel label identifying a foreign guest thread.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ThreadLabel(NonZeroU64);

impl ThreadLabel {
    /// Creates a thread label from a non-zero kernel label.
    pub const fn new(raw: u64) -> Option<Self> {
        match NonZeroU64::new(raw) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Raw kernel label value.
    pub const fn raw(self) -> u64 {
        self.0.get()
    }
}

/// Non-zero kernel ticket identifying one fault-port delivery.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Ticket(NonZeroU64);

impl Ticket {
    /// Creates a ticket from a non-zero kernel ticket value.
    pub const fn new(raw: u64) -> Option<Self> {
        match NonZeroU64::new(raw) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Raw kernel ticket value.
    pub const fn raw(self) -> u64 {
        self.0.get()
    }
}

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

/// Why a raw kernel [`FaultReport`] could not be decoded into a
/// [`DeliveredReport`].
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
            EVENT_FAULT => {
                let address = (raw.flags & ADDRESS_VALID != 0).then_some(raw.address);
                ReportKind::Fault(FaultDetails {
                    address,
                    instruction: raw.instruction,
                    detail: raw.detail,
                    class: raw.class,
                    cause: raw.cause,
                    access: raw.access,
                })
            }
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

/// Event dispatched to the Linux handler once no stop caller holds the report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DispatchableEvent {
    Start,
    Syscall { instruction: u64, abi: SyscallAbi },
}

/// Service-side reason for ending a guest administratively.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AdminEndCause {
    Timeout,
    Cancelled,
    WorkerLost,
    LabelMismatch,
    ProtocolError,
    AnswerRejected,
    HandlerAbort,
}

/// Handler decision after processing a [`DispatchableEvent`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Disposition {
    /// Resume guest execution with action 1.
    Resume,
    /// Stage the exit byte and end the guest thread with action 3.
    Exit(ExitStatus),
    /// Abort the guest administratively without resuming.
    Terminate(AdminEndCause),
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

/// Outcome of the native `fault_stop` call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StopRequestOutcome {
    /// Kernel accepted the stop request.
    Accepted,
    /// Kernel returned `NotFound` because the thread or port ended.
    NotFound,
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
    /// Launcher completed handoff with validated process and thread labels.
    HandoffCompleted {
        process: ProcessLabel,
        thread: ThreadLabel,
    },
    /// Launcher closed or failed before delivering a valid handoff.
    HandoffIncomplete,
    /// Worker thread died or disconnected.
    WorkerLost,
    /// A stop caller asks to hold the guest at a marked boundary.
    StopRequested(RequestId),
    /// A stop caller cancels its request (pending or already held).
    CancelStop(RequestId),
    /// A held caller releases its hold so the underlying event may proceed.
    ReleaseStop(RequestId),
    /// Result of an earlier [`LifecycleEffect::RequestStop`].
    StopRequestResult(StopRequestOutcome),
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
    /// Administrative request to terminate the guest.
    AdminEnd(AdminEndCause),
    /// Wait set observed fault-port closure.
    PortClosed,
    /// Wait set observed process settlement with kernel exit info.
    ProcessSettled(KernelEnd),
}

/// Effects returned by [`GuestLifecycle::step`] for the host runner to carry out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LifecycleEffect {
    /// Handoff is validated; the worker may now poll the fault port.
    BeginPollingPort,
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
    /// Issue one native `process_end` on the guest process handle.
    EndProcess,
    /// Settlement finished; release worker and guest handles.
    ReleaseResources,
    /// Final guest outcome, emitted once per run.
    ReportOutcome(GuestOutcome),
}

/// Contract violations rejected by [`GuestLifecycle::step`] without mutating state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LifecycleError {
    /// Handoff event arrived after handoff already completed or failed.
    UnexpectedHandoff,
    /// Stop request reused an identifier that is already active.
    DuplicateRequestId(RequestId),
    /// `ReleaseStop` named a caller that is still pending rather than held.
    NotYetHeld(RequestId),
    /// Report arrived while another report is already delivered for this thread,
    /// or before handoff completed.
    UnexpectedReport,
    /// Handler disposition did not match an active dispatched ticket.
    UnexpectedDisposition,
    /// Answer result did not match an in-flight answer ticket.
    UnexpectedAnswerResult,
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedHandoff => f.write_str("unexpected handoff event"),
            Self::DuplicateRequestId(id) => {
                write!(f, "duplicate active stop request id {}", id.raw())
            }
            Self::NotYetHeld(id) => {
                write!(f, "release for pending stop request id {}", id.raw())
            }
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
        self.ids
            .iter()
            .take(self.len())
            .any(|&existing| existing == id)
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
        let position = self
            .ids
            .iter()
            .take(len)
            .position(|&existing| existing == id)?;

        let last_index = len - 1;
        for index in position..last_index {
            if let Some(&next_value) = self.ids.get(index + 1)
                && let Some(slot) = self.ids.get_mut(index)
            {
                *slot = next_value;
            }
        }
        if let Some(last_slot) = self.ids.get_mut(last_index) {
            *last_slot = RequestId::new(0);
        }
        self.len = u8::try_from(last_index).ok()?;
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

#[expect(
    clippy::large_enum_variant,
    reason = "allocation-free Copy state machine; HeldReport carries the bounded caller set"
)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ThreadPhase {
    Running,
    HeldReport {
        report: DeliveredReport,
        holders: CallerSet,
    },
    InHandler {
        ticket: Ticket,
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
    fn active_caller_count(&self) -> usize {
        let pending = self.pending_hold.map_or(0, |hold| hold.len());
        let held = match self.thread_phase {
            ThreadPhase::HeldReport { holders, .. } => holders.len(),
            ThreadPhase::Running
            | ThreadPhase::InHandler { .. }
            | ThreadPhase::Answering { .. } => 0,
        };
        pending + held
    }

    fn contains_caller(&self, id: RequestId) -> bool {
        let in_pending = self.pending_hold.is_some_and(|hold| hold.contains(id));
        let in_held = match self.thread_phase {
            ThreadPhase::HeldReport { holders, .. } => holders.contains(id),
            ThreadPhase::Running
            | ThreadPhase::InHandler { .. }
            | ThreadPhase::Answering { .. } => false,
        };
        in_pending || in_held
    }

    fn delivered_ticket(&self) -> Option<Ticket> {
        match self.thread_phase {
            ThreadPhase::Running => None,
            ThreadPhase::HeldReport { report, .. } => Some(report.ticket),
            ThreadPhase::InHandler { ticket } | ThreadPhase::Answering { ticket, .. } => {
                Some(ticket)
            }
        }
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
        if let ThreadPhase::HeldReport { holders, .. } = self.thread_phase {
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
        fallback_admin: Option<AdminEndCause>,
    },
    RecordedFault(FaultDetails),
    Admin(AdminEndCause),
    PortClosed,
    External,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EndProcessSent {
    NotSent,
    Sent,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct EndingState {
    cause: EndingCause,
    end_sent: EndProcessSent,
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

    /// Whether the guest has reached terminal settlement.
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

    /// Number of callers waiting in a pending or next hold.
    pub const fn pending_caller_count(&self) -> usize {
        match self.phase {
            Phase::Active(active) => match active.pending_hold {
                Some(hold) => hold.len(),
                None => 0,
            },
            Phase::AwaitingHandoff | Phase::Ending(_) | Phase::Settled(_) => 0,
        }
    }

    /// Number of callers currently holding a classified marked report.
    pub const fn held_caller_count(&self) -> usize {
        match self.phase {
            Phase::Active(active) => match active.thread_phase {
                ThreadPhase::HeldReport { holders, .. } => holders.len(),
                ThreadPhase::Running
                | ThreadPhase::InHandler { .. }
                | ThreadPhase::Answering { .. } => 0,
            },
            Phase::AwaitingHandoff | Phase::Ending(_) | Phase::Settled(_) => 0,
        }
    }

    /// Whether an unsatisfied native stop request is currently pending.
    pub const fn has_pending_stop_request(&self) -> bool {
        match self.phase {
            Phase::Active(active) => active.pending_hold.is_some(),
            Phase::AwaitingHandoff | Phase::Ending(_) | Phase::Settled(_) => false,
        }
    }

    /// Currently delivered ticket, if any.
    pub const fn delivered_ticket(&self) -> Option<Ticket> {
        match self.phase {
            Phase::Active(active) => match active.thread_phase {
                ThreadPhase::Running => None,
                ThreadPhase::HeldReport { report, .. } => Some(report.ticket),
                ThreadPhase::InHandler { ticket } | ThreadPhase::Answering { ticket, .. } => {
                    Some(ticket)
                }
            },
            Phase::AwaitingHandoff | Phase::Ending(_) | Phase::Settled(_) => None,
        }
    }

    /// Advances the state machine by one [`LifecycleEvent`].
    ///
    /// # Errors
    ///
    /// Returns [`LifecycleError`] without modifying state if the event
    /// violates the caller contract (for example, a duplicate active stop ID,
    /// an unexpected report while another report is still delivered, or a
    /// mismatched handler disposition).
    pub fn step(&mut self, event: LifecycleEvent) -> Result<Effects, LifecycleError> {
        let mut effects = Effects::new();

        match event {
            LifecycleEvent::HandoffCompleted { process, thread } => {
                self.on_handoff_completed((process, thread), &mut effects)?;
            }
            LifecycleEvent::HandoffIncomplete => {
                self.on_handoff_incomplete(&mut effects)?;
            }
            LifecycleEvent::WorkerLost => {
                self.on_worker_lost(&mut effects);
            }
            LifecycleEvent::StopRequested(id) => {
                self.on_stop_requested(id, &mut effects)?;
            }
            LifecycleEvent::CancelStop(id) => {
                self.on_cancel_stop(id, &mut effects);
            }
            LifecycleEvent::ReleaseStop(id) => {
                self.on_release_stop(id, &mut effects)?;
            }
            LifecycleEvent::StopRequestResult(outcome) => {
                self.on_stop_request_result(outcome, &mut effects);
            }
            LifecycleEvent::ReportReceived(report) => {
                self.on_report_received(report, &mut effects)?;
            }
            LifecycleEvent::Disposition {
                ticket,
                disposition,
            } => {
                self.on_disposition((ticket, disposition), &mut effects)?;
            }
            LifecycleEvent::AnswerResult { ticket, outcome } => {
                self.on_answer_result((ticket, outcome), &mut effects)?;
            }
            LifecycleEvent::TicketVoid(ticket) => {
                self.on_ticket_void(ticket, &mut effects);
            }
            LifecycleEvent::AdminEnd(cause) => {
                self.on_admin_end(cause, &mut effects);
            }
            LifecycleEvent::PortClosed => {
                self.on_port_closed(&mut effects);
            }
            LifecycleEvent::ProcessSettled(kernel_end) => {
                self.on_process_settled(kernel_end, &mut effects);
            }
        }

        Ok(effects)
    }

    fn on_handoff_completed(
        &mut self,
        labels: (ProcessLabel, ThreadLabel),
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let (process, thread) = labels;
        if !matches!(self.phase, Phase::AwaitingHandoff) {
            return Err(LifecycleError::UnexpectedHandoff);
        }

        self.phase = Phase::Active(ActiveState {
            process,
            thread,
            thread_phase: ThreadPhase::Running,
            pending_hold: None,
        });
        effects.push(LifecycleEffect::BeginPollingPort);
        Ok(())
    }

    fn on_handoff_incomplete(&mut self, effects: &mut Effects) -> Result<(), LifecycleError> {
        if !matches!(self.phase, Phase::AwaitingHandoff) {
            return Err(LifecycleError::UnexpectedHandoff);
        }

        self.settle(
            GuestOutcome::TransportFailed(TransportFailure::IncompleteHandoff),
            effects,
        );
        Ok(())
    }

    fn on_worker_lost(&mut self, effects: &mut Effects) {
        match self.phase {
            Phase::AwaitingHandoff => {
                self.settle(
                    GuestOutcome::TransportFailed(TransportFailure::WorkerLost),
                    effects,
                );
            }
            Phase::Active(mut active) => {
                active.teardown_all_holds(StopFailure::WorkerLost, effects);
                effects.push(LifecycleEffect::EndProcess);
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::Admin(AdminEndCause::WorkerLost),
                    end_sent: EndProcessSent::Sent,
                });
            }
            Phase::Ending(mut ending) => {
                if matches!(ending.end_sent, EndProcessSent::NotSent) {
                    effects.push(LifecycleEffect::EndProcess);
                    ending.end_sent = EndProcessSent::Sent;
                }
                if let EndingCause::ConfirmedExit {
                    ref mut fallback_admin,
                    ..
                } = ending.cause
                    && fallback_admin.is_none()
                {
                    *fallback_admin = Some(AdminEndCause::WorkerLost);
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
        match &mut self.phase {
            Phase::AwaitingHandoff => {
                effects.push(LifecycleEffect::StopReply {
                    id,
                    outcome: StopOutcome::Failed(StopFailure::BeforeHandoff),
                });
                Ok(())
            }
            Phase::Active(active) => {
                if active.contains_caller(id) {
                    return Err(LifecycleError::DuplicateRequestId(id));
                }
                if matches!(
                    active.thread_phase,
                    ThreadPhase::Answering {
                        action: PendingAnswer::EndThread(_),
                        ..
                    }
                ) {
                    effects.push(LifecycleEffect::StopReply {
                        id,
                        outcome: StopOutcome::Failed(StopFailure::GuestEnding),
                    });
                    return Ok(());
                }
                if active.active_caller_count() >= MAX_STOP_CALLERS {
                    effects.push(LifecycleEffect::StopReply {
                        id,
                        outcome: StopOutcome::Failed(StopFailure::CapacityReached),
                    });
                    return Ok(());
                }

                if let Some(hold) = &mut active.pending_hold {
                    let _ = hold.push(id);
                } else {
                    let mut hold = CallerSet::new();
                    let _ = hold.push(id);
                    active.pending_hold = Some(hold);
                    effects.push(LifecycleEffect::RequestStop);
                }
                Ok(())
            }
            Phase::Ending(_) => {
                effects.push(LifecycleEffect::StopReply {
                    id,
                    outcome: StopOutcome::Failed(StopFailure::GuestEnding),
                });
                Ok(())
            }
            Phase::Settled(_) => {
                effects.push(LifecycleEffect::StopReply {
                    id,
                    outcome: StopOutcome::Failed(StopFailure::AlreadySettled),
                });
                Ok(())
            }
        }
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

    fn on_release_stop(
        &mut self,
        id: RequestId,
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let Phase::Active(mut active) = self.phase else {
            return Ok(());
        };

        if active.pending_hold.is_some_and(|hold| hold.contains(id)) {
            return Err(LifecycleError::NotYetHeld(id));
        }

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
            return Ok(());
        }

        self.phase = Phase::Active(active);
        Ok(())
    }

    fn on_stop_request_result(&mut self, outcome: StopRequestOutcome, effects: &mut Effects) {
        let Phase::Active(mut active) = self.phase else {
            return;
        };

        match outcome {
            StopRequestOutcome::Accepted => {
                self.phase = Phase::Active(active);
            }
            StopRequestOutcome::NotFound => {
                active.teardown_all_holds(StopFailure::GuestEnding, effects);
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::External,
                    end_sent: EndProcessSent::NotSent,
                });
            }
        }
    }

    fn on_report_received(
        &mut self,
        report: DeliveredReport,
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let Phase::Active(mut active) = self.phase else {
            return match self.phase {
                Phase::AwaitingHandoff => Err(LifecycleError::UnexpectedReport),
                Phase::Ending(_) | Phase::Settled(_) => Ok(()),
                Phase::Active(_) => Ok(()),
            };
        };

        if !matches!(active.thread_phase, ThreadPhase::Running) {
            return Err(LifecycleError::UnexpectedReport);
        }

        if report.process != active.process || report.thread != active.thread {
            active.teardown_all_holds(StopFailure::GuestEnding, effects);
            effects.push(LifecycleEffect::EndProcess);
            self.phase = Phase::Ending(EndingState {
                cause: EndingCause::Admin(AdminEndCause::LabelMismatch),
                end_sent: EndProcessSent::Sent,
            });
            return Ok(());
        }

        match report.mark {
            StopMark::Unmarked => {
                if matches!(report.kind, ReportKind::Stopped) {
                    active.teardown_all_holds(StopFailure::GuestEnding, effects);
                    effects.push(LifecycleEffect::EndProcess);
                    self.phase = Phase::Ending(EndingState {
                        cause: EndingCause::Admin(AdminEndCause::ProtocolError),
                        end_sent: EndProcessSent::Sent,
                    });
                    return Ok(());
                }
                self.dispatch_report_event((active, report), effects);
            }
            StopMark::SatisfiesRequest => {
                let Some(hold) = active.pending_hold.take() else {
                    active.teardown_all_holds(StopFailure::GuestEnding, effects);
                    effects.push(LifecycleEffect::EndProcess);
                    self.phase = Phase::Ending(EndingState {
                        cause: EndingCause::Admin(AdminEndCause::ProtocolError),
                        end_sent: EndProcessSent::Sent,
                    });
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
            ReportKind::Start => {
                active.thread_phase = ThreadPhase::InHandler {
                    ticket: report.ticket,
                };
                self.phase = Phase::Active(active);
                effects.push(LifecycleEffect::DispatchEvent {
                    ticket: report.ticket,
                    event: DispatchableEvent::Start,
                });
            }
            ReportKind::Syscall { instruction, abi } => {
                active.thread_phase = ThreadPhase::InHandler {
                    ticket: report.ticket,
                };
                self.phase = Phase::Active(active);
                effects.push(LifecycleEffect::DispatchEvent {
                    ticket: report.ticket,
                    event: DispatchableEvent::Syscall { instruction, abi },
                });
            }
            ReportKind::Stopped => {
                active.thread_phase = ThreadPhase::Answering {
                    ticket: report.ticket,
                    action: PendingAnswer::Resume,
                };
                self.phase = Phase::Active(active);
                effects.push(LifecycleEffect::Answer {
                    ticket: report.ticket,
                    action: AnswerAction::Resume,
                });
            }
            ReportKind::Fault(fault) => {
                active.fail_pending_hold(StopFailure::GuestEnding, effects);
                effects.push(LifecycleEffect::EndProcess);
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::RecordedFault(fault),
                    end_sent: EndProcessSent::Sent,
                });
            }
        }
    }

    fn on_disposition(
        &mut self,
        input: (Ticket, Disposition),
        effects: &mut Effects,
    ) -> Result<(), LifecycleError> {
        let (ticket, disposition) = input;
        let Phase::Active(mut active) = self.phase else {
            return match self.phase {
                Phase::Ending(_) | Phase::Settled(_) => Ok(()),
                Phase::AwaitingHandoff | Phase::Active(_) => {
                    Err(LifecycleError::UnexpectedDisposition)
                }
            };
        };

        let ThreadPhase::InHandler { ticket: expected } = active.thread_phase else {
            return Err(LifecycleError::UnexpectedDisposition);
        };
        if ticket != expected {
            return Err(LifecycleError::UnexpectedDisposition);
        }

        match disposition {
            Disposition::Resume => {
                active.thread_phase = ThreadPhase::Answering {
                    ticket,
                    action: PendingAnswer::Resume,
                };
                self.phase = Phase::Active(active);
                effects.push(LifecycleEffect::Answer {
                    ticket,
                    action: AnswerAction::Resume,
                });
            }
            Disposition::Exit(status) => {
                active.fail_pending_hold(StopFailure::GuestEnding, effects);
                active.thread_phase = ThreadPhase::Answering {
                    ticket,
                    action: PendingAnswer::EndThread(status),
                };
                self.phase = Phase::Active(active);
                effects.push(LifecycleEffect::Answer {
                    ticket,
                    action: AnswerAction::EndThread,
                });
            }
            Disposition::Terminate(cause) => {
                active.fail_pending_hold(StopFailure::GuestEnding, effects);
                effects.push(LifecycleEffect::EndProcess);
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::Admin(cause),
                    end_sent: EndProcessSent::Sent,
                });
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
        let Phase::Active(mut active) = self.phase else {
            return match self.phase {
                Phase::Ending(_) | Phase::Settled(_) => Ok(()),
                Phase::AwaitingHandoff | Phase::Active(_) => {
                    Err(LifecycleError::UnexpectedAnswerResult)
                }
            };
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
                    self.phase = Phase::Ending(EndingState {
                        cause: EndingCause::ConfirmedExit {
                            status,
                            fallback_admin: None,
                        },
                        end_sent: EndProcessSent::NotSent,
                    });
                }
            },
            AnswerOutcome::TicketVoid => {
                active.fail_pending_hold(StopFailure::GuestEnding, effects);
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::External,
                    end_sent: EndProcessSent::NotSent,
                });
            }
            AnswerOutcome::Rejected => {
                active.fail_pending_hold(StopFailure::GuestEnding, effects);
                effects.push(LifecycleEffect::EndProcess);
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::Admin(AdminEndCause::AnswerRejected),
                    end_sent: EndProcessSent::Sent,
                });
            }
        }

        Ok(())
    }

    fn on_ticket_void(&mut self, ticket: Ticket, effects: &mut Effects) {
        let Phase::Active(mut active) = self.phase else {
            return;
        };

        if active.delivered_ticket() != Some(ticket) {
            return;
        }

        active.teardown_all_holds(StopFailure::GuestEnding, effects);
        self.phase = Phase::Ending(EndingState {
            cause: EndingCause::External,
            end_sent: EndProcessSent::NotSent,
        });
    }

    fn on_admin_end(&mut self, cause: AdminEndCause, effects: &mut Effects) {
        match self.phase {
            Phase::AwaitingHandoff => {
                self.settle(outcome_from_admin(cause), effects);
            }
            Phase::Active(mut active) => {
                let stop_reason = match cause {
                    AdminEndCause::WorkerLost => StopFailure::WorkerLost,
                    AdminEndCause::Timeout
                    | AdminEndCause::Cancelled
                    | AdminEndCause::LabelMismatch
                    | AdminEndCause::ProtocolError
                    | AdminEndCause::AnswerRejected
                    | AdminEndCause::HandlerAbort => StopFailure::GuestEnding,
                };
                active.teardown_all_holds(stop_reason, effects);
                effects.push(LifecycleEffect::EndProcess);
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::Admin(cause),
                    end_sent: EndProcessSent::Sent,
                });
            }
            Phase::Ending(mut ending) => {
                if matches!(ending.end_sent, EndProcessSent::NotSent) {
                    effects.push(LifecycleEffect::EndProcess);
                    ending.end_sent = EndProcessSent::Sent;
                }
                if let EndingCause::ConfirmedExit {
                    ref mut fallback_admin,
                    ..
                } = ending.cause
                    && fallback_admin.is_none()
                {
                    *fallback_admin = Some(cause);
                }
                self.phase = Phase::Ending(ending);
            }
            Phase::Settled(_) => {}
        }
    }

    fn on_port_closed(&mut self, effects: &mut Effects) {
        match self.phase {
            Phase::AwaitingHandoff => {
                self.settle(GuestOutcome::PortClosed, effects);
            }
            Phase::Active(mut active) => {
                active.teardown_all_holds(StopFailure::PortClosed, effects);
                self.phase = Phase::Ending(EndingState {
                    cause: EndingCause::PortClosed,
                    end_sent: EndProcessSent::NotSent,
                });
            }
            Phase::Ending(_) | Phase::Settled(_) => {}
        }
    }

    fn on_process_settled(&mut self, kernel_end: KernelEnd, effects: &mut Effects) {
        let outcome = match self.phase {
            Phase::Settled(_) => return,
            Phase::AwaitingHandoff => resolve_unclassified(kernel_end),
            Phase::Active(mut active) => {
                let stop_reason = match kernel_end {
                    KernelEnd::PortClosed => StopFailure::PortClosed,
                    KernelEnd::Exited(_)
                    | KernelEnd::Faulted(_)
                    | KernelEnd::EndedByHandle
                    | KernelEnd::JobEnded => StopFailure::GuestEnding,
                };
                active.teardown_all_holds(stop_reason, effects);
                resolve_unclassified(kernel_end)
            }
            Phase::Ending(ending) => resolve_ending(ending.cause, kernel_end),
        };

        self.settle(outcome, effects);
    }

    fn settle(&mut self, outcome: GuestOutcome, effects: &mut Effects) {
        self.phase = Phase::Settled(outcome);
        effects.push(LifecycleEffect::ReleaseResources);
        effects.push(LifecycleEffect::ReportOutcome(outcome));
    }
}

fn outcome_from_admin(cause: AdminEndCause) -> GuestOutcome {
    match cause {
        AdminEndCause::Timeout => GuestOutcome::Ended(EndCause::Timeout),
        AdminEndCause::Cancelled => GuestOutcome::Ended(EndCause::Cancelled),
        AdminEndCause::WorkerLost => GuestOutcome::TransportFailed(TransportFailure::WorkerLost),
        AdminEndCause::LabelMismatch => {
            GuestOutcome::TransportFailed(TransportFailure::LabelMismatch)
        }
        AdminEndCause::ProtocolError => {
            GuestOutcome::TransportFailed(TransportFailure::ProtocolError)
        }
        AdminEndCause::AnswerRejected => {
            GuestOutcome::TransportFailed(TransportFailure::AnswerRejected)
        }
        AdminEndCause::HandlerAbort => {
            GuestOutcome::TransportFailed(TransportFailure::HandlerAbort)
        }
    }
}

fn resolve_unclassified(kernel_end: KernelEnd) -> GuestOutcome {
    match kernel_end {
        KernelEnd::Exited(code) => {
            GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(code))
        }
        KernelEnd::Faulted(fault) => GuestOutcome::Faulted {
            fault,
            source: FaultSource::KernelReturn,
        },
        KernelEnd::EndedByHandle => GuestOutcome::Ended(EndCause::External),
        KernelEnd::JobEnded => GuestOutcome::Ended(EndCause::Job),
        KernelEnd::PortClosed => GuestOutcome::PortClosed,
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
            EndingCause::RecordedFault(fault) => GuestOutcome::Faulted {
                fault,
                source: FaultSource::Reported,
            },
            EndingCause::ConfirmedExit { .. }
            | EndingCause::Admin(_)
            | EndingCause::PortClosed
            | EndingCause::External => GuestOutcome::Ended(EndCause::Job),
        },
        KernelEnd::Exited(0) => match cause {
            EndingCause::ConfirmedExit { status, .. } => GuestOutcome::Exited(status),
            EndingCause::RecordedFault(fault) => GuestOutcome::Faulted {
                fault,
                source: FaultSource::Reported,
            },
            EndingCause::Admin(_) | EndingCause::PortClosed | EndingCause::External => {
                GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(0))
            }
        },
        KernelEnd::Exited(nonzero) => match cause {
            EndingCause::RecordedFault(fault) => GuestOutcome::Faulted {
                fault,
                source: FaultSource::Reported,
            },
            EndingCause::ConfirmedExit { .. }
            | EndingCause::Admin(_)
            | EndingCause::PortClosed
            | EndingCause::External => {
                GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(nonzero))
            }
        },
        KernelEnd::EndedByHandle => match cause {
            EndingCause::RecordedFault(fault) => GuestOutcome::Faulted {
                fault,
                source: FaultSource::Reported,
            },
            EndingCause::Admin(admin) => outcome_from_admin(admin),
            EndingCause::ConfirmedExit {
                fallback_admin: Some(admin),
                ..
            } => outcome_from_admin(admin),
            EndingCause::ConfirmedExit {
                fallback_admin: None,
                ..
            }
            | EndingCause::PortClosed
            | EndingCause::External => GuestOutcome::Ended(EndCause::External),
        },
    }
}
