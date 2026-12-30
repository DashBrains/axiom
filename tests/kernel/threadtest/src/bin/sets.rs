//! `wait-sets`: threads that wait at many objects and timers with one wait set.
//!
//! The kernel test gives it the jobs one by one, see [`jobs`].

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "the shared jobs read the thread pointer")]

extern crate alloc;

#[path = "../jobs.rs"]
#[expect(dead_code, reason = "the helpers for thread pointers")]
mod jobs;
#[path = "../timers.rs"]
mod timers;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use user_runtime::abi::channel::QUEUE_MESSAGES;
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{
    Deadline, Event, Interest, OwnedHandle, Start, WaitSet, channel_create, channel_receive,
    channel_send, object_wait, thread,
};

use jobs::{Outcome, expect, step};

user_runtime::main!(run);

/// An entry for messages.
const fn messages(key: u64) -> Interest {
    Interest {
        key,
        conditions: Some(Conditions::READABLE),
        is_once: false,
    }
}

const PAUSED: Interest = Interest {
    conditions: None,
    ..messages(0)
};

fn run(start: &Start) -> u64 {
    jobs::serve(start, |job, _| match job {
        b"clients" => clients(),
        b"workers" => workers(),
        b"cancel" => cancel(),
        b"entries" => entries(),
        b"refusals" => refusals(),
        b"drop" => dropped(),
        b"timers" => timers::beside_a_channel(),
        b"timer changes" => timers::changes(),
        b"timer threads" => timers::threads(),
        b"timer refusals" => timers::refusals(),
        _ => Err(String::from("an unknown job")),
    })
}

fn pair() -> Result<(OwnedHandle, OwnedHandle), String> {
    step("channel", channel_create(8, 0))
}

fn handle(owner: &OwnedHandle) -> Result<Handle, String> {
    step("a handle", owner.as_handle())
}

fn send(end: &OwnedHandle, byte: u8) -> Outcome {
    step("send", channel_send(end, &[byte], &mut []))
}

/// Sends as soon as there is room.
fn send_later(end: &OwnedHandle, byte: u8) -> Result<(), AxiomError> {
    loop {
        match channel_send(end, &[byte], &mut []) {
            Err(AxiomError::Busy) => {
                object_wait(end.as_handle()?, Conditions::WRITABLE, Deadline::NEVER)?;
            }
            result => return result,
        }
    }
}

/// Takes the next message, which has one byte.
fn take(end: &OwnedHandle) -> Result<u8, AxiomError> {
    let mut byte = [0; 1];
    channel_receive(end, &mut byte, &mut [])?;
    let [byte] = byte;
    Ok(byte)
}

/// A service with a set for eight clients, each of which sends ten messages. Two
/// events fit in the array. A client that is done leaves the set, because its channel
/// stays readable once the sender is gone.
fn clients() -> Outcome {
    const CLIENTS: u8 = 8;
    const MESSAGES: u8 = 10;

    let set = step("a set", WaitSet::new(CLIENTS.into()))?;
    let mut ends = Vec::new();
    let mut senders = Vec::new();
    for key in 0..CLIENTS {
        let (near, far) = pair()?;
        let entry = step("add", set.add(handle(&near)?, messages(key.into())))?;
        ends.push((near, entry));
        senders.push(far);
    }
    let clients = step(
        "spawn",
        thread::spawn(move || {
            for message in 0..MESSAGES {
                for sender in &senders {
                    send_later(sender, message)?;
                }
            }
            Ok(())
        }),
    )?;

    let mut received = [0; CLIENTS as usize];
    let mut events = [Event::default(); 2];
    while received.iter().any(|&count| count < MESSAGES) {
        for event in step("wait", set.wait(&mut events, Deadline::NEVER))? {
            let client = usize::try_from(event.key()).unwrap_or(usize::MAX);
            let (end, entry) = ends.get(client).ok_or("an event with an unknown key")?;
            let count = received.get_mut(client).ok_or("too many clients")?;
            expect(
                "a message is there",
                event.holds(Conditions::READABLE),
                true,
            )?;
            expect("nothing else", event.holds(Conditions::WRITABLE), false)?;
            expect("the next message", take(end), Ok(*count))?;
            *count += 1;
            if *count == MESSAGES {
                step("remove", set.remove(*entry))?;
            }
        }
    }
    step("the clients", step("join", clients.join())?)
}

/// Three threads share a set. An entry that reports once gives each message to one
/// of them, and that one arms it again.
fn workers() -> Outcome {
    const MESSAGES: u32 = 300;
    static TAKEN: AtomicU32 = AtomicU32::new(0);
    static EMPTY: AtomicU32 = AtomicU32::new(0);

    TAKEN.store(0, Ordering::SeqCst);
    EMPTY.store(0, Ordering::SeqCst);
    let once = Interest {
        is_once: true,
        ..messages(1)
    };
    let (near, far) = pair()?;
    let near = Arc::new(near);
    let set = Arc::new(step("a set", WaitSet::new(1))?);
    let entry = step("add", set.add(handle(&near)?, once))?;

    let workers = [(); 3].map(|()| {
        let (set, near) = (Arc::clone(&set), Arc::clone(&near));
        thread::spawn(move || {
            let mut events = [Event::default(); 4];
            loop {
                let found = match set.wait(&mut events, Deadline::NEVER) {
                    Ok(found) => found,
                    Err(error) => return Err(error),
                };
                if found.len() != 1 || found.iter().any(|event| event.entry() != entry.number()) {
                    return Err(AxiomError::InvalidArgument);
                }

                // Nobody else looks at the channel before the entry is armed.
                match take(&near) {
                    Ok(_) => TAKEN.fetch_add(1, Ordering::SeqCst),
                    Err(AxiomError::PeerClosed) => {
                        // The end is for every worker.
                        return set.change(entry, once);
                    }
                    Err(_) => EMPTY.fetch_add(1, Ordering::SeqCst),
                };
                set.change(entry, once)?;
            }
        })
    });
    for _ in 0..MESSAGES {
        step("send", send_later(&far, 1))?;
    }
    drop(far);
    for worker in workers {
        let result = step("join", step("spawn", worker)?.join())?;
        step("a worker", result)?;
    }
    expect(
        "messages, and events without one",
        [&TAKEN, &EMPTY].map(|count| count.load(Ordering::SeqCst)),
        [MESSAGES, 0],
    )
}

/// How a wait for room ends.
#[derive(Debug, PartialEq)]
enum Room {
    Free,
    Cancelled,
}

/// Waits for room at `end`, and ends early if a message comes to `cancel`.
fn wait_for_room(end: &OwnedHandle, cancel: &OwnedHandle) -> Result<Room, AxiomError> {
    const ROOM: u64 = 1;
    const CANCEL: u64 = 2;

    let set = WaitSet::new(2)?;
    let room = Interest {
        conditions: Some(Conditions::WRITABLE),
        ..messages(ROOM)
    };
    set.add(end.as_handle()?, room)?;
    set.add(cancel.as_handle()?, messages(CANCEL))?;
    let mut events = [Event::default(); 2];
    let found = set.wait(&mut events, Deadline::NEVER)?;
    if found.iter().any(|event| event.key() == CANCEL) {
        return Ok(Room::Cancelled);
    }
    Ok(Room::Free)
}

/// A thread waits for room in a full queue, and a message on a second channel
/// cancels the wait. The queue stays full.
///
/// The sleep only makes it likely that the worker waits already. The same case in the
/// kernel, `reports::cancel` of `test-waitset`, knows that its thread has parked.
fn cancel() -> Outcome {
    let (sender, receiver) = pair()?;
    let (cancel, cancelled) = pair()?;
    for _ in 0..QUEUE_MESSAGES {
        send(&sender, 1)?;
    }
    let sender = Arc::new(sender);
    let cancelled = Arc::new(cancelled);

    let wait = || {
        let (sender, cancelled) = (Arc::clone(&sender), Arc::clone(&cancelled));
        step(
            "spawn",
            thread::spawn(move || wait_for_room(&sender, &cancelled)),
        )
    };
    let waiter = wait()?;
    user_runtime::sleep(3);
    send(&cancel, 1)?;
    expect(
        "a wait that is cancelled",
        step("join", waiter.join())?,
        Ok(Room::Cancelled),
    )?;
    expect(
        "a send to the full queue",
        channel_send(&sender, b"m", &mut []),
        Err(AxiomError::Busy),
    )?;
    step("take the message", take(&cancelled))?;

    let waiter = wait()?;
    user_runtime::sleep(3);
    step("make room", take(&receiver))?;
    expect(
        "the next wait",
        step("join", waiter.join())?,
        Ok(Room::Free),
    )?;
    send(&sender, 1)
}

/// What the runtime makes of an entry: paused, armed, once, changed, and removed.
fn entries() -> Outcome {
    let set = step("a set", WaitSet::new(4))?;
    let (near, far) = pair()?;
    let near = handle(&near).map(|handle| (near, handle))?;
    let mut events = [Event::default(); 4];
    let mut poll = |set: &WaitSet| {
        set.wait(&mut events, Deadline::PASSED).map(|found| {
            found
                .iter()
                .map(|event| (event.key(), event.entry()))
                .collect::<Vec<_>>()
        })
    };
    let nothing = || Err(AxiomError::TimedOut);

    send(&far, 1)?;
    let entry = step("add", set.add(near.1, PAUSED))?;
    expect("a paused entry", poll(&set), nothing())?;
    step("arm", set.change(entry, messages(5)))?;
    expect("an armed one", poll(&set), Ok([(5, entry.number())].into()))?;
    expect("and again", poll(&set), Ok([(5, entry.number())].into()))?;
    let once = Interest {
        is_once: true,
        ..messages(6)
    };
    step("once", set.change(entry, once))?;
    expect("once", poll(&set), Ok([(6, entry.number())].into()))?;
    expect("and not twice", poll(&set), nothing())?;
    step("remove", set.remove(entry))?;
    expect("remove again", set.remove(entry), Err(AxiomError::NotFound))?;
    let next = step("add again", set.add(near.1, messages(7)))?;
    expect(
        "a number is used once",
        next.number() == entry.number(),
        false,
    )?;
    expect("the new entry", poll(&set), Ok([(7, next.number())].into()))?;
    drop(near);
    expect("a closed handle", poll(&set), nothing())
}

fn refusals() -> Outcome {
    let invalid = Some(AxiomError::InvalidArgument);
    expect("no entries", WaitSet::new(0).err(), invalid)?;
    expect("too many entries", WaitSet::new(1025).err(), invalid)?;

    let set = step("a set", WaitSet::new(1))?;
    let (near, _far) = pair()?;
    let near = handle(&near).map(|handle| (near, handle))?;
    let settled = Interest {
        conditions: Some(Conditions::SETTLED),
        ..messages(0)
    };
    expect(
        "a condition that a channel does not have",
        set.add(near.1, settled),
        Err(AxiomError::Unsupported),
    )?;
    let entry = step("add", set.add(near.1, messages(0)))?;
    let other = step("another set", WaitSet::new(1))?;
    let twin = step("add to it", other.add(near.1, messages(0)))?;
    expect("the same number", twin.number(), entry.number())?;
    expect(
        "a remove from another set",
        other.remove(entry),
        Err(AxiomError::InvalidArgument),
    )?;
    expect(
        "a change in another set",
        other.change(entry, PAUSED),
        Err(AxiomError::InvalidArgument),
    )?;
    step("the own entry is still there", other.remove(twin))?;
    expect(
        "a second entry in a set for one",
        set.add(near.1, messages(0)),
        Err(AxiomError::OutOfMemory),
    )?;
    expect(
        "an empty array",
        set.wait(&mut [], Deadline::PASSED),
        Err(AxiomError::InvalidArgument),
    )?;
    let mut events = [Event::default(); 65];
    expect(
        "an array for 65",
        set.wait(&mut events, Deadline::PASSED),
        Err(AxiomError::InvalidArgument),
    )
}

/// A dropped set gives its room back at once.
fn dropped() -> Outcome {
    let (near, _far) = pair()?;
    for _ in 0..50 {
        let sets = [(); 2].map(|()| WaitSet::new(1024));
        for set in &sets {
            let set = set.as_ref().map_err(|error| format!("a set: {error:?}"))?;
            step("add", set.add(handle(&near)?, messages(0)))?;
        }
        expect(
            "a set over the limit",
            WaitSet::new(1).err(),
            Some(AxiomError::OutOfMemory),
        )?;
    }
    Ok(())
}
