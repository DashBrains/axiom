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

fn active_machine() -> GuestLifecycle {
    let mut machine = GuestLifecycle::new();
    let effects = machine
        .step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        })
        .expect("handoff succeeds");
    let list: Vec<_> = effects.iter().collect();
    assert_eq!(list, [LifecycleEffect::BeginPollingPort]);
    machine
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
    assert_eq!(decoded.process, process(10));
    assert_eq!(decoded.thread, thread(20));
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
    let fault = DeliveredReport::from_abi(&fault_raw).expect("valid fault report");
    assert_eq!(fault.mark, StopMark::Unmarked);
    assert_eq!(
        fault.kind,
        ReportKind::Fault(FaultDetails {
            address: Some(0xdead_beef),
            instruction: 0x401000,
            detail: SYSCALL_INSTRUCTION,
            class: 1,
            cause: 2,
            access: 2,
        })
    );

    let int80_raw = FaultReport {
        detail: SYSCALL_INT80,
        ..base
    };
    assert_eq!(
        DeliveredReport::from_abi(&int80_raw).expect("int80").kind,
        ReportKind::Syscall {
            instruction: 0x401000,
            abi: SyscallAbi::Int80,
        }
    );

    let start_raw = FaultReport {
        event: EVENT_START,
        ..base
    };
    assert_eq!(
        DeliveredReport::from_abi(&start_raw).expect("start").kind,
        ReportKind::Start
    );

    let stopped_raw = FaultReport {
        event: EVENT_STOPPED,
        ..base
    };
    assert_eq!(
        DeliveredReport::from_abi(&stopped_raw)
            .expect("stopped")
            .kind,
        ReportKind::Stopped
    );

    let bad_cases = [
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
    ];

    for (raw, expected) in bad_cases {
        assert_eq!(DeliveredReport::from_abi(&raw), Err(expected));
    }
}

#[test]
fn pre_handoff_events_and_failures() {
    // Stop before handoff fails immediately with BeforeHandoff.
    let mut machine = GuestLifecycle::new();
    let effects: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("stop before handoff")
        .iter()
        .collect();
    assert_eq!(
        effects,
        [LifecycleEffect::StopReply {
            id: req(1),
            outcome: StopOutcome::Failed(StopFailure::BeforeHandoff),
        }]
    );
    assert!(!machine.is_settled());

    // Incomplete handoff settles immediately.
    let effects: Vec<_> = machine
        .step(LifecycleEvent::HandoffIncomplete)
        .expect("incomplete handoff")
        .iter()
        .collect();
    assert_eq!(
        effects,
        [
            LifecycleEffect::ReleaseResources,
            LifecycleEffect::ReportOutcome(GuestOutcome::TransportFailed(
                TransportFailure::IncompleteHandoff
            )),
        ]
    );
    assert!(machine.is_settled());

    // Worker lost before handoff settles immediately.
    let mut lost = GuestLifecycle::new();
    let effects: Vec<_> = lost
        .step(LifecycleEvent::WorkerLost)
        .expect("worker lost")
        .iter()
        .collect();
    assert_eq!(
        effects,
        [
            LifecycleEffect::ReleaseResources,
            LifecycleEffect::ReportOutcome(GuestOutcome::TransportFailed(
                TransportFailure::WorkerLost
            )),
        ]
    );
    assert!(lost.is_settled());
}

#[test]
fn pending_hold_joining_cancellation_and_empty_drain() {
    let mut machine = active_machine();

    // First caller triggers one RequestStop.
    let e1: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("first stop")
        .iter()
        .collect();
    assert_eq!(e1, [LifecycleEffect::RequestStop]);

    // Second caller joins without issuing a second RequestStop.
    let e2: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(2)))
        .expect("second stop")
        .iter()
        .collect();
    assert!(e2.is_empty());

    // Both cancel before the marked report arrives; pending hold stays pending!
    let c1: Vec<_> = machine
        .step(LifecycleEvent::CancelStop(req(1)))
        .expect("cancel 1")
        .iter()
        .collect();
    assert_eq!(
        c1,
        [LifecycleEffect::StopReply {
            id: req(1),
            outcome: StopOutcome::Cancelled,
        }]
    );
    let c2: Vec<_> = machine
        .step(LifecycleEvent::CancelStop(req(2)))
        .expect("cancel 2")
        .iter()
        .collect();
    assert_eq!(
        c2,
        [LifecycleEffect::StopReply {
            id: req(2),
            outcome: StopOutcome::Cancelled,
        }]
    );
    assert_eq!(machine.pending_caller_count(), 0);
    assert!(machine.has_pending_stop_request());

    // A third caller joins the empty pending hold without a second RequestStop.
    let e3: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(3)))
        .expect("third stop")
        .iter()
        .collect();
    assert!(e3.is_empty());

    // Third caller cancels too, leaving an empty pending hold.
    let c3: Vec<_> = machine
        .step(LifecycleEvent::CancelStop(req(3)))
        .expect("cancel 3")
        .iter()
        .collect();
    assert_eq!(
        c3,
        [LifecycleEffect::StopReply {
            id: req(3),
            outcome: StopOutcome::Cancelled,
        }]
    );

    // Marked report arrives with no remaining callers: proceeds immediately!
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
    assert!(!machine.has_pending_stop_request());
}

#[test]
fn marked_report_holds_each_underlying_event_until_all_callers_release() {
    let underlying_cases = [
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

    for (kind, expected_after_release) in underlying_cases {
        let mut machine = active_machine();
        let _ = machine
            .step(LifecycleEvent::StopRequested(req(1)))
            .expect("stop 1");
        let _ = machine
            .step(LifecycleEvent::StopRequested(req(2)))
            .expect("stop 2");

        let marked = make_report(50, kind, StopMark::SatisfiesRequest);
        let held_effects: Vec<_> = machine
            .step(LifecycleEvent::ReportReceived(marked))
            .expect("marked report")
            .iter()
            .collect();
        assert_eq!(
            held_effects,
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
        assert_eq!(machine.held_caller_count(), 2);

        // First caller releases: underlying event MUST NOT run yet.
        let after_first: Vec<_> = machine
            .step(LifecycleEvent::ReleaseStop(req(1)))
            .expect("release 1")
            .iter()
            .collect();
        assert!(after_first.is_empty());
        assert_eq!(machine.held_caller_count(), 1);

        // Second caller cancels while held: no second StopReply, event now runs!
        let after_second: Vec<_> = machine
            .step(LifecycleEvent::CancelStop(req(2)))
            .expect("cancel 2 while held")
            .iter()
            .collect();
        assert_eq!(after_second, [expected_after_release]);
        assert_eq!(machine.held_caller_count(), 0);
    }
}

#[test]
fn older_unmarked_report_and_next_hold_chain() {
    let mut machine = active_machine();

    // Caller 1 requests a stop.
    let e1: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("stop 1")
        .iter()
        .collect();
    assert_eq!(e1, [LifecycleEffect::RequestStop]);

    // An older unmarked syscall report arrives first.
    let older = make_report(
        10,
        ReportKind::Syscall {
            instruction: 0x401000,
            abi: SyscallAbi::Syscall,
        },
        StopMark::Unmarked,
    );
    let dispatched: Vec<_> = machine
        .step(LifecycleEvent::ReportReceived(older))
        .expect("older unmarked")
        .iter()
        .collect();
    assert_eq!(
        dispatched,
        [LifecycleEffect::DispatchEvent {
            ticket: ticket(10),
            event: DispatchableEvent::Syscall {
                instruction: 0x401000,
                abi: SyscallAbi::Syscall,
            },
        }]
    );
    // Caller 1 is still pending in the unsatisfied hold!
    assert_eq!(machine.pending_caller_count(), 1);

    // Caller 2 joins the unsatisfied hold without a second RequestStop.
    let e2: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(2)))
        .expect("stop 2 joins")
        .iter()
        .collect();
    assert!(e2.is_empty());

    // Handler resumes older report.
    let ans: Vec<_> = machine
        .step(LifecycleEvent::Disposition {
            ticket: ticket(10),
            disposition: Disposition::Resume,
        })
        .expect("resume")
        .iter()
        .collect();
    assert_eq!(
        ans,
        [LifecycleEffect::Answer {
            ticket: ticket(10),
            action: AnswerAction::Resume,
        }]
    );
    let _ = machine
        .step(LifecycleEvent::AnswerResult {
            ticket: ticket(10),
            outcome: AnswerOutcome::Committed,
        })
        .expect("resume committed");

    // Now the kernel delivers the marked report satisfying callers 1 and 2.
    let marked = make_report(11, ReportKind::Stopped, StopMark::SatisfiesRequest);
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
                outcome: StopOutcome::Held(ticket(11)),
            },
            LifecycleEffect::StopReply {
                id: req(2),
                outcome: StopOutcome::Held(ticket(11)),
            },
        ]
    );

    // While report 11 is held, caller 3 opens the next hold -> ONE new RequestStop!
    let next1: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(3)))
        .expect("next hold")
        .iter()
        .collect();
    assert_eq!(next1, [LifecycleEffect::RequestStop]);

    // Caller 4 joins next hold -> no second RequestStop!
    let next2: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(4)))
        .expect("join next hold")
        .iter()
        .collect();
    assert!(next2.is_empty());

    // Callers 1 and 2 release -> report 11 resumes; next hold stays pending.
    let _ = machine
        .step(LifecycleEvent::ReleaseStop(req(1)))
        .expect("rel 1");
    let res11: Vec<_> = machine
        .step(LifecycleEvent::ReleaseStop(req(2)))
        .expect("rel 2")
        .iter()
        .collect();
    assert_eq!(
        res11,
        [LifecycleEffect::Answer {
            ticket: ticket(11),
            action: AnswerAction::Resume,
        }]
    );
    let _ = machine
        .step(LifecycleEvent::AnswerResult {
            ticket: ticket(11),
            outcome: AnswerOutcome::Committed,
        })
        .expect("commit 11");
    assert_eq!(machine.pending_caller_count(), 2);

    // Kernel publishes next marked report satisfying callers 3 and 4.
    let marked2 = make_report(12, ReportKind::Stopped, StopMark::SatisfiesRequest);
    let held2: Vec<_> = machine
        .step(LifecycleEvent::ReportReceived(marked2))
        .expect("marked 2")
        .iter()
        .collect();
    assert_eq!(
        held2,
        [
            LifecycleEffect::StopReply {
                id: req(3),
                outcome: StopOutcome::Held(ticket(12)),
            },
            LifecycleEffect::StopReply {
                id: req(4),
                outcome: StopOutcome::Held(ticket(12)),
            },
        ]
    );
}

#[test]
fn staged_exit_confirmation_table() {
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

    let cases = [
        (
            AnswerOutcome::Committed,
            KernelEnd::from(ExitInfo::Exited(0)),
            GuestOutcome::Exited(ExitStatus::new(42)),
        ),
        (
            AnswerOutcome::Committed,
            KernelEnd::from(ExitInfo::Exited(9)),
            GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(9)),
        ),
        (
            AnswerOutcome::Committed,
            KernelEnd::from(ExitInfo::Faulted(exit_fault)),
            GuestOutcome::Faulted {
                fault,
                source: FaultSource::KernelReturn,
            },
        ),
        (
            AnswerOutcome::Committed,
            KernelEnd::from(ExitInfo::Ended),
            GuestOutcome::Ended(EndCause::External),
        ),
        (
            AnswerOutcome::Committed,
            KernelEnd::from(ExitInfo::JobEnded),
            GuestOutcome::Ended(EndCause::Job),
        ),
        (
            AnswerOutcome::Committed,
            KernelEnd::from(ExitInfo::FaultPortClosed),
            GuestOutcome::PortClosed,
        ),
        (
            AnswerOutcome::TicketVoid,
            KernelEnd::from(ExitInfo::Exited(0)),
            GuestOutcome::TransportFailed(TransportFailure::UnexpectedNativeExit(0)),
        ),
    ];

    for (answer_outcome, kernel_end, expected_outcome) in cases {
        let mut machine = active_machine();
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

        // Open a next hold before terminal Exit disposition.
        let _ = machine
            .step(LifecycleEvent::StopRequested(req(99)))
            .expect("next hold");

        let disp: Vec<_> = machine
            .step(LifecycleEvent::Disposition {
                ticket: ticket(1),
                disposition: Disposition::Exit(ExitStatus::new(42)),
            })
            .expect("exit disp")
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

        // Stop requested while EndThread is in flight fails immediately without RequestStop.
        let late_stop: Vec<_> = machine
            .step(LifecycleEvent::StopRequested(req(100)))
            .expect("late stop")
            .iter()
            .collect();
        assert_eq!(
            late_stop,
            [LifecycleEffect::StopReply {
                id: req(100),
                outcome: StopOutcome::Failed(StopFailure::GuestEnding),
            }]
        );

        let _ = machine
            .step(LifecycleEvent::AnswerResult {
                ticket: ticket(1),
                outcome: answer_outcome,
            })
            .expect("answer result");

        let settled: Vec<_> = machine
            .step(LifecycleEvent::ProcessSettled(kernel_end))
            .expect("settled")
            .iter()
            .collect();
        assert_eq!(
            settled,
            [
                LifecycleEffect::ReleaseResources,
                LifecycleEffect::ReportOutcome(expected_outcome),
            ]
        );
        assert_eq!(machine.outcome(), Some(expected_outcome));
        assert!(machine.is_settled());
    }
}

#[test]
fn administrative_ends_are_serialized_and_preserve_first_cause() {
    let mut machine = active_machine();
    let _ = machine
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("stop 1");

    // First admin end emits EndProcess and fails pending caller.
    let first: Vec<_> = machine
        .step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))
        .expect("timeout")
        .iter()
        .collect();
    assert_eq!(
        first,
        [
            LifecycleEffect::StopReply {
                id: req(1),
                outcome: StopOutcome::Failed(StopFailure::GuestEnding),
            },
            LifecycleEffect::EndProcess,
        ]
    );

    // Second admin end and subsequent worker loss emit no second EndProcess
    // and do not overwrite Timeout.
    let second: Vec<_> = machine
        .step(LifecycleEvent::AdminEnd(AdminEndCause::Cancelled))
        .expect("second admin end")
        .iter()
        .collect();
    assert!(second.is_empty());

    let lost_during_ending: Vec<_> = machine
        .step(LifecycleEvent::WorkerLost)
        .expect("worker lost during ending")
        .iter()
        .collect();
    assert!(lost_during_ending.is_empty());

    let settled: Vec<_> = machine
        .step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle))
        .expect("settled")
        .iter()
        .collect();
    assert_eq!(
        settled,
        [
            LifecycleEffect::ReleaseResources,
            LifecycleEffect::ReportOutcome(GuestOutcome::Ended(EndCause::Timeout)),
        ]
    );
}

#[test]
fn label_mismatch_worker_loss_and_ticket_void_paths() {
    // Label mismatch ends the process and fails holds.
    let mut machine = active_machine();
    let _ = machine
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("stop 1");
    let bad_report = DeliveredReport {
        ticket: ticket(5),
        process: process(999),
        thread: thread(20),
        kind: ReportKind::Start,
        mark: StopMark::Unmarked,
    };
    let effects: Vec<_> = machine
        .step(LifecycleEvent::ReportReceived(bad_report))
        .expect("mismatch")
        .iter()
        .collect();
    assert_eq!(
        effects,
        [
            LifecycleEffect::StopReply {
                id: req(1),
                outcome: StopOutcome::Failed(StopFailure::GuestEnding),
            },
            LifecycleEffect::EndProcess,
        ]
    );
    let _ = machine
        .step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle))
        .expect("settle");
    assert_eq!(
        machine.outcome(),
        Some(GuestOutcome::TransportFailed(
            TransportFailure::LabelMismatch
        ))
    );

    // Worker loss while active revokes held callers, fails next hold, and ends process.
    let mut lost = active_machine();
    let _ = lost
        .step(LifecycleEvent::StopRequested(req(1)))
        .expect("stop 1");
    let _ = lost
        .step(LifecycleEvent::ReportReceived(make_report(
            3,
            ReportKind::Start,
            StopMark::SatisfiesRequest,
        )))
        .expect("held");
    let _ = lost
        .step(LifecycleEvent::StopRequested(req(2)))
        .expect("next");
    let effects: Vec<_> = lost
        .step(LifecycleEvent::WorkerLost)
        .expect("worker lost")
        .iter()
        .collect();
    assert_eq!(
        effects,
        [
            LifecycleEffect::HoldRevoked {
                id: req(1),
                reason: StopFailure::WorkerLost,
            },
            LifecycleEffect::StopReply {
                id: req(2),
                outcome: StopOutcome::Failed(StopFailure::WorkerLost),
            },
            LifecycleEffect::EndProcess,
        ]
    );
    let _ = lost
        .step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle))
        .expect("settle");
    assert_eq!(
        lost.outcome(),
        Some(GuestOutcome::TransportFailed(TransportFailure::WorkerLost))
    );

    // TicketVoid during handler fails next hold without issuing EndProcess.
    let mut voided = active_machine();
    let _ = voided
        .step(LifecycleEvent::ReportReceived(make_report(
            7,
            ReportKind::Start,
            StopMark::Unmarked,
        )))
        .expect("start");
    let _ = voided
        .step(LifecycleEvent::StopRequested(req(5)))
        .expect("next");
    let effects: Vec<_> = voided
        .step(LifecycleEvent::TicketVoid(ticket(7)))
        .expect("void")
        .iter()
        .collect();
    assert_eq!(
        effects,
        [LifecycleEffect::StopReply {
            id: req(5),
            outcome: StopOutcome::Failed(StopFailure::GuestEnding),
        }]
    );
    let _ = voided
        .step(LifecycleEvent::ProcessSettled(KernelEnd::PortClosed))
        .expect("settle");
    assert_eq!(voided.outcome(), Some(GuestOutcome::PortClosed));
}

#[test]
fn bounded_callers_and_contract_errors() {
    let mut machine = active_machine();

    for index in 0..MAX_STOP_CALLERS {
        let id = req(u64::try_from(index + 1).expect("index fits u64"));
        let effects = machine
            .step(LifecycleEvent::StopRequested(id))
            .expect("within capacity");
        if index == 0 {
            assert_eq!(effects.len(), 1);
        } else {
            assert!(effects.is_empty());
        }
    }

    // Duplicate active ID is rejected without changing state.
    assert_eq!(
        machine.step(LifecycleEvent::StopRequested(req(1))),
        Err(LifecycleError::DuplicateRequestId(req(1)))
    );

    // Release while still pending is rejected.
    assert_eq!(
        machine.step(LifecycleEvent::ReleaseStop(req(1))),
        Err(LifecycleError::NotYetHeld(req(1)))
    );

    // Overflow caller receives CapacityReached immediately.
    let overflow: Vec<_> = machine
        .step(LifecycleEvent::StopRequested(req(999)))
        .expect("overflow handled")
        .iter()
        .collect();
    assert_eq!(
        overflow,
        [LifecycleEffect::StopReply {
            id: req(999),
            outcome: StopOutcome::Failed(StopFailure::CapacityReached),
        }]
    );
    assert_eq!(machine.pending_caller_count(), MAX_STOP_CALLERS);

    // Duplicate handoff fails cleanly.
    assert_eq!(
        machine.step(LifecycleEvent::HandoffCompleted {
            process: process(10),
            thread: thread(20),
        }),
        Err(LifecycleError::UnexpectedHandoff)
    );
}

#[test]
fn fault_after_hold_reports_guest_fault_on_ended_by_handle() {
    let mut machine = active_machine();
    let fault = sample_fault(Some(0x1234));
    let report = make_report(1, ReportKind::Fault(fault), StopMark::Unmarked);
    let effects: Vec<_> = machine
        .step(LifecycleEvent::ReportReceived(report))
        .expect("fault")
        .iter()
        .collect();
    assert_eq!(effects, [LifecycleEffect::EndProcess]);

    let settled: Vec<_> = machine
        .step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle))
        .expect("settled")
        .iter()
        .collect();
    assert_eq!(
        settled,
        [
            LifecycleEffect::ReleaseResources,
            LifecycleEffect::ReportOutcome(GuestOutcome::Faulted {
                fault,
                source: FaultSource::Reported,
            }),
        ]
    );
}

#[test]
fn confirmed_exit_racing_admin_end_resolves_by_kernel_winner() {
    for (kernel_end, expected) in [
        (
            KernelEnd::Exited(0),
            GuestOutcome::Exited(ExitStatus::new(7)),
        ),
        (
            KernelEnd::EndedByHandle,
            GuestOutcome::Ended(EndCause::Timeout),
        ),
    ] {
        let mut machine = active_machine();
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
        let _ = machine
            .step(LifecycleEvent::Disposition {
                ticket: ticket(1),
                disposition: Disposition::Exit(ExitStatus::new(7)),
            })
            .expect("exit");
        let _ = machine
            .step(LifecycleEvent::AnswerResult {
                ticket: ticket(1),
                outcome: AnswerOutcome::Committed,
            })
            .expect("committed");

        let admin_effects: Vec<_> = machine
            .step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))
            .expect("admin end")
            .iter()
            .collect();
        assert_eq!(admin_effects, [LifecycleEffect::EndProcess]);

        let _ = machine
            .step(LifecycleEvent::ProcessSettled(kernel_end))
            .expect("settled");
        assert_eq!(machine.outcome(), Some(expected));
    }
}

/// Deterministic xorshift64* PRNG for fixed-seed randomized tests.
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
        let raw = self.next_u64() % u64::try_from(bound).expect("non-zero bound");
        usize::try_from(raw).expect("fits usize")
    }
}

#[test]
fn random_event_orders_preserve_lifecycle_promises() {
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

    for seed in SEEDS {
        for run in 0..runs_per_seed {
            run_random_lifecycle(seed.wrapping_mul(6364_1362_2384_6793) ^ (run + 1));
        }
    }
}

fn run_random_lifecycle(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut machine = GuestLifecycle::new();

    let mut next_request_id: u64 = 1;
    let mut next_ticket_id: u64 = 1;

    // Track every accepted StopRequested(id) -> number of StopReply effects received.
    let mut reply_counts: BTreeMap<RequestId, usize> = BTreeMap::new();
    // Callers currently holding a report (received Held, not yet released/cancelled/revoked).
    let mut held_callers: Vec<RequestId> = Vec::new();
    // Callers currently waiting for a reply (not yet replied).
    let mut pending_callers: Vec<RequestId> = Vec::new();
    // Ticket currently held by `held_callers`.
    let mut held_ticket: Option<Ticket> = None;
    // Track tickets that have been answered so no ticket is answered twice.
    let mut answered_tickets: BTreeMap<Ticket, usize> = BTreeMap::new();

    let mut dispatched_ticket: Option<Ticket> = None;
    let mut answering_ticket: Option<(Ticket, AnswerAction)> = None;
    let mut kernel_stop_armed = false;
    let mut end_process_count: usize = 0;
    let mut outcome_count: usize = 0;
    let mut reported_outcome: Option<GuestOutcome> = None;

    let check_and_record =
        |effects: Effects,
         reply_counts: &mut BTreeMap<RequestId, usize>,
         held_callers: &mut Vec<RequestId>,
         pending_callers: &mut Vec<RequestId>,
         held_ticket: &mut Option<Ticket>,
         answered_tickets: &mut BTreeMap<Ticket, usize>,
         dispatched_ticket: &mut Option<Ticket>,
         answering_ticket: &mut Option<(Ticket, AnswerAction)>,
         kernel_stop_armed: &mut bool,
         end_process_count: &mut usize,
         outcome_count: &mut usize,
         reported_outcome: &mut Option<GuestOutcome>| {
            for effect in effects.iter() {
                match effect {
                    LifecycleEffect::BeginPollingPort => {}
                    LifecycleEffect::RequestStop => {
                        assert!(
                            !*kernel_stop_armed,
                            "seed {seed}: duplicate RequestStop while already armed"
                        );
                        *kernel_stop_armed = true;
                    }
                    LifecycleEffect::StopReply { id, outcome } => {
                        let count = reply_counts.entry(id).or_insert(0);
                        *count += 1;
                        assert_eq!(*count, 1, "seed {seed}: caller {id:?} got multiple replies");
                        pending_callers.retain(|&existing| existing != id);
                        if let StopOutcome::Held(ticket_id) = outcome {
                            held_callers.push(id);
                            *held_ticket = Some(ticket_id);
                        }
                    }
                    LifecycleEffect::HoldRevoked { id, .. } => {
                        held_callers.retain(|&existing| existing != id);
                        if held_callers.is_empty() {
                            *held_ticket = None;
                        }
                    }
                    LifecycleEffect::DispatchEvent { ticket, .. } => {
                        assert!(
                            held_callers.is_empty(),
                            "seed {seed}: event dispatched while callers still hold report"
                        );
                        assert_eq!(
                            *held_ticket, None,
                            "seed {seed}: held ticket still active at dispatch"
                        );
                        *dispatched_ticket = Some(ticket);
                    }
                    LifecycleEffect::Answer { ticket, action } => {
                        assert!(
                            held_callers.is_empty(),
                            "seed {seed}: answer emitted while callers still hold report"
                        );
                        let count = answered_tickets.entry(ticket).or_insert(0);
                        *count += 1;
                        assert_eq!(
                            *count, 1,
                            "seed {seed}: ticket {ticket:?} answered more than once"
                        );
                        if *dispatched_ticket == Some(ticket) {
                            *dispatched_ticket = None;
                        }
                        *answering_ticket = Some((ticket, action));
                    }
                    LifecycleEffect::EndProcess => {
                        assert!(
                            held_callers.is_empty(),
                            "seed {seed}: EndProcess while callers still hold report"
                        );
                        *end_process_count += 1;
                        assert!(
                            *end_process_count <= 1,
                            "seed {seed}: EndProcess emitted more than once"
                        );
                        *dispatched_ticket = None;
                        *answering_ticket = None;
                        *kernel_stop_armed = false;
                    }
                    LifecycleEffect::ReleaseResources => {}
                    LifecycleEffect::ReportOutcome(outcome) => {
                        *outcome_count += 1;
                        assert_eq!(
                            *outcome_count, 1,
                            "seed {seed}: ReportOutcome emitted more than once"
                        );
                        *reported_outcome = Some(outcome);
                        *dispatched_ticket = None;
                        *answering_ticket = None;
                        *kernel_stop_armed = false;
                    }
                }
            }
        };

    // Optional pre-handoff stop request.
    if rng.next_usize(3) == 0 {
        let id = req(next_request_id);
        next_request_id += 1;
        pending_callers.push(id);
        let eff = machine
            .step(LifecycleEvent::StopRequested(id))
            .expect("pre-handoff stop");
        check_and_record(
            eff,
            &mut reply_counts,
            &mut held_callers,
            &mut pending_callers,
            &mut held_ticket,
            &mut answered_tickets,
            &mut dispatched_ticket,
            &mut answering_ticket,
            &mut kernel_stop_armed,
            &mut end_process_count,
            &mut outcome_count,
            &mut reported_outcome,
        );
    }

    // Handoff phase: 10% incomplete or worker lost before handoff.
    match rng.next_usize(10) {
        0 => {
            let eff = machine
                .step(LifecycleEvent::HandoffIncomplete)
                .expect("handoff incomplete");
            check_and_record(
                eff,
                &mut reply_counts,
                &mut held_callers,
                &mut pending_callers,
                &mut held_ticket,
                &mut answered_tickets,
                &mut dispatched_ticket,
                &mut answering_ticket,
                &mut kernel_stop_armed,
                &mut end_process_count,
                &mut outcome_count,
                &mut reported_outcome,
            );
        }
        1 => {
            let eff = machine
                .step(LifecycleEvent::WorkerLost)
                .expect("pre-handoff worker lost");
            check_and_record(
                eff,
                &mut reply_counts,
                &mut held_callers,
                &mut pending_callers,
                &mut held_ticket,
                &mut answered_tickets,
                &mut dispatched_ticket,
                &mut answering_ticket,
                &mut kernel_stop_armed,
                &mut end_process_count,
                &mut outcome_count,
                &mut reported_outcome,
            );
        }
        _ => {
            let eff = machine
                .step(LifecycleEvent::HandoffCompleted {
                    process: process(10),
                    thread: thread(20),
                })
                .expect("handoff completed");
            check_and_record(
                eff,
                &mut reply_counts,
                &mut held_callers,
                &mut pending_callers,
                &mut held_ticket,
                &mut answered_tickets,
                &mut dispatched_ticket,
                &mut answering_ticket,
                &mut kernel_stop_armed,
                &mut end_process_count,
                &mut outcome_count,
                &mut reported_outcome,
            );
        }
    }

    // Drive randomized steps until settled.
    let mut started = false;
    for _ in 0..80 {
        if machine.is_settled() {
            break;
        }

        let choice = rng.next_usize(14);
        let event = match choice {
            // New stop request (including bursts beyond MAX_STOP_CALLERS).
            0..=2 => {
                let id = req(next_request_id);
                next_request_id += 1;
                pending_callers.push(id);
                LifecycleEvent::StopRequested(id)
            }
            // Cancel a pending or held caller, or a stale id.
            3 => {
                if !pending_callers.is_empty() && rng.next_usize(2) == 0 {
                    let index = rng.next_usize(pending_callers.len());
                    LifecycleEvent::CancelStop(pending_callers[index])
                } else if !held_callers.is_empty() {
                    let index = rng.next_usize(held_callers.len());
                    let id = held_callers.remove(index);
                    if held_callers.is_empty() {
                        held_ticket = None;
                    }
                    LifecycleEvent::CancelStop(id)
                } else {
                    LifecycleEvent::CancelStop(req(999_999))
                }
            }
            // Release a held caller.
            4..=5 if !held_callers.is_empty() => {
                let index = rng.next_usize(held_callers.len());
                let id = held_callers.remove(index);
                if held_callers.is_empty() {
                    held_ticket = None;
                }
                LifecycleEvent::ReleaseStop(id)
            }
            // Deliver a report if the thread is currently running (no delivered ticket).
            6..=8 if machine.delivered_ticket().is_none() && end_process_count == 0 => {
                let ticket_id = next_ticket_id;
                next_ticket_id += 1;
                let mark = if kernel_stop_armed && rng.next_usize(3) != 0 {
                    kernel_stop_armed = false;
                    StopMark::SatisfiesRequest
                } else {
                    StopMark::Unmarked
                };
                let kind = if !started {
                    started = true;
                    ReportKind::Start
                } else if mark == StopMark::SatisfiesRequest && rng.next_usize(3) == 0 {
                    ReportKind::Stopped
                } else if rng.next_usize(10) == 0 {
                    ReportKind::Fault(sample_fault(Some(0x3000)))
                } else {
                    ReportKind::Syscall {
                        instruction: 0x401000,
                        abi: SyscallAbi::Syscall,
                    }
                };
                LifecycleEvent::ReportReceived(make_report(ticket_id, kind, mark))
            }
            // Handler disposition if an event is dispatched.
            9..=10 if dispatched_ticket.is_some() => {
                let t = dispatched_ticket.expect("dispatched");
                let disp = match rng.next_usize(8) {
                    0 => Disposition::Exit(ExitStatus::new(
                        u8::try_from(rng.next_usize(256)).expect("u8"),
                    )),
                    1 => Disposition::Terminate(AdminEndCause::HandlerAbort),
                    _ => Disposition::Resume,
                };
                LifecycleEvent::Disposition {
                    ticket: t,
                    disposition: disp,
                }
            }
            // Answer result if an answer is in flight.
            11 if answering_ticket.is_some() => {
                let (t, _action) = answering_ticket.take().expect("answering");
                let outcome = match rng.next_usize(10) {
                    0 => AnswerOutcome::TicketVoid,
                    1 => AnswerOutcome::Rejected,
                    _ => AnswerOutcome::Committed,
                };
                LifecycleEvent::AnswerResult { ticket: t, outcome }
            }
            // Occasional external / admin / port / worker-loss / ticket-void events.
            12 => match rng.next_usize(6) {
                0 => LifecycleEvent::AdminEnd(AdminEndCause::Timeout),
                1 => LifecycleEvent::AdminEnd(AdminEndCause::Cancelled),
                2 => LifecycleEvent::WorkerLost,
                3 => LifecycleEvent::PortClosed,
                4 => LifecycleEvent::StopRequestResult(if rng.next_usize(4) == 0 {
                    StopRequestOutcome::NotFound
                } else {
                    StopRequestOutcome::Accepted
                }),
                _ => {
                    if let Some(t) = machine.delivered_ticket() {
                        LifecycleEvent::TicketVoid(t)
                    } else {
                        LifecycleEvent::AdminEnd(AdminEndCause::Cancelled)
                    }
                }
            },
            // Process settlement.
            _ => {
                let kernel_end = match rng.next_usize(6) {
                    0 | 1 => KernelEnd::Exited(0),
                    2 => KernelEnd::Exited(3),
                    3 => KernelEnd::Faulted(sample_fault(None)),
                    4 => KernelEnd::EndedByHandle,
                    _ => KernelEnd::PortClosed,
                };
                LifecycleEvent::ProcessSettled(kernel_end)
            }
        };

        let eff = machine.step(event).expect("valid random transition");
        check_and_record(
            eff,
            &mut reply_counts,
            &mut held_callers,
            &mut pending_callers,
            &mut held_ticket,
            &mut answered_tickets,
            &mut dispatched_ticket,
            &mut answering_ticket,
            &mut kernel_stop_armed,
            &mut end_process_count,
            &mut outcome_count,
            &mut reported_outcome,
        );
    }

    // Ensure every run settles and check post-settlement idempotence and invariants.
    if !machine.is_settled() {
        let kernel_end = match rng.next_usize(4) {
            0 => KernelEnd::Exited(0),
            1 => KernelEnd::EndedByHandle,
            2 => KernelEnd::Faulted(sample_fault(Some(0x5000))),
            _ => KernelEnd::PortClosed,
        };
        let eff = machine
            .step(LifecycleEvent::ProcessSettled(kernel_end))
            .expect("final settle");
        check_and_record(
            eff,
            &mut reply_counts,
            &mut held_callers,
            &mut pending_callers,
            &mut held_ticket,
            &mut answered_tickets,
            &mut dispatched_ticket,
            &mut answering_ticket,
            &mut kernel_stop_armed,
            &mut end_process_count,
            &mut outcome_count,
            &mut reported_outcome,
        );
    }

    // Post-settlement stop request still gets exactly one Failed(AlreadySettled) answer.
    let late_id = req(next_request_id);
    pending_callers.push(late_id);
    let late_eff = machine
        .step(LifecycleEvent::StopRequested(late_id))
        .expect("post-settlement stop");
    check_and_record(
        late_eff,
        &mut reply_counts,
        &mut held_callers,
        &mut pending_callers,
        &mut held_ticket,
        &mut answered_tickets,
        &mut dispatched_ticket,
        &mut answering_ticket,
        &mut kernel_stop_armed,
        &mut end_process_count,
        &mut outcome_count,
        &mut reported_outcome,
    );

    // Duplicate settlement emits nothing.
    let dup = machine
        .step(LifecycleEvent::ProcessSettled(KernelEnd::EndedByHandle))
        .expect("duplicate settle");
    assert!(dup.is_empty());

    // Final promise checks.
    assert!(machine.is_settled());
    assert_eq!(
        outcome_count, 1,
        "seed {seed}: must emit exactly one outcome"
    );
    assert_eq!(machine.outcome(), reported_outcome);
    assert!(
        pending_callers.is_empty(),
        "seed {seed}: callers still waiting for an answer: {pending_callers:?}"
    );
    assert!(
        held_callers.is_empty(),
        "seed {seed}: callers still holding a report: {held_callers:?}"
    );
    for (id, count) in reply_counts {
        assert_eq!(count, 1, "seed {seed}: caller {id:?} got {count} replies");
    }
    assert_eq!(machine.pending_caller_count(), 0);
    assert_eq!(machine.held_caller_count(), 0);
    assert!(!machine.has_pending_stop_request());
    assert_eq!(machine.delivered_ticket(), None);
}
