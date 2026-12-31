//! A client that does what no client should. The driver must survive it, or end with a reason.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use disk_protocol::{
    Disk, Hello, HelloReply, MESSAGE_BYTES, Range, Request, SECTOR_BYTES, Status, VERSION,
};
use user_runtime::abi::channel::{MESSAGE_BYTES as MAX_BYTES, MESSAGE_HANDLES};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::{AxiomError, Rights, user};
use user_runtime::{
    Deadline, MessageTransfer, OwnedHandle, channel_create, channel_receive, memory, object_wait,
    yield_now,
};

use crate::connection::{Connection, send_hello};
use crate::{Outcome, content, range, step};

/// Connects after hellos that are none, and sends messages that are no requests. Each gets a
/// refusal, if a reply can name it at all. The disk is open afterward.
pub(crate) fn nonsense(entry: &OwnedHandle) -> Outcome<Connection> {
    bad_hellos(entry)?;
    let mut connection = Connection::new(entry)?;
    bad_messages(&mut connection)?;
    Ok(connection)
}

/// A channel can carry a HELLO reply without being able to carry the handle for Open.
pub(crate) fn no_handle_room(entry: &OwnedHandle) -> Outcome {
    let bytes = u32::try_from(MESSAGE_BYTES).map_err(|_| String::from("message size"))?;
    let (near, mut far) = step("channel_create", channel_create(bytes, 0))?;
    let hello = Hello::new(VERSION);
    let transfer = MessageTransfer::Move(&mut far, Rights::READ | Rights::WRITE);
    step("hello", send_hello(entry, &hello.encode(), &mut [transfer]))?;
    let near_handle = step("the channel", near.as_handle())?;
    step(
        "wait for refusal",
        object_wait(
            near_handle,
            Conditions::READABLE,
            Deadline::after(Duration::from_secs(5)),
        ),
    )?;

    let mut bytes = [0; HelloReply::SIZE];
    let message = step(
        "receive refusal",
        channel_receive(&near, &mut bytes, &mut []),
    )?;
    let reply = HelloReply::decode(
        hello,
        bytes.get(..message.bytes).unwrap_or_default(),
        message.handles,
    )
    .map_err(|error| format!("hello reply: {error:?}"))?;
    expect("a HELLO without room for a handle", reply.accepted(), false)
}

/// No reply comes to any of these, and the driver goes on waiting for a client.
fn bad_hellos(entry: &OwnedHandle) -> Outcome {
    let hello = Hello::new(VERSION).encode();
    let mut other = hello;
    if let Some(protocol) = other.get_mut(3) {
        *protocol ^= 1;
    }
    let object = object()?;
    let (_near, mut far) = step("channel_create", channel_create(256, 0))?;
    let (_old, mut unknown) = step("channel_create", channel_create(256, 0))?;
    let (writer, _reader) = step("channel_create", channel_create(256, 0))?;

    for (name, bytes, transfer) in [
        ("no bytes", &[] as &[u8], None),
        ("no handle", &hello, None),
        (
            "a memory object",
            &hello,
            Some(MessageTransfer::Copy(&object, Rights::READ)),
        ),
        (
            "a channel that only sends",
            &hello,
            Some(MessageTransfer::Copy(&writer, Rights::WRITE)),
        ),
        (
            "a message that is no hello",
            &[7; Hello::SIZE],
            Some(MessageTransfer::Move(
                &mut far,
                Rights::READ | Rights::WRITE,
            )),
        ),
        (
            "another protocol",
            &other,
            Some(MessageTransfer::Move(
                &mut unknown,
                Rights::READ | Rights::WRITE,
            )),
        ),
    ] {
        let mut transfers: Vec<_> = transfer.into_iter().collect();
        step(name, send_hello(entry, bytes, &mut transfers))?;
    }
    Ok(())
}

/// A memory object to put into messages.
fn object() -> Outcome<OwnedHandle> {
    let rights = Rights::READ | Rights::DUPLICATE | Rights::TRANSFER;
    step("memory_create", memory::create(user::PAGE_SIZE, rights)).map(OwnedHandle::adopt)
}

fn bad_messages(connection: &mut Connection) -> Outcome {
    let last = range(2047, 1)?;
    for early in [Request::Read(last), Request::Write(last), Request::Flush] {
        refused(connection, "a request before open", &early.encode())?;
    }
    connection.open()?;
    refused(connection, "a second open", &Request::Open.encode())?;

    // No reply comes to these two, or the next one would be taken for it.
    connection.send(&[])?;
    connection.send(&[7])?;

    let good = Request::Read(last).encode();
    let changed = |at: usize, value: u8| {
        let mut bytes = good;
        if let Some(byte) = bytes.get_mut(at) {
            *byte = value;
        }
        bytes
    };
    for (name, message) in [
        ("two bytes", good.get(..2).unwrap_or_default()),
        (
            "15 bytes",
            good.get(..MESSAGE_BYTES - 1).unwrap_or_default(),
        ),
        ("17 bytes", &[0; MESSAGE_BYTES + 1]),
        ("the longest message", &[0xff; MAX_BYTES]),
        ("an unknown kind", &changed(2, 9)),
        ("no sectors", &changed(4, 0)),
        ("65 sectors", &changed(4, 65)),
        ("16 million sectors", &changed(7, 1)),
    ] {
        refused(connection, name, message)?;
    }

    // Handles, up to as many as a message can have. The driver has to close them.
    for count in [1, MESSAGE_HANDLES] {
        // A message cannot have two copies of one handle.
        let objects: Vec<_> = (0..count).map(|_| object()).collect::<Outcome<_>>()?;
        let mut handles: Vec<_> = objects
            .iter()
            .map(|object| MessageTransfer::Copy(object, Rights::READ))
            .collect();
        let reply = connection.call(&good, (&mut handles, &mut []))?;
        expect("handles", reply.status, Status::Refused)?;
    }

    // Good requests for sectors that the disk does not have.
    for (first, sectors) in [(2048, 1), (2047, 2), (1 << 40, 1), (u64::MAX - 1, 1)] {
        let reply = connection.call(
            &Request::Read(range(first, sectors)?).encode(),
            (&mut [], &mut []),
        )?;
        expect("a read past the end", reply.status, Status::OutOfRange)?;
        let reply = connection.call(
            &Request::Write(range(first, sectors)?).encode(),
            (&mut [], &mut []),
        )?;
        expect("a write past the end", reply.status, Status::OutOfRange)?;
    }
    connection.done(Request::Read(last))
}

fn refused(connection: &Connection, name: &str, bytes: &[u8]) -> Outcome {
    let reply = connection.call(bytes, (&mut [], &mut []));
    let reply = reply.map_err(|error| format!("{name}: {error}"))?;
    expect(
        name,
        (reply.status, reply.disk),
        (Status::Refused, Disk::default()),
    )
}

fn expect<T: PartialEq + core::fmt::Debug>(name: &str, found: T, wanted: T) -> Outcome {
    if found == wanted {
        return Ok(());
    }
    Err(format!("{name}: {found:?} instead of {wanted:?}"))
}

/// Changes the shared memory while the driver writes it to 62 of the 64 sectors from `first`
/// on. Each byte of them is then the old or the new one, and the sectors beside them are as
/// before.
pub(crate) fn change(connection: &mut Connection, first: u64) -> Outcome {
    const SEEDS: [u64; 2] = [21, 22];
    const ROUNDS: usize = 8;
    let whole = range(first, 64)?;
    let middle = range(first + 1, 62)?;
    let [old, new] = SEEDS.map(|seed| content(middle, seed));
    let around = content(whole, 20);
    crate::write(connection, whole, 20)?;

    for _ in 0..ROUNDS {
        let shared = connection.shared()?;
        shared.write(&old);
        step("write", connection.begin(Request::Write(middle)))?;
        let reply = loop {
            shared.write(&new);
            if let Some(reply) = connection.try_end()? {
                break reply;
            }
            shared.write(&old);
            yield_now();
        };
        expect("the write", reply.status, Status::Done)?;

        connection.done(Request::Read(whole))?;
        let mut found = alloc::vec![0; whole.bytes()];
        connection.shared()?.read(&mut found);
        check_mixed(&found, &around, [&old, &new])?;
    }
    Ok(())
}

fn check_mixed(found: &[u8], around: &[u8], [old, new]: [&[u8]; 2]) -> Outcome {
    let end = found.len() - SECTOR_BYTES;
    if found[..SECTOR_BYTES] != around[..SECTOR_BYTES] || found[end..] != around[end..] {
        return Err(String::from("a sector beside the write has changed"));
    }

    let mut middle = found[SECTOR_BYTES..end].iter().zip(old).zip(new);
    if middle.any(|((byte, old), new)| byte != old && byte != new) {
        return Err(String::from("a byte that nobody has written"));
    }
    Ok(())
}

/// Sends requests and never reads a reply, until the driver is gone.
pub(crate) fn flood(connection: &Connection) -> Outcome {
    loop {
        match connection.begin(Request::Flush) {
            Ok(()) => {}
            Err(AxiomError::Busy) => yield_now(),
            Err(AxiomError::PeerClosed) => return Ok(()),
            Err(error) => return Err(format!("channel_send: {error:?}")),
        }
    }
}

/// Queues a write and closes the channel without waiting for its reply.
pub(crate) fn leave(connection: Connection, first: Option<u64>) -> Outcome {
    let range: Range = range(first.unwrap_or(0), 64)?;
    connection.shared()?.write(&content(range, 30));
    step("write", connection.begin(Request::Write(range)))
}
