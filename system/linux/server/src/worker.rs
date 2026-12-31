use alloc::sync::Arc;
use linux_core::calls::{CallOutcome, SyscallRegs, decode_syscall};
use linux_core::lifecycle::{
    AnswerAction, AnswerOutcome, DeliveredReport, DispatchableEvent, Disposition, LifecycleEvent,
    ThreadLabel, Ticket,
};
use user_runtime::abi::AxiomError;
use user_runtime::abi::arch::x86_64::Registers;
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::{
    Deadline, FaultAction, Mutex, OwnedHandle, channel_receive, channel_send, fault_answer,
    fault_receive, fault_stop, thread_self,
};
use user_runtime::{Event, Interest, WaitSet};

use crate::control::{GuestAccess, Handler};
use crate::handoff::{Handoff, receive};
use crate::native::{NativeVm, TicketMemory};

pub(crate) enum Command {
    Start(Handoff, NativeVm, AddressSpaceInfo),
    Dispatch(Ticket, DispatchableEvent),
    Answer(Ticket, AnswerAction),
    Receive,
}

#[derive(Default)]
pub(crate) struct Mailbox {
    pub thread: Option<OwnedHandle>,
    pub command: Option<Command>,
    pub event: Option<LifecycleEvent>,
    pub stop: Option<ThreadLabel>,
    pub stop_result: Option<Result<(), AxiomError>>,
}

#[derive(Clone, Copy)]
pub(crate) enum Signal {
    Work,
    Stop,
}

impl Signal {
    fn decode(byte: [u8; 1]) -> Result<Self, AxiomError> {
        match byte {
            [1] => Ok(Self::Work),
            [2] => Ok(Self::Stop),
            _ => Err(AxiomError::InvalidArgument),
        }
    }
}

/// One typed slot per direction for ticket work and another for a stop that
/// overlaps that work. FIFO channel signals tell the receiver which to drain.
pub(crate) struct Link {
    pub channel: OwnedHandle,
    pub mailbox: Arc<Mutex<Mailbox>>,
}

impl Link {
    pub(crate) fn signal(&self, signal: Signal) -> Result<(), AxiomError> {
        let byte = match signal {
            Signal::Work => 1,
            Signal::Stop => 2,
        };
        channel_send(&self.channel, &[byte], &mut [])
    }

    pub(crate) fn drain(&self) -> Result<Signal, AxiomError> {
        let mut byte = [0];
        channel_receive(&self.channel, &mut byte, &mut [])?;
        Signal::decode(byte)
    }

    fn next(&self, port: &OwnedHandle) -> Result<Option<Command>, AxiomError> {
        let mut byte = [0];
        receive(&self.channel, (&mut byte, &mut []), Deadline::NEVER)?;
        match Signal::decode(byte)? {
            Signal::Work => self
                .mailbox
                .lock()
                .command
                .take()
                .map(Some)
                .ok_or(AxiomError::InvalidArgument),
            Signal::Stop => {
                let thread = self
                    .mailbox
                    .lock()
                    .stop
                    .take()
                    .ok_or(AxiomError::InvalidArgument)?;
                let result = fault_stop(port, thread.raw());
                self.mailbox.lock().stop_result = Some(result);
                self.signal(Signal::Stop)?;
                Ok(None)
            }
        }
    }

    fn command(&self, port: &OwnedHandle) -> Result<Command, AxiomError> {
        loop {
            if let Some(command) = self.next(port)? {
                return Ok(command);
            }
        }
    }

    fn tell(&self, event: LifecycleEvent) -> Result<(), AxiomError> {
        self.mailbox.lock().event = Some(event);
        self.signal(Signal::Work)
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
    // The join handle has no waitable thread handle. Publish one for control.
    let thread = thread_self()?;
    link.mailbox.lock().thread = Some(thread);
    link.signal(Signal::Work)?;

    let Command::Start(handoff, mut vm, bounds) = link.command(port)? else {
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
            // Control owns settlement and cleanup. Stay alive until it closes
            // the channel so an ordinary guest exit never looks like worker loss.
            match link.next(port) {
                Ok(None) => continue,
                Err(AxiomError::PeerClosed) => return Ok(()),
                Err(error) => return Err(error),
                Ok(Some(_)) => return Err(AxiomError::InvalidArgument),
            }
        }
        let mut registers = Registers::default();
        let report = match fault_receive(port, Some(&mut registers)) {
            Err(AxiomError::Busy) => continue,
            result => result?,
        };
        let report = DeliveredReport::from_abi(&report).map_err(|_| AxiomError::InvalidArgument)?;
        link.tell(LifecycleEvent::ReportReceived(report))?;

        let mut command = link.command(port)?;
        if let Command::Dispatch(ticket, event) = command {
            let access = GuestAccess {
                memory: &mut TicketMemory {
                    port,
                    ticket,
                    bounds,
                },
                vm: &mut vm,
            };
            let event = dispatch(
                &mut handler,
                (handoff, ticket, event),
                (access, &mut registers),
            );
            link.tell(event)?;
            command = link.command(port)?;
        }

        let Command::Answer(ticket, action) = command else {
            return Err(AxiomError::InvalidArgument);
        };
        let answer = match action {
            AnswerAction::Resume => FaultAction::Resume(Some(&registers)),
            AnswerAction::EndThread => FaultAction::EndThread,
        };
        let outcome = match fault_answer(port, ticket.raw(), answer) {
            Ok(()) => AnswerOutcome::Committed,
            Err(AxiomError::NotFound) => AnswerOutcome::TicketVoid,
            Err(_) => AnswerOutcome::Rejected,
        };
        link.tell(LifecycleEvent::AnswerResult { ticket, outcome })?;
        if !matches!(link.command(port)?, Command::Receive) {
            return Err(AxiomError::InvalidArgument);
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
