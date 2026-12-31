//! Counts files and shared memory for connected clients.
//! See the word-count crate for the format and the effects of COUNT.

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "reading and unmapping client memory")]

use core::ops::ControlFlow;

use user_runtime::abi::channel::{MAX_BYTES, MAX_HANDLES};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::{KIND_ANONYMOUS, MapRequest, Permissions};
use user_runtime::abi::{AxiomError, Handle, ObjectKind, Rights, user};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    Deadline, Event, Interest, OwnedHandle, Received, Start, WaitEntry, WaitSet, accept_service,
    channel_receive, channel_send,
};
use word_count::{
    ClientRoom, Count, CountMemory, Counts, Error, Failure, RequestHeader, Tally, UNSUPPORTED,
    VERSION, Version,
};

user_runtime::main!(run);

/// Connected clients served at once.
const MAX_CLIENTS: usize = 7;
/// Entries of the wait set: the connect endpoint and the clients.
const SOURCES: usize = 1 + MAX_CLIENTS;

/// Exit status when the service cannot continue.
const EXIT_FAILURE: u64 = 1;
/// Exit status when the service was not given its endpoint.
const EXIT_USAGE: u64 = 2;

fn run(start: &Start) -> u64 {
    let Some(connect) = start.handle(0) else {
        return EXIT_USAGE;
    };

    let Ok(space) = AddressSpace::own() else {
        return EXIT_FAILURE;
    };
    let Ok(mut service) = Service::new(OwnedHandle::adopt(connect), space) else {
        return EXIT_FAILURE;
    };

    service.serve()
}

struct Client {
    endpoint: OwnedHandle,
    entry: WaitEntry,
    version: Version,
}

struct Service {
    /// The connect endpoint and every client. A client that is dropped closes
    /// its channel, and its entry goes with the handle.
    wait_set: WaitSet,
    connect: OwnedHandle,
    connect_entry: WaitEntry,
    clients: [Option<Client>; MAX_CLIENTS],
    space: AddressSpace,
}

/// Reports the channel for as long as it has a message or has lost its peer.
fn watch(wait_set: &WaitSet, channel: &OwnedHandle) -> Result<WaitEntry, AxiomError> {
    let interest = Interest {
        // The entry number tells the channels apart.
        key: 0,
        conditions: Some(Conditions::READABLE),
        is_once: false,
    };
    wait_set.add(channel.as_handle()?, interest)
}

impl Service {
    fn new(connect: OwnedHandle, space: AddressSpace) -> Result<Self, AxiomError> {
        let capacity = u16::try_from(SOURCES).map_err(|_| AxiomError::InvalidArgument)?;
        let wait_set = WaitSet::new(capacity)?;
        let connect_entry = watch(&wait_set, &connect)?;

        Ok(Self {
            wait_set,
            connect,
            connect_entry,
            clients: [const { None }; MAX_CLIENTS],
            space,
        })
    }

    /// Serves until nothing is left to serve (status 0) or a syscall
    /// fails.
    fn serve(&mut self) -> u64 {
        loop {
            if let ControlFlow::Break(status) = self.serve_next() {
                return status;
            }
        }
    }

    /// Waits for one channel and handles its message. The set reports the
    /// channels that are ready in turn, so no client hides another one. One
    /// event at a time is never out of date.
    fn serve_next(&mut self) -> ControlFlow<u64> {
        let mut events = [Event::default()];
        let Ok([event]) = self.wait_set.wait(&mut events, Deadline::NEVER) else {
            return ControlFlow::Break(EXIT_FAILURE);
        };

        if event.entry() == self.connect_entry.number() {
            return match self.accept() {
                Ok(()) | Err(AxiomError::Busy) => ControlFlow::Continue(()),
                Err(AxiomError::PeerClosed) => ControlFlow::Break(0),
                Err(_) => ControlFlow::Break(EXIT_FAILURE),
            };
        }

        let is_source = |client: &mut Client| client.entry.number() == event.entry();
        for slot in &mut self.clients {
            if let Some(client) = slot.take_if(is_source)
                && serve_client(&client, &self.space)
            {
                *slot = Some(client);
            }
        }

        ControlFlow::Continue(())
    }

    fn accept(&mut self) -> Result<(), AxiomError> {
        let slot = self.clients.iter_mut().find(|slot| slot.is_none());
        let room = if slot.is_some() {
            ClientRoom::Available
        } else {
            ClientRoom::Full
        };
        if let (Some(slot), Some((endpoint, version))) = (
            slot,
            accept_service(&self.connect, VERSION, (Counts::SIZE, room))?,
        ) {
            // Without an entry the client is closed.
            *slot = watch(&self.wait_set, &endpoint).ok().map(|entry| Client {
                endpoint,
                entry,
                version,
            });
        }
        Ok(())
    }
}

fn serve_client(client: &Client, space: &AddressSpace) -> bool {
    let mut bytes = [0; MAX_BYTES];
    let mut handles = [const { None }; MAX_HANDLES];
    let message = match channel_receive(&client.endpoint, &mut bytes, &mut handles) {
        Ok(message) => message,
        Err(AxiomError::Busy) => return true,
        Err(_) => return false,
    };
    let (Some(bytes), Some(handles)) = (bytes.get(..message.bytes), handles.get(..message.handles))
    else {
        return false;
    };

    answer(client, (bytes, handles), space)
}

/// Returns whether the client's channel can stay open.
fn answer(
    client: &Client,
    (message, handles): (&[u8], &[Option<Received>]),
    space: &AddressSpace,
) -> bool {
    let endpoint = &client.endpoint;
    let Ok((header, body)) = RequestHeader::read(message) else {
        return false;
    };
    let mut out = [0; Counts::SIZE];
    let result = match (Count::decode(header, body, handles.len()), handles) {
        (Ok(Count), [Some(file)]) => checked_read(file, ObjectKind::File).and_then(count_file),
        (Err(Error::UnknownTag), _) => {
            let request = if client.version.supports(CountMemory::VERSION) {
                CountMemory::decode(header, body, handles.len())
            } else {
                Err(Error::UnknownTag)
            };
            match (request, handles) {
                (Ok(request), [Some(object)]) => checked_read(object, ObjectKind::MemoryRegion)
                    .and_then(|handle| count_memory(space, handle, request.length)),
                (Err(Error::UnknownTag), _) => {
                    return channel_send(endpoint, &header.reply_bytes(UNSUPPORTED), &mut [])
                        .is_ok();
                }
                _ => Err(Failure::BadRequest),
            }
        }
        _ => Err(Failure::BadRequest),
    };

    match result {
        Ok(counts) => {
            counts.encode(header, &mut out).is_ok() && channel_send(endpoint, &out, &mut []).is_ok()
        }
        Err(failure) => channel_send(endpoint, &header.reply_bytes(failure as u8), &mut []).is_ok(),
    }
}

fn checked_read(received: &Received, kind: ObjectKind) -> Result<Handle, Failure> {
    if received.kind() != Some(kind) || !received.rights().is_some_and(|r| r.contains(Rights::READ))
    {
        return Err(Failure::BadRequest);
    }
    received.handle.as_handle().map_err(|_| Failure::BadRequest)
}

/// Lines, words, and bytes of the file, read from its current offset. The
/// size at the start bounds the count, because the client can keep a handle
/// that shares the offset and move it back while the service reads.
fn count_file(file: Handle) -> Result<Counts, Failure> {
    let size = user_runtime::stat(file)
        .map_err(|_| Failure::ReadFailed)?
        .size;
    let mut tally = Tally::new();
    let read = tally.read_up_to(size, |piece| user_runtime::read(file, piece));

    match read {
        Ok(()) => Ok(tally.counts()),
        Err(_) if tally.counts().bytes == 0 => Err(Failure::ReadFailed),
        Err(_) => Err(Failure::OutcomeUnknown),
    }
}

/// Counts directly from a read-only mapping. Client memory can change
/// despite the protocol, so no Rust reference points into it.
fn count_memory(space: &AddressSpace, object: Handle, length: u64) -> Result<Counts, Failure> {
    let info = memory::info(object).map_err(|_| Failure::BadRequest)?;
    if info.kind != KIND_ANONYMOUS || info.flags != 0 || length > info.size {
        return Err(Failure::BadRequest);
    }

    let mapped_length = length.next_multiple_of(user::PAGE_SIZE);
    let length = usize::try_from(length).map_err(|_| Failure::BadRequest)?;
    let permissions = Permissions::READ.bits();
    let start = space
        .map(&MapRequest {
            object: u64::from(object.to_raw()),
            length: mapped_length,
            permissions,
            maximum: permissions,
            ..MapRequest::default()
        })
        .map_err(|_| Failure::ReadFailed)?;
    let mapping = CountMapping {
        space,
        start,
        length: mapped_length,
    };
    let start_address = usize::try_from(mapping.start).map_err(|_| Failure::ReadFailed)?;

    let mut tally = Tally::new();
    for offset in 0..length {
        let pointer = core::ptr::with_exposed_provenance(start_address + offset);
        // SAFETY: this byte lies in the live readable mapping. Volatile
        // reads do not create references to the client's memory.
        let byte = unsafe { core::ptr::read_volatile(pointer) };
        tally.add(byte);
    }

    Ok(tally.counts())
}

/// Owns the service's temporary view of a client's memory.
struct CountMapping<'a> {
    space: &'a AddressSpace,
    start: u64,
    length: u64,
}

impl Drop for CountMapping<'_> {
    fn drop(&mut self) {
        // SAFETY: only count_memory uses this range and it creates no
        // references into it.
        let unmapped = unsafe { self.space.unmap(self.start, self.length, Afterward::Free) };
        if unmapped.is_err() {
            // Process teardown releases the view even if unmap fails.
            user_runtime::exit(EXIT_FAILURE);
        }
    }
}
