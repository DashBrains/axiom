use alloc::sync::Arc;
use linux_core::calls::{CallOutcome, LinuxCall};
use linux_core::lifecycle::{
    AdminEndCause, GuestLifecycle, GuestOutcome, GuestPresence, LifecycleEffect, LifecycleEvent,
};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::{AxiomError, ObjectKind, Rights};
use user_runtime::memory::AddressSpace;
use user_runtime::{
    Deadline, Mutex, OwnedHandle, Received, channel_create, channel_send, fault_port_create,
    process_end, process_exit_info, thread,
};
use user_runtime::{Event, WaitEntry, WaitSet};

use crate::handoff::{ACCEPTED, Handoff, PORT_OFFER, REJECTED, receive};
use crate::native::{NativeVm, TicketMemory};
use crate::worker::{self, Command, Link, Mailbox, watch};

/// Native effects available while the only guest thread is stopped.
pub struct GuestAccess<'a, 'ticket> {
    pub memory: &'a mut TicketMemory<'ticket>,
    pub vm: &'a mut NativeVm,
}

/// The worker passes the decoded call and native effect interfaces to the
/// handler. The handler has no authority to answer tickets or end a process.
pub trait Handler: Send + 'static {
    /// Initializes guest state on the worker after control accepts handoff.
    ///
    /// # Errors
    ///
    /// Returns a setup error if the guest state cannot be initialized.
    fn accepted(
        &mut self,
        launcher: OwnedHandle,
        bounds: AddressSpaceInfo,
    ) -> Result<(), AxiomError>;

    fn syscall(&mut self, call: LinuxCall, access: GuestAccess<'_, '_>) -> CallOutcome;
}

const WORK: u64 = 1;
const WORKER: u64 = 2;
const GUEST: u64 = 3;

/// Serves one guest, releasing its resources and observing its final outcome
/// before returning. The launcher and service share a private channel.
///
/// # Errors
///
/// Returns the native setup, wait, or transport error if the run cannot be
/// started or driven to settlement.
pub fn serve(
    launcher: OwnedHandle,
    handler: impl Handler,
    options: RunOptions,
) -> Result<GuestOutcome, AxiomError> {
    let deadline = options.deadline;
    let port = fault_port_create()?;
    let mut offer = port.duplicate(Rights::WRITE | Rights::TRANSFER)?;
    let (local, remote) = channel_create(1, 0)?;
    let mailbox = Arc::new(Mutex::new(Mailbox::default()));
    let worker_link = Link {
        channel: remote,
        mailbox: Arc::clone(&mailbox),
    };
    let worker = thread::spawn(move || worker::run(worker_link, port, handler))?;
    let link = Link {
        channel: local,
        mailbox,
    };
    receive(&link.channel, (&mut [0], &mut []), deadline)?;
    let worker_thread = link
        .mailbox
        .lock()
        .thread
        .take()
        .ok_or(AxiomError::InvalidHandle)?;
    let mut control = Control {
        state: GuestLifecycle::new(),
        link,
        process: None,
        in_flight: false,
        outcome: None,
    };

    control.handoff(launcher, (&mut offer, options))?;
    if let Some(process) = &control.process {
        let set = WaitSet::new(3)?;
        let work = watch(
            &set,
            control.link.channel.as_handle()?,
            (WORK, Conditions::READABLE),
        )?;
        let thread = watch(
            &set,
            worker_thread.as_handle()?,
            (WORKER, Conditions::SETTLED),
        )?;
        let guest = watch(&set, process.as_handle()?, (GUEST, Conditions::SETTLED))?;
        control.drive((&set, [work, thread, guest]), deadline)?;
    }

    drop(control.link);
    drop(worker_thread);
    // The worker can see channel closure while holding a reported ticket after
    // a rejection or after the guest ends. Guest settlement is already known.
    let _worker_result = worker.join();
    control.outcome.ok_or(AxiomError::InvalidArgument)
}

pub struct RunOptions {
    pub deadline: Deadline,
    /// Exercise a queued handoff whose sender has already died.
    #[cfg(feature = "probe")]
    pub wait_for_launcher_death: bool,
}

struct Control {
    state: GuestLifecycle,
    link: Link,
    process: Option<OwnedHandle>,
    in_flight: bool,
    outcome: Option<GuestOutcome>,
}

impl Control {
    fn handoff(
        &mut self,
        launcher: OwnedHandle,
        (offer, options): (&mut OwnedHandle, RunOptions),
    ) -> Result<(), AxiomError> {
        match channel_send(
            &launcher,
            PORT_OFFER,
            &mut [user_runtime::MessageTransfer::Move(offer, Rights::WRITE)],
        ) {
            Err(AxiomError::PeerClosed) => return self.step(LifecycleEvent::LauncherLost),
            result => result?,
        }

        #[cfg(feature = "probe")]
        if options.wait_for_launcher_death {
            user_runtime::object_wait(launcher.as_handle()?, Conditions::CLOSED, options.deadline)?;
        }
        let mut bytes = [0; Handoff::SIZE];
        let mut received = [const { None }; 2];
        let message = match receive(&launcher, (&mut bytes, &mut received), options.deadline) {
            Err(AxiomError::PeerClosed) => return self.step(LifecycleEvent::LauncherLost),
            Err(AxiomError::TimedOut) => {
                self.step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))?;
                return self.step(LifecycleEvent::LauncherLost);
            }
            result => result?,
        };
        let [process, space] = received;
        let record = bytes.get(..message.bytes).and_then(Handoff::decode);
        let (Some(process), Some(space)) = (process, space) else {
            return self.reject(&launcher, None);
        };
        let record = record
            .ok_or(AxiomError::InvalidArgument)
            .and_then(|record| record.validate(&process, &space));
        let Ok(record) = record else {
            return self.reject(&launcher, Some(process));
        };
        let space = AddressSpace::from_owned(space.handle)?;
        let bounds = space.info()?;
        if !(bounds.lowest..bounds.end).contains(&record.entry)
            || !(bounds.lowest..bounds.end).contains(&record.stack)
        {
            return self.reject(&launcher, Some(process));
        }

        self.process = Some(process.handle);
        if channel_send(&launcher, ACCEPTED, &mut []).is_err() {
            return self.step(LifecycleEvent::HandoffIncomplete(
                GuestPresence::GuestExists,
            ));
        }

        self.step(LifecycleEvent::HandoffCompleted {
            process: record.process,
            thread: record.thread,
        })?;
        let vm = NativeVm {
            space,
            process: self.process()?.as_handle()?,
        };
        self.send(Command::Start(record, vm, launcher))
    }

    fn reject(
        &mut self,
        launcher: &OwnedHandle,
        process: Option<Received>,
    ) -> Result<(), AxiomError> {
        self.process = process
            .filter(|process| {
                process.kind() == Some(ObjectKind::Process)
                    && process
                        .rights()
                        .is_some_and(|rights| rights.contains(Rights::ADMIN | Rights::READ))
            })
            .map(|process| process.handle);
        let presence = if self.process.is_some() {
            GuestPresence::GuestExists
        } else {
            GuestPresence::NoGuest
        };
        self.step(LifecycleEvent::HandoffIncomplete(presence))?;
        let _rejection = channel_send(launcher, REJECTED, &mut []);
        Ok(())
    }

    fn drive(
        &mut self,
        (set, [work_entry, worker_entry, guest_entry]): (&WaitSet, [WaitEntry; 3]),
        mut deadline: Deadline,
    ) -> Result<(), AxiomError> {
        let mut ready = [Event::default(); 3];
        let mut worker_lost = false;
        let mut settlement = None;
        while !self.state.is_settled() {
            if !self.in_flight
                && let Some(end) = settlement.take()
            {
                self.step(LifecycleEvent::ProcessSettled(end))?;
                continue;
            }
            let events = match set.wait(&mut ready, deadline) {
                Err(AxiomError::TimedOut) if !self.in_flight => {
                    self.step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))?;
                    deadline = Deadline::NEVER;
                    continue;
                }
                result => result?,
            };

            if events.iter().any(|event| event.key() == GUEST) {
                settlement = Some(process_exit_info(self.process()?)?.into());
                set.remove(guest_entry)?;
            }

            if !worker_lost && events.iter().any(|event| event.key() == WORK) {
                match self.link.drain() {
                    Ok(()) => {
                        let event = self
                            .link
                            .mailbox
                            .lock()
                            .event
                            .take()
                            .ok_or(AxiomError::InvalidArgument)?;
                        self.in_flight = false;
                        self.step(event)?;
                        if matches!(event, LifecycleEvent::AnswerResult { .. }) {
                            self.send(Command::Receive)?;
                        }
                        continue;
                    }
                    Err(AxiomError::PeerClosed) => {}
                    Err(error) => return Err(error),
                }
            }
            if !worker_lost
                && events
                    .iter()
                    .any(|event| matches!(event.key(), WORKER | WORK))
            {
                worker_lost = true;
                for entry in [work_entry, worker_entry] {
                    set.remove(entry)?;
                }
                self.in_flight = false;
                self.step(LifecycleEvent::WorkerLost)?;
            }
        }
        Ok(())
    }

    fn step(&mut self, event: LifecycleEvent) -> Result<(), AxiomError> {
        let effects = self
            .state
            .step(event)
            .map_err(|_| AxiomError::InvalidArgument)?;
        for effect in effects.iter() {
            match effect {
                LifecycleEffect::EndProcess => process_end(self.process()?)?,
                LifecycleEffect::ReleaseResources => drop(self.process.take()),
                LifecycleEffect::ReportOutcome(outcome) => self.outcome = Some(outcome),
                LifecycleEffect::DispatchEvent { ticket, event } => {
                    self.in_flight = true;
                    self.send(Command::Dispatch(ticket, event))?;
                }
                LifecycleEffect::Answer { ticket, action } => {
                    self.in_flight = true;
                    self.send(Command::Answer(ticket, action))?;
                }
                LifecycleEffect::RequestStop
                | LifecycleEffect::StopReply { .. }
                | LifecycleEffect::HoldRevoked { .. } => return Err(AxiomError::Unsupported),
            }
        }
        Ok(())
    }

    fn send(&self, command: Command) -> Result<(), AxiomError> {
        self.link.mailbox.lock().command = Some(command);
        match self.link.signal() {
            // A dead receiver is observed by drive as worker loss.
            Err(AxiomError::PeerClosed) => Ok(()),
            result => result,
        }
    }

    fn process(&self) -> Result<&OwnedHandle, AxiomError> {
        self.process.as_ref().ok_or(AxiomError::InvalidHandle)
    }
}
