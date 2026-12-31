use alloc::sync::Arc;
use linux_core::calls::{CallOutcome, LinuxCall};
use linux_core::lifecycle::{
    AdminEndCause, GuestOutcome, GuestPresence, LifecycleEffect, LifecycleEvent, MAX_STOP_CALLERS,
    RequestId, StopFailure, StopOutcome,
};
use user_runtime::abi::channel::{MESSAGE_BYTES, MESSAGE_HANDLES};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::{AxiomError, ObjectKind, Rights};
use user_runtime::memory::AddressSpace;
use user_runtime::{
    Deadline, Event, MessageTransfer, Mutex, OwnedHandle, Received, WaitEntry, WaitSet,
    channel_create, channel_send, fault_port_create, fault_stop, object_wait, process_end,
    process_exit_info, thread,
};

use crate::handoff::{ACCEPTED, Handoff, PORT_OFFER, REJECTED, receive};
use crate::native::{NativeVm, TicketMemory};
use crate::stops::{Caller, StopCommand, StopControl, StopNotice, Stops, send_notice};
use crate::worker::{self, Link, Prepared, Shared, Startup, interest};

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
    let setup = || {
        let port = Arc::new(fault_port_create()?);
        let receiver = Arc::clone(&port);
        let (local, remote) = channel_create(1, 0)?;
        let shared = Arc::new(Mutex::new(Shared::new()));
        let worker_link = Link {
            channel: remote,
            shared: Arc::clone(&shared),
        };
        let worker = thread::spawn(move || worker::run(worker_link, &receiver, handler))?;
        let link = Link {
            channel: local,
            shared,
        };
        Ok((port, link, worker))
    };
    let (port, link, worker) = match setup() {
        Ok(setup) => setup,
        Err(error) => {
            // Free the launcher handle before receiving a reply endpoint.
            drop(launcher);
            if let Some(stops) = &stops {
                stops.reject_queued(StopFailure::BeforeHandoff);
            }
            return Err(error);
        }
    };
    let mut control = Control {
        port: &port,
        link,
        targets: [const { None }; MESSAGE_HANDLES],
        stops: stops.map(Stops::new),
        accepted: false,
    };
    let result = control.run(launcher, options.deadline);
    if result.is_err() {
        let _end = control.step(LifecycleEvent::AdminEnd(AdminEndCause::Cancelled));
    }
    let settlement = control.settle_targets();
    control.reject_queued_stops();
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

struct Control<'a> {
    port: &'a OwnedHandle,
    link: Link,
    targets: [Option<OwnedHandle>; MESSAGE_HANDLES],
    stops: Option<Stops>,
    accepted: bool,
}

struct Watches {
    set: WaitSet,
    work: WaitEntry,
    worker: WaitEntry,
    stops: Option<WaitEntry>,
}

impl Control<'_> {
    fn run(
        &mut self,
        launcher: OwnedHandle,
        deadline: Deadline,
    ) -> Result<GuestOutcome, AxiomError> {
        // Reserve the worker and its waitable handle before the launcher can start.
        self.link.wait()?;
        let Startup::Ready(thread) = self.link.take_startup() else {
            return Err(AxiomError::InvalidHandle);
        };
        if deadline.has_passed() {
            self.timeout_handoff()?;
            return self.outcome();
        }
        match send_port(self.port, &launcher) {
            Err(AxiomError::PeerClosed) => {
                self.step(LifecycleEvent::LauncherLost)?;
                return self.outcome();
            }
            result => result?,
        }

        self.handoff(launcher, deadline)?;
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
            set.add(guest.as_handle()?, interest(GUEST, Conditions::SETTLED))?;

            let worker = set.add(thread.as_handle()?, interest(WORKER, Conditions::SETTLED))?;
            let stops = self
                .stops
                .as_ref()
                .map(|stops| {
                    set.add(
                        stops.control.0.as_handle()?,
                        interest(STOP_CONTROL, Conditions::READABLE),
                    )
                })
                .transpose()?;
            let watches = Watches {
                set,
                work,
                worker,
                stops,
            };
            self.drive(&watches, deadline)?;
        }
        self.outcome()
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
        self.accepted = true;
        self.link.publish_startup(Startup::Accepted(Prepared {
            handoff: record,
            vm,
            bounds,
        }))?;
        self.wake_worker()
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
        while !self.link.shared.lock().lifecycle.is_settled() {
            if deadline.has_passed() {
                self.step(LifecycleEvent::AdminEnd(AdminEndCause::Timeout))?;
                deadline = Deadline::NEVER;
            }
            let events = match watches.set.wait(ready, deadline) {
                Err(AxiomError::TimedOut) => continue,
                result => result?,
            };

            if events.iter().any(|event| event.key() == GUEST) {
                let end = process_exit_info(self.process()?)?.into();
                self.step(LifecycleEvent::ProcessSettled(end))?;
                break;
            }

            let mut worker_lost = events.iter().any(|event| event.key() == WORKER);
            if !worker_lost && events.iter().any(|event| event.key() == WORK) {
                match self.link.drain() {
                    Ok(()) | Err(AxiomError::Busy) => self.flush()?,
                    Err(AxiomError::PeerClosed) => worker_lost = true,
                    Err(error) => return Err(error),
                }
            }
            if worker_lost {
                watches.set.remove(watches.work)?;
                watches.set.remove(watches.worker)?;
                self.step(LifecycleEvent::WorkerLost)?;
            }

            if let Some(entry) = watches.stops {
                for event in events {
                    self.stop_event((&watches.set, entry), *event)?;
                }
            }
        }
        Ok(())
    }

    fn outcome(&self) -> Result<GuestOutcome, AxiomError> {
        self.link
            .shared
            .lock()
            .lifecycle
            .outcome()
            .ok_or(AxiomError::InvalidArgument)
    }

    fn settle_targets(&self) -> Result<(), AxiomError> {
        let mut result = Ok(());
        for (index, process) in self.targets.iter().enumerate() {
            let Some(process) = process else { continue };
            if index == 0 && self.link.shared.lock().lifecycle.is_settled() {
                continue;
            }

            let settled = process_end(process).and_then(|()| wait_settled(process));
            result = result.and(settled);
        }
        result
    }

    fn reject_queued_stops(&self) {
        let Some(stops) = &self.stops else { return };
        let reason = if self.accepted {
            StopFailure::AlreadySettled
        } else {
            StopFailure::BeforeHandoff
        };
        stops.control.reject_queued(reason);
    }

    fn step(&mut self, event: LifecycleEvent) -> Result<(), AxiomError> {
        let (effects, defer_request) = loop {
            let mut guard = self.link.shared.lock();
            let shared = &mut *guard;
            let Some(effects) = shared
                .lifecycle
                .step_control(event, &shared.notices)
                .map_err(|_| AxiomError::InvalidArgument)?
            else {
                drop(guard);
                self.flush_notices()?;
                continue;
            };
            let defer_request = shared.verified.is_none()
                && effects
                    .iter()
                    .any(|effect| effect == LifecycleEffect::RequestStop);
            if defer_request {
                shared.deferred_stop = true;
            }
            if shared.lifecycle.pending_stop_thread().is_none() {
                shared.deferred_stop = false;
            }
            break (effects, defer_request);
        };
        for effect in effects.iter() {
            if !defer_request || effect != LifecycleEffect::RequestStop {
                self.apply_effect(effect)?;
            }
        }
        self.flush_deferred_stop()
    }

    fn flush(&mut self) -> Result<(), AxiomError> {
        self.flush_notices()?;
        self.flush_deferred_stop()
    }

    fn flush_notices(&mut self) -> Result<(), AxiomError> {
        let mut failed = [None; MAX_STOP_CALLERS];
        let mut slots = failed.iter_mut();
        loop {
            let effect = self.link.shared.lock().notices.pop_front();
            let Some(effect) = effect else { break };
            if let LifecycleEffect::StopReply {
                id,
                outcome: outcome @ StopOutcome::Held(_),
            } = effect
            {
                if !self.notice(id, StopNotice::Reply(outcome)) {
                    *slots.next().ok_or(AxiomError::InvalidArgument)? = Some(id);
                }
            } else {
                self.apply_effect(effect)?;
            }
        }
        // These callers still hold the ticket while the earlier notices are sent.
        for id in failed.into_iter().flatten() {
            self.step(LifecycleEvent::CancelStop(id))?;
        }
        Ok(())
    }

    fn flush_deferred_stop(&mut self) -> Result<(), AxiomError> {
        let stop = {
            let shared = self.link.shared.lock();
            shared.verified.is_some() && shared.deferred_stop
        };
        if stop {
            self.request_stop()?;
            self.link.shared.lock().deferred_stop = false;
            self.wake_worker()?;
        }
        Ok(())
    }

    fn apply_effect(&mut self, effect: LifecycleEffect) -> Result<(), AxiomError> {
        match effect {
            LifecycleEffect::EndProcess => process_end(self.process()?),
            LifecycleEffect::ReleaseResources | LifecycleEffect::ReportOutcome(_) => Ok(()),
            LifecycleEffect::DispatchEvent { .. } | LifecycleEffect::Answer { .. } => {
                self.wake_worker()
            }
            LifecycleEffect::RequestStop => self.request_stop(),
            LifecycleEffect::StopReply { id, outcome } => {
                let _sent = self.notice(id, StopNotice::Reply(outcome));
                Ok(())
            }
            LifecycleEffect::HoldRevoked { id, reason } => {
                let _sent = self.notice(id, StopNotice::Revoked(reason));
                Ok(())
            }
        }
    }

    fn request_stop(&mut self) -> Result<(), AxiomError> {
        let thread = {
            let shared = self.link.shared.lock();
            let Some(thread) = shared.lifecycle.pending_stop_thread() else {
                return Ok(());
            };
            if shared.verified != Some(thread) {
                return Ok(());
            }
            thread
        };
        match fault_stop(self.port, thread.raw()) {
            Err(AxiomError::NotFound) => self.step(LifecycleEvent::StopRequestFailed),
            result => result,
        }
    }

    fn wake_worker(&self) -> Result<(), AxiomError> {
        match self.link.wake() {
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
        match stops.control.next() {
            Ok(Some(StopCommand::Request(id, reply))) => {
                if stops.caller(id).is_some() {
                    return Ok(());
                }
                let Some(slot) = stops.callers.iter_mut().find(|caller| caller.is_none()) else {
                    let _reply = send_notice(
                        &reply,
                        StopNotice::Reply(StopOutcome::Failed(StopFailure::CapacityReached)),
                    );
                    return Ok(());
                };
                let Ok(watch) = set.add(
                    reply.as_handle()?,
                    interest(STOP_CALLER, Conditions::CLOSED),
                ) else {
                    return Ok(());
                };
                *slot = Some(Caller {
                    id,
                    reply,
                    watch,
                    acknowledged: false,
                });
                self.step(LifecycleEvent::StopRequested(id))
            }
            Ok(Some(StopCommand::Cancel(id))) => {
                self.finish_stop(LifecycleEvent::CancelStop(id), id)
            }
            Ok(Some(StopCommand::Release(id))) => {
                // Judge the release as received, before sending any pending Held reply.
                if !stops
                    .caller(id)
                    .and_then(|slot| slot.as_ref())
                    .is_some_and(|caller| caller.acknowledged)
                {
                    return Ok(());
                }
                self.finish_stop(LifecycleEvent::ReleaseStop(id), id)
            }
            Ok(None) | Err(AxiomError::Busy) => Ok(()),
            Err(_) => {
                set.remove(entry)?;
                self.step(LifecycleEvent::CancelAllStops)?;
                self.stops = None;
                Ok(())
            }
        }
    }

    fn finish_stop(&mut self, event: LifecycleEvent, id: RequestId) -> Result<(), AxiomError> {
        self.step(event)?;
        if let Some(slot) = self.stops.as_mut().and_then(|stops| stops.caller(id)) {
            *slot = None;
        }
        Ok(())
    }

    fn notice(&mut self, id: RequestId, notice: StopNotice) -> bool {
        let Some(slot) = self.stops.as_mut().and_then(|stops| stops.caller(id)) else {
            return false;
        };
        let Some(caller) = slot.as_mut() else {
            return false;
        };
        let held = matches!(notice, StopNotice::Reply(StopOutcome::Held(_)));
        let delivered = send_notice(&caller.reply, notice).is_ok();
        if held && delivered {
            caller.acknowledged = true;
        } else {
            *slot = None;
        }
        delivered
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
