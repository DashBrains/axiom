//! Every read, write, and flush of a short mix fails once.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::super::volume::Scope;
use super::super::{Cause, OpenError, WriteError};
use super::cuts::{self, Plan};
use super::disk::{Fault, Image};
use super::files::volume;
use super::life::{Life, NOTHING};
use super::recovery::{Checker, Depth};
use super::std;
use super::walk::Tree;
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

fn volume_of(name: &str) -> Image {
    std::thread_local! {
        static LAST: core::cell::RefCell<Option<(String, Image)>> =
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

/// Disks that need a recovery, each with the only legal state: one in use, and
/// every torn superblock.
fn unfinished(name: &str) -> Result<Vec<(Image, Tree)>, String> {
    let mut life = Life::new(volume_of(name), 53);
    life.open().unwrap();
    for _ in 0..2 {
        let file = life.any_file();
        life.change(file, NOTHING).unwrap();
        life.sync(Scope::All).unwrap();
    }
    let last = life.states[life.states.len() - 1].clone();
    let mut disks = vec![(life.drive.image(), last)];
    life.unmount().unwrap();

    let trace = life.trace();
    let mut seen = BTreeSet::new();
    cuts::each(&trace, Plan::full(0, 54), &mut |cut| {
        let new = cut.torn && cut.low == cut.high;
        if new && seen.insert(cut.image.fingerprint(|_| true)) {
            disks.push((cut.image.clone(), trace.states[cut.low].clone()));
        }
        Ok(())
    })?;

    Ok(disks)
}

/// One fault in each request of a mount that recovers, then every cut.
pub(super) fn one_fault_in_a_recovery(name: &str) -> Result<[usize; 2], String> {
    let mut runs = 0;
    let mut disks = 0;
    for (index, (image, tree)) in unfinished(name)?.into_iter().enumerate() {
        let requests = {
            let mut life = Life::with_tree(image.clone(), tree.clone(), 55);
            life.open().map_err(|error| format!("{error:?}"))?;
            life.drive.total()
        };
        for request in 0..requests {
            for fault in FAULTS {
                let context =
                    |error| format!("{name}, disk {index}, {fault:?} at {request}: {error}");
                let mut life = Life::with_tree(image.clone(), tree.clone(), 55);
                life.drive.plan(request, fault);
                let harmless = match life.open() {
                    Ok(()) => fault == Fault::SucceedsAndLoses && !life.drive.lost(),
                    Err(error) => error == OpenError::Refused(Refusal::Device),
                };
                if !life.drive.faulted() || !harmless {
                    return Err(context("the mount hid the fault".into()));
                }
                let counts = Checker::new(&life.trace(), Depth::Flat)
                    .all(Plan::full(0, 56))
                    .map_err(context)?;
                runs += 1;
                disks += counts.disks;
            }
        }
    }

    Ok([runs, disks])
}

fn recovery_survives_faults(name: &str) {
    let [runs, disks] = one_fault_in_a_recovery(name).unwrap();
    std::eprintln!("faults in a recovery of {name}: {runs} runs, {disks} disks");
}

#[test]
fn every_request_of_a_recovery_fails_once_on_list_1k() {
    recovery_survives_faults("list-1k");
}

#[test]
fn every_request_of_a_recovery_fails_once_on_file_1k() {
    recovery_survives_faults("file-1k");
}

#[test]
fn every_request_of_a_recovery_fails_once_on_list_4k() {
    recovery_survives_faults("list-4k");
}

#[test]
fn every_request_of_a_recovery_fails_once_on_file_4k() {
    recovery_survives_faults("file-4k");
}
