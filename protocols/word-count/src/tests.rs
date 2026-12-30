extern crate std;

use super::*;
use std::collections::BTreeMap;
use std::vec::Vec;
use wire::OK;

fn numbered() -> BTreeMap<&'static str, u8> {
    let mut inventory = BTreeMap::new();
    for line in include_str!("../numbers.txt").lines() {
        let (name, code) = line.split_once('|').unwrap();
        assert_eq!(inventory.insert(name, code.parse().unwrap()), None);
    }
    inventory
}

fn hex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2));
    (0..text.len())
        .step_by(2)
        .map(|start| u8::from_str_radix(text.get(start..start + 2).unwrap(), 16).unwrap())
        .collect()
}

fn code(code: u8, values: &[u8], observed: &mut Vec<u8>) {
    assert!(values.contains(&code));
    assert!(!observed.contains(&code));
    observed.push(code);
}

#[test]
fn assigned_numbers_and_golden_vectors_agree() {
    let mut numbers = numbered();
    let mut requests = Vec::new();
    let mut hello_statuses = Vec::new();
    let mut outcomes = Vec::new();
    let mut assignments = Failure::CODES.to_vec();
    assignments.push(OK);
    let hello = Hello::new(VERSION);
    let id = NonZeroU16::new(2).unwrap();
    let count = Count::header(id).unwrap();
    let counts = Counts {
        lines: 1,
        words: 3,
        bytes: 13,
    };

    for line in include_str!("../vectors.txt").lines() {
        let (name, vector) = line.split_once('|').unwrap();
        let assigned = numbers.remove(name).unwrap();
        let bytes = hex(vector);
        match name {
            "request.hello" => {
                code(assigned, OPERATIONS, &mut requests);
                assert_eq!(Hello::decode(&bytes, 1), Ok(hello));
                assert_eq!(hello.header.operation(), assigned);
                assert_eq!(hello.encode().as_slice(), bytes);
            }
            "request.count" => {
                code(assigned, OPERATIONS, &mut requests);
                let (header, body) = RequestHeader::read(&bytes).unwrap();
                assert!(Count::decode(header, body, 1).is_ok());
                assert_eq!(header, count);
                assert_eq!(header.operation(), assigned);
                assert_eq!(header.request_bytes().as_slice(), bytes);
            }
            "request.count_memory" => {
                code(assigned, OPERATIONS, &mut requests);
                let (header, body) = RequestHeader::read(&bytes).unwrap();
                let expected = CountMemory {
                    length: CountMemory::MAX_LENGTH,
                };
                assert_eq!(header, CountMemory::header(id).unwrap());
                assert_eq!(header.operation(), assigned);
                assert_eq!(CountMemory::decode(header, body, 1), Ok(expected));
                assert_eq!(expected.encode(header).unwrap().as_slice(), bytes);
            }
            name if name.starts_with("hello.") => {
                code(assigned, HelloStatus::CODES, &mut hello_statuses);
                let status = match name {
                    "hello.ok" => HelloStatus::Accepted,
                    "hello.busy" => HelloStatus::Busy,
                    "hello.unsupported" => HelloStatus::Unsupported,
                    _ => panic!("unknown HELLO vector {name}"),
                };
                assert_eq!(status as u8, assigned);
                let expected = HelloReply {
                    status: status.into(),
                    version: VERSION,
                };
                assert_eq!(HelloReply::decode(hello, &bytes, 0), Ok(expected));
                assert_eq!(expected.encode(hello).as_slice(), bytes);
            }
            "reply.ok" => {
                code(assigned, &assignments, &mut outcomes);
                assert_eq!(assigned, OK);
                assert_eq!(Counts::decode(count, &bytes, 0), Ok(Ok(counts)));
                let mut encoded = [0; Counts::SIZE];
                assert_eq!(counts.encode(count, &mut encoded), Ok(Counts::SIZE));
                assert_eq!(encoded.as_slice(), bytes);
            }
            name => {
                code(assigned, &assignments, &mut outcomes);
                let failure = match name {
                    "reply.read_failed" => Failure::ReadFailed,
                    "reply.bad_request" => Failure::BadRequest,
                    "reply.unsupported" => Failure::Unsupported,
                    "reply.outcome_unknown" => Failure::OutcomeUnknown,
                    _ => panic!("unknown COUNT vector {name}"),
                };
                assert_eq!(failure as u8, assigned);
                assert_eq!(Counts::decode(count, &bytes, 0), Ok(Err(Outcome(assigned))));
                assert_eq!(count.reply_bytes(assigned).as_slice(), bytes);
            }
        }
    }
    assert!(numbers.is_empty(), "missing vectors for {numbers:?}");
    assert_eq!(requests.len(), OPERATIONS.len());
    assert_eq!(hello_statuses.len(), HelloStatus::CODES.len());
    assert_eq!(outcomes.len(), assignments.len());
}

#[test]
fn count_replies_require_correlation_and_canonical_fields() {
    let header = Count::header(NonZeroU16::new(2).unwrap()).unwrap();
    let max = Counts {
        lines: u64::MAX,
        words: u64::MAX,
        bytes: u64::MAX,
    };
    let mut bytes = [0; Counts::SIZE];
    assert_eq!(max.encode(header, &mut bytes), Ok(Counts::SIZE));

    for length in 0..bytes.len() {
        assert_eq!(
            Counts::decode(header, &bytes[..length], 0),
            Err(Error::Short)
        );
    }
    assert_eq!(Counts::decode(header, &bytes, 1), Err(Error::WrongHandles));
    assert_eq!(Counts::decode(header, &bytes, 0), Ok(Ok(max)));

    for outcome in [13, 250] {
        assert_eq!(
            Counts::decode(header, &header.reply_bytes(outcome), 0),
            Ok(Err(Outcome(outcome)))
        );
        assert_eq!(Outcome(outcome).may_have_changed(), outcome >= 128);
    }
    bytes[3] = BAD_REQUEST;
    assert_eq!(Counts::decode(header, &bytes, 0), Err(Error::Trailing));
    bytes[0] = 1;
    assert_eq!(Counts::decode(header, &bytes, 0), Err(Error::WrongReply));
}

#[test]
fn every_single_bit_change_is_rejected_or_canonical() {
    let header = Count::header(NonZeroU16::new(2).unwrap()).unwrap();
    let hello = Hello::new(VERSION);
    for line in include_str!("../vectors.txt").lines() {
        let (name, payload) = line.split_once('|').unwrap();
        let bytes = hex(payload);
        for position in 0..bytes.len() {
            for bit in 0..8 {
                let mut changed = bytes.clone();
                changed[position] ^= 1 << bit;
                let canonical = match name {
                    "request.hello" => Hello::decode(&changed, 1)
                        .ok()
                        .map(|value| value.encode().to_vec()),
                    "request.count" => {
                        RequestHeader::read(&changed)
                            .ok()
                            .and_then(|(header, body)| {
                                Count::decode(header, body, 1).ok()?;
                                Some(header.request_bytes().to_vec())
                            })
                    }
                    "request.count_memory" => {
                        RequestHeader::read(&changed)
                            .ok()
                            .and_then(|(header, body)| {
                                let request = CountMemory::decode(header, body, 1).ok()?;
                                Some(request.encode(header).ok()?.to_vec())
                            })
                    }
                    name if name.starts_with("hello.") => HelloReply::decode(hello, &changed, 0)
                        .ok()
                        .map(|value| value.encode(hello).to_vec()),
                    _ => Counts::decode(header, &changed, 0)
                        .ok()
                        .map(|value| match value {
                            Ok(counts) => {
                                let mut encoded = [0; Counts::SIZE];
                                assert_eq!(counts.encode(header, &mut encoded), Ok(Counts::SIZE));
                                encoded.to_vec()
                            }
                            Err(Outcome(code)) => header.reply_bytes(code).to_vec(),
                        }),
                };
                if let Some(encoded) = canonical {
                    assert_eq!(encoded, changed, "{name}, byte {position}, bit {bit}");
                }
            }
        }
    }
}

#[test]
fn count_memory_needs_one_handle_and_a_bounded_length() {
    let header = CountMemory::header(NonZeroU16::new(2).unwrap()).unwrap();
    for length in [0, CountMemory::MAX_LENGTH + 1, u64::MAX] {
        assert_eq!(
            CountMemory { length }.encode(header),
            Err(Error::InvalidValue)
        );
        assert_eq!(
            CountMemory::decode(header, &length.to_le_bytes(), 1),
            Err(Error::InvalidValue)
        );
    }
    for count in [0, 2] {
        assert_eq!(
            CountMemory::decode(header, &1u64.to_le_bytes(), count),
            Err(Error::WrongHandles)
        );
    }
}

#[test]
fn the_service_advertises_shared_counts_to_both_versions() {
    let hello = Hello::new(FILE_VERSION);
    assert_eq!(hello.encode(), [1, 0, 0, 2, 0, 2, 0]);
    assert!(!FILE_VERSION.supports(CountMemory::VERSION));

    for version in [FILE_VERSION, CountMemory::VERSION] {
        let hello = Hello::new(version);
        let reply = HelloReply::negotiate(hello, VERSION, ClientRoom::Available);
        assert!(reply.accepted());
        assert_eq!(reply.encode(hello), [1, 0, 128, 0, 2, 0, 2, 1]);
    }
}

/// A file whose reader's offset the client can move while it is read.
struct Shared {
    bytes: Vec<u8>,
    offset: usize,
}

impl Shared {
    fn read(&mut self, piece: &mut [u8]) -> Result<usize, ()> {
        let rest = self.bytes.get(self.offset..).unwrap();
        let length = rest.len().min(piece.len());
        piece
            .get_mut(..length)
            .unwrap()
            .copy_from_slice(rest.get(..length).unwrap());
        self.offset += length;
        Ok(length)
    }
}

fn shared() -> Shared {
    Shared {
        bytes: b"one two\n".repeat(400),
        offset: 0,
    }
}

#[test]
fn a_count_reads_the_whole_file_from_its_offset() {
    let mut file = shared();
    file.offset = 4;
    let size = file.bytes.len() as u64;
    let mut tally = Tally::new();
    tally.read_up_to(size, |piece| file.read(piece)).unwrap();
    assert_eq!(
        tally.counts(),
        Counts {
            lines: 400,
            words: 799,
            bytes: size - 4,
        }
    );
}

#[test]
fn moving_the_offset_back_cannot_make_a_count_longer() {
    let mut file = shared();
    let size = file.bytes.len() as u64;
    let mut reads = 0;
    let mut tally = Tally::new();
    tally
        .read_up_to(size, |piece| {
            reads += 1;
            assert!(reads < 100, "the count does not end");
            file.offset = 0;
            file.read(piece)
        })
        .unwrap();
    assert_eq!((tally.counts().bytes, reads), (size, 4));
}

#[test]
fn appending_cannot_make_a_count_longer() {
    let mut file = shared();
    let size = file.bytes.len() as u64;
    let mut reads = 0;
    let mut tally = Tally::new();
    tally
        .read_up_to(size, |piece| {
            reads += 1;
            assert!(reads < 100, "the count does not end");
            file.bytes.extend_from_slice(&[b'x'; 2048]);
            file.read(piece)
        })
        .unwrap();
    assert_eq!((tally.counts().bytes, reads), (size, 4));
}

#[test]
fn a_failed_read_keeps_what_was_counted_before_it() {
    let mut reads = 0;
    let mut tally = Tally::new();
    let result = tally.read_up_to(100, |piece| {
        reads += 1;
        let (first, _) = piece.split_at_mut(3);
        first.copy_from_slice(b"a b");
        if reads == 1 { Ok(3) } else { Err("bad sector") }
    });
    assert_eq!(result, Err("bad sector"));
    assert_eq!((tally.counts().words, tally.counts().bytes), (2, 3));
}
