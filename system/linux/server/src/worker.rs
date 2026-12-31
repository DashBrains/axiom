use alloc::collections::VecDeque;
use alloc::sync::Arc;
use linux_core::calls::{CallOutcome, SyscallRegs, decode_syscall};
use linux_core::lifecycle::{
    AnswerAction, AnswerOutcome, DeliveredReport, DispatchableEvent, Disposition, GuestLifecycle,
    LifecycleEffect, LifecycleEvent, MAX_EFFECTS, ThreadLabel, Ticket,
};
use user_runtime::abi::AxiomError;
use user_runtime::abi::arch::x86_64::Registers;
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::{
    Deadline, FaultAction, Mutex, OwnedHandle, channel_receive, channel_send, fault_answer,
    fault_receive, thread_self,
};
use user_runtime::{Event, Interest, WaitSet};

use crate::control::{GuestAccess, Handler};
use crate::handoff::{Handoff, receive};
use crate::native::{NativeVm, TicketMemory};

pub(crate) struct Prepared {
    pub handoff: Handoff,
    pub vm: NativeVm,
    pub bounds: AddressSpaceInfo,
}

#[derive(Default)]
pub(crate) enum Startup {
    #[default]
    Waiting,
    Ready(OwnedHandle),
    Accepted(Prepared),
}

pub(crate) struct Shared {
    pub lifecycle: GuestLifecycle,
    pub startup: Startup,
    pub verified: Option<ThreadLabel>,
    pub deferred_stop: bool,
    pub notices: VecDeque<LifecycleEffect>,
}

impl Shared {
    pub(crate) fn new() -> Self {
        Self {
            lifecycle: GuestLifecycle::new(),
            startup: Startup::Waiting,
            verified: None,
            deferred_stop: false,
            notices: VecDeque::with_capacity(MAX_EFFECTS),
        }
    }
}

/// Only setup and exceptional work use the channel. Each call to the model
/// completes under the lifecycle lock, and every native effect runs after it.
pub(crate) struct Link {
    pub channel: OwnedHandle,
    pub shared: Arc<Mutex<Shared>>,
}

impl Link {
    pub(crate) fn wake(&self) -> Result<(), AxiomError> {
        match channel_send(&self.channel, &[1], &mut []) {
            Err(AxiomError::Busy) => Ok(()),
            result => result,
        }
    }

    pub(crate) fn drain(&self) -> Result<(), AxiomError> {
        channel_receive(&self.channel, &mut [0], &mut []).map(|_| ())
    }

    pub(crate) fn wait(&self) -> Result<(), AxiomError> {
        receive(&self.channel, (&mut [0], &mut []), Deadline::NEVER).map(|_| ())
    }

    pub(crate) fn take_startup(&self) -> Startup {
        core::mem::take(&mut self.shared.lock().startup)
    }

    pub(crate) fn publish_startup(&self, startup: Startup) -> Result<(), AxiomError> {
        let previous = core::mem::replace(&mut self.shared.lock().startup, startup);
        match previous {
            Startup::Waiting => Ok(()),
            Startup::Ready(_) | Startup::Accepted(_) => Err(AxiomError::InvalidArgument),
        }
    }

    fn advance(
        &self,
        event: LifecycleEvent,
        verified: Option<ThreadLabel>,
    ) -> Result<Option<LifecycleEffect>, AxiomError> {
        let (mut work, mut waiting, notify) = {
            let mut shared = self.shared.lock();
            let effects = shared
                .lifecycle
                .step(event)
                .map_err(|_| AxiomError::InvalidArgument)?;
            if shared.lifecycle.pending_stop_thread().is_none() {
                shared.deferred_stop = false;
            }
            let verified_now = shared.verified.is_none() && verified.is_some();
            if verified_now {
                shared.verified = verified;
            }
            let was_empty = shared.notices.is_empty();
            for effect in effects.iter() {
                if matches!(
                    effect,
                    LifecycleEffect::StopReply { .. }
                        | LifecycleEffect::HoldRevoked { .. }
                        | LifecycleEffect::EndProcess
                ) {
                    assert!(
                        shared.notices.len() < MAX_EFFECTS,
                        "worker notices exceed active callers and end"
                    );
                    shared.notices.push_back(effect);
                }
            }
            (
                shared.lifecycle.ticket_work(),
                shared.lifecycle.has_held_report() || shared.deferred_stop,
                (was_empty && !shared.notices.is_empty()) || (verified_now && shared.deferred_stop),
            )
        };
        if notify {
            self.wake()?;
        }

        while waiting {
            self.wait()?;
            let shared = self.shared.lock();
            (work, waiting) = (
                shared.lifecycle.ticket_work(),
                shared.lifecycle.has_held_report() || shared.deferred_stop,
            );
        }
        Ok(work)
    }
}

pub(crate) const fn interest(key: u64, conditions: Conditions) -> Interest {
    Interest {
        key,
        conditions: Some(conditions),
        is_once: false,
    }
}

const CONTROL: u64 = 1;
const PORT: u64 = 2;

pub(crate) fn run(
    link: Link,
    port: &OwnedHandle,
    mut handler: impl Handler,
) -> Result<(), AxiomError> {
    let thread = thread_self()?;
    link.publish_startup(Startup::Ready(thread))?;
    link.wake()?;
    link.wait()?;
    let Startup::Accepted(Prepared {
        handoff,
        mut vm,
        bounds,
    }) = link.take_startup()
    else {
        return Err(AxiomError::InvalidArgument);
    };

    handler.accepted(bounds)?;
    let set = WaitSet::new(2)?;
    set.add(
        link.channel.as_handle()?,
        interest(CONTROL, Conditions::READABLE),
    )?;
    set.add(port.as_handle()?, interest(PORT, Conditions::READABLE))?;

    let mut ready = [Event::default(); 2];
    loop {
        let events = set.wait(&mut ready, Deadline::NEVER)?;
        if events.iter().any(|event| event.key() == CONTROL) {
            match link.drain() {
                Err(AxiomError::PeerClosed) => return Ok(()),
                result => result?,
            }
        }
        if !events.iter().any(|event| event.key() == PORT) {
            continue;
        }

        let mut registers = Registers::default();
        let report = match fault_receive(port, Some(&mut registers)) {
            Err(AxiomError::Busy) => continue,
            result => result?,
        };
        let report = DeliveredReport::from_abi(&report).map_err(|_| AxiomError::InvalidArgument)?;
        let verified = ((report.process, report.thread) == (handoff.process, handoff.thread))
            .then_some(report.thread);
        let mut work = link.advance(LifecycleEvent::ReportReceived(report), verified)?;
        if let Some(LifecycleEffect::DispatchEvent { ticket, event }) = work {
            let access = GuestAccess {
                memory: &mut TicketMemory {
                    port,
                    ticket,
                    bounds,
                },
                vm: &mut vm,
            };
            let result = dispatch(
                &mut handler,
                (handoff, ticket, event),
                (access, &mut registers),
            );
            work = link.advance(result, None)?;
        }
        if let Some(LifecycleEffect::Answer { ticket, action }) = work {
            let answer = match action {
                AnswerAction::Resume => FaultAction::Resume(Some(&registers)),
                AnswerAction::EndThread => FaultAction::EndThread,
            };
            let outcome = match fault_answer(port, ticket.raw(), answer) {
                Ok(()) => AnswerOutcome::Committed,
                Err(AxiomError::NotFound) => AnswerOutcome::TicketVoid,
                Err(_) => AnswerOutcome::Rejected,
            };
            let _ = link.advance(LifecycleEvent::AnswerResult { ticket, outcome }, None)?;
        }
    }
}

fn dispatch(
    handler: &mut impl Handler,
    (handoff, ticket, event): (Handoff, Ticket, DispatchableEvent),
    (access, registers): (GuestAccess<'_, '_>, &mut Registers),
) -> LifecycleEvent {
    let result = match event {
        DispatchableEvent::Start => {
            *registers = Registers {
                rip: handoff.entry,
                rsp: handoff.stack,
                rflags: 0x202,
                ..Registers::default()
            };
            CallOutcome::Return {
                rax: 0,
                fs_base: None,
            }
        }
        DispatchableEvent::Syscall { abi, .. } => {
            let call = decode_syscall(abi, SyscallRegs::from(&*registers));
            handler.syscall(call, access)
        }
    };
    match result {
        CallOutcome::Return { rax, fs_base } => {
            registers.rax = rax;
            if let Some(base) = fs_base {
                registers.fs_base = base;
            }
            LifecycleEvent::Disposition {
                ticket,
                disposition: Disposition::Resume,
            }
        }
        CallOutcome::Exit { status, .. } => LifecycleEvent::Disposition {
            ticket,
            disposition: Disposition::Exit(status),
        },
        CallOutcome::Abort(_) => LifecycleEvent::Disposition {
            ticket,
            disposition: Disposition::Abort,
        },
        CallOutcome::TargetEnded => LifecycleEvent::TargetEnded,
    }
}
