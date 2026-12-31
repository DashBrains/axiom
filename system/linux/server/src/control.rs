use alloc::sync::Arc;
use linux_core::calls::{CallOutcome, LinuxCall};
use linux_core::lifecycle::{
    AdminEndCause, Effects, GuestLifecycle, GuestOutcome, GuestPresence, LifecycleEffect,
    LifecycleError, LifecycleEvent, MAX_STOP_CALLERS, RequestId, StopFailure, StopOutcome,
    ThreadLabel,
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
use crate::stops::{Caller, StopCommand, StopControl, StopNotice, Stops, send_notice};
use crate::worker::{self, Command, Link, Mailbox, Signal, interest};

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
const STOP_CONTROL: u64 = 4;
const STOP_CALLER: u64 = 5;
const STOP_WATCHES: usize = 4 + MAX_STOP_CALLERS;

pub struct RunOptions {
    pub deadline: Deadline,
}

fn send_port(port: &OwnedHandle, launcher: &OwnedHandle) -> Result<(), AxiomError> {
    let mut offer = port.duplicate(Rights::WRITE | Rights::TRANSFER)?;
    channel_send(
        launcher,
        PORT_OFFER,
        &mut [MessageTransfer::Move(&mut offer, Rights::WRITE)],
    )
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
    run(launcher, handler, (options, None))
}

/// Serves one guest and processes stop requests from `control` after handoff.
///
/// # Errors
///
/// Returns the native setup, wait, or transport error if the run cannot be
/// started or driven to settlement.
pub fn serve_controlled(
    launcher: OwnedHandle,
    handler: impl Handler,
    (options, control): (RunOptions, StopControl),
) -> Result<GuestOutcome, AxiomError> {
    run(launcher, handler, (options, Some(control)))
}

fn run(
    launcher: OwnedHandle,
    handler: impl Handler,
    (options, stops): (RunOptions, Option<StopControl>),
) -> Result<GuestOutcome, AxiomError> {
    let port = Arc::new(fault_port_create()?);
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
        stops: stops.map(Stops::new),
        handoff: None,
        stop_target: None,
        unissued_stop: false,
        in_flight: false,
        outcome: None,
    };

    let launcher = Launcher {
        endpoint: launcher,
        port: port.as_ref(),
    };
    let result = control.run(launcher, options.deadline);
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
    port: &'a OwnedHandle,
}

struct Control {
    state: GuestLifecycle,
    link: Link,
    targets: [Option<OwnedHandle>; MESSAGE_HANDLES],
    stops: Option<Stops>,
    handoff: Option<Handoff>,
    stop_target: Option<ThreadLabel>,
    unissued_stop: bool,
    in_flight: bool,
    outcome: Option<GuestOutcome>,
}

struct Watches {
    set: WaitSet,
    work: WaitEntry,
    worker: WaitEntry,
    guest: WaitEntry,
    stops: Option<WaitEntry>,
}

impl Control {
    fn run(
        &mut self,
        Launcher { endpoint, port }: Launcher<'_>,
        deadline: Deadline,
    ) -> Result<GuestOutcome, AxiomError> {
        // Reserve the worker and its waitable handle before the launcher can start.
        receive(&self.link.channel, (&mut [0], &mut []), Deadline::NEVER)?;
        let thread = self
            .link
            .mailbox
            .lock()
            .thread
            .take()
            .ok_or(AxiomError::InvalidHandle)?;
        if deadline.has_passed() {
            self.timeout_handoff()?;
            return self.outcome.ok_or(AxiomError::InvalidArgument);
        }
        match send_port(port, &endpoint) {
            Err(AxiomError::PeerClosed) => {
                self.step(LifecycleEvent::LauncherLost)?;
                return self.outcome.ok_or(AxiomError::InvalidArgument);
            }
            result => result?,
        }

        self.handoff(endpoint, deadline)?;
        if let Ok(guest) = self.process() {
            let capacity = if self.stops.is_some() {
                STOP_WATCHES
            } else {
                3
            };
            let set =
                WaitSet::new(u16::try_from(capacity).map_err(|_| AxiomError::InvalidArgument)?)?;
            let work = set.add(
                self.link.channel.as_handle()?,
                interest(WORK, Conditions::READABLE),
            )?;
            let guest = set.add(guest.as_handle()?, interest(GUEST, Conditions::SETTLED))?;

            let worker = set.add(thread.as_handle()?, interest(WORKER, Conditions::SETTLED))?;
            let stops = self
                .stops
                .as_ref()
                .map(|stops| {
                    set.add(
                        stops.control.0.as_handle()?,
                        interest(STOP_CONTROL, Conditions::READABLE | Conditions::CLOSED),
                    )
                })
                .transpose()?;
            let watches = Watches {
                set,
                work,
                worker,
                guest,
                stops,
            };
            self.drive(&watches, deadline)?;
        }
        self.outcome.ok_or(AxiomError::InvalidArgument)
    }

    fn timeout_handoff(&mut self) -> Result<(), AxiomError> {
        self.step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))?;
        self.step(LifecycleEvent::LauncherLost)
    }

    fn handoff(&mut self, launcher: OwnedHandle, deadline: Deadline) -> Result<(), AxiomError> {
        // Drain a whole ABI message so even malformed offers reveal their handles.
        let mut bytes = [0; MESSAGE_BYTES];
        let mut received = [const { None }; MESSAGE_HANDLES];
        let message = match receive(&launcher, (&mut bytes, &mut received), deadline) {
            Err(AxiomError::PeerClosed) => return self.step(LifecycleEvent::LauncherLost),
            Err(AxiomError::TimedOut) => return self.timeout_handoff(),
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
        self.handoff = Some(record);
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
        let mut basic_events = [Event::default(); 3];
        let mut stop_events = [Event::default(); STOP_WATCHES];
        let ready = if watches.stops.is_some() {
            stop_events.as_mut_slice()
        } else {
            basic_events.as_mut_slice()
        };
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
            let events = match watches.set.wait(ready, deadline) {
                Err(AxiomError::TimedOut) => continue,
                result => result?,
            };

            if events.iter().any(|event| event.key() == GUEST) {
                settlement = Some(process_exit_info(self.process()?)?.into());
                watches.set.remove(watches.guest)?;
                if !self.in_flight {
                    // A queued report cannot grant a hold after observed settlement.
                    continue;
                }
            }

            let (worker_closed, worker_reported) =
                if !worker_lost && events.iter().any(|event| event.key() == WORK) {
                    match self.link.drain() {
                        Ok(Signal::Work) => {
                            self.worker_event()?;
                            (false, true)
                        }
                        Ok(Signal::Stop) => {
                            let result = self
                                .link
                                .mailbox
                                .lock()
                                .stop_result
                                .take()
                                .ok_or(AxiomError::InvalidArgument)?;
                            match result {
                                Err(AxiomError::NotFound) => {
                                    self.step(LifecycleEvent::StopRequestFailed)?
                                }
                                result => result?,
                            }
                            (false, true)
                        }
                        Err(AxiomError::Busy) => (false, false),
                        Err(AxiomError::PeerClosed) => (true, false),
                        Err(error) => return Err(error),
                    }
                } else {
                    (false, false)
                };

            if !worker_lost
                && !worker_reported
                && (worker_closed || events.iter().any(|event| event.key() == WORKER))
            {
                worker_lost = true;
                watches.set.remove(watches.work)?;
                watches.set.remove(watches.worker)?;
                self.in_flight = false;
                self.step(LifecycleEvent::WorkerLost)?;
            }

            if settlement.is_none()
                && let Some(entry) = watches.stops
            {
                for event in events {
                    self.stop_event((&watches.set, entry), *event)?;
                }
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
        if let LifecycleEvent::ReportReceived(report) = event
            && self.stop_target.is_none()
            && self.handoff.is_some_and(|handoff| {
                (handoff.process, handoff.thread) == (report.process, report.thread)
            })
        {
            // Until both labels match a report, the handoff's thread is unverified.
            self.stop_target = Some(report.thread);
            if core::mem::take(&mut self.unissued_stop) {
                self.request_stop()?;
            }
        }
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

            let settled = process_end(process).and_then(|()| wait_settled(process));
            result = result.and(settled);
        }
        result
    }

    fn step(&mut self, event: LifecycleEvent) -> Result<(), AxiomError> {
        let effects = self
            .state
            .step(event)
            .map_err(|_| AxiomError::InvalidArgument)?;
        self.apply(&effects)
    }

    fn apply(&mut self, effects: &Effects) -> Result<(), AxiomError> {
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
                LifecycleEffect::RequestStop => self.request_stop()?,
                LifecycleEffect::StopReply { id, outcome } => {
                    self.notice(id, StopNotice::Reply(outcome))?;
                }
                LifecycleEffect::HoldRevoked { id, reason } => {
                    self.notice(id, StopNotice::Revoked(reason))?;
                }
            }
        }
        Ok(())
    }

    fn send(&self, command: Command) -> Result<(), AxiomError> {
        self.link.mailbox.lock().command = Some(command);
        self.signal(Signal::Work)
    }

    fn request_stop(&mut self) -> Result<(), AxiomError> {
        let Some(thread) = self.stop_target else {
            self.unissued_stop = true;
            return Ok(());
        };
        self.link.mailbox.lock().stop = Some(thread);
        self.signal(Signal::Stop)
    }

    fn signal(&self, signal: Signal) -> Result<(), AxiomError> {
        match self.link.signal(signal) {
            // The wait set reports a dead receiver as worker loss.
            Err(AxiomError::PeerClosed) => Ok(()),
            result => result,
        }
    }

    fn stop_event(
        &mut self,
        (set, entry): (&WaitSet, WaitEntry),
        event: Event,
    ) -> Result<(), AxiomError> {
        let Some(stops) = &mut self.stops else {
            return Ok(());
        };
        if event.key() == STOP_CALLER {
            let caller = stops
                .callers
                .iter()
                .flatten()
                .find(|caller| caller.watch.number() == event.entry())
                .map(|caller| caller.id);
            return if let Some(id) = caller {
                self.finish_stop(LifecycleEvent::CancelStop(id), id)
            } else {
                Ok(())
            };
        }
        if event.key() != STOP_CONTROL {
            return Ok(());
        }
        let command = if event.holds(Conditions::CLOSED) {
            Err(AxiomError::PeerClosed)
        } else {
            stops.control.next()
        };
        match command {
            Ok(StopCommand::Request(id, reply)) => {
                if stops.caller(id).is_some() {
                    return Ok(());
                }
                let Some(slot) = stops.callers.iter_mut().find(|caller| caller.is_none()) else {
                    return notice_to(
                        &reply,
                        StopNotice::Reply(StopOutcome::Failed(StopFailure::CapacityReached)),
                    );
                };
                let watch = set.add(
                    reply.as_handle()?,
                    interest(STOP_CALLER, Conditions::CLOSED),
                )?;
                *slot = Some(Caller { id, reply, watch });
                self.step(LifecycleEvent::StopRequested(id))
            }
            Ok(StopCommand::Cancel(id)) => self.finish_stop(LifecycleEvent::CancelStop(id), id),
            Ok(StopCommand::Release(id)) => self.finish_stop(LifecycleEvent::ReleaseStop(id), id),
            Err(AxiomError::Busy) => Ok(()),
            Err(AxiomError::PeerClosed) => {
                set.remove(entry)?;
                self.step(LifecycleEvent::CancelAllStops)?;
                self.stops = None;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn finish_stop(&mut self, event: LifecycleEvent, id: RequestId) -> Result<(), AxiomError> {
        let effects = match self.state.step(event) {
            Ok(effects) => effects,
            Err(LifecycleError::NotYetHeld(_)) => return Ok(()),
            Err(_) => return Err(AxiomError::InvalidArgument),
        };
        self.apply(&effects)?;
        if let Some(slot) = self.stops.as_mut().and_then(|stops| stops.caller(id)) {
            *slot = None;
        }
        Ok(())
    }

    fn notice(&mut self, id: RequestId, notice: StopNotice) -> Result<(), AxiomError> {
        let Some(slot) = self.stops.as_mut().and_then(|stops| stops.caller(id)) else {
            return Ok(());
        };
        if let Some(caller) = slot.as_ref() {
            notice_to(&caller.reply, notice)?;
        }
        if !matches!(notice, StopNotice::Reply(StopOutcome::Held(_))) {
            *slot = None;
        }
        Ok(())
    }

    fn process(&self) -> Result<&OwnedHandle, AxiomError> {
        let [primary, ..] = &self.targets;
        primary.as_ref().ok_or(AxiomError::InvalidHandle)
    }
}

fn notice_to(reply: &OwnedHandle, notice: StopNotice) -> Result<(), AxiomError> {
    match send_notice(reply, notice) {
        // The wait set also observes closure for any hold still in the model.
        Err(AxiomError::PeerClosed) => Ok(()),
        result => result,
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
