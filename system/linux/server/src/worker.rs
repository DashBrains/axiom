use alloc::sync::Arc;
use linux_core::calls::{CallOutcome, SyscallRegs, decode_syscall};
use linux_core::lifecycle::{
    AnswerAction, AnswerOutcome, DeliveredReport, DispatchableEvent, Disposition, LifecycleEvent,
    Ticket,
};
use user_runtime::abi::arch::x86_64::Registers;
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{
    Deadline, FaultAction, Mutex, OwnedHandle, channel_receive, channel_send, fault_answer,
    fault_receive, thread_self,
};
use user_runtime::{Event, Interest, WaitEntry, WaitSet};

use crate::control::{GuestAccess, Handler};
use crate::handoff::{Handoff, receive};
use crate::native::{NativeVm, TicketMemory};

pub(crate) enum Command {
    Start(Handoff, NativeVm, OwnedHandle),
    Dispatch(Ticket, DispatchableEvent),
    Answer(Ticket, AnswerAction),
    Receive,
}

#[derive(Default)]
pub(crate) struct Mailbox {
    pub thread: Option<OwnedHandle>,
    pub command: Option<Command>,
    pub event: Option<LifecycleEvent>,
}

/// The channel carries wakeups. A single typed slot in each direction carries
/// the data, so a kernel message never contains a Rust layout or a pointer.
pub(crate) struct Link {
    pub channel: OwnedHandle,
    pub mailbox: Arc<Mutex<Mailbox>>,
}

impl Link {
    pub(crate) fn signal(&self) -> Result<(), AxiomError> {
        channel_send(&self.channel, &[1], &mut [])
    }

    pub(crate) fn drain(&self) -> Result<(), AxiomError> {
        channel_receive(&self.channel, &mut [0], &mut []).map(|_| ())
    }

    fn command(&self) -> Result<Command, AxiomError> {
        receive(&self.channel, (&mut [0], &mut []), Deadline::NEVER)?;
        self.mailbox
            .lock()
            .command
            .take()
            .ok_or(AxiomError::InvalidArgument)
    }

    fn tell(&self, event: LifecycleEvent) -> Result<(), AxiomError> {
        self.mailbox.lock().event = Some(event);
        self.signal()
    }
}

pub(crate) fn watch(
    set: &WaitSet,
    handle: Handle,
    (key, conditions): (u64, Conditions),
) -> Result<WaitEntry, AxiomError> {
    set.add(
        handle,
        Interest {
            key,
            conditions: Some(conditions),
            is_once: false,
        },
    )
}

const CONTROL: u64 = 1;
const GUEST: u64 = 2;
const PORT: u64 = 3;

pub(crate) fn run(
    link: Link,
    port: OwnedHandle,
    mut handler: impl Handler,
) -> Result<(), AxiomError> {
    let thread = thread_self()?;
    link.mailbox.lock().thread = Some(thread);
    link.signal()?;

    let Command::Start(handoff, mut vm, launcher) = link.command()? else {
        return Err(AxiomError::InvalidArgument);
    };
    let bounds = vm.space.info()?;
    handler.accepted(launcher, bounds)?;
    let set = WaitSet::new(3)?;
    watch(
        &set,
        link.channel.as_handle()?,
        (CONTROL, Conditions::READABLE),
    )?;
    watch(&set, vm.process, (GUEST, Conditions::SETTLED))?;
    watch(
        &set,
        port.as_handle()?,
        (PORT, Conditions::READABLE | Conditions::CLOSED),
    )?;

    let mut ready = [Event::default(); 3];
    loop {
        let events = set.wait(&mut ready, Deadline::NEVER)?;
        if events
            .iter()
            .any(|event| matches!(event.key(), CONTROL | GUEST))
        {
            // Control owns settlement and cleanup. Stay alive until it closes
            // the channel so an ordinary guest exit never looks like worker loss.
            return match link.command() {
                Err(AxiomError::PeerClosed) => Ok(()),
                Err(error) => Err(error),
                Ok(_) => Err(AxiomError::InvalidArgument),
            };
        }
        if events.iter().any(|event| event.holds(Conditions::CLOSED)) {
            link.tell(LifecycleEvent::PortClosed)?;
            return link.command().map(|_| ());
        }

        let mut registers = Registers::default();
        let report = match fault_receive(&port, Some(&mut registers)) {
            Err(AxiomError::Busy) => continue,
            result => result?,
        };
        let report = DeliveredReport::from_abi(&report).map_err(|_| AxiomError::InvalidArgument)?;
        link.tell(LifecycleEvent::ReportReceived(report))?;

        let Command::Dispatch(ticket, event) = link.command()? else {
            return Err(AxiomError::InvalidArgument);
        };
        let result = match event {
            DispatchableEvent::Start => {
                registers = Registers {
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
                let mut memory = TicketMemory {
                    port: &port,
                    ticket,
                    bounds,
                };
                let call = decode_syscall(abi, SyscallRegs::from(&registers));
                handler.syscall(
                    call,
                    GuestAccess {
                        memory: &mut memory,
                        vm: &mut vm,
                    },
                )
            }
        };
        let event = match result {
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
        };
        link.tell(event)?;

        let Command::Answer(ticket, action) = link.command()? else {
            return Err(AxiomError::InvalidArgument);
        };
        let answer = match action {
            AnswerAction::Resume => FaultAction::Resume(Some(&registers)),
            AnswerAction::EndThread => FaultAction::EndThread,
        };
        let outcome = match fault_answer(&port, ticket.raw(), answer) {
            Ok(()) => AnswerOutcome::Committed,
            Err(AxiomError::NotFound) => AnswerOutcome::TicketVoid,
            Err(_) => AnswerOutcome::Rejected,
        };
        link.tell(LifecycleEvent::AnswerResult { ticket, outcome })?;
        if !matches!(link.command()?, Command::Receive) {
            return Err(AxiomError::InvalidArgument);
        }
    }
}
