//! What a hostile client can send, and what a hostile driver can answer.

use super::*;

/// A small deterministic generator (xorshift), so a failure repeats.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).unwrap()
    }

    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

/// Rounds of a test with random messages.
const ROUNDS: usize = if cfg!(miri) { 500 } else { 200_000 };

fn range(first: u64, sectors: u32) -> Range {
    Range::new(first, sectors).unwrap()
}

fn requests() -> [Request; 6] {
    [
        Request::Open,
        Request::Read(range(0, 1)),
        Request::Read(range(u64::MAX - 64, 64)),
        Request::Write(range(7, 64)),
        Request::Write(range(0x1234_5678_9abc, 3)),
        Request::Flush,
    ]
}

/// What a decoded request promises, whatever the bytes were.
fn assert_in_limits(request: Request) {
    match request {
        Request::Read(range) | Request::Write(range) => {
            assert!((SECTOR_BYTES..=SHARED_BYTES).contains(&range.bytes()));
            assert!(range.bytes().is_multiple_of(SECTOR_BYTES));
            let sectors = (range.bytes() / SECTOR_BYTES) as u64;
            assert!(range.first().checked_add(sectors).is_some());
        }
        Request::Open | Request::Flush => {}
    }
}

#[test]
fn requests_round_trip_with_the_identifier_of_the_call() {
    for request in requests() {
        let mut bytes = request.encode();
        bytes[..2].copy_from_slice(&0xbeef_u16.to_le_bytes());
        let incoming = Incoming::decode(&bytes, 0).unwrap();
        assert_eq!(incoming.id, 0xbeef);
        assert_eq!(incoming.request, Some(request));
    }
}

#[test]
fn the_bytes_are_fixed() {
    assert_eq!(
        Request::Write(range(0x0102_0304_0506_0708, 9)).encode(),
        [0, 0, 3, 0, 9, 0, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1]
    );
    let reply = Reply {
        id: 0x8001,
        status: Status::Done,
        disk: Disk {
            flags: FLAG_FLUSH,
            sectors: 2048,
        },
    };
    assert_eq!(
        reply.encode(),
        [1, 0x80, 0, 0, 2, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0]
    );
}

#[test]
fn ranges_are_bounded() {
    for (first, sectors) in [
        (0, 0),
        (0, MAX_SECTORS + 1),
        (0, u32::MAX),
        (u64::MAX, 1),
        (u64::MAX - 63, 64),
    ] {
        assert_eq!(Range::new(first, sectors), None, "{first} {sectors}");
    }
    assert_eq!(range(5, 64).bytes(), SHARED_BYTES);
}

#[test]
fn every_wrong_message_gets_an_answer_if_it_has_an_identifier() {
    let refused = |bytes: &[u8], handles| {
        let incoming = Incoming::decode(bytes, handles).unwrap();
        assert_eq!(incoming.request, None, "{bytes:?} with {handles} handles");
        assert_eq!(incoming.id.to_le_bytes(), bytes[..2]);
    };

    for short in 0..2 {
        assert_eq!(Incoming::decode(&[1; 2][..short], 0), None);
    }
    for request in requests() {
        let bytes = request.encode();
        for length in 2..MESSAGE_BYTES {
            refused(&bytes[..length], 0);
        }
        let mut long = bytes.to_vec();
        long.push(0);
        refused(&long, 0);
        refused(&bytes, 1);
        refused(&bytes, 8);
    }
    refused(&[0xff; 8192], 0);

    let changed = |request: Request, at: usize, value: u8| {
        let mut bytes = request.encode();
        bytes[at] = value;
        bytes
    };
    // An unknown kind, and fields that a request does not use.
    for kind in [0, 5, 0xff] {
        refused(&changed(Request::Flush, 2, kind), 0);
    }
    refused(&changed(Request::Flush, 3, 1), 0);
    for request in [Request::Open, Request::Flush] {
        for at in 4..MESSAGE_BYTES {
            refused(&changed(request, at, 1), 0);
        }
    }
    // Lengths: none, one too many, and one that is small in its low byte only.
    for request in [Request::Read(range(1, 1)), Request::Write(range(1, 1))] {
        refused(&changed(request, 4, 0), 0);
        refused(&changed(request, 4, 65), 0);
        refused(&changed(request, 7, 0x80), 0);
    }
    // A range past the last number.
    let mut bytes = Request::Read(range(1, 2)).encode();
    bytes[8..].copy_from_slice(&(u64::MAX - 1).to_le_bytes());
    refused(&bytes, 0);
}

#[test]
fn random_messages_never_leave_the_limits() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut accepted = 0;
    for _ in 0..ROUNDS {
        // A good request with a few changed bytes, a changed length, and now and then a
        // handle. Pure noise would hardly ever pass the first check.
        let mut bytes = requests()[random.below(6)].encode().to_vec();
        for _ in 0..random.below(4) {
            let at = random.below(MESSAGE_BYTES);
            bytes[at] = random.byte();
        }
        if random.below(8) == 0 {
            bytes.resize(random.below(40), random.byte());
        }
        let handles = usize::from(random.below(16) == 0);

        let Some(incoming) = Incoming::decode(&bytes, handles) else {
            assert!(bytes.len() < 2);
            continue;
        };
        if let Some(request) = incoming.request {
            accepted += 1;
            assert_eq!((bytes.len(), handles), (MESSAGE_BYTES, 0));
            assert_in_limits(request);
            // Nothing that was refused or ignored hides in an accepted one.
            assert_eq!(request.encode()[2..], bytes[2..]);
        }
    }
    assert!(
        accepted > ROUNDS / 20,
        "the test also reaches good requests"
    );
}

#[test]
fn replies_round_trip_and_wrong_ones_are_refused() {
    for status in Status::EACH {
        let reply = Reply {
            id: 0x8765,
            status,
            disk: Disk::default(),
        };
        assert_eq!(Reply::decode(&reply.encode()), Ok(reply));
    }
    let opened = Reply {
        id: 1,
        status: Status::Done,
        disk: Disk {
            flags: FLAG_READ_ONLY | FLAG_FLUSH,
            sectors: u64::MAX,
        },
    };
    assert_eq!(Reply::decode(&opened.encode()), Ok(opened));

    let refused = |at: usize, value: u8| {
        let mut bytes = opened.encode();
        bytes[at] = value;
        assert_eq!(Reply::decode(&bytes), Err(DecodeError), "{value} at {at}");
    };
    // An unknown status, a disk in a reply that is not `Done`, and unknown flags.
    refused(2, 7);
    refused(3, 1);
    refused(2, 1);
    refused(4, 4);
    refused(7, 0x80);

    let mut random = Random(0x0123_4567_89ab_cdef);
    for _ in 0..ROUNDS {
        let mut bytes = opened.encode().to_vec();
        for _ in 0..random.below(4) {
            let at = random.below(MESSAGE_BYTES);
            bytes[at] = random.byte();
        }
        if random.below(8) == 0 {
            bytes.resize(random.below(40), 0);
        }
        if let Ok(reply) = Reply::decode(&bytes) {
            assert_eq!(reply.encode(), bytes[..]);
            assert!(reply.status == Status::Done || reply.disk == Disk::default());
        }
    }
}

#[test]
fn a_copy_stays_in_the_shared_memory() {
    /// Words of the shared memory, and one behind it.
    const WORDS: usize = SHARED_BYTES / 8 + 1;
    let mut words = vec![0x1111_1111_1111_1111_u64; WORDS];
    // SAFETY: the vector has more words than that, and nothing else uses it before `drop`.
    let memory = unsafe { SharedMemory::new(words.as_mut_ptr()) };

    let bytes: Vec<u8> = (0..SHARED_BYTES + 8)
        .map(|index| index.to_le_bytes()[0] ^ index.to_le_bytes()[1])
        .collect();
    memory.write(&bytes);
    let mut back = vec![0xee; SHARED_BYTES + 8];
    memory.read(&mut back);
    assert_eq!(back[..SHARED_BYTES], bytes[..SHARED_BYTES]);
    assert_eq!(back[SHARED_BYTES..], [0xee; 8], "nothing past the end");

    // A short copy leaves the rest alone.
    memory.write(&[0xaa; SECTOR_BYTES]);
    memory.read(&mut back);
    assert_eq!(back[..SECTOR_BYTES], [0xaa; SECTOR_BYTES]);
    assert_eq!(
        back[SECTOR_BYTES..SHARED_BYTES],
        bytes[SECTOR_BYTES..SHARED_BYTES]
    );
    assert_eq!(words[WORDS - 1], 0x1111_1111_1111_1111);
}

#[test]
fn both_processes_can_write_shared_words() {
    use std::sync::atomic::AtomicU64;

    let mapping: Vec<_> = (0..SHARED_BYTES / 8).map(|_| AtomicU64::new(0)).collect();
    std::thread::scope(|scope| {
        let mapping = &mapping;
        for value in [1, 2] {
            scope.spawn(move || {
                let pointer = mapping.as_ptr().cast_mut().cast();
                // SAFETY: the mapping stays live until both threads join and all
                // accesses use the same aligned atomic word size.
                let shared = unsafe { SharedMemory::new(pointer) };
                shared.write(&[value; 8]);
            });
        }
    });
    let first = mapping[0].load(std::sync::atomic::Ordering::Relaxed);
    assert!([[1; 8], [2; 8]].contains(&first.to_ne_bytes()));
}
