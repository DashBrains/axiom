//! An entry goes with the handle that it was added with, and with no other one.

use abi::channel::{CallRequest, FOREVER, QUEUE_MESSAGES};
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;

use super::{
    CLOSED, Checks, READABLE, RECORD, WRITABLE, Waiter, add, change, close, entry, links, new_set,
    paused, quick, ready, remove,
};
use crate::scheduler::{Block, clock};
use crate::tests::deadlines::{FAR, deadline_in};
use crate::tests::hooks::waits_in;
use crate::tests::msg::{COPY, WRITE, copying, current, holds, moving, poll as poll_object, send};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};

const GONE: Result<u64, AxiomError> = Err(AxiomError::NotFound);

/// The entries for two handles to one end, which always has room.
struct Two {
    p: Proxy,
    set: Handle,
    /// The entry with the key 1 is for this handle, and it stays.
    stays: Handle,
}

impl Two {
    /// Another handle to the end, and the number of its entry with the key 2.
    fn second(&mut self) -> (Handle, u64) {
        let rights = u64::from((WRITE | COPY).bits());
        let copy = quick(
            &mut self.p,
            syscall::DUPLICATE,
            [raw(self.stays), rights, 0, 0, 0],
        );
        let copy = crate::tests::msg::handle(copy.expect("duplicate"));
        let number = add(&mut self.p, self.set, entry(copy, 2, WRITABLE));
        (copy, number)
    }

    fn keys(&mut self) -> Vec<u64> {
        let mut keys: Vec<_> = ready(&mut self.p, self.set)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        keys.sort_unstable();
        keys
    }

    /// Checks that the second entry is gone and the first one is not.
    fn check_left(&mut self, c: &mut Checks, (what, number): (&str, u64)) {
        c.check(what).equals(
            (
                self.keys(),
                remove(&mut self.p, (self.set, number)),
                poll_object(&mut self.p, self.stays, WRITABLE),
            ),
            (alloc::vec![1], GONE, holds(WRITABLE)),
        );
    }
}

/// Each way in which a program gives a handle away, and those in which it does not.
pub(super) fn leaving(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (other, _) = current(&[]);
    let links = links(&p, &other, 4);
    let set = new_set(&mut p, 8);
    let stays = links[0].near;
    add(&mut p, set, entry(stays, 1, WRITABLE));
    let mut t = Two { p, set, stays };

    let (copy, number) = t.second();
    c.check("two handles to one object have entries of their own")
        .equals(t.keys(), alloc::vec![1, 2]);
    close(&mut t.p, copy);
    t.check_left(
        c,
        (
            "a closed handle takes its entry along, and no other",
            number,
        ),
    );

    let (copy, number) = t.second();
    send(&mut t.p, links[1].near, b"x", &[copying(copy, WRITE)]).expect("send a copy");
    c.check("a handle that is copied in a message keeps its entry")
        .equals(t.keys(), alloc::vec![1, 2]);
    send(&mut t.p, links[1].near, b"x", &[moving(copy, WRITE)]).expect("move it");
    t.check_left(c, ("one that is moved in a message does not", number));

    let (copy, number) = t.second();
    let request = CallRequest {
        request_bytes: DATA,
        request_length: 2,
        request_handles: PATH_A,
        request_count: 1,
        reply_bytes: DATA,
        reply_capacity: 2,
        reply_handles: PATH_B,
        info: PATH_B + 256,
        ..CallRequest::default()
    };
    t.p.write(PATH_A, &moving(copy, WRITE).encode());
    t.p.write(RECORD, &request.encode());
    let call = [raw(links[2].near), RECORD, deadline_in(FAR), 0, 0];
    t.p.post(syscall::CHANNEL_CALL, call);
    let is_message = |block| matches!(block, Block::Message { .. });
    assert!(waits_in(t.p.slot(), is_message), "channel_call waits");
    clock::advance_to(clock::ticks() + FAR);
    assert_eq!(t.p.finish(), Err(AxiomError::OutcomeUnknown));
    t.check_left(c, ("nor does one that is moved in a call", number));

    let (copy, number) = t.second();
    for _ in 0..QUEUE_MESSAGES {
        send(&mut t.p, links[3].near, b"x", &[]).expect("fill the queue");
    }
    let refused = send(&mut t.p, links[3].near, b"x", &[moving(copy, WRITE)]);
    c.check("a send that fails leaves the handle and its entry")
        .equals(
            (refused, t.keys()),
            (Err(AxiomError::Busy), alloc::vec![1, 2]),
        );

    // A thread that waits learns nothing of an entry that goes.
    let paused = paused(entry(stays, 1, WRITABLE));
    let first = add(&mut t.p, set, paused);
    remove(&mut t.p, (set, first)).expect("remove");
    let (mut p, stays) = (t.p, t.stays);
    let empty = new_set(&mut p, 2);
    let watched = entry(copy, 3, CLOSED);
    let last = add(&mut p, empty, watched);
    let mut waiter = Waiter::new(&mut p, 1);
    waiter.park(empty, 1);
    close(&mut p, copy);
    c.check("an entry that goes ends no wait, and it goes from every set")
        .equals(
            (
                waiter.rests(),
                remove(&mut p, (empty, last)),
                remove(&mut p, (set, number)),
            ),
            (true, GONE, GONE),
        );
    close(&mut p, stays);
    c.check("the last handle to an object takes the last entry along")
        .equals(ready(&mut p, set), Vec::new());
}

/// The slot of a closed handle gets another object, and the slot of its entry too.
pub(super) fn reused(c: &mut Checks) {
    let _lower = crate::tests::hooks::LaterSlab::fill();
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let first = links(&p, &other, 1);
    let original = first[0].end;
    assert!(usize::from(original.index()) >= crate::objects::BOOT_OBJECT_SLOTS);
    let set = new_set(&mut p, 1);
    let old = entry(first[0].near, 1, READABLE);
    let number = add(&mut p, set, old);
    send(&mut other, first[0].far, b"x", &[]).expect("a message");
    close(&mut p, first[0].near);

    let second = links(&p, &other, 1);
    let replacement = second[0].end;
    assert_eq!(original.index(), replacement.index());
    assert_ne!(original.generation(), replacement.generation());
    assert_eq!(
        quick(&mut p, syscall::CLOSE, [raw(first[0].near), 0, 0, 0, 0]),
        Err(AxiomError::InvalidHandle)
    );
    let new = entry(second[0].near, 2, READABLE);
    let next = add(&mut p, set, new);
    c.check("a new handle in the slot of an old one, and its entry, have other numbers")
        .equals(
            (
                first[0].near.index() == second[0].near.index(),
                first[0].near == second[0].near,
                number == next,
            ),
            (true, false, false),
        );
    c.check("the new entry has nothing of the old one")
        .equals(ready(&mut p, set), Vec::new());
    c.check("the old number names nothing").equals(
        [
            change(&mut p, (set, number), new),
            remove(&mut p, (set, number)),
        ],
        [GONE; 2],
    );
    send(&mut other, second[0].far, b"x", &[]).expect("a message");
    let args = super::wait_args(set, (0, 1), FOREVER);
    let result = quick(&mut p, syscall::WAIT_SET_WAIT, args);
    c.check("and events have the new one").equals(
        super::reported(&p, 0, result).map(|events| (events[0].key, events[0].entry)),
        Ok((2, next)),
    );
}
