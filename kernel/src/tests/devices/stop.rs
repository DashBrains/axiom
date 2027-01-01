//! `test-udev-stop`: a process uses a device, and the use ends in every way that
//! it can (ADR 0060).
//!
//! - **Use:** one process is the driver, reads configuration space, and the
//!   kernel does nothing to the device meanwhile.
//! - **Stop:** by another process, and in each state of the device.
//! - **Last handles** of a device that is in use, and of one that is stopping.
//! - **The end of the driver:** each way that a process ends, also before, in, and
//!   after its `device_start`, and beside another process that waits.
//! - **A restart** while the first reset has not begun, and in its silence.
//! - **Pins** in each kind of end: the memory goes after the fence and not before, one pin in
//!   each turn, and the vector after the last one.
//! - **Stuck:** a hidden confirmation in the teardown.
//! - **A program** that uses the runtime.
//!
//! A running device can use memory, so each end of a use has that to turn off.

use core::sync::atomic::Ordering;

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::device::{CONFIG_SIZE, DeviceState, RIGHTS, ROOT_RIGHTS};
use abi::{AxiomError, Handle, Rights, syscall};
use alloc::vec::Vec;

use super::disk::{
    BARS, activity, bars, device_objects, ends_unready, hold_after_start, is_device_wait, settled,
    spare_disk, works,
};
use super::pins::{NewOwner, create, pin, pinned_pages};
use super::{
    Disks, Hooked, IN_USE, Root, assign, drive, handle, settled_args, share, start, state, stop,
    wait, wait_args,
};
use crate::devices::block::SpareDisk;
use crate::devices::registry::{self, OwnerError};
use crate::devices::reset::hooks::{
    Event, HELD_STARTS, HIDE_CONFIRMATION, HOLD, HOLD_START, SMALL_GROUPS, STARTS, STEPS,
    take_events,
};
use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::objects::{self, reaper};
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::scheduler::clock;
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    PATIENCE_TICKS, exit_beside, has_stopped, registrations, resources, settles, turns_until,
    waits_in, warm_up,
};
use crate::tests::proxy::{DATA, Proxy, raw};

const READ: Rights = Rights::READ;
const GONE: AxiomError = AxiomError::NotFound;
/// The command bits of a disk that answers to its addresses and cannot use memory, in a
/// teardown until the reset.
const ANSWERS_ONLY: u32 = pci::COMMAND_MEMORY as u32;
/// The same for the disk with an I/O BAR as well.
const PORTS_TOO: u32 = ANSWERS_ONLY | pci::COMMAND_IO as u32;
const ACTIVE: u32 = IN_USE as u32;
/// A teardown in the order of its steps.
const TEARDOWN: [Event; 6] = [
    Event::Closed,
    Event::Withdrawn,
    Event::Started,
    Event::Restored,
    Event::Fenced,
    Event::Released,
];
/// The same for a device with pins and an interrupt.
const TEARDOWN_WITH_PINS: [Event; 8] = {
    let [closed, withdrawn, started, restored, fenced, released] = TEARDOWN;
    [
        closed,
        withdrawn,
        started,
        restored,
        fenced,
        Event::Unpinned,
        Event::Returned,
        released,
    ]
};
/// Pins that a device can have.
const PINS: usize = 32;
/// Assignments in a row that end in different ways.
const ROUNDS: usize = 12;
/// More steps than the reaper needs until a peer sees the loss of a channel.
const STEPS_TO_LOSS: usize = 20;

pub(in crate::tests) fn run() {
    let mut c = Checks::new("udev-stop");
    warm_up();
    let disks = Disks::find();
    let mut spare = spare_disk(disks.modern);
    let baseline = resources();

    first_use(&mut c, disks, &mut spare);
    settled(&mut c, disks, &baseline, "a device in use leaves nothing");
    stopped_by_another(&mut c, disks, &mut spare);
    settled(&mut c, disks, &baseline, "nor does one that another stops");
    stopped_unused(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor does one that nobody used");
    last_handles(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do last handles");
    ended_drivers(&mut c, disks);
    ended_peer(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do drivers that end");
    around_start(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do ends around a start");
    two_devices(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do two devices of a driver");
    restart_in_reset(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor does a restart in a reset");
    stuck(&mut c, disks, &mut spare);
    settled(&mut c, disks, &baseline, "nor do devices that were stuck");
    rounds(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do many uses in a row");
    pinned(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do pins");
    quota_pin_duplicate_charge(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor do duplicate pins");
    quota_pin_stuck_keeps_object(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor does a stuck pin");
    program(&mut c, disks);
    settled(&mut c, disks, &baseline, "nor does the program");
    works(&mut c, disks.modern, &mut spare);
    c.finish();
}

/// The value of [`take_events`] after `events`.
fn trace(events: &[Event]) -> u64 {
    events
        .iter()
        .fold(0, |trace, &event| trace << 4 | event as u64)
}

fn starts() -> u64 {
    STARTS.load(Ordering::Relaxed)
}

/// Reads a field of function 0, given as its offset and width.
fn config_read(
    p: &mut Proxy,
    device: Handle,
    (offset, width): (u32, u32),
) -> Result<u64, AxiomError> {
    let [offset, width] = [offset, width].map(u64::from);
    p.call(
        syscall::DEVICE_CONFIG_READ,
        [raw(device), 0, offset, width, 0],
    )
}

fn id_of(p: &Proxy) -> object_arena::ObjectId {
    process::object_id(p.process()).expect("its process")
}

/// Whether the process has ended and given back what it had. This does not wait.
fn has_settled(p: &Proxy) -> bool {
    process::try_wait(p.process()) != Ok(None)
}

fn first_use(c: &mut Checks, disks: Disks, spare: &mut SpareDisk) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let ready = wait(&mut p, device, FOREVER);
    assert_eq!(ready, Ok(DeviceState::Ready), "the first reset");

    c.check("a device that is ready can be started")
        .equals(start(&mut p, device), Ok(0));
    c.check("it is running for its handle, for the list, and for device_wait")
        .equals(
            (
                state(&mut p, device),
                place.state(),
                wait(&mut p, device, 0),
            ),
            (
                DeviceState::Running,
                DeviceState::Running,
                Ok(DeviceState::Running),
            ),
        );
    c.check("it answers to its addresses and can use memory")
        .equals(activity(place), ACTIVE);
    c.check("a second start is refused, and it goes on").equals(
        (start(&mut p, device), state(&mut p, device)),
        (Err(AxiomError::AlreadyExists), DeviceState::Running),
    );

    let mut same = 0;
    let mut fields = 0;
    for width in [1, 2, 4] {
        for offset in (0..CONFIG_SIZE).step_by(width) {
            let register = u8::try_from(offset & !3).expect("below 256");
            let value = registry::read_config(place.address, register).expect("a function");
            let shifted = u64::from(value) >> ((offset & 3) * 8);
            let width = u32::try_from(width).expect("a width");
            let expected = shifted & ((1 << (width * 8)) - 1);
            fields += 1;
            same += u32::from(config_read(&mut p, device, (offset, width)) == Ok(expected));
        }
    }
    c.check("every field of 1, 2, and 4 bytes has its part of the register")
        .equals((same, fields), (448, 448));

    let steps = STEPS.load(Ordering::Relaxed);
    let later = clock::ticks() + 3;
    assert!(settles(|| clock::ticks() >= later), "3 ticks pass");
    c.check("a running device needs no steps")
        .equals(STEPS.load(Ordering::Relaxed), steps);

    let addresses = bars(place);
    take_events();
    c.check("its driver can stop it")
        .equals(stop(&mut p, device), Ok(0));
    c.check("then it ends")
        .equals(wait(&mut p, device, FOREVER), Ok(DeviceState::Ended));
    c.check("it is closed, withdrawn, reset, restored, and fenced before it is free")
        .equals(
            (take_events(), place.state()),
            (trace(&TEARDOWN), DeviceState::Free),
        );
    c.check("it has its addresses, and answers to none")
        .equals((bars(place), activity(place)), (addresses, 0));
    works(c, place, spare);
}

fn stopped_by_another(c: &mut Checks, disks: Disks, spare: &mut SpareDisk) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let (mut other, other_list) = root.program();
    let device = drive(&mut p, list, place);
    let copy = share(&p, (device, RIGHTS), &other);
    c.check("another process with a handle is not the driver")
        .equals(
            (
                start(&mut other, copy),
                config_read(&mut other, copy, (0, 4)),
                activity(place),
            ),
            (
                Err(AxiomError::AlreadyExists),
                Err(AxiomError::AccessDenied),
                ACTIVE,
            ),
        );

    take_events();
    let begun = starts();
    let held = Hooked::on(&HOLD);
    let stopped = stop(&mut other, copy);
    c.check("it can stop the device, which cannot use memory when the call returns")
        .equals(
            (stopped, state(&mut p, device), activity(place)),
            (Ok(0), DeviceState::Stopping, ANSWERS_ONLY),
        );
    c.check("the driver can use it no more, and nobody can start it")
        .equals(
            (
                config_read(&mut p, device, (0, 4)),
                start(&mut p, device),
                start(&mut other, copy),
            ),
            (Err(GONE), Err(GONE), Err(GONE)),
        );
    c.check("a second stop changes nothing").equals(
        (stop(&mut p, device), take_events(), place.state()),
        (Ok(0), trace(&[Event::Closed]), DeviceState::Stopping),
    );
    c.check("nobody gets the device in its teardown").equals(
        (
            assign(&mut other, other_list, place.number()),
            registry::claim(place.address),
        ),
        (Err(AxiomError::Busy), Err(OwnerError::Busy)),
    );

    p.post(syscall::DEVICE_WAIT, wait_args(device, FOREVER));
    other.post(syscall::OBJECT_WAIT, settled_args(copy, FOREVER));
    let parked = [p.slot(), other.slot()].map(|slot| waits_in(slot, is_device_wait));
    c.check("both processes wait for the end")
        .equals((parked, registrations()), ([true; 2], 2));
    drop(held);
    assert!(settles(|| p.is_done() && other.is_done()), "both wake");
    c.check("both learn of it").equals(
        [p.finish(), other.finish()],
        [
            Ok(DeviceState::Ended as u64),
            Ok(u64::from(Conditions::SETTLED.bits())),
        ],
    );
    c.check("there was one reset, and its steps came in their order")
        .equals(
            (starts() - begun, take_events()),
            (1, trace(&TEARDOWN[1..])),
        );

    let next = drive(&mut other, other_list, place);
    c.check("the old handles cannot reach the next use").equals(
        (
            stop(&mut p, device),
            config_read(&mut p, device, (0, 4)),
            start(&mut p, device),
            state(&mut p, device),
        ),
        (Ok(0), Err(GONE), Err(GONE), DeviceState::Ended),
    );
    p.close(device).expect("close");
    other.close(copy).expect("close");
    c.check("nor can their last handle").equals(
        (
            state(&mut other, next),
            activity(place),
            config_read(&mut other, next, (0, 4)),
        ),
        (DeviceState::Running, ACTIVE, Ok(0x1042_1af4)),
    );
    other.close(next).expect("close");
    assert!(place.settles_as(DeviceState::Free), "it ends");
    works(c, place, spare);
}

/// `device_stop` in the states without a driver.
fn stopped_unused(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let number = place.number();

    let begun = starts();
    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, number).expect("device_assign");
    let stopped = stop(&mut p, device);
    c.check("a device whose reset has not begun is stopping")
        .equals(
            (stopped, state(&mut p, device)),
            (Ok(0), DeviceState::Stopping),
        );
    drop(held);
    c.check("it ends with its first reset and is never ready")
        .equals(
            (ends_unready(place), state(&mut p, device), starts() - begun),
            (true, DeviceState::Ended, 1),
        );
    p.close(device).expect("close");

    let begun = starts();
    let device = assign(&mut p, list, number).expect("device_assign");
    let held = hold_after_start(begun);
    let stopped = stop(&mut p, device);
    drop(held);
    c.check("in the middle of the first reset no other one begins")
        .equals(
            (stopped, ends_unready(place), starts() - begun),
            (Ok(0), true, 1),
        );
    p.close(device).expect("close");

    let device = assign(&mut p, list, number).expect("device_assign");
    let ready = wait(&mut p, device, FOREVER);
    assert_eq!(ready, Ok(DeviceState::Ready), "the first reset");
    take_events();
    c.check("a device that is ready ends at once, without a reset")
        .equals(
            (
                stop(&mut p, device),
                state(&mut p, device),
                place.state(),
                take_events(),
            ),
            (Ok(0), DeviceState::Ended, DeviceState::Free, 0),
        );
    c.check("an ended device stays ended").equals(
        (stop(&mut p, device), state(&mut p, device)),
        (Ok(0), DeviceState::Ended),
    );
    p.close(device).expect("close");

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, number).expect("device_assign");
    stop(&mut p, device).expect("device_stop");
    drop(held);
    c.check("a device that is stopped in a reset without a confirmation is stuck")
        .equals(wait(&mut p, device, FOREVER), Ok(DeviceState::Stuck));
    let begun = starts();
    c.check("a stop changes nothing for a device that is stuck")
        .equals(
            (
                stop(&mut p, device),
                start(&mut p, device),
                state(&mut p, device),
                starts() - begun,
            ),
            (Ok(0), Err(GONE), DeviceState::Stuck, 0),
        );
    drop(hidden);
    let next = assign(&mut p, list, number).expect("device_assign");
    c.check("another assignment brings it back").equals(
        (wait(&mut p, next, FOREVER), start(&mut p, next)),
        (Ok(DeviceState::Ready), Ok(0)),
    );
}

fn last_handles(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();

    let device = drive(&mut p, list, place);
    take_events();
    let held = Hooked::on(&HOLD);
    p.close(device).expect("close");
    c.check("the last handle of a running device begins its teardown")
        .equals(
            (place.state(), activity(place), device_objects()),
            (DeviceState::Stopping, ANSWERS_ONLY, 1),
        );
    drop(held);
    assert!(place.settles_as(DeviceState::Free), "it ends");
    c.check("which has every step, and the object goes with the last one")
        .equals((take_events(), device_objects()), (trace(&TEARDOWN), 0));

    let device = drive(&mut p, list, place);
    let (near, far) = p.channel().expect("channel");
    p.send(near, b"", &[(device, READ)]).expect("send");
    p.close(device).expect("close");
    let of_message = place.state();
    take_events();
    let held = Hooked::on(&HOLD);
    for end in [near, far] {
        p.close(end).expect("close");
    }
    c.check("a message keeps a running device, and its end stops it")
        .equals(
            (of_message, place.state(), activity(place)),
            (DeviceState::Running, DeviceState::Stopping, ANSWERS_ONLY),
        );
    drop(held);
    assert!(place.settles_as(DeviceState::Free), "it ends");
    c.check("with every step as well")
        .equals((take_events(), device_objects()), (trace(&TEARDOWN), 0));

    let device = drive(&mut p, list, place);
    take_events();
    let begun = starts();
    stop(&mut p, device).expect("device_stop");
    let held = hold_after_start(begun);
    p.close(device).expect("close");
    let was = (place.state(), device_objects());
    drop(held);
    assert!(place.settles_as(DeviceState::Free), "it ends");
    c.check("the last handle in the middle of a teardown starts no other one")
        .equals(
            (was, take_events(), starts() - begun, device_objects()),
            ((DeviceState::Stopping, 1), trace(&TEARDOWN), 1, 0),
        );
}

/// Ends a process from inside or outside, without the wait for its end.
type End = fn(&mut Proxy);

fn ended_drivers(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut other, _) = root.program();

    let ends: [(&str, End); 3] = [
        ("exit", |p| p.post(syscall::EXIT, [7, 0, 0, 0, 0])),
        ("the thread_exit of its last thread", |p| {
            p.post(syscall::THREAD_EXIT, [0; 5]);
        }),
        ("an end from outside", |p| exit_beside(id_of(p), 7)),
    ];
    for (name, end) in ends {
        let (mut p, list) = root.program();
        let device = drive(&mut p, list, place);
        let copy = share(&p, (device, READ), &other);
        p.close(device).expect("close");
        assert_eq!(
            place.state(),
            DeviceState::Running,
            "another handle is left"
        );
        take_events();

        let held = Hooked::on(&HOLD);
        end(&mut p);
        assert!(settles(|| has_settled(&p)), "the driver ends");
        c.check(&alloc::format!("{name} takes the device from the driver"))
            .equals(
                (place.state(), activity(place), device_objects()),
                (DeviceState::Stopping, ANSWERS_ONLY, 1),
            );
        other.post(syscall::DEVICE_WAIT, wait_args(copy, FOREVER));
        assert!(waits_in(other.slot(), is_device_wait), "the other waits");
        drop(held);
        assert!(settles(|| other.is_done()), "it wakes");
        c.check("the process has ended before its device, for which another waits")
            .equals(
                (other.finish(), take_events()),
                (Ok(DeviceState::Ended as u64), trace(&TEARDOWN)),
            );
        other.close(copy).expect("close");
    }

    // The last handle to a process kills it, and the drop waits for its end.
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, place);
    let copy = share(&p, (device, READ), &other);
    take_events();
    let held = Hooked::on(&HOLD);
    drop(p);
    c.check("a driver that is killed is gone before its device")
        .equals(
            (place.state(), activity(place), device_objects()),
            (DeviceState::Stopping, ANSWERS_ONLY, 1),
        );
    drop(held);
    c.check("which ends then").equals(
        (wait(&mut other, copy, FOREVER), take_events()),
        (Ok(DeviceState::Ended), trace(&TEARDOWN)),
    );
    other.close(copy).expect("close");

    let (mut p, list) = root.program();
    let mut sibling = p.sibling();
    let device = drive(&mut p, list, place);
    sibling.post(syscall::THREAD_EXIT, [0; 5]);
    let args = [raw(sibling.thread), FOREVER, DATA, 0, 0];
    p.call(syscall::THREAD_WAIT, args).expect("thread_wait");
    c.check("the end of one thread of two leaves the device alone")
        .equals(
            (state(&mut p, device), activity(place)),
            (DeviceState::Running, ACTIVE),
        );
    let (bystander, _) = root.program();
    share(&p, (device, RIGHTS), &bystander);
    drop(bystander);
    c.check("so does the end of another process with every right to it")
        .equals(
            (state(&mut p, device), activity(place)),
            (DeviceState::Running, ACTIVE),
        );
    exit_beside(id_of(&p), 7);
    c.check("so does the mark of a process whose thread has not stopped")
        .equals(place.state(), DeviceState::Running);
    assert!(settles(|| has_settled(&p)), "the driver ends");
    drop(p);
    assert!(place.settles_as(DeviceState::Free), "its device ends");
}

/// The driver of two devices has a channel to another process. The reaper takes one
/// step at a time, and the other process looks after each one.
fn ended_peer(c: &mut Checks, disks: Disks) {
    let places = [
        (disks.modern, ANSWERS_ONLY),
        (disks.transitional, PORTS_TOO),
    ];
    let root = Root::new();
    let (mut other, _) = root.program();
    let (mut p, list) = root.program();
    for (place, _) in places {
        drive(&mut p, list, place);
    }
    let own = channel(&mut p);
    // Only one handle can read, and the right to write is enough to see the end.
    let end = share(&p, (own, Rights::WRITE), &other);
    let stopped = || {
        places
            .into_iter()
            .filter(|&(place, answers)| {
                (place.state(), activity(place)) == (DeviceState::Stopping, answers)
            })
            .count()
    };
    let mut has_closed = || {
        let closed = Conditions::CLOSED.bits().into();
        other.post(syscall::OBJECT_WAIT, [raw(end), closed, 0, 0, 0]);
        assert!(turns_until(|| other.is_done()), "a look at the channel");
        other.finish() == Ok(closed)
    };

    let held = Hooked::on(&HOLD);
    let slot = p.slot();
    p.post(syscall::EXIT, [7, 0, 0, 0, 0]);
    assert!(turns_until(|| has_stopped(slot)), "its thread stops");
    let mut seen = Vec::new();
    for _ in 0..STEPS_TO_LOSS {
        let look = (stopped(), has_closed());
        if seen.last() != Some(&look) {
            seen.push(look);
        }
        reaper::run_one_step();
    }
    c.check("a driver loses one device in each step, and a peer sees its end after that")
        .equals(
            seen,
            alloc::vec![(0, false), (1, false), (2, false), (2, true)],
        );
    drop(held);
}

/// One end of a new channel of the process, which has the other end too.
fn channel(p: &mut Proxy) -> Handle {
    p.call(syscall::CHANNEL_CREATE, [1, 0, DATA, 0, 0])
        .expect("channel_create");
    let mut end = [0; 8];
    p.read(DATA, &mut end);
    handle(u64::from_le_bytes(end))
}

/// A process ends before, in, and after its `device_start`.
fn around_start(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let (mut other, _) = root.program();

    let (mut p, list) = root.program();
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let ready = wait(&mut p, device, FOREVER);
    assert_eq!(ready, Ok(DeviceState::Ready), "the first reset");
    let copy = share(&p, (device, RIGHTS), &other);
    take_events();
    drop(p);
    c.check("a process that ends before its start leaves the device to others")
        .equals(
            (place.state(), start(&mut other, copy), take_events()),
            (DeviceState::Ready, Ok(0), 0),
        );
    other.close(copy).expect("close");
    assert!(place.settles_as(DeviceState::Free), "it ends");

    let (mut p, list) = root.program();
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let ready = wait(&mut p, device, FOREVER);
    assert_eq!(ready, Ok(DeviceState::Ready), "the first reset");
    let copy = share(&p, (device, RIGHTS), &other);
    take_events();
    let calls = HELD_STARTS.load(Ordering::Relaxed);
    let held = Hooked::on(&HOLD_START);
    p.post(syscall::DEVICE_START, [raw(device), 0, 0, 0, 0]);
    let is_inside = turns_until(|| HELD_STARTS.load(Ordering::Relaxed) > calls);
    assert!(is_inside, "the call has begun");
    exit_beside(id_of(&p), 7);
    drop(held);
    // The hold of the start refuses a thread that is marked (U9).
    assert!(settles(|| has_settled(&p)), "the process ends");
    c.check("so does one that ends in its start").equals(
        (place.state(), start(&mut other, copy), take_events()),
        (DeviceState::Ready, Ok(0), 0),
    );
    other.close(copy).expect("close");
    assert!(place.settles_as(DeviceState::Free), "it ends");
    drop(p);

    // This one can return from its start and does nothing with the device.
    let (mut p, list) = root.program();
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let ready = wait(&mut p, device, FOREVER);
    assert_eq!(ready, Ok(DeviceState::Ready), "the first reset");
    let copy = share(&p, (device, RIGHTS), &other);
    take_events();
    p.post(syscall::DEVICE_START, [raw(device), 0, 0, 0, 0]);
    let has_started = turns_until(|| place.state() == DeviceState::Running);
    assert!(has_started, "the start succeeds");
    exit_beside(id_of(&p), 7);
    c.check("one that ends right after it gives the device back")
        .equals(
            (
                settles(|| state(&mut other, copy) == DeviceState::Ended),
                take_events(),
            ),
            (true, trace(&TEARDOWN)),
        );
    other.close(copy).expect("close");
}

fn two_devices(c: &mut Checks, disks: Disks) {
    let places = [disks.modern, disks.transitional];
    let root = Root::new();
    let (mut other, _) = root.program();
    let (mut p, list) = root.program();
    let devices = places.map(|place| drive(&mut p, list, place));
    let copies = devices.map(|device| share(&p, (device, READ), &other));
    let begun = starts();

    let held = Hooked::on(&HOLD);
    p.post(syscall::EXIT, [7, 0, 0, 0, 0]);
    assert!(settles(|| has_settled(&p)), "the driver ends");
    c.check("a driver that ends gives up both of its devices")
        .equals(
            (disks.states(), places.map(activity)),
            ([DeviceState::Stopping; 2], [ANSWERS_ONLY, PORTS_TOO]),
        );
    drop(held);
    c.check("each has its own reset").equals(
        (
            copies.map(|copy| wait(&mut other, copy, FOREVER)),
            starts() - begun,
        ),
        ([Ok(DeviceState::Ended); 2], 2),
    );
    drop(p);

    let (mut p, list) = root.program();
    let [first, second] = places.map(|place| drive(&mut p, list, place));
    stop(&mut p, first).expect("device_stop");
    c.check("one of two devices ends alone").equals(
        (
            wait(&mut p, first, FOREVER),
            state(&mut p, second),
            activity(disks.transitional),
        ),
        (
            Ok(DeviceState::Ended),
            DeviceState::Running,
            ACTIVE | PORTS_TOO,
        ),
    );
}

/// What the shell does directly before the machine resets, at two places in the
/// first reset of a device. Bus mastering is on as if the firmware had left it so,
/// and in the silence it shows whether the kernel has touched the device.
fn restart_in_reset(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let set_activity = |active| {
        registry::set_activity(place.address, active).expect("a known function");
    };
    let root = Root::new();
    let (mut p, list) = root.program();
    let begun = starts();

    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    set_activity(IN_USE);
    registry::quiet_assigned();
    c.check("a restart quiets a device whose reset has not begun")
        .equals(
            (place.state(), starts() - begun, activity(place)),
            (DeviceState::Preparing, 0, ANSWERS_ONLY),
        );
    drop(held);

    let held = hold_after_start(begun);
    set_activity(IN_USE);
    registry::quiet_assigned();
    c.check("it leaves a device alone in the silence of its reset")
        .equals(
            (place.state(), activity(place)),
            (DeviceState::Preparing, ACTIVE),
        );
    set_activity(0);
    drop(held);
    let ready = wait(&mut p, device, FOREVER);
    assert_eq!(ready, Ok(DeviceState::Ready), "the reset goes on");
}

fn stuck(c: &mut Checks, disks: Disks, spare: &mut SpareDisk) {
    let place = disks.modern;
    let root = Root::new();
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, place);
    let addresses = bars(place);
    take_events();

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    stop(&mut p, device).expect("device_stop");
    c.check("a teardown without a confirmation leaves the device stuck")
        .equals(
            (
                wait(&mut p, device, FOREVER),
                place.state(),
                activity(place),
            ),
            (Ok(DeviceState::Stuck), DeviceState::Stuck, 0),
        );
    c.check("it has no addresses, no fence, and no release")
        .equals(
            (bars(place).map(|bar| bar & !0xf), take_events()),
            ([0; BARS.len()], trace(&TEARDOWN[..3])),
        );
    c.check("nobody can use it or claim it").equals(
        (
            config_read(&mut p, device, (0, 4)),
            start(&mut p, device),
            registry::claim(place.address),
        ),
        (Err(GONE), Err(GONE), Err(OwnerError::Busy)),
    );
    p.close(device).expect("close");
    c.check("its last handle leaves it stuck, without an object")
        .equals((place.state(), device_objects()), (DeviceState::Stuck, 0));
    drop(hidden);

    drive(&mut p, list, place);
    c.check("another assignment brings its addresses back")
        .equals((bars(place), activity(place)), (addresses, ACTIVE));
    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    p.post(syscall::EXIT, [7, 0, 0, 0, 0]);
    assert!(settles(|| has_settled(&p)), "the driver ends");
    assert!(place.settles_as(DeviceState::Stuck), "it is stuck");
    c.check("a driver can end with a device that gets stuck")
        .equals((device_objects(), p.end()), (0, UserReturn::Exited(7)));
    drop(hidden);
    drop(p);

    let (mut p, list) = root.program();
    let device = drive(&mut p, list, place);
    stop(&mut p, device).expect("device_stop");
    c.check("the next teardown is confirmed and releases it")
        .equals(wait(&mut p, device, FOREVER), Ok(DeviceState::Ended));
    works(c, place, spare);
}

fn rounds(c: &mut Checks, disks: Disks) {
    let root = Root::new();
    let begun = starts();
    let mut ended = 0;
    let places = [disks.modern, disks.transitional].into_iter().cycle();
    for (round, place) in places.take(ROUNDS).enumerate() {
        let (mut p, list) = root.program();
        let device = drive(&mut p, list, place);
        match round % 3 {
            0 => {
                stop(&mut p, device).expect("device_stop");
            }
            1 => p.close(device).expect("close"),
            _ => drop(p),
        }
        ended += usize::from(place.settles_as(DeviceState::Free));
    }
    c.check("12 uses in a row each have two resets").equals(
        (ended, starts() - begun, device_objects()),
        (ROUNDS, 2 * ROUNDS as u64, 0),
    );
}

/// Ends a use of the device. A program that lives on comes back.
type UseEnd = fn(Proxy, Handle) -> Option<Proxy>;

/// The driver pins as many objects as it can and keeps no handle to them. Each turn of the
/// kernel thread releases one, so the device is not free before the last turn.
fn pinned(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let _one_by_one = Hooked::on(&SMALL_GROUPS);
    let ends: [(&str, UseEnd); 3] = [
        ("a stop", |mut p, device| {
            stop(&mut p, device).expect("device_stop");
            Some(p)
        }),
        ("the last handle", |mut p, device| {
            p.close(device).expect("close");
            Some(p)
        }),
        ("the end of the driver", |p, _| {
            drop(p);
            None
        }),
    ];

    for (name, end) in ends {
        let (mut p, list) = root.program();
        let device = drive(&mut p, list, place);
        // Its vector stays until the last pin is gone.
        let entry = [raw(device), 0, 0, 0, 0];
        let interrupt = p.call(syscall::INTERRUPT_CREATE, entry);
        interrupt.expect("interrupt_create");
        let before = assert_recount(PrivateBacking::default());
        let mut frames = Vec::new();
        for _ in 0..PINS {
            let memory = create(&mut p, 1);
            frames.extend(pin(&mut p, device, (memory, 0, 1)).expect("device_pin"));
            p.close(memory).expect("close");
        }
        let pinned = assert_recount(PrivateBacking::default());
        let per_pin = crate::memory::frame::FRAME_BYTES + size_of::<crate::memory::Frame>();
        assert!(pinned.committed.memory - before.committed.memory >= PINS * per_pin);
        assert_eq!(
            pinned.committed.pinned - before.committed.pinned,
            PINS * crate::memory::frame::FRAME_BYTES
        );
        take_events();

        let begun = starts();
        let survivor = end(p, device);
        let held = hold_after_start(begun);
        let during = assert_recount(PrivateBacking::default());
        assert_eq!(
            during.committed.pinned,
            PINS * crate::memory::frame::FRAME_BYTES
        );
        c.check(&alloc::format!(
            "after {name} the memory stays in the reset"
        ))
        .equals(
            (pinned_pages(place), NewOwner::of(&frames).taken()),
            (PINS as u64, 0),
        );
        drop(held);
        // Nobody but this loop runs the kernel thread's steps.
        let mut left = alloc::vec![(PINS as u64, DeviceState::Stopping)];
        let late = clock::ticks() + PATIENCE_TICKS;
        while place.state() != DeviceState::Free && clock::ticks() < late {
            reaper::run();
            let now = (pinned_pages(place), place.state());
            let mid = assert_recount(PrivateBacking::default());
            assert_eq!(
                mid.committed.pinned,
                crate::memory::to_usize(now.0) * crate::memory::frame::FRAME_BYTES
            );
            if left.last() != Some(&now) {
                left.push(now);
            }
        }
        let one_by_one = (1..=PINS as u64)
            .rev()
            .map(|pins| (pins, DeviceState::Stopping))
            .chain([(0, DeviceState::Free)]);
        c.check("then one pin goes in each turn, and the device ends with the last one")
            .equals(left, one_by_one.collect());
        c.check("and the memory goes after the fence, before the vector and the device")
            .equals(
                (take_events(), NewOwner::of(&frames).taken()),
                (trace(&TEARDOWN_WITH_PINS), PINS),
            );
        drop(survivor);
        assert_recount(PrivateBacking::default());
    }
}

/// Pinning the same pages twice charges pinned bytes for each pin without
/// duplicating the memory object's frame charge.
fn quota_pin_duplicate_charge(c: &mut Checks, disks: Disks) {
    const FRAME: usize = crate::memory::frame::FRAME_BYTES;

    let place = disks.modern;
    let root = Root::new();
    let outer = assert_recount(PrivateBacking::default());
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, place);
    let before = assert_recount(PrivateBacking::default());

    let memory = create(&mut p, 4);
    let after_mem = assert_recount(PrivateBacking::default());
    pin(&mut p, device, (memory, 0, 4)).expect("first pin");
    let pin1 = assert_recount(PrivateBacking::default());
    pin(&mut p, device, (memory, 0, 4)).expect("duplicate pin");
    let pin2 = assert_recount(PrivateBacking::default());
    pin(&mut p, device, (memory, 1, 2)).expect("overlapping pin");
    let pin3 = assert_recount(PrivateBacking::default());
    p.close(memory).expect("close memory");
    let after_close = assert_recount(PrivateBacking::default());
    c.check("duplicate pins charge pinned bytes each time without duplicating memory")
        .equals(
            (
                after_mem.committed.pinned,
                pin1.committed.pinned,
                pin2.committed.pinned,
                pin3.committed.pinned,
                pin1.committed.memory == after_mem.committed.memory,
                pin2.committed.memory == after_mem.committed.memory,
                pin3.committed.memory == after_mem.committed.memory,
                after_close,
            ),
            (0, 4 * FRAME, 8 * FRAME, 10 * FRAME, true, true, true, pin3),
        );

    let one_by_one = Hooked::on(&SMALL_GROUPS);
    let begun = starts();
    stop(&mut p, device).expect("device_stop");
    let held = hold_after_start(begun);
    assert_eq!(assert_recount(PrivateBacking::default()), pin3);
    drop(held);

    let mut observed = alloc::vec![(pin3.committed.pinned, pin3.committed.memory)];
    let late = clock::ticks() + PATIENCE_TICKS;
    while place.state() != DeviceState::Free && clock::ticks() < late {
        reaper::run();
        let now = assert_recount(PrivateBacking::default());
        let pair = (now.committed.pinned, now.committed.memory);
        if observed.last() != Some(&pair) {
            observed.push(pair);
        }
    }
    drop(one_by_one);
    drop(p);
    c.check("releasing duplicate pins refunds pinned bytes one by one and memory on the last")
        .equals(
            (observed, assert_recount(PrivateBacking::default())),
            (
                alloc::vec![
                    (10 * FRAME, after_mem.committed.memory),
                    (6 * FRAME, after_mem.committed.memory),
                    (2 * FRAME, after_mem.committed.memory),
                    (0, before.committed.memory),
                ],
                outer,
            ),
        );
}

/// A device that fails to confirm its reset stays charged for its pins and
/// keeps the pinned memory object alive even after the driver and all handles go.
fn quota_pin_stuck_keeps_object(c: &mut Checks, disks: Disks) {
    const FRAME: usize = crate::memory::frame::FRAME_BYTES;

    let place = disks.modern;
    let root = Root::new();
    let outer = assert_recount(PrivateBacking::default());
    let (mut p, list) = root.program();
    let device = drive(&mut p, list, place);
    let memory = create(&mut p, 3);
    let mut frames = pin(&mut p, device, (memory, 0, 1)).expect("first pin");
    frames.extend(pin(&mut p, device, (memory, 1, 2)).expect("second pin"));
    p.close(memory).expect("close memory");
    let pinned = assert_recount(PrivateBacking::default());
    assert_eq!(pinned.committed.pinned, 3 * FRAME);

    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    drop(p);
    assert!(place.settles_as(DeviceState::Stuck), "device becomes stuck");
    let stuck = assert_recount(PrivateBacking::default());
    let mem_bytes = 3 * FRAME + 3 * size_of::<crate::memory::Frame>();
    c.check("a stuck pin stays charged and keeps its memory object after driver exit")
        .equals(
            (
                stuck.committed.pinned,
                stuck.committed.memory - outer.committed.memory,
                NewOwner::of(&frames).taken(),
            ),
            (3 * FRAME, mem_bytes, 0),
        );
    drop(hidden);

    let (mut other, list) = root.program();
    let recovered = drive(&mut other, list, place);
    let after_recover = assert_recount(PrivateBacking::default());
    let taken = NewOwner::of(&frames).taken();
    stop(&mut other, recovered).expect("stop recovered");
    assert!(place.settles_as(DeviceState::Free), "recovered settles");
    drop(other);
    c.check("a later confirmed reset refunds the stuck pins and frees the memory object")
        .equals(
            (
                after_recover.committed.pinned,
                taken,
                assert_recount(PrivateBacking::default()),
            ),
            (0, frames.len(), outer),
        );
}

/// An ordinary program that uses all of the calls and then ends as the driver of
/// a device.
fn program(c: &mut Checks, disks: Disks) {
    let place = disks.modern;
    let root = Root::new();
    let boot = objects::boot_handles().expect("boot handles");
    let image = loader::boot_program("devicetest").expect("a program of the boot archive");
    let begun = starts();
    let grants = [(boot.console, Rights::WRITE), (root.0, ROOT_RIGHTS)];
    let number = alloc::format!("{}", place.number());

    let program = process::spawn_with_args(ProgramImage::Elf(image), &grants, number.as_bytes())
        .and_then(process::start_owned)
        .expect("start the program");
    let result = process::wait(program);
    objects::close_kernel_handle(program).expect("close");
    c.check("a program uses every call for devices through the runtime")
        .equals(result, Ok(UserReturn::Exited(0)));
    assert!(place.settles_as(DeviceState::Free), "its device ends");
    c.check("its last device is reset after it")
        .equals(starts() - begun, 4);
}
