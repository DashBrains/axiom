//! `disk-client`: the one client of `disk-driver`.
//!
//! Slot 0 is the console, slot 1 a channel to the kernel test, and slot 2 the connect end of
//! the driver. Slot 3 is the directory `/disk`, which the driver of the kernel serves. Each message
//! of the test is a job, and the reply is `ok`, a result, or what went wrong. The program ends
//! with 0 when the test closes its end.
//!
//! | Job | What it does |
//! | --- | --- |
//! | `open` | Connects, opens the disk, and gets the shared memory |
//! | `write A N S`, `read A N S` | Moves N sectors from sector A on, whose content follows from S |
//! | `flush` | Makes the writes durable |
//! | `copy A` | Copies a file of `/disk` to the sectors from A on, and back to a new file |
//! | `nonsense`, `change A`, `flood`, `leave A` | What a bad client does ([`hostile`]) |
//! | `time N C`, `time-refused C`, `time-copy C`, `time-file N C` | Measures ([`measure`]) |

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "shared memory and the time stamp counter")]

extern crate alloc;

mod connection;
mod files;
mod hostile;
mod measure;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use disk_protocol::{Range, Request, SECTOR_BYTES};
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{OwnedHandle, Start};

use connection::Connection;

user_runtime::main!(run);

/// What went wrong, for the reply.
type Outcome<T = ()> = Result<T, String>;

fn run(start: &Start) -> u64 {
    let [Some(jobs), Some(driver), Some(directory)] = [1, 2, 3].map(|slot| start.handle(slot))
    else {
        return 2;
    };
    let mut driver = Driver {
        entry: Some(OwnedHandle::adopt(driver)),
        connection: None,
    };

    let mut buffer = [0u8; 64];
    loop {
        let length = match user_runtime::receive(jobs, &mut buffer, &mut []) {
            Ok((length, _)) => length,
            Err(AxiomError::PeerClosed) => return 0,
            Err(_) => return 3,
        };

        let job = buffer.get(..length).unwrap_or_default();
        let outcome = core::str::from_utf8(job)
            .map_err(|_| String::from("the job is no text"))
            .and_then(|job| work(job, &mut driver, directory));
        let (Ok(reply) | Err(reply)) = outcome;
        if user_runtime::send(jobs, reply.as_bytes(), &[]).is_err() {
            return 4;
        }
    }
}

/// How the client reaches the driver: first with the end that connects, once.
struct Driver {
    entry: Option<OwnedHandle>,
    connection: Option<Connection>,
}

impl Driver {
    fn entry(&mut self) -> Outcome<OwnedHandle> {
        self.entry
            .take()
            .ok_or_else(|| String::from("there is a connection"))
    }
}

fn work(job: &str, driver: &mut Driver, directory: Handle) -> Outcome<String> {
    let mut words = job.split(' ');
    let name = words.next().unwrap_or_default();
    let numbers: Vec<u64> = words.filter_map(|word| word.parse().ok()).collect();
    match name {
        "open" => {
            let connection = Connection::new(&driver.entry()?)?;
            return done(driver.connection.insert(connection).open());
        }
        "hello-no-handles" => {
            let entry = driver
                .entry
                .as_ref()
                .ok_or_else(|| String::from("there is a connection"))?;
            return done(hostile::no_handle_room(entry));
        }
        "nonsense" => {
            driver.connection = Some(hostile::nonsense(&driver.entry()?)?);
            return done(Ok(()));
        }
        _ => {}
    }

    let closed = || String::from("there is no connection");
    if name == "leave" {
        let connection = driver.connection.take().ok_or_else(closed)?;
        return done(hostile::leave(connection, numbers.first().copied()));
    }
    let connection = driver.connection.as_mut().ok_or_else(closed)?;
    match (name, numbers.as_slice()) {
        ("write", &[first, sectors, seed]) => done(write(connection, range(first, sectors)?, seed)),
        ("read", &[first, sectors, seed]) => done(read(connection, range(first, sectors)?, seed)),
        ("flush", []) => done(connection.done(Request::Flush)),
        ("copy", &[first]) => done(files::copy(connection, directory, first)),
        ("change", &[first]) => done(hostile::change(connection, first)),
        ("flood", []) => done(hostile::flood(connection)),
        ("time", &[sectors, count]) => measure::requests(connection, range(0, sectors)?, count),
        ("time-refused", &[count]) => measure::refusals(connection, count),
        ("time-copy", &[count]) => measure::copies(connection, count),
        ("time-file", &[bytes, count]) => measure::file(directory, bytes, count),
        _ => Err(format!("no such job: {job}")),
    }
}

fn done(outcome: Outcome) -> Outcome<String> {
    outcome.map(|()| String::from("ok"))
}

/// Makes a failed call the reply, with the step it failed in.
fn step<T>(name: &str, result: Result<T, AxiomError>) -> Outcome<T> {
    result.map_err(|error| format!("{name}: {error:?}"))
}

fn range(first: u64, sectors: u64) -> Outcome<Range> {
    u32::try_from(sectors)
        .ok()
        .and_then(|sectors| Range::new(first, sectors))
        .ok_or_else(|| String::from("no such range"))
}

/// The content that follows from `seed`. Each sector has its own.
fn content(range: Range, seed: u64) -> Vec<u8> {
    let words = range.bytes() / size_of::<u64>();
    let words_of_sector = SECTOR_BYTES / size_of::<u64>();
    let place = range.first() * words_of_sector as u64;

    (place..)
        .take(words)
        .flat_map(|place| {
            let mixed = (place ^ seed << 40).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            mixed.to_le_bytes()
        })
        .collect()
}

fn write(connection: &mut Connection, range: Range, seed: u64) -> Outcome {
    connection.shared()?.write(&content(range, seed));
    connection.done(Request::Write(range))
}

fn read(connection: &mut Connection, range: Range, seed: u64) -> Outcome {
    // What the memory has now must not pass for the content of the disk.
    let mut found = alloc::vec![0xee; range.bytes()];
    connection.shared()?.write(&found);
    connection.done(Request::Read(range))?;

    connection.shared()?.read(&mut found);
    if found != content(range, seed) {
        return Err(String::from("another content"));
    }
    Ok(())
}
