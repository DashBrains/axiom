//! Every read, write, and flush of a short mix fails once.

use alloc::format;
use alloc::string::String;

use super::super::volume::Scope;
use super::super::{Cause, OpenError, WriteError};
use super::cuts::Plan;
use super::disk::Fault;
use super::files::volume;
use super::life::{Life, NOTHING};
use super::recovery::{Checker, Depth};
use super::std;
use crate::journal::Refusal;

const FAULTS: [Fault; 3] = [Fault::Fails, Fault::FailsAndLoses, Fault::SucceedsAndLoses];

#[derive(Clone, Copy, Debug)]
enum Call {
    Open,
    Change,
    /// Changes times alone.
    Touch,
    Read,
    Sync(Scope),
    Checkpoint,
    Unmount,
}

const CALLS: [Call; 22] = [
    Call::Open,
    Call::Change,
    Call::Change,
    Call::Sync(Scope::All),
    Call::Read,
    Call::Touch,
    Call::Sync(Scope::Data),
    Call::Change,
    Call::Touch,
    Call::Sync(Scope::Data),
    Call::Checkpoint,
    Call::Touch,
    Call::Sync(Scope::All),
    Call::Change,
    Call::Checkpoint,
    Call::Read,
    Call::Change,
    Call::Unmount,
    Call::Open,
    Call::Read,
    Call::Change,
    Call::Unmount,
];

/// What a call told its caller. `None` if it does not exist for the caller.
fn call(life: &mut Life, call: Call) -> Result<(), Failed> {
    let file = life.any_file();
    let done = match call {
        Call::Open => return life.open().map_err(Failed::Open),
        Call::Change => {
            let mut fields = life.any_fields(file);
            fields.uid = Some(7);
            life.change(file, fields)
        }
        Call::Touch => life.change(file, NOTHING),
        Call::Read => life.read(file),
        Call::Sync(scope) => life.sync(scope),
        Call::Checkpoint => {
            // It has no caller of its own. An operation starts it.
            let volume = life.volume.as_mut().unwrap();
            volume
                .commit(crate::Timestamp {
                    seconds: 1_800_000_000,
                    nanoseconds: 0,
                })
                .and_then(|()| volume.checkpoint())
                .map_err(WriteError::from)
        }
        Call::Unmount => return life.unmount().map_err(Failed::Unmount),
    };

    done.map_err(Failed::Call)
}

#[derive(Debug)]
enum Failed {
    Open(OpenError),
    Call(WriteError),
    Unmount(WriteError),
}

/// Runs the calls with one fault. A volume that froze must stay frozen, and a
/// failed read may have no effect at all. Also returns true if the fault ended
/// the life.
fn run(name: &str, request: usize, fault: Fault) -> Result<(Life, bool), String> {
    let mut life = Life::new(volume_of(name), 51);
    life.drive.plan(request, fault);
    for step in CALLS {
        let states = life.states.len();
        let Err(failed) = call(&mut life, step) else {
            let volume = life.volume.as_ref();
            if life.drive.lost() && volume.is_some_and(|volume| volume.waiting().frozen.is_none()) {
                return Err(format!("{step:?} hid that writes were lost"));
            }
            continue;
        };
        if !life.drive.faulted() {
            return Err(format!("{step:?} failed without a fault: {failed:?}"));
        }
        match failed {
            Failed::Open(OpenError::Refused(Refusal::Device))
            | Failed::Unmount(WriteError::Device) => return Ok((life, true)),
            Failed::Call(WriteError::Device) if life.states.len() == states => {}
            Failed::Open(_) | Failed::Unmount(_) | Failed::Call(_) => {
                return Err(format!("{step:?} gave {failed:?}"));
            }
        }
        let frozen = life.volume.as_ref().unwrap().waiting().frozen;
        match frozen {
            Some(Cause::Device) => return stays_frozen(life).map(|life| (life, true)),
            // A read failed, and no write was lost. The same call works now.
            None if !life.drive.lost() => {
                call(&mut life, step).map_err(|error| format!("again: {error:?}"))?;
            }
            _ => return Err(format!("{step:?} left {frozen:?}")),
        }
    }
    if !life.drive.faulted() {
        return Err("the fault never happened".into());
    }

    Ok((life, false))
}

fn stays_frozen(mut life: Life) -> Result<Life, String> {
    let requests = life.drive.requests();
    let frozen = Err(WriteError::ReadOnly(Cause::Device));
    for step in [
        Call::Sync(Scope::All),
        Call::Sync(Scope::Data),
        Call::Change,
        Call::Touch,
    ] {
        match call(&mut life, step) {
            Err(Failed::Call(error)) if Err(error) == frozen => {}
            other => return Err(format!("{step:?} on a frozen volume gave {other:?}")),
        }
    }
    for id in life.files.clone() {
        life.read(id)
            .map_err(|error| format!("a read of a frozen volume gave {error:?}"))?;
    }
    if life.unmount() != frozen {
        return Err("a frozen volume was unmounted".into());
    }
    let after = life.drive.requests();
    if (after.writes, after.flushes) != (requests.writes, requests.flushes) {
        return Err("a frozen volume was written".into());
    }

    Ok(life)
}

fn volume_of(name: &str) -> super::disk::Image {
    std::thread_local! {
        static LAST: core::cell::RefCell<Option<(String, super::disk::Image)>> =
            const { core::cell::RefCell::new(None) };
    }
    LAST.with_borrow_mut(|last| {
        if last.as_ref().is_none_or(|(of, _)| of != name) {
            *last = Some((name.into(), volume(name)));
        }

        last.as_ref().unwrap().1.clone()
    })
}

/// The mix with a fault in each request, then every cut from there on.
pub(super) fn one_fault_anywhere(name: &str) -> Result<usize, String> {
    let requests = {
        let mut life = Life::new(volume_of(name), 51);
        for step in CALLS {
            call(&mut life, step).unwrap();
        }
        life.drive.total()
    };
    let mut disks = 0;
    for request in 0..requests {
        for fault in FAULTS {
            let context = |error| format!("{name}, {fault:?} at request {request}: {error}");
            let (life, stopped) = run(name, request, fault).map_err(context)?;
            let trace = life.trace();
            // Without an effect, the rest of the mix is like any other.
            let from = if stopped {
                life.drive.faulted_at()
            } else {
                trace.events.len()
            };
            let plan = Plan {
                from,
                ..Plan::full(0, 52)
            };
            let counts = Checker::new(&trace, Depth::Flat)
                .all(plan)
                .map_err(context)?;
            disks += counts.disks;
        }
    }

    Ok(disks)
}

#[test]
fn every_request_fails_once_on_file_1k() {
    let disks = one_fault_anywhere("file-1k").unwrap();
    std::eprintln!("faults on file-1k: {disks} disks");
}

#[test]
fn every_request_fails_once_on_list_4k() {
    let disks = one_fault_anywhere("list-4k").unwrap();
    std::eprintln!("faults on list-4k: {disks} disks");
}
