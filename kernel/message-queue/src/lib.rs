//! A bounded FIFO of messages for one channel endpoint.
//!
//! A message is up to `BYTES` bytes and up to `HANDLES` handles of type `H`
//! (the kernel stores arena ids with their kind and rights). The queue's
//! storage is allocated once, fallibly, when it is created; afterwards no
//! operation allocates, so `push` and `pop` can run under a lock.
//!
//! - **All or nothing:** `push` checks every limit before it changes
//!   anything, and a refused message leaves the queue as it was.
//! - **Peek before taking:** `front` shows the oldest message, so a reader
//!   can refuse one that does not fit its buffer and leave it queued.
//! - **Teardown:** `drain` hands every queued handle to the caller (who owns
//!   their references) and empties the queue: at most
//!   `capacity * HANDLES` of them.
//!
//! No `unsafe`.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt;

/// One message: bytes and handles, stored inline.
#[derive(Clone, Copy, Debug)]
pub struct Message<H, const BYTES: usize, const HANDLES: usize> {
    bytes: [u8; BYTES],
    len: usize,
    handles: [H; HANDLES],
    handle_count: usize,
}

impl<H: Copy + Default, const BYTES: usize, const HANDLES: usize> Message<H, BYTES, HANDLES> {
    fn empty() -> Self {
        Self {
            bytes: [0; BYTES],
            len: 0,
            handles: [H::default(); HANDLES],
            handle_count: 0,
        }
    }

    /// The message's bytes.
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }

    /// The handles the message carries.
    pub fn handles(&self) -> &[H] {
        self.handles.get(..self.handle_count).unwrap_or(&[])
    }
}

/// Why a message was refused; the queue is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushError {
    /// More bytes than a message holds.
    TooLarge,
    /// More handles than a message holds.
    TooManyHandles,
    /// The queue holds as many messages as its capacity.
    Full,
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::TooLarge => "the message has more bytes than the queue allows",
            Self::TooManyHandles => "the message has more handles than the queue allows",
            Self::Full => "the queue is full",
        };

        f.write_str(message)
    }
}

impl core::error::Error for PushError {}

/// The storage could not be allocated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfMemory;

impl fmt::Display for OutOfMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the queue's storage could not be allocated")
    }
}

impl core::error::Error for OutOfMemory {}

/// A ring of up to `capacity` messages, fixed when the queue is created.
pub struct Queue<H, const BYTES: usize, const HANDLES: usize> {
    slots: Vec<Message<H, BYTES, HANDLES>>,
    head: usize,
    len: usize,
}

impl<H: Copy + Default, const BYTES: usize, const HANDLES: usize> Queue<H, BYTES, HANDLES> {
    /// A queue for `capacity` messages, its storage allocated now.
    ///
    /// # Errors
    ///
    /// [`OutOfMemory`] if the storage cannot be reserved.
    pub fn new(capacity: usize) -> Result<Self, OutOfMemory> {
        let mut slots = Vec::new();
        slots.try_reserve_exact(capacity).map_err(|_| OutOfMemory)?;

        // Within the reservation: no further allocation.
        slots.resize(capacity, Message::empty());

        Ok(Self {
            slots,
            head: 0,
            len: 0,
        })
    }

    /// How many messages the queue can hold.
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// How many messages are queued.
    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_full(&self) -> bool {
        self.len >= self.slots.len()
    }

    /// Appends a message, or refuses it and changes nothing.
    ///
    /// # Errors
    ///
    /// [`PushError::TooLarge`] or [`PushError::TooManyHandles`] if the
    /// message exceeds `BYTES` or `HANDLES`, and [`PushError::Full`] if the
    /// queue holds `capacity` messages.
    pub fn push(&mut self, bytes: &[u8], handles: &[H]) -> Result<(), PushError> {
        if bytes.len() > BYTES {
            return Err(PushError::TooLarge);
        }
        if handles.len() > HANDLES {
            return Err(PushError::TooManyHandles);
        }
        if self.is_full() {
            return Err(PushError::Full);
        }

        let index = (self.head + self.len) % self.slots.len();
        let slot = self.slots.get_mut(index).ok_or(PushError::Full)?;
        slot.bytes
            .get_mut(..bytes.len())
            .ok_or(PushError::TooLarge)?
            .copy_from_slice(bytes);
        slot.len = bytes.len();
        slot.handles
            .get_mut(..handles.len())
            .ok_or(PushError::TooManyHandles)?
            .copy_from_slice(handles);
        slot.handle_count = handles.len();
        self.len += 1;

        Ok(())
    }

    /// The oldest message, left queued.
    pub fn front(&self) -> Option<&Message<H, BYTES, HANDLES>> {
        if self.is_empty() {
            return None;
        }

        self.slots.get(self.head)
    }

    /// Removes and returns the oldest message.
    pub fn pop(&mut self) -> Option<Message<H, BYTES, HANDLES>> {
        let message = *self.front()?;
        self.head = (self.head + 1) % self.slots.len();
        self.len -= 1;

        Some(message)
    }

    /// Bytes allocated for the fixed message slots.
    pub fn backing_bytes(&self) -> usize {
        self.slots.capacity() * size_of::<Message<H, BYTES, HANDLES>>()
    }

    /// How many handles are still owned by the queue.
    pub fn queued_handles(&self) -> usize {
        (0..self.len)
            .filter_map(|offset| self.slots.get((self.head + offset) % self.slots.len()))
            .map(|slot| slot.handle_count)
            .sum()
    }

    /// Takes one handle in reverse enqueue order during teardown.
    /// Skips messages without handles without copying their payloads.
    pub fn pop_back_handle(&mut self) -> Option<H> {
        while self.len != 0 {
            let index = (self.head + self.len - 1) % self.slots.len();
            let slot = self.slots.get_mut(index)?;
            if let Some(index) = slot.handle_count.checked_sub(1) {
                slot.handle_count = index;
                return slot.handles.get(index).copied();
            }
            self.len -= 1;
        }
        None
    }

    /// Empties the queue, handing every queued handle to `release`.
    pub fn drain(&mut self, mut release: impl FnMut(H)) {
        while let Some(message) = self.pop() {
            for &handle in message.handles() {
                release(handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Small = Queue<u32, 8, 2>;

    #[test]
    fn messages_come_out_in_order_with_their_handles() {
        let mut queue = Small::new(3).unwrap();
        assert!(queue.is_empty() && queue.front().is_none() && queue.pop().is_none());

        queue.push(b"one", &[1]).unwrap();
        queue.push(b"", &[]).unwrap();
        queue.push(b"three333", &[3, 4]).unwrap();

        assert!(queue.is_full());
        assert_eq!(queue.front().unwrap().bytes(), b"one");
        assert_eq!(queue.len(), 3, "front leaves the message queued");

        let first = queue.pop().unwrap();
        assert_eq!((first.bytes(), first.handles()), (&b"one"[..], &[1][..]));
        let second = queue.pop().unwrap();
        assert_eq!((second.bytes(), second.handles()), (&b""[..], &[][..]));

        // Wrap around the ring.
        queue.push(b"four", &[]).unwrap();

        let third = queue.pop().unwrap();
        assert_eq!(
            (third.bytes(), third.handles()),
            (&b"three333"[..], &[3, 4][..])
        );
        assert_eq!(queue.pop().unwrap().bytes(), b"four");
        assert!(queue.is_empty());
    }

    #[test]
    fn teardown_takes_handles_in_reverse_across_the_end_of_the_ring() {
        let mut queue = Small::new(3).unwrap();
        queue.push(b"old", &[1]).unwrap();
        queue.push(b"", &[2, 3]).unwrap();
        queue.push(b"none", &[]).unwrap();
        assert_eq!(queue.pop().unwrap().handles(), &[1]);
        queue.push(b"wrapped", &[4, 5]).unwrap();

        let before = queue.backing_bytes();
        let handles: Vec<_> = core::iter::from_fn(|| queue.pop_back_handle()).collect();
        assert_eq!(handles, [5, 4, 3, 2]);
        assert!(queue.is_empty());
        assert_eq!(queue.backing_bytes(), before);
    }

    #[test]
    fn refused_messages_change_nothing() {
        let mut queue = Small::new(1).unwrap();
        assert_eq!(queue.push(b"123456789", &[]), Err(PushError::TooLarge));
        assert_eq!(queue.push(b"x", &[1, 2, 3]), Err(PushError::TooManyHandles));
        assert!(queue.is_empty());

        queue.push(b"kept", &[7]).unwrap();

        assert_eq!(queue.push(b"y", &[]), Err(PushError::Full));

        let kept = queue.pop().unwrap();
        assert_eq!((kept.bytes(), kept.handles()), (&b"kept"[..], &[7][..]));
    }

    #[test]
    fn drain_hands_back_every_handle_once() {
        let mut queue = Small::new(4).unwrap();
        queue.push(b"a", &[1, 2]).unwrap();
        queue.pop();
        queue.push(b"b", &[3]).unwrap();
        queue.push(b"c", &[]).unwrap();
        queue.push(b"d", &[4, 5]).unwrap();

        let mut released = Vec::new();
        queue.drain(|handle| released.push(handle));

        assert_eq!(
            released,
            [3, 4, 5],
            "popped messages' handles are the reader's"
        );
        assert!(queue.is_empty());

        queue.drain(|_| panic!("nothing left"));
    }

    #[test]
    fn a_zero_capacity_queue_is_always_full() {
        let mut queue = Small::new(0).unwrap();
        assert_eq!(queue.push(b"", &[]), Err(PushError::Full));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_random_sequence_matches_a_model() {
        let mut queue = Small::new(3).unwrap();
        let mut model: std::collections::VecDeque<(Vec<u8>, Vec<u32>)> = Default::default();
        let mut seed = 0x1234_5678u32;

        for step in 0..10_000u32 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;

            if seed.is_multiple_of(2) {
                let [fill, ..] = step.to_le_bytes();
                let bytes = vec![fill; (seed >> 4) as usize % 10];
                let handles: Vec<u32> = (0..(seed >> 8) % 4).collect();

                let pushed = queue.push(&bytes, &handles);

                let accepted = bytes.len() <= 8 && handles.len() <= 2 && model.len() < 3;
                assert_eq!(pushed.is_ok(), accepted, "step {step}");
                if accepted {
                    model.push_back((bytes, handles));
                }
            } else {
                let got = queue
                    .pop()
                    .map(|m| (m.bytes().to_vec(), m.handles().to_vec()));
                assert_eq!(got, model.pop_front(), "step {step}");
            }

            assert_eq!(queue.len(), model.len());
        }
    }

    #[test]
    fn every_error_has_a_distinct_message() {
        let messages = [
            PushError::TooLarge.to_string(),
            PushError::TooManyHandles.to_string(),
            PushError::Full.to_string(),
            OutOfMemory.to_string(),
        ];

        for (index, message) in messages.iter().enumerate() {
            assert!(!messages[..index].contains(message), "{message}");
        }
    }
}
