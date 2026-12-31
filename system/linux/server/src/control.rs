use alloc::sync::Arc;
use linux_core::calls::{CallOutcome, LinuxCall};
use linux_core::lifecycle::{
    AdminEndCause, GuestLifecycle, GuestOutcome, GuestPresence, LifecycleEffect, LifecycleEvent,
};
use user_runtime::abi::channel::{MESSAGE_BYTES, MESSAGE_HANDLES};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::{AxiomError, ObjectKind, Rights};
use user_runtime::memory::AddressSpace;
use user_runtime::{
    Deadline, Event, MessageTransfer, Mutex, OwnedHandle, Received, WaitEntry, WaitSet,
    channel_create, channel_send, fault_port_create, object_wait, process_end, process_exit_info,
    thread,
};

use crate::handoff::{ACCEPTED, Handoff, PORT_OFFER, REJECTED, receive};
use crate::native::{NativeVm, TicketMemory};
use crate::worker::{self, Command, Link, Mailbox, interest};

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
    fn accepted(&mut self, bounds: AddressSpaceInfo) -> Result<(), AxiomError>;

    fn syscall(&mut self, call: LinuxCall, access: GuestAccess<'_, '_>) -> CallOutcome;
}

const WORK: u64 = 1;
const WORKER: u64 = 2;
const GUEST: u64 = 3;

pub struct RunOptions {
    pub deadline: Deadline,
}

/// A private launcher channel whose write-only fault-port copy has been sent.
pub struct Offered {
    port: OwnedHandle,
    launcher: OwnedHandle,
}

impl Offered {
    /// Offers a port before the service is ready to receive. One start report
    /// can wait on the port until the handoff is accepted.
    ///
    /// # Errors
    ///
    /// Returns the fault-port creation or channel send error.
    pub fn send(launcher: OwnedHandle) -> Result<Self, AxiomError> {
        let port = fault_port_create()?;
        send_port(&port, &launcher)?;
        Ok(Self { port, launcher })
    }

    pub const fn launcher(&self) -> &OwnedHandle {
        &self.launcher
    }
}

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
    let port = fault_port_create()?;
    run(
        Launch::Offer(Offered { port, launcher }),
        handler,
        options.deadline,
    )
}

/// Serves a guest whose port has already been offered.
///
/// # Errors
///
/// Returns the native setup, wait, or transport error if the run cannot be
/// started or driven to settlement.
pub fn serve_offered(
    offered: Offered,
    handler: impl Handler,
    options: RunOptions,
) -> Result<GuestOutcome, AxiomError> {
    run(Launch::Offered(offered), handler, options.deadline)
}

enum Launch {
    Offer(Offered),
    Offered(Offered),
}

fn send_port(port: &OwnedHandle, launcher: &OwnedHandle) -> Result<(), AxiomError> {
    let mut offer = port.duplicate(Rights::WRITE | Rights::TRANSFER)?;
    channel_send(
        launcher,
        PORT_OFFER,
        &mut [MessageTransfer::Move(&mut offer, Rights::WRITE)],
    )
}

fn run(
    launch: Launch,
    handler: impl Handler,
    deadline: Deadline,
) -> Result<GuestOutcome, AxiomError> {
    let send_offer = matches!(launch, Launch::Offer(_));
    let (Launch::Offer(Offered { port, launcher }) | Launch::Offered(Offered { port, launcher })) =
        launch;
    let port = Arc::new(port);
    let receiver = Arc::clone(&port);
    let (local, remote) = channel_create(1, 0)?;
    let mailbox = Arc::new(Mutex::new(Mailbox::default()));
    let worker_link = Link {
        channel: remote,
        mailbox: Arc::clone(&mailbox),
    };
    let worker = thread::spawn(move || worker::run(worker_link, &receiver, handler))?;
    let mut control = Control {
        state: GuestLifecycle::new(),
        link: Link {
            channel: local,
            mailbox,
        },
        targets: [const { None }; MESSAGE_HANDLES],
        in_flight: false,
        outcome: None,
    };

    let launcher = Launcher {
        endpoint: launcher,
        offer: send_offer.then_some(port.as_ref()),
    };
    let result = control.run(launcher, deadline);
    let settlement = control.settle_targets();
    drop(control);
    let joined = worker.join();
    // Control holds the unique receiver open until the guest and worker settle.
    drop(port);

    let outcome = result?;
    settlement?;
    if let Err(error) = joined
        && error != AxiomError::NotFound
    {
        return Err(error);
    }
    Ok(outcome)
}

struct Launcher<'a> {
    endpoint: OwnedHandle,
    offer: Option<&'a OwnedHandle>,
}

struct Control {
    state: GuestLifecycle,
    link: Link,
    targets: [Option<OwnedHandle>; MESSAGE_HANDLES],
    in_flight: bool,
    outcome: Option<GuestOutcome>,
}

struct Watches {
    set: WaitSet,
    work: WaitEntry,
    worker: WaitEntry,
    guest: WaitEntry,
}

impl Control {
    fn run(
        &mut self,
        Launcher { endpoint, offer }: Launcher<'_>,
        deadline: Deadline,
    ) -> Result<GuestOutcome, AxiomError> {
        // Reserve the worker and its waitable handle before the launcher can start.
        receive(&self.link.channel, (&mut [0], &mut []), deadline)?;
        let thread = self
            .link
            .mailbox
            .lock()
            .thread
            .take()
            .ok_or(AxiomError::InvalidHandle)?;
        if let Some(port) = offer {
            match send_port(port, &endpoint) {
                Err(AxiomError::PeerClosed) => {
                    self.step(LifecycleEvent::LauncherLost)?;
                    return self.outcome.ok_or(AxiomError::InvalidArgument);
                }
                result => result?,
            }
        }

        self.handoff(endpoint, deadline)?;
        if let Ok(guest) = self.process() {
            let set = WaitSet::new(3)?;
            let work = set.add(
                self.link.channel.as_handle()?,
                interest(WORK, Conditions::READABLE),
            )?;
            let guest = set.add(guest.as_handle()?, interest(GUEST, Conditions::SETTLED))?;

            let worker = set.add(thread.as_handle()?, interest(WORKER, Conditions::SETTLED))?;
            let watches = Watches {
                set,
                work,
                worker,
                guest,
            };
            self.drive(&watches, deadline)?;
        }
        self.outcome.ok_or(AxiomError::InvalidArgument)
    }

    fn handoff(&mut self, launcher: OwnedHandle, deadline: Deadline) -> Result<(), AxiomError> {
        // Drain a whole ABI message so even malformed offers reveal their handles.
        let mut bytes = [0; MESSAGE_BYTES];
        let mut received = [const { None }; MESSAGE_HANDLES];
        let message = match receive(&launcher, (&mut bytes, &mut received), deadline) {
            Err(AxiomError::PeerClosed) => return self.step(LifecycleEvent::LauncherLost),
            Err(AxiomError::TimedOut) => {
                self.step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))?;
                return self.step(LifecycleEvent::LauncherLost);
            }
            result => result?,
        };
        let prepared = if message.handles == 2 {
            bytes
                .get(..message.bytes)
                .and_then(Handoff::decode)
                .and_then(|record| prepare(record, &mut received))
        } else {
            None
        };
        let [process, ..] = &mut self.targets;
        let Some((record, vm, bounds)) = prepared else {
            return self.reject(&launcher, received);
        };

        let [first, ..] = &mut received;
        *process = first.take().map(|process| process.handle);
        if channel_send(&launcher, ACCEPTED, &mut []).is_err() {
            return self.step(LifecycleEvent::HandoffIncomplete(
                GuestPresence::GuestExists,
            ));
        }

        self.step(LifecycleEvent::HandoffCompleted {
            process: record.process,
            thread: record.thread,
        })?;
        self.send(Command::Start(record, vm, bounds))
    }

    fn reject(
        &mut self,
        launcher: &OwnedHandle,
        received: [Option<Received>; MESSAGE_HANDLES],
    ) -> Result<(), AxiomError> {
        let usable = received.into_iter().flatten().filter(|received| {
            received.kind() == Some(ObjectKind::Process)
                && received
                    .rights()
                    .is_some_and(|rights| rights.contains(Rights::ADMIN | Rights::READ))
        });
        for (slot, received) in self.targets.iter_mut().zip(usable) {
            *slot = Some(received.handle);
        }
        let presence = if self.process().is_ok() {
            GuestPresence::GuestExists
        } else {
            GuestPresence::NoGuest
        };
        self.step(LifecycleEvent::HandoffIncomplete(presence))?;
        let _rejection = channel_send(launcher, REJECTED, &mut []);
        Ok(())
    }

    fn drive(&mut self, watches: &Watches, mut deadline: Deadline) -> Result<(), AxiomError> {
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
            if deadline.has_passed() {
                self.step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))?;
                deadline = Deadline::NEVER;
            }
            let events = match watches.set.wait(&mut ready, deadline) {
                Err(AxiomError::TimedOut) => continue,
                result => result?,
            };

            if events.iter().any(|event| event.key() == GUEST) {
                settlement = Some(process_exit_info(self.process()?)?.into());
                watches.set.remove(watches.guest)?;
            }

            let mut worker_closed = false;
            if !worker_lost && events.iter().any(|event| event.key() == WORK) {
                match self.link.drain() {
                    Ok(()) => {
                        self.worker_event()?;
                        continue;
                    }
                    Err(AxiomError::Busy) => {}
                    Err(AxiomError::PeerClosed) => worker_closed = true,
                    Err(error) => return Err(error),
                }
            }

            if !worker_lost && (worker_closed || events.iter().any(|event| event.key() == WORKER)) {
                worker_lost = true;
                watches.set.remove(watches.work)?;
                watches.set.remove(watches.worker)?;
                self.in_flight = false;
                self.step(LifecycleEvent::WorkerLost)?;
            }
        }
        Ok(())
    }

    fn worker_event(&mut self) -> Result<(), AxiomError> {
        let event = self
            .link
            .mailbox
            .lock()
            .event
            .take()
            .ok_or(AxiomError::InvalidArgument)?;
        // This result retires the previous command. The model may issue the next one.
        self.in_flight = false;
        self.step(event)?;
        if matches!(event, LifecycleEvent::AnswerResult { .. }) {
            // The worker cannot publish its next report until control drains this result.
            self.send(Command::Receive)?;
        }
        Ok(())
    }

    fn settle_targets(&self) -> Result<(), AxiomError> {
        let mut result = Ok(());
        for (index, process) in self.targets.iter().enumerate() {
            let Some(process) = process else { continue };
            if index == 0 && self.state.is_settled() {
                continue;
            }

            let end = process_end(process);
            let settled = wait_settled(process);
            result = result.and(end).and(settled);
        }
        result
    }

    fn step(&mut self, event: LifecycleEvent) -> Result<(), AxiomError> {
        let effects = self
            .state
            .step(event)
            .map_err(|_| AxiomError::InvalidArgument)?;
        for effect in effects.iter() {
            match effect {
                LifecycleEffect::EndProcess => process_end(self.process()?)?,
                // The common teardown releases the native handle after settlement.
                LifecycleEffect::ReleaseResources => {}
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
            // The wait set reports a dead receiver as worker loss.
            Err(AxiomError::PeerClosed) => Ok(()),
            result => result,
        }
    }

    fn process(&self) -> Result<&OwnedHandle, AxiomError> {
        let [primary, ..] = &self.targets;
        primary.as_ref().ok_or(AxiomError::InvalidHandle)
    }
}

fn prepare(
    record: Handoff,
    received: &mut [Option<Received>; MESSAGE_HANDLES],
) -> Option<(Handoff, NativeVm, AddressSpaceInfo)> {
    let [process, space, ..] = received;
    let record = record.validate(process.as_ref()?, space.as_ref()?).ok()?;
    let space = AddressSpace::from_owned(space.take()?.handle).ok()?;
    let bounds = space.info().ok()?;
    let window = bounds.lowest..bounds.end;
    if !window.contains(&record.entry) || !window.contains(&record.stack) {
        return None;
    }
    Some((record, NativeVm { space }, bounds))
}

fn wait_settled(process: &OwnedHandle) -> Result<(), AxiomError> {
    object_wait(process.as_handle()?, Conditions::SETTLED, Deadline::NEVER).map(|_| ())
}
