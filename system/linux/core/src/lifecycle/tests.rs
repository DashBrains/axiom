use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use abi::fault::{
    ADDRESS_VALID, EVENT_FAULT, EVENT_START, EVENT_STOPPED, EVENT_SYSCALL, FaultReport,
    PROCESS_FOREIGN, SATISFIES_REQUEST, SYSCALL_INSTRUCTION, SYSCALL_INT80,
};
use abi::process::{ExitFault, ExitInfo};

use super::*;

fn process(raw: u64) -> ProcessLabel {
    ProcessLabel::new(raw).expect("non-zero process label")
}

fn thread(raw: u64) -> ThreadLabel {
    ThreadLabel::new(raw).expect("non-zero thread label")
}

fn ticket(raw: u64) -> Ticket {
    Ticket::new(raw).expect("non-zero ticket")
}

fn req(raw: u64) -> RequestId {
    RequestId::new(raw)
}

fn sample_fault(addr: Option<u64>) -> FaultDetails {
    FaultDetails {
        address: addr,
        instruction: 0x4011_1d00,
        detail: 14,
        class: 1,
        cause: 1,
        access: 1,
    }
}

fn make_report(ticket_id: u64, kind: ReportKind, mark: StopMark) -> DeliveredReport {
    DeliveredReport {
        ticket: ticket(ticket_id),
        process: process(10),
        thread: thread(20),
        kind,
        mark,
    }
}

fn pending_caller_count(machine: &GuestLifecycle) -> usize {
    match machine.phase {
        Phase::Active(active) => active.pending_hold.map_or(0, |hold| hold.len()),
        Phase::AwaitingHandoff | Phase::Ending(_) | Phase::Settled(_) => 0,
    }
}

fn held_caller_count(machine: &GuestLifecycle) -> usize {
    match machine.phase {
        Phase::Active(active) => active.held_callers().map_or(0, |hold| hold.len()),
        Phase::AwaitingHandoff | Phase::Ending(_) | Phase::Settled(_) => 0,
    }
}

fn has_pending_stop_request(machine: &GuestLifecycle) -> bool {
    matches!(
        machine.phase,
        Phase::Active(ActiveState {
            pending_hold: Some(_),
            ..
        })
    )
}

fn has_delivered_ticket(machine: &GuestLifecycle) -> bool {
    matches!(
        machine.phase,
        Phase::Active(ActiveState {
            thread_phase: ThreadPhase::HeldReport { .. }
                | ThreadPhase::InHandler { .. }
                | ThreadPhase::Answering { .. },
            ..
        })
    )
}

/// Independent model of the Axiom kernel fault port, guest thread, and
/// synchronous worker loop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KernelThread {
    Running,
    Queued(DeliveredReport),
    Delivered(DeliveredReport),
    Ended,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HandlerReply {
    Disposition(Disposition),
    TicketVoid,
    TargetEnded,
    RejectAnswer,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FixtureCause {
    IncompleteHandoff,
    LauncherLost,
    WorkerLost,
    Timeout,
    Cancelled,
    PortClosed,
    ReportedFault(FaultDetails),
    CommittedExit {
        status: ExitStatus,
        fallback: Option<GuestOutcome>,
    },
    HandlerAbort,
    AnswerRejected,
    LabelMismatch,
    ProtocolError,
    External,
}

impl FixtureCause {
    const fn as_outcome(self) -> GuestOutcome {
        match self {
            Self::IncompleteHandoff => {
                GuestOutcome::TransportFailed(TransportFailure::IncompleteHandoff)
            }
            Self::LauncherLost => GuestOutcome::TransportFailed(TransportFailure::LauncherLost),
            Self::WorkerLost => GuestOutcome::TransportFailed(TransportFailure::WorkerLost),
            Self::Timeout => GuestOutcome::Ended(EndCause::Timeout),
            Self::Cancelled => GuestOutcome::Ended(EndCause::Cancelled),
            Self::PortClosed => GuestOutcome::PortClosed,
            Self::ReportedFault(fault) => GuestOutcome::Faulted {
                fault,
                source: FaultSource::Reported,
            },
            Self::CommittedExit { status, .. } => GuestOutcome::Exited(status),
            Self::HandlerAbort => GuestOutcome::TransportFailed(TransportFailure::HandlerAbort),
            Self::AnswerRejected => GuestOutcome::TransportFailed(TransportFailure::AnswerRejected),
            Self::LabelMismatch => GuestOutcome::TransportFailed(TransportFailure::LabelMismatch),
            Self::ProtocolError => GuestOutcome::TransportFailed(TransportFailure::ProtocolError),
            Self::External => GuestOutcome::Ended(EndCause::External),
        }
    }
}

struct NativeFixture {
    lifecycle: GuestLifecycle,
    guest_exists: bool,
    handoff_done: bool,
    port_open: bool,
    stop_armed: bool,
    thread: KernelThread,
    end_reason: Option<KernelEnd>,
    settlement_ready: bool,
    settlement_observed: bool,
    next_ticket: u64,
    next_request: u64,
    next_handler: HandlerReply,
    reject_next_answer: bool,
    reply_counts: BTreeMap<RequestId, usize>,
    pending_callers: Vec<RequestId>,
    held_callers: Vec<RequestId>,
    answered_tickets: BTreeMap<Ticket, usize>,
    end_process_calls: usize,
    released_resources: bool,
    outcome_count: usize,
    reported_outcome: Option<GuestOutcome>,
    expected_cause: Option<FixtureCause>,
    held_fault: Option<FaultDetails>,
    staged_exit: Option<(Ticket, ExitStatus)>,
    pending_stop_outstanding: bool,
    launcher_lost: bool,
}

impl NativeFixture {
    fn new(presence: GuestPresence) -> Self {
        let guest_exists = matches!(presence, GuestPresence::GuestExists);
        Self {
            lifecycle: GuestLifecycle::new(),
            guest_exists,
            handoff_done: false,
            port_open: true,
            stop_armed: false,
            thread: if guest_exists {
                KernelThread::Running
            } else {
                KernelThread::Ended
            },
            end_reason: None,
            settlement_ready: false,
            settlement_observed: false,
            next_ticket: 1,
            next_request: 1,
            next_handler: HandlerReply::Disposition(Disposition::Resume),
            reject_next_answer: false,
            reply_counts: BTreeMap::new(),
            pending_callers: Vec::new(),
            held_callers: Vec::new(),
            answered_tickets: BTreeMap::new(),
            end_process_calls: 0,
            released_resources: false,
            outcome_count: 0,
            reported_outcome: None,
            expected_cause: None,
            held_fault: None,
            staged_exit: None,
            pending_stop_outstanding: false,
            launcher_lost: false,
        }
    }

    fn record_cause(&mut self, cause: FixtureCause) {
        if self.expected_cause.is_none() {
            self.expected_cause = Some(cause);
            return;
        }
        if let Some(FixtureCause::CommittedExit {
            ref mut fallback, ..
        }) = self.expected_cause
            && fallback.is_none()
            && matches!(
                cause,
                FixtureCause::WorkerLost | FixtureCause::Timeout | FixtureCause::Cancelled
            )
        {
            *fallback = Some(cause.as_outcome());
        }
    }

    fn expected_outcome(&self) -> GuestOutcome {
        let cause = self.expected_cause.unwrap_or(FixtureCause::External);
        if !self.guest_exists || self.launcher_lost {
            return cause.as_outcome();
        }
        match self.end_reason.expect("settled guest has kernel end") {
            KernelEnd::PortClosed => GuestOutcome::PortClosed,
            KernelEnd::Faulted(fault) => GuestOutcome::Faulted {
                fault,
                source: FaultSource::KernelReturn,
            },
            KernelEnd::JobEnded => match cause {
                FixtureCause::ReportedFault(_) => cause.as_outcome(),
                FixtureCause::IncompleteHandoff
                | FixtureCause::LauncherLost
                | FixtureCause::WorkerLost
                | FixtureCause::Timeout
                | FixtureCause::Cancelled
                | FixtureCause::PortClosed
                | FixtureCause::CommittedExit { .. }
                | FixtureCause::HandlerAbort
                | FixtureCause::AnswerRejected
                | FixtureCause::LabelMismatch
                | FixtureCause::ProtocolError
                | FixtureCause::External => GuestOutcome::Ended(EndCause::Job),
            },
            KernelEnd::Exited(code) => match (code, cause) {
                (0, FixtureCause::CommittedExit { status, .. }) => GuestOutcome::Exited(status),
                (_, FixtureCause::ReportedFault(_)) => cause.as_outcome(),
                (_, FixtureCause::CommittedExit { .. })
                | (_, FixtureCause::IncompleteHandoff)
                | (_, FixtureCause::LauncherLost)
                | (_, FixtureCause::WorkerLost)
                | (_, FixtureCause::Timeout)
                | (_, FixtureCause::Cancelled)
                | (_, FixtureCause::PortClosed)
                | (_, FixtureCause::HandlerAbort)
                | (_, FixtureCause::AnswerRejected)
                | (_, FixtureCause::LabelMismatch)
                | (_, FixtureCause::ProtocolError)
                | (_, FixtureCause::External) => {
                    GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(code))
                }
            },
            KernelEnd::EndedByHandle => match cause {
                FixtureCause::CommittedExit {
                    fallback: Some(outcome),
                    ..
                } => outcome,
                FixtureCause::CommittedExit { fallback: None, .. } | FixtureCause::PortClosed => {
                    GuestOutcome::Ended(EndCause::External)
                }
                FixtureCause::IncompleteHandoff
                | FixtureCause::LauncherLost
                | FixtureCause::WorkerLost
                | FixtureCause::Timeout
                | FixtureCause::Cancelled
                | FixtureCause::ReportedFault(_)
                | FixtureCause::HandlerAbort
                | FixtureCause::AnswerRejected
                | FixtureCause::LabelMismatch
                | FixtureCause::ProtocolError
                | FixtureCause::External => cause.as_outcome(),
            },
        }
    }

    fn started() -> Self {
        let mut fixture = Self::new(GuestPresence::GuestExists);
        fixture.complete_handoff();
        fixture
    }

    fn complete_handoff(&mut self) {
        assert!(self.guest_exists);
        self.handoff_done = true;
        self.drive(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        });
    }

    fn alloc_ticket(&mut self) -> Ticket {
        let t = ticket(self.next_ticket);
        self.next_ticket += 1;
        t
    }

    fn queue_guest_event(&mut self, kind: ReportKind) -> bool {
        if !self.port_open || !matches!(self.thread, KernelThread::Running) {
            return false;
        }
        let mark = if self.stop_armed {
            self.stop_armed = false;
            StopMark::SatisfiesRequest
        } else {
            StopMark::Unmarked
        };
        let t = self.alloc_ticket();
        self.thread = KernelThread::Queued(DeliveredReport {
            ticket: t,
            process: process(10),
            thread: thread(20),
            kind,
            mark,
        });
        true
    }

    fn receive_queued_report(&mut self) -> Option<DeliveredReport> {
        if !self.port_open {
            return None;
        }
        let KernelThread::Queued(report) = self.thread else {
            return None;
        };
        self.thread = KernelThread::Delivered(report);
        Some(report)
    }

    fn kernel_fault_stop(&mut self) -> bool {
        if !self.port_open || matches!(self.thread, KernelThread::Ended) {
            return false;
        }
        self.stop_armed = true;
        if matches!(self.thread, KernelThread::Running) {
            // A running thread with a request reports Stopped+flag4 at return.
            self.stop_armed = false;
            let t = self.alloc_ticket();
            self.thread = KernelThread::Queued(DeliveredReport {
                ticket: t,
                process: process(10),
                thread: thread(20),
                kind: ReportKind::Stopped,
                mark: StopMark::SatisfiesRequest,
            });
        }
        true
    }

    fn kernel_fault_answer(&mut self, ticket_id: Ticket, action: AnswerAction) -> AnswerOutcome {
        if self.reject_next_answer {
            self.reject_next_answer = false;
            return AnswerOutcome::Rejected;
        }
        if !self.port_open {
            return AnswerOutcome::TicketVoid;
        }
        let KernelThread::Delivered(delivered) = self.thread else {
            return AnswerOutcome::TicketVoid;
        };
        if delivered.ticket != ticket_id {
            return AnswerOutcome::TicketVoid;
        }
        match action {
            AnswerAction::Resume => {
                if self.stop_armed {
                    self.stop_armed = false;
                    let next = self.alloc_ticket();
                    self.thread = KernelThread::Queued(DeliveredReport {
                        ticket: next,
                        process: process(10),
                        thread: thread(20),
                        kind: ReportKind::Stopped,
                        mark: StopMark::SatisfiesRequest,
                    });
                } else {
                    self.thread = KernelThread::Running;
                }
                AnswerOutcome::Committed
            }
            AnswerAction::EndThread => {
                self.thread = KernelThread::Ended;
                if self.end_reason.is_none() {
                    self.end_reason = Some(KernelEnd::Exited(0));
                }
                self.settlement_ready = true;
                AnswerOutcome::Committed
            }
        }
    }

    fn kernel_end_process(&mut self, reason: KernelEnd) {
        if !self.guest_exists {
            return;
        }
        let live_before = !matches!(self.thread, KernelThread::Ended);
        self.thread = KernelThread::Ended;
        if self.end_reason.is_none() || (live_before && matches!(reason, KernelEnd::PortClosed)) {
            self.end_reason = Some(reason);
        }
        self.settlement_ready = true;
    }

    fn close_port(&mut self) {
        if !self.port_open {
            return;
        }
        self.port_open = false;
        self.kernel_end_process(KernelEnd::PortClosed);
    }

    fn request_stop(&mut self) -> RequestId {
        let id = req(self.next_request);
        self.next_request += 1;
        self.pending_callers.push(id);
        self.drive(LifecycleEvent::StopRequested(id));
        id
    }

    fn deliver_settlement(&mut self) {
        assert!(self.settlement_ready && !self.settlement_observed);
        let reason = self.end_reason.expect("end reason recorded");
        self.settlement_observed = true;
        self.drive(LifecycleEvent::ProcessSettled(reason));
    }

    /// Synchronous worker step: feeds `event` and drains every emitted effect
    /// (including immediate native results) before returning.
    fn drive(&mut self, event: LifecycleEvent) {
        let mut queue = Vec::new();
        queue.push(event);

        while let Some(next_event) = queue.first().copied() {
            let _ = queue.remove(0);
            match next_event {
                LifecycleEvent::HandoffIncomplete(_) => {
                    self.record_cause(FixtureCause::IncompleteHandoff);
                }
                LifecycleEvent::LauncherLost => {
                    self.launcher_lost = true;
                    self.record_cause(FixtureCause::LauncherLost);
                }
                LifecycleEvent::WorkerLost => {
                    self.held_fault = None;
                    self.record_cause(FixtureCause::WorkerLost);
                }
                LifecycleEvent::AdminEnd(AdminEndCause::Timeout) => {
                    self.held_fault = None;
                    self.record_cause(FixtureCause::Timeout);
                }
                LifecycleEvent::AdminEnd(AdminEndCause::Cancelled) => {
                    self.held_fault = None;
                    self.record_cause(FixtureCause::Cancelled);
                }
                LifecycleEvent::PortClosed => {
                    self.held_fault = None;
                    self.record_cause(FixtureCause::PortClosed);
                }
                LifecycleEvent::StopRequestFailed | LifecycleEvent::TargetEnded => {
                    self.held_fault = None;
                    if self.handoff_done {
                        self.record_cause(FixtureCause::External);
                    }
                }
                LifecycleEvent::TicketVoid(_) => {
                    self.held_fault = None;
                    if self.handoff_done {
                        self.record_cause(FixtureCause::External);
                    }
                }
                LifecycleEvent::ReportReceived(report) => {
                    if self.handoff_done && self.expected_cause.is_none() {
                        if report.process != process(10) || report.thread != thread(20) {
                            self.record_cause(FixtureCause::LabelMismatch);
                        } else if (report.mark == StopMark::Unmarked
                            && matches!(report.kind, ReportKind::Stopped))
                            || (report.mark == StopMark::SatisfiesRequest
                                && !self.pending_stop_outstanding)
                        {
                            self.record_cause(FixtureCause::ProtocolError);
                        } else {
                            if report.mark == StopMark::SatisfiesRequest {
                                self.pending_stop_outstanding = false;
                            }
                            if let ReportKind::Fault(fault) = report.kind {
                                if report.mark == StopMark::SatisfiesRequest
                                    && !self.pending_callers.is_empty()
                                {
                                    self.held_fault = Some(fault);
                                } else {
                                    self.record_cause(FixtureCause::ReportedFault(fault));
                                }
                            }
                        }
                    }
                }
                LifecycleEvent::ReleaseStop(id) | LifecycleEvent::CancelStop(id) => {
                    let was_held = !self.held_callers.is_empty();
                    self.held_callers.retain(|&existing| existing != id);
                    if was_held
                        && self.held_callers.is_empty()
                        && let Some(fault) = self.held_fault.take()
                    {
                        self.record_cause(FixtureCause::ReportedFault(fault));
                    }
                }
                LifecycleEvent::ProcessSettled(_) => {
                    self.held_fault = None;
                    if self.expected_cause.is_none() {
                        self.record_cause(FixtureCause::External);
                    }
                }
                LifecycleEvent::HandoffCompleted { .. }
                | LifecycleEvent::NoGuestToSettle
                | LifecycleEvent::StopRequested(_)
                | LifecycleEvent::CancelAllStops
                | LifecycleEvent::Disposition { .. }
                | LifecycleEvent::AnswerResult { .. } => {}
            }

            let effects = self
                .lifecycle
                .step(next_event)
                .expect("synchronous fixture transition");

            // Control-thread contract: every batch places all control-thread
            // effects before at most one worker-thread effect.
            let mut saw_worker_effect = false;
            for effect in effects.iter() {
                let is_worker = matches!(
                    effect,
                    LifecycleEffect::RequestStop
                        | LifecycleEffect::DispatchEvent { .. }
                        | LifecycleEffect::Answer { .. }
                );
                assert!(
                    !saw_worker_effect,
                    "batch emitted {effect:?} after a worker effect"
                );
                if is_worker {
                    saw_worker_effect = true;
                }
            }

            for effect in effects.iter() {
                match effect {
                    LifecycleEffect::RequestStop => {
                        if self.kernel_fault_stop() {
                            self.pending_stop_outstanding = true;
                        } else {
                            queue.push(LifecycleEvent::StopRequestFailed);
                        }
                    }
                    LifecycleEffect::StopReply { id, outcome } => {
                        let count = self.reply_counts.entry(id).or_insert(0);
                        *count += 1;
                        assert_eq!(*count, 1, "caller {id:?} got multiple replies");
                        self.pending_callers.retain(|&existing| existing != id);
                        if matches!(outcome, StopOutcome::Held(_)) {
                            self.held_callers.push(id);
                        }
                    }
                    LifecycleEffect::HoldRevoked { id, .. } => {
                        self.held_callers.retain(|&existing| existing != id);
                    }
                    LifecycleEffect::DispatchEvent { ticket, .. } => {
                        assert!(
                            self.held_callers.is_empty(),
                            "event dispatched while callers still hold report"
                        );
                        let reply = self.next_handler;
                        self.next_handler = HandlerReply::Disposition(Disposition::Resume);
                        match reply {
                            HandlerReply::Disposition(disposition) => {
                                if let Disposition::Exit(status) = disposition {
                                    self.staged_exit = Some((ticket, status));
                                } else if matches!(disposition, Disposition::Abort) {
                                    self.record_cause(FixtureCause::HandlerAbort);
                                }
                                queue.push(LifecycleEvent::Disposition {
                                    ticket,
                                    disposition,
                                });
                            }
                            HandlerReply::TicketVoid => {
                                self.kernel_end_process(KernelEnd::EndedByHandle);
                                queue.push(LifecycleEvent::TicketVoid(ticket));
                            }
                            HandlerReply::TargetEnded => {
                                self.kernel_end_process(KernelEnd::EndedByHandle);
                                queue.push(LifecycleEvent::TargetEnded);
                            }
                            HandlerReply::RejectAnswer => {
                                self.reject_next_answer = true;
                                queue.push(LifecycleEvent::Disposition {
                                    ticket,
                                    disposition: Disposition::Resume,
                                });
                            }
                        }
                    }
                    LifecycleEffect::Answer { ticket, action } => {
                        assert!(
                            self.held_callers.is_empty(),
                            "answer emitted while callers still hold report"
                        );
                        let count = self.answered_tickets.entry(ticket).or_insert(0);
                        *count += 1;
                        assert_eq!(*count, 1, "ticket {ticket:?} answered more than once");
                        let outcome = self.kernel_fault_answer(ticket, action);
                        match outcome {
                            AnswerOutcome::Committed => {
                                if matches!(action, AnswerAction::EndThread)
                                    && let Some((t, status)) = self.staged_exit.take()
                                    && t == ticket
                                {
                                    self.record_cause(FixtureCause::CommittedExit {
                                        status,
                                        fallback: None,
                                    });
                                }
                            }
                            AnswerOutcome::TicketVoid => {
                                self.record_cause(FixtureCause::External);
                            }
                            AnswerOutcome::Rejected => {
                                self.record_cause(FixtureCause::AnswerRejected);
                            }
                        }
                        queue.push(LifecycleEvent::AnswerResult { ticket, outcome });
                    }
                    LifecycleEffect::EndProcess => {
                        assert!(
                            self.held_callers.is_empty(),
                            "EndProcess while callers still hold report"
                        );
                        self.end_process_calls += 1;
                        self.kernel_end_process(KernelEnd::EndedByHandle);
                    }
                    LifecycleEffect::ReleaseResources => {
                        assert!(
                            !self.guest_exists || self.settlement_observed || self.launcher_lost,
                            "resources released before guest settlement was observed"
                        );
                        assert!(!self.released_resources, "duplicate ReleaseResources");
                        self.released_resources = true;
                    }
                    LifecycleEffect::ReportOutcome(outcome) => {
                        assert!(
                            !self.guest_exists || self.settlement_observed || self.launcher_lost,
                            "outcome reported before guest settlement was observed"
                        );
                        self.outcome_count += 1;
                        assert_eq!(self.outcome_count, 1, "duplicate ReportOutcome");
                        self.reported_outcome = Some(outcome);
                    }
                }
            }
        }
    }

    fn assert_clean_end(&self) {
        assert!(self.lifecycle.is_settled());
        assert!(self.released_resources);
        assert_eq!(self.outcome_count, 1);
        assert_eq!(self.lifecycle.outcome(), self.reported_outcome);
        assert_eq!(
            self.reported_outcome,
            Some(self.expected_outcome()),
            "reported outcome must match fixture's independent expectation"
        );
        assert!(self.pending_callers.is_empty());
        assert!(self.held_callers.is_empty());
        for (&id, &count) in &self.reply_counts {
            assert_eq!(count, 1, "caller {id:?} got {count} replies");
        }
        assert_eq!(pending_caller_count(&self.lifecycle), 0);
        assert_eq!(held_caller_count(&self.lifecycle), 0);
        assert!(!has_pending_stop_request(&self.lifecycle));
        assert!(!has_delivered_ticket(&self.lifecycle));
    }
}

#[test]
fn report_decode_validates_abi_fields() {
    let base = FaultReport {
        ticket: 7,
        process: 10,
        thread: 20,
        address: 0xdead_beef,
        instruction: 0x401000,
        detail: SYSCALL_INSTRUCTION,
        event: EVENT_SYSCALL,
        class: 0,
        cause: 0,
        access: 0,
        flags: PROCESS_FOREIGN | SATISFIES_REQUEST,
        reserved: 0,
    };

    let decoded = DeliveredReport::from_abi(&base).expect("valid syscall report");
    assert_eq!(decoded.ticket, ticket(7));
    assert_eq!(decoded.mark, StopMark::SatisfiesRequest);
    assert_eq!(
        decoded.kind,
        ReportKind::Syscall {
            instruction: 0x401000,
            abi: SyscallAbi::Syscall,
        }
    );

    let fault_raw = FaultReport {
        event: EVENT_FAULT,
        class: 1,
        cause: 2,
        access: 2,
        flags: PROCESS_FOREIGN | ADDRESS_VALID,
        ..base
    };
    assert_eq!(
        DeliveredReport::from_abi(&fault_raw).expect("fault").kind,
        ReportKind::Fault(FaultDetails {
            address: Some(0xdead_beef),
            instruction: 0x401000,
            detail: SYSCALL_INSTRUCTION,
            class: 1,
            cause: 2,
            access: 2,
        })
    );
    assert_eq!(
        DeliveredReport::from_abi(&FaultReport {
            detail: SYSCALL_INT80,
            ..base
        })
        .expect("int80")
        .kind,
        ReportKind::Syscall {
            instruction: 0x401000,
            abi: SyscallAbi::Int80,
        }
    );
    assert_eq!(
        DeliveredReport::from_abi(&FaultReport {
            event: EVENT_START,
            ..base
        })
        .expect("start")
        .kind,
        ReportKind::Start
    );
    assert_eq!(
        DeliveredReport::from_abi(&FaultReport {
            event: EVENT_STOPPED,
            ..base
        })
        .expect("stopped")
        .kind,
        ReportKind::Stopped
    );

    for (raw, expected) in [
        (
            FaultReport { ticket: 0, ..base },
            ReportDecodeError::ZeroTicket,
        ),
        (
            FaultReport { process: 0, ..base },
            ReportDecodeError::ZeroProcessLabel,
        ),
        (
            FaultReport { thread: 0, ..base },
            ReportDecodeError::ZeroThreadLabel,
        ),
        (
            FaultReport { flags: 0, ..base },
            ReportDecodeError::NotForeign,
        ),
        (
            FaultReport {
                flags: PROCESS_FOREIGN | 0x80,
                ..base
            },
            ReportDecodeError::UnknownFlags(PROCESS_FOREIGN | 0x80),
        ),
        (
            FaultReport { event: 99, ..base },
            ReportDecodeError::UnknownEvent(99),
        ),
    ] {
        assert_eq!(DeliveredReport::from_abi(&raw), Err(expected));
    }
}

#[test]
fn pre_handoff_no_guest_vs_guest_exists_and_worker_loss_recovery() {
    // 1. Stop before handoff fails with BeforeHandoff, then HandoffIncomplete(NoGuest) settles.
    let mut no_guest = NativeFixture::new(GuestPresence::NoGuest);
    let _ = no_guest.request_stop();
    no_guest.drive(LifecycleEvent::HandoffIncomplete(GuestPresence::NoGuest));
    assert_eq!(
        no_guest.lifecycle.outcome(),
        Some(GuestOutcome::TransportFailed(
            TransportFailure::IncompleteHandoff
        ))
    );
    no_guest.assert_clean_end();

    // 2. HandoffIncomplete(GuestExists): MUST NOT emit final effects until settlement!
    let mut with_guest = NativeFixture::new(GuestPresence::GuestExists);
    with_guest.drive(LifecycleEvent::HandoffIncomplete(
        GuestPresence::GuestExists,
    ));
    assert!(!with_guest.lifecycle.is_settled());
    assert!(!with_guest.released_resources);
    assert_eq!(with_guest.outcome_count, 0);
    assert_eq!(with_guest.end_process_calls, 1);
    with_guest.deliver_settlement();
    assert_eq!(
        with_guest.lifecycle.outcome(),
        Some(GuestOutcome::TransportFailed(
            TransportFailure::IncompleteHandoff
        ))
    );
    with_guest.assert_clean_end();

    // 3. Creation still open when WorkerLost or Timeout arrives:
    //    no EndProcess is emitted until creation resolves; if NoGuest, finalizes
    //    immediately; if GuestExists (or HandoffCompleted), emits EndProcess then
    //    and preserves the first cause through settlement.
    let mut lost_no_guest = NativeFixture::new(GuestPresence::NoGuest);
    lost_no_guest.drive(LifecycleEvent::WorkerLost);
    assert!(!lost_no_guest.lifecycle.is_settled());
    assert!(!lost_no_guest.released_resources);
    assert_eq!(lost_no_guest.end_process_calls, 0);
    lost_no_guest.drive(LifecycleEvent::HandoffIncomplete(GuestPresence::NoGuest));
    assert_eq!(lost_no_guest.end_process_calls, 0);
    assert_eq!(
        lost_no_guest.lifecycle.outcome(),
        Some(GuestOutcome::TransportFailed(TransportFailure::WorkerLost))
    );
    lost_no_guest.assert_clean_end();

    let mut timeout_then_created = NativeFixture::new(GuestPresence::GuestExists);
    timeout_then_created.drive(LifecycleEvent::AdminEnd(AdminEndCause::Timeout));
    assert!(!timeout_then_created.lifecycle.is_settled());
    assert!(!timeout_then_created.released_resources);
    assert_eq!(timeout_then_created.end_process_calls, 0);
    // Creation finishes with a live guest: EndProcess goes out NOW, Timeout stays!
    timeout_then_created.drive(LifecycleEvent::HandoffIncomplete(
        GuestPresence::GuestExists,
    ));
    assert_eq!(timeout_then_created.end_process_calls, 1);
    assert!(!timeout_then_created.lifecycle.is_settled());
    assert!(timeout_then_created.settlement_ready);
    timeout_then_created.deliver_settlement();
    assert_eq!(
        timeout_then_created.lifecycle.outcome(),
        Some(GuestOutcome::Ended(EndCause::Timeout))
    );
    timeout_then_created.assert_clean_end();

    // Creation finishes with HandoffCompleted after a pre-handoff Timeout:
    // EndProcess goes out then and Timeout stays!
    let mut timeout_then_handoff = NativeFixture::new(GuestPresence::GuestExists);
    timeout_then_handoff.drive(LifecycleEvent::AdminEnd(AdminEndCause::Timeout));
    assert_eq!(timeout_then_handoff.end_process_calls, 0);
    timeout_then_handoff.drive(LifecycleEvent::HandoffCompleted {
        process: process(10),
        thread: thread(20),
    });
    assert_eq!(timeout_then_handoff.end_process_calls, 1);
    timeout_then_handoff.deliver_settlement();
    assert_eq!(
        timeout_then_handoff.lifecycle.outcome(),
        Some(GuestOutcome::Ended(EndCause::Timeout))
    );
    timeout_then_handoff.assert_clean_end();

    // Pre-handoff WorkerLost followed by NoGuestToSettle settles with zero EndProcess.
    let mut lost_confirmed_none = NativeFixture::new(GuestPresence::NoGuest);
    lost_confirmed_none.drive(LifecycleEvent::WorkerLost);
    assert_eq!(lost_confirmed_none.end_process_calls, 0);
    lost_confirmed_none.drive(LifecycleEvent::NoGuestToSettle);
    assert_eq!(lost_confirmed_none.end_process_calls, 0);
    lost_confirmed_none.assert_clean_end();

    // 4. Worker dies AFTER EndProcess was emitted for Timeout: surviving owner gets a
    //    recovery EndProcess without overwriting Timeout!
    let mut machine = GuestLifecycle::new();
    let _ = machine
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff");
    let e1: Vec<_> = machine
        .step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))
        .expect("timeout")
        .iter()
        .collect();
    assert_eq!(e1, [LifecycleEffect::EndProcess]);

    // Second live AdminEnd does NOT emit another EndProcess.
    let e2: Vec<_> = machine
        .step(LifecycleEvent::AdminEnd(AdminEndCause::Cancelled))
        .expect("second admin")
        .iter()
        .collect();
    assert!(e2.is_empty());

    // WorkerLost DOES re-emit EndProcess for the surviving owner while keeping Timeout!
    let e3: Vec<_> = machine
        .step(LifecycleEvent::WorkerLost)
        .expect("worker lost recovery")
        .iter()
        .collect();
    assert_eq!(e3, [LifecycleEffect::EndProcess]);

    let _ = machine
        .step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle))
        .expect("settle");
    assert_eq!(
        machine.outcome(),
        Some(GuestOutcome::Ended(EndCause::Timeout))
    );
}

#[test]
fn deadline_ends_in_flight_work_and_preserves_an_exit_that_already_committed() {
    let report = make_report(
        1,
        ReportKind::Syscall {
            instruction: 0x401000,
            abi: SyscallAbi::Syscall,
        },
        StopMark::Unmarked,
    );
    let exit = ExitStatus::new(42);
    for (answer_in_flight, native, expected) in [
        (
            false,
            KernelEnd::EndedByHandle,
            GuestOutcome::Ended(EndCause::Timeout),
        ),
        (
            true,
            KernelEnd::EndedByHandle,
            GuestOutcome::Ended(EndCause::Timeout),
        ),
        (true, KernelEnd::Exited(0), GuestOutcome::Exited(exit)),
    ] {
        let mut machine = GuestLifecycle::new();
        let _handoff = machine
            .step(LifecycleEvent::HandoffCompleted {
                process: report.process,
                thread: report.thread,
            })
            .unwrap();
        let _dispatch = machine
            .step(LifecycleEvent::ReportReceived(report))
            .unwrap();
        let disposition = LifecycleEvent::Disposition {
            ticket: report.ticket,
            disposition: Disposition::Exit(exit),
        };
        let late = if answer_in_flight {
            let _answer = machine.step(disposition).unwrap();
            let outcome = if native == KernelEnd::Exited(0) {
                AnswerOutcome::Committed
            } else {
                AnswerOutcome::TicketVoid
            };
            LifecycleEvent::AnswerResult {
                ticket: report.ticket,
                outcome,
            }
        } else {
            disposition
        };

        let end = machine
            .step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))
            .unwrap();
        assert_eq!(
            end.iter().collect::<Vec<_>>(),
            [LifecycleEffect::EndProcess]
        );
        assert!(machine.step(late).unwrap().is_empty());
        let final_effects = machine
            .step(LifecycleEvent::ProcessSettled(native))
            .unwrap();
        assert_eq!(
            final_effects.iter().collect::<Vec<_>>(),
            [
                LifecycleEffect::ReleaseResources,
                LifecycleEffect::ReportOutcome(expected),
            ]
        );
    }
}

#[test]
fn settlement_can_confirm_staged_exit_before_the_worker_reports_its_answer() {
    let mut machine = GuestLifecycle::new();
    let _ = machine
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff");
    let report = make_report(
        1,
        ReportKind::Syscall {
            instruction: 0x401000,
            abi: SyscallAbi::Syscall,
        },
        StopMark::Unmarked,
    );
    let _ = machine
        .step(LifecycleEvent::ReportReceived(report))
        .expect("syscall");

    let mut outside_end = machine;
    let _ = outside_end
        .step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle))
        .expect("the leader sees settlement while the worker runs a handler");
    assert_eq!(
        outside_end.outcome(),
        Some(GuestOutcome::Ended(EndCause::External))
    );
    assert_eq!(outside_end.ticket_work(), None);
    let stop = machine
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("a stop during a delivered report opens the next hold");
    assert!(stop.iter().eq([LifecycleEffect::RequestStop]));

    let ans: Vec<_> = machine
        .step(LifecycleEvent::Disposition {
            ticket: ticket(1),
            disposition: Disposition::Exit(ExitStatus::new(42)),
        })
        .expect("exit disp")
        .iter()
        .collect();
    assert_eq!(
        ans,
        [
            LifecycleEffect::StopReply {
                id: req(1),
                outcome: StopOutcome::Failed(StopFailure::GuestEnding),
            },
            LifecycleEffect::Answer {
                ticket: ticket(1),
                action: AnswerAction::EndThread,
            },
        ]
    );

    let late_stop = machine
        .step(LifecycleEvent::StopRequested(req(2)))
        .expect("exit is staged");
    assert!(late_stop.iter().eq([LifecycleEffect::StopReply {
        id: req(2),
        outcome: StopOutcome::Failed(StopFailure::GuestEnding),
    }]));

    // An earlier fault_stop can return NotFound just as the native exit commits.
    for failed_request in [false, true] {
        let mut machine = machine;
        if failed_request {
            let _ = machine
                .step(LifecycleEvent::StopRequestFailed)
                .expect("stop lost to exit");
        }
        let _ = machine
            .step(LifecycleEvent::ProcessSettled(KernelEnd::Exited(0)))
            .expect("settlement");
        let late = machine
            .step(LifecycleEvent::AnswerResult {
                ticket: ticket(1),
                outcome: AnswerOutcome::Committed,
            })
            .expect("late answer");
        assert!(late.is_empty());
        assert_eq!(
            machine.outcome(),
            Some(GuestOutcome::Exited(ExitStatus::new(42)))
        );
    }
}

#[test]
fn the_worker_records_its_answer_before_classifying_the_next_report() {
    let mut fixture = NativeFixture::started();
    let c1 = fixture.request_stop();
    let marked = fixture.receive_queued_report().expect("stopped report");
    fixture.drive(LifecycleEvent::ReportReceived(marked));
    assert_eq!(held_caller_count(&fixture.lifecycle), 1);

    // Open next_hold while marked report is held.
    let c2 = fixture.request_stop();
    assert_eq!(pending_caller_count(&fixture.lifecycle), 1);

    // Release c1 manually to inspect Answering state before AnswerResult.
    let rel_effects: Vec<_> = fixture
        .lifecycle
        .step(LifecycleEvent::ReleaseStop(c1))
        .expect("release c1")
        .iter()
        .collect();
    assert_eq!(
        rel_effects,
        [LifecycleEffect::Answer {
            ticket: marked.ticket,
            action: AnswerAction::Resume,
        }]
    );
    fixture.held_callers.retain(|&id| id != c1);

    // Kernel executes Resume and IMMEDIATELY queues the marked report for c2.
    let ans_outcome = fixture.kernel_fault_answer(marked.ticket, AnswerAction::Resume);
    assert_eq!(ans_outcome, AnswerOutcome::Committed);
    let next_report = fixture
        .receive_queued_report()
        .expect("ready marked report for next_hold");
    assert_eq!(next_report.mark, StopMark::SatisfiesRequest);

    // Feeding that ready report BEFORE AnswerResult is refused!
    assert_eq!(
        fixture
            .lifecycle
            .step(LifecycleEvent::ReportReceived(next_report)),
        Err(LifecycleError::AnswerInFlight)
    );

    // Synchronous order: AnswerResult first, then the waiting marked report.
    fixture.drive(LifecycleEvent::AnswerResult {
        ticket: marked.ticket,
        outcome: ans_outcome,
    });
    fixture.drive(LifecycleEvent::ReportReceived(next_report));
    assert_eq!(fixture.held_callers, [c2]);
    fixture.drive(LifecycleEvent::ReleaseStop(c2));
    assert!(fixture.held_callers.is_empty());
}

#[test]
fn pending_hold_joining_cancellation_and_empty_drain() {
    let mut machine = GuestLifecycle::new();
    let _ = machine
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff");

    let e1: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("stop 1")
        .iter()
        .collect();
    assert_eq!(e1, [LifecycleEffect::RequestStop]);

    let e2: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(2)))
        .expect("stop 2 joins")
        .iter()
        .collect();
    assert!(e2.is_empty());

    // Cancel both -> empty pending hold stays armed.
    for id in [req(1), req(2)] {
        let c: Vec<_> = machine
            .step(LifecycleEvent::CancelStop(id))
            .expect("cancel")
            .iter()
            .collect();
        assert_eq!(
            c,
            [LifecycleEffect::StopReply {
                id,
                outcome: StopOutcome::Cancelled,
            }]
        );
    }
    assert_eq!(pending_caller_count(&machine), 0);
    assert!(has_pending_stop_request(&machine));

    // Third caller joins empty pending hold without a second RequestStop, then cancels.
    assert!(
        machine
            .step(LifecycleEvent::StopRequested(req(3)))
            .expect("join empty")
            .is_empty()
    );
    let _ = machine
        .step(LifecycleEvent::CancelStop(req(3)))
        .expect("cancel 3");

    // Marked report with zero callers proceeds straight to Answer(Resume).
    let report = make_report(100, ReportKind::Stopped, StopMark::SatisfiesRequest);
    let r: Vec<_> = machine
        .step(LifecycleEvent::ReportReceived(report))
        .expect("marked stopped")
        .iter()
        .collect();
    assert_eq!(
        r,
        [LifecycleEffect::Answer {
            ticket: ticket(100),
            action: AnswerAction::Resume,
        }]
    );
    assert!(!has_pending_stop_request(&machine));
}

#[test]
fn control_drains_held_notices_before_releasing_a_report() {
    let mut state = NativeFixture::started().lifecycle;
    let first = req(1);
    let second = req(2);
    for id in [first, second] {
        let _ = state.step(LifecycleEvent::StopRequested(id)).expect("stop");
    }
    let report = make_report(8, ReportKind::Stopped, StopMark::SatisfiesRequest);
    let held = state
        .step(LifecycleEvent::ReportReceived(report))
        .expect("marked report");
    let mut notices: VecDeque<_> = held.iter().collect();

    let release = LifecycleEvent::ReleaseStop(second);
    let lost = LifecycleEvent::CancelStop(first);
    assert_eq!(state.step_control(release, &notices), Ok(None));
    assert_eq!(
        notices.pop_front(),
        Some(LifecycleEffect::StopReply {
            id: first,
            outcome: StopOutcome::Held(report.ticket),
        })
    );
    assert_eq!(state.step_control(lost, &notices), Ok(None));
    assert!(state.has_held_report());
    assert_eq!(state.ticket_work(), None);

    assert_eq!(
        notices.pop_front(),
        Some(LifecycleEffect::StopReply {
            id: second,
            outcome: StopOutcome::Held(report.ticket),
        })
    );
    let cancelled = state
        .step_control(lost, &notices)
        .expect("lost caller")
        .expect("notices sent");
    assert!(cancelled.is_empty());
    assert!(state.has_held_report());
    let released = state
        .step_control(release, &notices)
        .expect("release")
        .expect("notices sent");
    assert!(released.iter().eq([LifecycleEffect::Answer {
        ticket: report.ticket,
        action: AnswerAction::Resume,
    }]));
}

#[test]
fn disconnect_cancels_pending_callers_and_releases_a_held_event() {
    for kind in [
        ReportKind::Start,
        ReportKind::Fault(sample_fault(Some(0x1000))),
    ] {
        let mut state = NativeFixture::started().lifecycle;
        let _ = state
            .step(LifecycleEvent::StopRequested(req(1)))
            .expect("first stop");
        let _ = state
            .step(LifecycleEvent::StopRequested(req(2)))
            .expect("joining stop");
        let report = make_report(8, kind, StopMark::SatisfiesRequest);

        let mut pending = state;
        let cancelled = pending
            .step(LifecycleEvent::CancelAllStops)
            .expect("peer lost before report");
        assert!(
            cancelled
                .iter()
                .eq([req(1), req(2)].map(|id| LifecycleEffect::StopReply {
                    id,
                    outcome: StopOutcome::Cancelled,
                }))
        );
        assert_eq!(pending.pending_stop_thread(), Some(thread(20)));
        assert_eq!(pending_caller_count(&pending), 0);

        let direct = pending
            .step(LifecycleEvent::ReportReceived(report))
            .expect("empty marked report");
        let _ = state
            .step(LifecycleEvent::ReportReceived(report))
            .expect("held marked report");
        let _ = state
            .step(LifecycleEvent::StopRequested(req(3)))
            .expect("next stop");
        let released = state
            .step(LifecycleEvent::CancelAllStops)
            .expect("peer lost while held");
        assert!(
            released
                .iter()
                .eq(core::iter::once(LifecycleEffect::StopReply {
                    id: req(3),
                    outcome: StopOutcome::Cancelled,
                })
                .chain(direct.iter()))
        );
        assert!(!state.has_held_report());
    }
}

#[test]
fn resume_answer_can_arm_and_cancel_the_next_hold() {
    let mut state = NativeFixture::started().lifecycle;
    let _ = state
        .step(LifecycleEvent::ReportReceived(make_report(
            1,
            ReportKind::Start,
            StopMark::Unmarked,
        )))
        .expect("older start report");
    let _ = state
        .step(LifecycleEvent::Disposition {
            ticket: ticket(1),
            disposition: Disposition::Resume,
        })
        .expect("answering resume");

    let requested = state
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("stop during answer");
    assert!(requested.iter().eq([LifecycleEffect::RequestStop]));
    assert_eq!(
        state.step(LifecycleEvent::ReleaseStop(req(1))),
        Err(LifecycleError::NotYetHeld(req(1)))
    );
    let cancelled = state
        .step(LifecycleEvent::CancelStop(req(1)))
        .expect("cancel during answer");
    assert!(cancelled.iter().eq([LifecycleEffect::StopReply {
        id: req(1),
        outcome: StopOutcome::Cancelled
    }]));
    assert!(
        state
            .step(LifecycleEvent::StopRequested(req(2)))
            .expect("join while answering")
            .is_empty()
    );

    let failed = state
        .step(LifecycleEvent::StopRequestFailed)
        .expect("target ended during answer");
    assert!(failed.iter().eq([LifecycleEffect::StopReply {
        id: req(2),
        outcome: StopOutcome::Failed(StopFailure::GuestEnding)
    }]));
    let ending = state
        .step(LifecycleEvent::StopRequested(req(3)))
        .expect("late stop while ending");
    assert!(ending.iter().eq([LifecycleEffect::StopReply {
        id: req(3),
        outcome: StopOutcome::Failed(StopFailure::GuestEnding)
    }]));
    assert_eq!(state.ticket_work(), None);
}

#[test]
fn marked_report_holds_each_underlying_event_until_all_callers_release() {
    let cases = [
        (
            ReportKind::Start,
            LifecycleEffect::DispatchEvent {
                ticket: ticket(50),
                event: DispatchableEvent::Start,
            },
        ),
        (
            ReportKind::Syscall {
                instruction: 0x401200,
                abi: SyscallAbi::Syscall,
            },
            LifecycleEffect::DispatchEvent {
                ticket: ticket(50),
                event: DispatchableEvent::Syscall {
                    instruction: 0x401200,
                    abi: SyscallAbi::Syscall,
                },
            },
        ),
        (
            ReportKind::Stopped,
            LifecycleEffect::Answer {
                ticket: ticket(50),
                action: AnswerAction::Resume,
            },
        ),
        (
            ReportKind::Fault(sample_fault(Some(0x1000))),
            LifecycleEffect::EndProcess,
        ),
    ];

    for (kind, expected_after_release) in cases {
        let mut machine = GuestLifecycle::new();
        let _ = machine
            .step(LifecycleEvent::HandoffCompleted {
                process: process(10),
                thread: thread(20),
            })
            .expect("handoff");
        let _ = machine
            .step(LifecycleEvent::StopRequested(req(1)))
            .expect("stop 1");
        let _ = machine
            .step(LifecycleEvent::StopRequested(req(2)))
            .expect("stop 2");

        let marked = make_report(50, kind, StopMark::SatisfiesRequest);
        let held: Vec<_> = machine
            .step(LifecycleEvent::ReportReceived(marked))
            .expect("marked")
            .iter()
            .collect();
        assert_eq!(
            held,
            [
                LifecycleEffect::StopReply {
                    id: req(1),
                    outcome: StopOutcome::Held(ticket(50)),
                },
                LifecycleEffect::StopReply {
                    id: req(2),
                    outcome: StopOutcome::Held(ticket(50)),
                },
            ]
        );
        assert!(
            machine
                .step(LifecycleEvent::ReleaseStop(req(1)))
                .expect("rel 1")
                .is_empty()
        );
        let released: Vec<_> = machine
            .step(LifecycleEvent::CancelStop(req(2)))
            .expect("cancel 2 while held")
            .iter()
            .collect();
        assert_eq!(released, [expected_after_release]);
        assert_eq!(held_caller_count(&machine), 0);
    }
}

#[test]
fn older_queued_report_two_callers_held_fault_and_port_closure() {
    // 1. Older unmarked report queued BEFORE two callers request stop; older report
    //    runs and resumes, then the marked report arrives for both callers.
    let mut fixture = NativeFixture::started();
    assert!(fixture.queue_guest_event(ReportKind::Syscall {
        instruction: 0x401000,
        abi: SyscallAbi::Syscall,
    }));
    let c1 = fixture.request_stop();
    let c2 = fixture.request_stop();
    assert_eq!(pending_caller_count(&fixture.lifecycle), 2);

    // Receive and drive the older unmarked report -> runs handler, resumes, kernel
    // immediately queues marked Stopped report!
    let older = fixture.receive_queued_report().expect("older report");
    assert_eq!(older.mark, StopMark::Unmarked);
    fixture.drive(LifecycleEvent::ReportReceived(older));
    assert_eq!(pending_caller_count(&fixture.lifecycle), 2);

    // Now receive the marked report -> holds for both c1 and c2.
    let marked = fixture.receive_queued_report().expect("marked report");
    assert_eq!(marked.mark, StopMark::SatisfiesRequest);
    fixture.drive(LifecycleEvent::ReportReceived(marked));
    assert_eq!(fixture.held_callers, [c1, c2]);

    fixture.drive(LifecycleEvent::ReleaseStop(c1));
    assert_eq!(fixture.held_callers, [c2]);
    fixture.drive(LifecycleEvent::ReleaseStop(c2));
    assert!(fixture.held_callers.is_empty());

    // 2. Held fault: two callers hold a marked fault, a third opens next_hold;
    //    when holders release, fault ends the process and fails next_hold!
    let c3 = fixture.request_stop();
    let c4 = fixture.request_stop();
    // Replace queued Stopped with a marked Fault (as if fault arrived while request armed).
    let fault = sample_fault(Some(0x2000));
    fixture.thread = KernelThread::Queued(make_report(
        90,
        ReportKind::Fault(fault),
        StopMark::SatisfiesRequest,
    ));
    let marked_fault = fixture.receive_queued_report().expect("marked fault");
    fixture.drive(LifecycleEvent::ReportReceived(marked_fault));
    let c5 = fixture.request_stop(); // opens next_hold
    assert_eq!(fixture.held_callers, [c3, c4]);
    assert_eq!(fixture.pending_callers, [c5]);

    fixture.drive(LifecycleEvent::ReleaseStop(c3));
    assert_eq!(fixture.end_process_calls, 0);
    fixture.drive(LifecycleEvent::ReleaseStop(c4));
    assert_eq!(fixture.end_process_calls, 1);
    assert!(fixture.pending_callers.is_empty());
    fixture.deliver_settlement();
    assert_eq!(
        fixture.lifecycle.outcome(),
        Some(GuestOutcome::Faulted {
            fault,
            source: FaultSource::Reported,
        })
    );
    fixture.assert_clean_end();

    // 3. Port closure while report is held revokes hold and settles as PortClosed.
    let mut closed = NativeFixture::started();
    let _h1 = closed.request_stop();
    let rep = closed.receive_queued_report().expect("stopped");
    closed.drive(LifecycleEvent::ReportReceived(rep));
    let _h2 = closed.request_stop();
    closed.close_port();
    closed.drive(LifecycleEvent::PortClosed);
    assert!(closed.held_callers.is_empty());
    assert!(closed.pending_callers.is_empty());
    assert!(!closed.lifecycle.is_settled());
    closed.deliver_settlement();
    assert_eq!(closed.lifecycle.outcome(), Some(GuestOutcome::PortClosed));
    closed.assert_clean_end();
}

#[test]
fn staged_exit_confirmation_and_admin_race_table() {
    assert_eq!(ExitStatus::from_linux_code(0x1234), ExitStatus::new(0x34));
    assert_eq!(ExitStatus::from_linux_code(-1), ExitStatus::new(0xff));

    let fault = sample_fault(Some(0x2000));
    let exit_fault = ExitFault {
        address: fault.address,
        instruction: fault.instruction,
        detail: fault.detail,
        class: fault.class,
        cause: fault.cause,
        access: fault.access,
    };

    for (answer_outcome, admin_after_commit, kernel_end, expected) in [
        (
            AnswerOutcome::Committed,
            None,
            KernelEnd::from(ExitInfo::Exited(0)),
            GuestOutcome::Exited(ExitStatus::new(42)),
        ),
        (
            AnswerOutcome::Committed,
            Some(AdminEndCause::Timeout),
            KernelEnd::from(ExitInfo::Exited(0)),
            GuestOutcome::Exited(ExitStatus::new(42)),
        ),
        (
            AnswerOutcome::Committed,
            Some(AdminEndCause::Timeout),
            KernelEnd::from(ExitInfo::Ended),
            GuestOutcome::Ended(EndCause::Timeout),
        ),
        (
            AnswerOutcome::Committed,
            None,
            KernelEnd::from(ExitInfo::Exited(9)),
            GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(9)),
        ),
        (
            AnswerOutcome::Committed,
            None,
            KernelEnd::from(ExitInfo::Faulted(exit_fault)),
            GuestOutcome::Faulted {
                fault,
                source: FaultSource::KernelReturn,
            },
        ),
        (
            AnswerOutcome::Committed,
            None,
            KernelEnd::from(ExitInfo::Ended),
            GuestOutcome::Ended(EndCause::External),
        ),
        (
            AnswerOutcome::Committed,
            None,
            KernelEnd::from(ExitInfo::JobEnded),
            GuestOutcome::Ended(EndCause::Job),
        ),
        (
            AnswerOutcome::Committed,
            None,
            KernelEnd::from(ExitInfo::FaultPortClosed),
            GuestOutcome::PortClosed,
        ),
        (
            AnswerOutcome::TicketVoid,
            None,
            KernelEnd::from(ExitInfo::Exited(0)),
            GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(0)),
        ),
    ] {
        let mut machine = GuestLifecycle::new();
        let _ = machine
            .step(LifecycleEvent::HandoffCompleted {
                process: process(10),
                thread: thread(20),
            })
            .expect("handoff");
        // Queue a pending hold that stays open across an unmarked syscall.
        let _ = machine
            .step(LifecycleEvent::StopRequested(req(99)))
            .expect("pending hold");
        let _ = machine
            .step(LifecycleEvent::ReportReceived(make_report(
                1,
                ReportKind::Syscall {
                    instruction: 0x401000,
                    abi: SyscallAbi::Syscall,
                },
                StopMark::Unmarked,
            )))
            .expect("syscall");

        let disp: Vec<_> = machine
            .step(LifecycleEvent::Disposition {
                ticket: ticket(1),
                disposition: Disposition::Exit(ExitStatus::new(42)),
            })
            .expect("exit")
            .iter()
            .collect();
        assert_eq!(
            disp,
            [
                LifecycleEffect::StopReply {
                    id: req(99),
                    outcome: StopOutcome::Failed(StopFailure::GuestEnding),
                },
                LifecycleEffect::Answer {
                    ticket: ticket(1),
                    action: AnswerAction::EndThread,
                },
            ]
        );
        let _ = machine
            .step(LifecycleEvent::AnswerResult {
                ticket: ticket(1),
                outcome: answer_outcome,
            })
            .expect("answer result");
        if let Some(cause) = admin_after_commit {
            let _ = machine
                .step(LifecycleEvent::AdminEnd(cause))
                .expect("admin race");
        }
        let _ = machine
            .step(LifecycleEvent::ProcessSettled(kernel_end))
            .expect("settled");
        assert_eq!(machine.outcome(), Some(expected));
    }
}

#[test]
fn label_mismatch_target_ended_and_ticket_void_paths() {
    // Label mismatch ends process and settles as LabelMismatch.
    let mut mismatch = NativeFixture::started();
    let _ = mismatch.request_stop();
    let bad = DeliveredReport {
        ticket: ticket(5),
        process: process(999),
        thread: thread(20),
        kind: ReportKind::Start,
        mark: StopMark::Unmarked,
    };
    mismatch.drive(LifecycleEvent::ReportReceived(bad));
    assert_eq!(mismatch.end_process_calls, 1);
    mismatch.deliver_settlement();
    assert_eq!(
        mismatch.lifecycle.outcome(),
        Some(GuestOutcome::TransportFailed(
            TransportFailure::LabelMismatch
        ))
    );
    mismatch.assert_clean_end();

    // TargetEnded during handler transitions to Ending without answering ticket.
    let mut target_ended = NativeFixture::started();
    target_ended.next_handler = HandlerReply::TargetEnded;
    assert!(target_ended.queue_guest_event(ReportKind::Start));
    let start_rep = target_ended.receive_queued_report().expect("start");
    target_ended.drive(LifecycleEvent::ReportReceived(start_rep));
    assert!(target_ended.answered_tickets.is_empty());
    target_ended.deliver_settlement();
    assert_eq!(
        target_ended.lifecycle.outcome(),
        Some(GuestOutcome::Ended(EndCause::External))
    );
    target_ended.assert_clean_end();

    // TicketVoid during handler transitions to Ending without answering ticket.
    let mut voided = NativeFixture::started();
    voided.next_handler = HandlerReply::TicketVoid;
    assert!(voided.queue_guest_event(ReportKind::Start));
    let start_rep = voided.receive_queued_report().expect("start");
    voided.drive(LifecycleEvent::ReportReceived(start_rep));
    assert!(voided.answered_tickets.is_empty());
    voided.deliver_settlement();
    assert_eq!(
        voided.lifecycle.outcome(),
        Some(GuestOutcome::Ended(EndCause::External))
    );
    voided.assert_clean_end();

    // LedgerBroken -> Disposition::Abort DOES emit EndProcess to end a live
    // parked guest (unlike TargetEnded, which waits passively for settlement).
    let mut broken = NativeFixture::started();
    broken.next_handler = HandlerReply::Disposition(Disposition::Abort);
    assert!(broken.queue_guest_event(ReportKind::Syscall {
        instruction: 0x401000,
        abi: SyscallAbi::Syscall,
    }));
    let rep = broken.receive_queued_report().expect("syscall");
    broken.drive(LifecycleEvent::ReportReceived(rep));
    assert_eq!(broken.end_process_calls, 1);
    assert!(broken.settlement_ready);
    broken.deliver_settlement();
    assert_eq!(
        broken.lifecycle.outcome(),
        Some(GuestOutcome::TransportFailed(
            TransportFailure::HandlerAbort
        ))
    );
    broken.assert_clean_end();
}

#[test]
fn worker_lost_between_native_answer_and_its_result() {
    // 1. Native action 3 committed exit 42, then worker dies before feeding
    //    AnswerResult. Control thread sends EndProcess (idempotent), and native
    //    reason 1 code 0 still confirms Exited(42).
    let mut committed = GuestLifecycle::new();
    let _ = committed
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff");
    let _ = committed
        .step(LifecycleEvent::ReportReceived(make_report(
            1,
            ReportKind::Syscall {
                instruction: 0x401000,
                abi: SyscallAbi::Syscall,
            },
            StopMark::Unmarked,
        )))
        .expect("syscall");
    let ans: Vec<_> = committed
        .step(LifecycleEvent::Disposition {
            ticket: ticket(1),
            disposition: Disposition::Exit(ExitStatus::new(42)),
        })
        .expect("exit disp")
        .iter()
        .collect();
    assert_eq!(
        ans,
        [LifecycleEffect::Answer {
            ticket: ticket(1),
            action: AnswerAction::EndThread,
        }]
    );

    // Worker is lost BEFORE feeding AnswerResult.
    let lost_effects: Vec<_> = committed
        .step(LifecycleEvent::WorkerLost)
        .expect("worker lost")
        .iter()
        .collect();
    assert_eq!(lost_effects, [LifecycleEffect::EndProcess]);
    assert!(!committed.is_settled());

    // Kernel settled with reason 1 code 0 (action 3 won).
    let final_effects: Vec<_> = committed
        .step(LifecycleEvent::ProcessSettled(KernelEnd::Exited(0)))
        .expect("settle")
        .iter()
        .collect();
    assert_eq!(
        final_effects,
        [
            LifecycleEffect::ReleaseResources,
            LifecycleEffect::ReportOutcome(GuestOutcome::Exited(ExitStatus::new(42))),
        ]
    );

    // 2. Worker dies BEFORE native action 3 executes; control thread's
    //    EndProcess wins with EndedByHandle -> WorkerLost (not Exited(42)).
    let mut not_committed = GuestLifecycle::new();
    let _ = not_committed
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff");
    let _ = not_committed
        .step(LifecycleEvent::ReportReceived(make_report(
            2,
            ReportKind::Syscall {
                instruction: 0x401000,
                abi: SyscallAbi::Syscall,
            },
            StopMark::Unmarked,
        )))
        .expect("syscall");
    let _ = not_committed
        .step(LifecycleEvent::Disposition {
            ticket: ticket(2),
            disposition: Disposition::Exit(ExitStatus::new(42)),
        })
        .expect("exit disp");
    let _ = not_committed
        .step(LifecycleEvent::WorkerLost)
        .expect("worker lost");
    let _ = not_committed
        .step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle))
        .expect("settle");
    assert_eq!(
        not_committed.outcome(),
        Some(GuestOutcome::TransportFailed(TransportFailure::WorkerLost))
    );

    // 3. Worker dies during Answering(Resume): native Exited(0) is STILL
    //    UnexpectedNativeExit(0) because EndThread was never attempted.
    let mut resuming = GuestLifecycle::new();
    let _ = resuming
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff");
    let _ = resuming
        .step(LifecycleEvent::ReportReceived(make_report(
            3,
            ReportKind::Start,
            StopMark::Unmarked,
        )))
        .expect("start");
    let _ = resuming
        .step(LifecycleEvent::Disposition {
            ticket: ticket(3),
            disposition: Disposition::Resume,
        })
        .expect("resume");
    let _ = resuming
        .step(LifecycleEvent::WorkerLost)
        .expect("worker lost");
    let _ = resuming
        .step(LifecycleEvent::ProcessSettled(KernelEnd::Exited(0)))
        .expect("settle");
    assert_eq!(
        resuming.outcome(),
        Some(GuestOutcome::TransportFailed(
            TransportFailure::UnexpectedNativeExit(0)
        ))
    );
}

#[test]
fn launcher_lost_finalizes_immediately_preserves_first_cause_and_refuses_late_handoff() {
    // 1. Direct LauncherLost before handoff finalizes immediately with
    //    TransportFailure::LauncherLost and zero EndProcess calls.
    let mut direct = GuestLifecycle::new();
    let e: Vec<_> = direct
        .step(LifecycleEvent::LauncherLost)
        .expect("launcher lost")
        .iter()
        .collect();
    assert_eq!(
        e,
        [
            LifecycleEffect::ReleaseResources,
            LifecycleEffect::ReportOutcome(GuestOutcome::TransportFailed(
                TransportFailure::LauncherLost,
            )),
        ]
    );
    assert!(direct.is_settled());

    // Any late handoff event after LauncherLost is refused.
    assert_eq!(
        direct.step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        }),
        Err(LifecycleError::UnexpectedHandoff)
    );
    assert_eq!(
        direct.step(LifecycleEvent::HandoffIncomplete(GuestPresence::NoGuest)),
        Err(LifecycleError::UnexpectedHandoff)
    );
    assert_eq!(
        direct.step(LifecycleEvent::HandoffIncomplete(
            GuestPresence::GuestExists
        )),
        Err(LifecycleError::UnexpectedHandoff)
    );
    assert_eq!(
        direct.step(LifecycleEvent::NoGuestToSettle),
        Err(LifecycleError::UnexpectedHandoff)
    );
    assert_eq!(
        direct.step(LifecycleEvent::LauncherLost),
        Err(LifecycleError::UnexpectedHandoff)
    );

    // 2. Pre-handoff Timeout followed by LauncherLost finalizes immediately
    //    and preserves Timeout as the first cause.
    let mut timed_out = GuestLifecycle::new();
    let e1: Vec<_> = timed_out
        .step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))
        .expect("timeout")
        .iter()
        .collect();
    assert!(e1.is_empty());
    assert!(!timed_out.is_settled());

    let e2: Vec<_> = timed_out
        .step(LifecycleEvent::LauncherLost)
        .expect("launcher lost after timeout")
        .iter()
        .collect();
    assert_eq!(
        e2,
        [
            LifecycleEffect::ReleaseResources,
            LifecycleEffect::ReportOutcome(GuestOutcome::Ended(EndCause::Timeout)),
        ]
    );
    assert_eq!(
        timed_out.step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        }),
        Err(LifecycleError::UnexpectedHandoff)
    );

    // 3. Pre-handoff WorkerLost followed by LauncherLost preserves WorkerLost.
    let mut worker_then_launcher = GuestLifecycle::new();
    assert!(
        worker_then_launcher
            .step(LifecycleEvent::WorkerLost)
            .expect("worker lost")
            .is_empty()
    );
    let e3: Vec<_> = worker_then_launcher
        .step(LifecycleEvent::LauncherLost)
        .expect("launcher lost")
        .iter()
        .collect();
    assert_eq!(
        e3,
        [
            LifecycleEffect::ReleaseResources,
            LifecycleEffect::ReportOutcome(GuestOutcome::TransportFailed(
                TransportFailure::WorkerLost,
            )),
        ]
    );

    // 4. LauncherLost is rejected once handoff completed or GuestExists was confirmed.
    let mut active = GuestLifecycle::new();
    let _ = active
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff");
    assert_eq!(
        active.step(LifecycleEvent::LauncherLost),
        Err(LifecycleError::UnexpectedHandoff)
    );

    let mut confirmed = GuestLifecycle::new();
    let _ = confirmed
        .step(LifecycleEvent::HandoffIncomplete(
            GuestPresence::GuestExists,
        ))
        .expect("guest exists");
    assert_eq!(
        confirmed.step(LifecycleEvent::LauncherLost),
        Err(LifecycleError::UnexpectedHandoff)
    );
}

#[test]
fn worker_lost_after_marked_report_still_delivers_first_reply_then_revocation() {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum CallerNotice {
        FirstReply(StopOutcome),
        Revoked(StopFailure),
    }

    struct ControlOwner {
        machine: GuestLifecycle,
        notices: BTreeMap<RequestId, Vec<CallerNotice>>,
        end_process_calls: usize,
        worker_effects: Vec<LifecycleEffect>,
        final_outcomes: Vec<GuestOutcome>,
    }

    impl ControlOwner {
        fn new() -> Self {
            Self {
                machine: GuestLifecycle::new(),
                notices: BTreeMap::new(),
                end_process_calls: 0,
                worker_effects: Vec::new(),
                final_outcomes: Vec::new(),
            }
        }

        fn step(&mut self, event: LifecycleEvent) {
            let batch = self.machine.step(event).expect("control step");
            let mut saw_worker = false;
            for effect in batch.iter() {
                match effect {
                    LifecycleEffect::StopReply { id, outcome } => {
                        assert!(!saw_worker, "control effect after worker effect");
                        self.notices
                            .entry(id)
                            .or_default()
                            .push(CallerNotice::FirstReply(outcome));
                    }
                    LifecycleEffect::HoldRevoked { id, reason } => {
                        assert!(!saw_worker, "control effect after worker effect");
                        self.notices
                            .entry(id)
                            .or_default()
                            .push(CallerNotice::Revoked(reason));
                    }
                    LifecycleEffect::EndProcess => {
                        assert!(!saw_worker, "control effect after worker effect");
                        self.end_process_calls += 1;
                    }
                    LifecycleEffect::ReleaseResources => {
                        assert!(!saw_worker, "control effect after worker effect");
                    }
                    LifecycleEffect::ReportOutcome(outcome) => {
                        assert!(!saw_worker, "control effect after worker effect");
                        self.final_outcomes.push(outcome);
                    }
                    LifecycleEffect::RequestStop
                    | LifecycleEffect::DispatchEvent { .. }
                    | LifecycleEffect::Answer { .. } => {
                        assert!(!saw_worker, "multiple worker effects in one batch");
                        saw_worker = true;
                        self.worker_effects.push(effect);
                    }
                }
            }
        }
    }

    // Control thread owns GuestLifecycle and delivers every control-thread
    // effect in each step batch itself before delegating worker work.
    let mut owner = ControlOwner::new();
    owner.step(LifecycleEvent::HandoffCompleted {
        process: process(10),
        thread: thread(20),
    });

    // Three stop callers join the same pending hold.
    for id in [req(1), req(2), req(3)] {
        owner.step(LifecycleEvent::StopRequested(id));
    }
    assert_eq!(owner.worker_effects, [LifecycleEffect::RequestStop]);
    owner.worker_effects.clear();

    // Marked report arrives: control thread classifies it and delivers all
    // three Held replies immediately (zero worker effects in this batch).
    owner.step(LifecycleEvent::ReportReceived(make_report(
        55,
        ReportKind::Syscall {
            instruction: 0x401000,
            abi: SyscallAbi::Syscall,
        },
        StopMark::SatisfiesRequest,
    )));
    assert!(owner.worker_effects.is_empty());

    // Worker dies immediately after the marked-report classification step.
    owner.step(LifecycleEvent::WorkerLost);
    assert_eq!(owner.end_process_calls, 1);
    assert!(owner.worker_effects.is_empty());

    owner.step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle));
    assert_eq!(
        owner.final_outcomes,
        [GuestOutcome::TransportFailed(TransportFailure::WorkerLost)]
    );

    // Every accepted caller received its first Held reply and then its
    // HoldRevoked notice, once each, in order.
    for id in [req(1), req(2), req(3)] {
        assert_eq!(
            owner.notices.get(&id).map(Vec::as_slice),
            Some(
                &[
                    CallerNotice::FirstReply(StopOutcome::Held(ticket(55))),
                    CallerNotice::Revoked(StopFailure::WorkerLost),
                ][..]
            ),
            "caller {id:?} notice sequence"
        );
    }
}

#[test]
fn bounded_callers_and_contract_errors() {
    let mut machine = GuestLifecycle::new();
    let _ = machine
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff");

    for index in 0..MAX_STOP_CALLERS {
        let id = req(u64::try_from(index + 1).expect("u64"));
        let effects = machine
            .step(LifecycleEvent::StopRequested(id))
            .expect("within capacity");
        assert_eq!(effects.len(), usize::from(index == 0));
    }

    assert_eq!(
        machine.step(LifecycleEvent::StopRequested(req(1))),
        Err(LifecycleError::DuplicateRequestId(req(1)))
    );
    assert_eq!(
        machine.step(LifecycleEvent::ReleaseStop(req(1))),
        Err(LifecycleError::NotYetHeld(req(1)))
    );

    let overflow: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(999)))
        .expect("overflow")
        .iter()
        .collect();
    assert_eq!(
        overflow,
        [LifecycleEffect::StopReply {
            id: req(999),
            outcome: StopOutcome::Failed(StopFailure::CapacityReached),
        }]
    );
    assert_eq!(
        machine.step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        }),
        Err(LifecycleError::UnexpectedHandoff)
    );
    assert_eq!(
        machine.step(LifecycleEvent::NoGuestToSettle),
        Err(LifecycleError::UnexpectedHandoff)
    );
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

#[test]
fn random_native_fixture_preserves_all_lifecycle_promises() {
    const SEEDS: [u64; 12] = [
        1,
        2,
        3,
        7,
        19,
        42,
        101,
        255,
        1024,
        9999,
        0xdead_beef,
        0xcafe_babe,
    ];
    let runs_per_seed: u64 = if cfg!(miri) { 4 } else { 40 };

    let mut saw_normal_exit = 0usize;
    let mut saw_reported_fault = 0usize;
    let mut saw_port_closed = 0usize;
    let mut saw_pre_handoff_settle = 0usize;

    for seed in SEEDS {
        for run in 0..runs_per_seed {
            let mut rng = Rng::new(seed.wrapping_mul(6364_1362_2384_6793) ^ (run + 1));
            let presence = if rng.next_usize(10) != 0 {
                GuestPresence::GuestExists
            } else {
                GuestPresence::NoGuest
            };
            let guest_exists = matches!(presence, GuestPresence::GuestExists);
            let mut fixture = NativeFixture::new(presence);

            if rng.next_usize(3) == 0 {
                let _ = fixture.request_stop();
            }

            // Handoff phase: normal completion, incomplete handoff, launcher
            // death before handoff, or early timeout/worker loss while creation
            // is still open.
            match rng.next_usize(11) {
                0 => {
                    fixture.drive(LifecycleEvent::HandoffIncomplete(presence));
                    if guest_exists {
                        saw_pre_handoff_settle += 1;
                    }
                }
                1 => {
                    if rng.next_usize(2) == 0 {
                        fixture.drive(LifecycleEvent::WorkerLost);
                    } else {
                        fixture.drive(LifecycleEvent::AdminEnd(AdminEndCause::Timeout));
                    }
                    assert_eq!(
                        fixture.end_process_calls, 0,
                        "no EndProcess while creation is still open"
                    );
                    if rng.next_usize(3) == 0 {
                        fixture.drive(LifecycleEvent::LauncherLost);
                    } else {
                        fixture.drive(LifecycleEvent::HandoffIncomplete(presence));
                        if guest_exists {
                            assert_eq!(fixture.end_process_calls, 1);
                            saw_pre_handoff_settle += 1;
                        }
                    }
                }
                2 => {
                    fixture.drive(LifecycleEvent::LauncherLost);
                }
                _ if guest_exists => {
                    fixture.complete_handoff();
                    let _ = fixture.queue_guest_event(ReportKind::Start);
                }
                _ => {
                    fixture.drive(LifecycleEvent::HandoffIncomplete(GuestPresence::NoGuest));
                }
            }

            for _ in 0..60 {
                if fixture.lifecycle.is_settled() {
                    break;
                }

                match rng.next_usize(13) {
                    // Stop request (including bursts beyond MAX_STOP_CALLERS).
                    0..=2 => {
                        let _ = fixture.request_stop();
                    }
                    // Cancel a pending, held, or unknown caller.
                    3 => {
                        if !fixture.pending_callers.is_empty() && rng.next_usize(2) == 0 {
                            let idx = rng.next_usize(fixture.pending_callers.len());
                            let id = fixture.pending_callers[idx];
                            fixture.drive(LifecycleEvent::CancelStop(id));
                        } else if !fixture.held_callers.is_empty() {
                            let idx = rng.next_usize(fixture.held_callers.len());
                            let id = fixture.held_callers[idx];
                            fixture.drive(LifecycleEvent::CancelStop(id));
                        } else {
                            fixture.drive(LifecycleEvent::CancelStop(req(999_999)));
                        }
                    }
                    // Release a held caller.
                    4..=5 if !fixture.held_callers.is_empty() => {
                        let idx = rng.next_usize(fixture.held_callers.len());
                        let id = fixture.held_callers[idx];
                        fixture.drive(LifecycleEvent::ReleaseStop(id));
                    }
                    // Guest produces a new kernel event into the fault port if Running.
                    6..=7 if matches!(fixture.thread, KernelThread::Running) => {
                        let kind = if rng.next_usize(9) == 0 {
                            ReportKind::Fault(sample_fault(Some(0x3000)))
                        } else {
                            ReportKind::Syscall {
                                instruction: 0x401000,
                                abi: SyscallAbi::Syscall,
                            }
                        };
                        let _ = fixture.queue_guest_event(kind);
                    }
                    // Worker receives a queued report from the kernel fault port.
                    8..=10
                        if fixture.handoff_done
                            && matches!(fixture.thread, KernelThread::Queued(_)) =>
                    {
                        fixture.next_handler = match rng.next_usize(11) {
                            0 => HandlerReply::Disposition(Disposition::Exit(ExitStatus::new(
                                u8::try_from(rng.next_usize(256)).expect("u8"),
                            ))),
                            1 => HandlerReply::Disposition(Disposition::Abort),
                            2 => HandlerReply::TicketVoid,
                            3 => HandlerReply::TargetEnded,
                            4 => HandlerReply::RejectAnswer,
                            _ => HandlerReply::Disposition(Disposition::Resume),
                        };
                        if let Some(report) = fixture.receive_queued_report() {
                            fixture.drive(LifecycleEvent::ReportReceived(report));
                        }
                    }
                    // Administrative end, worker loss, or port closure.
                    11 => match rng.next_usize(4) {
                        0 => fixture.drive(LifecycleEvent::AdminEnd(AdminEndCause::Timeout)),
                        1 => fixture.drive(LifecycleEvent::AdminEnd(AdminEndCause::Cancelled)),
                        2 => fixture.drive(LifecycleEvent::WorkerLost),
                        _ => {
                            fixture.close_port();
                            fixture.drive(LifecycleEvent::PortClosed);
                        }
                    },
                    // Deliver settlement if ready in the kernel.
                    _ if fixture.settlement_ready && !fixture.settlement_observed => {
                        fixture.deliver_settlement();
                    }
                    _ => {}
                }
            }

            if !fixture.lifecycle.is_settled() {
                if fixture.expected_cause.is_some() {
                    // Any preceding terminal operation MUST already have a
                    // live route to settlement without test-forced teardown.
                    assert!(
                        fixture.settlement_ready,
                        "terminal cause {:?} has no route to settlement",
                        fixture.expected_cause
                    );
                } else {
                    // Guest stayed live across all random steps; end cleanly.
                    fixture.kernel_end_process(KernelEnd::EndedByHandle);
                }
                if !fixture.settlement_observed {
                    fixture.deliver_settlement();
                }
            }

            // Post-settlement stop still gets exactly one Failed(AlreadySettled) reply.
            let _ = fixture.request_stop();
            fixture.assert_clean_end();

            match fixture.lifecycle.outcome() {
                Some(GuestOutcome::Exited(_)) => saw_normal_exit += 1,
                Some(GuestOutcome::Faulted {
                    source: FaultSource::Reported,
                    ..
                }) => saw_reported_fault += 1,
                Some(GuestOutcome::PortClosed) => saw_port_closed += 1,
                _ => {}
            }
        }
    }

    if !cfg!(miri) {
        assert!(saw_normal_exit > 0, "random runs must cover normal exit");
        assert!(
            saw_reported_fault > 0,
            "random runs must cover reported faults"
        );
        assert!(saw_port_closed > 0, "random runs must cover port closure");
        assert!(
            saw_pre_handoff_settle > 0,
            "random runs must cover pre-handoff guest settlement"
        );
    }
}
