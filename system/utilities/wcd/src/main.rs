//! Counts files and shared memory for connected clients.
//! See the word-count crate for the format and the effects of COUNT.

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "reading and unmapping client memory")]

use core::ops::ControlFlow;

use user_runtime::abi::channel::{FOREVER, MAX_BYTES, MAX_HANDLES, MAX_WAIT};
use user_runtime::abi::memory::{KIND_ANONYMOUS, MapRequest, Permissions};
use user_runtime::abi::{AxiomError, Handle, ObjectKind, Rights, user};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{OwnedHandle, Received, Start, accept_service, channel_receive, channel_send};
use word_count::{
    ClientRoom, Count, CountMemory, Counts, Error, Failure, RequestHeader, UNSUPPORTED, VERSION,
    Version,
};

user_runtime::main!(run);

/// Connected clients served at once: every channel but slot 0 in one wait.
const MAX_CLIENTS: usize = MAX_WAIT - 1;

/// Exit status when the service cannot continue.
const EXIT_FAILURE: u64 = 1;
/// Exit status when the service was not given its endpoint.
const EXIT_USAGE: u64 = 2;

fn run(start: &Start) -> u64 {
    let Some(entry) = start.handle(0) else {
        return EXIT_USAGE;
    };

    let Ok(space) = AddressSpace::own() else {
        return EXIT_FAILURE;
    };

    Service::new(OwnedHandle::adopt(entry), space).serve()
}

/// Which channel a message arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// Slot 0.
    Entry,
    /// The connected client in this slot of [`Service::clients`].
    Client(usize),
}

/// The channels one `wait_any` covers, and where each came from.
struct WaitSet {
    handles: [Handle; MAX_WAIT],
    sources: [Source; MAX_WAIT],
    len: usize,
}

impl WaitSet {
    fn handles(&self) -> &[Handle] {
        self.handles.get(..self.len).unwrap_or(&[])
    }

    /// The channel at `index` and where it came from.
    fn member(&self, index: usize) -> Option<Source> {
        if index >= self.len {
            return None;
        }

        self.sources.get(index).copied()
    }
}

struct Client {
    endpoint: OwnedHandle,
    version: Version,
}

struct Service {
    entry: OwnedHandle,
    clients: [Option<Client>; MAX_CLIENTS],
    space: AddressSpace,
    next_client: usize,
}

impl Service {
    fn new(entry: OwnedHandle, space: AddressSpace) -> Self {
        Self {
            entry,
            clients: [const { None }; MAX_CLIENTS],
            space,
            next_client: 0,
        }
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

    /// Waits for one channel and handles its message.
    fn serve_next(&mut self) -> ControlFlow<u64> {
        let set = self.wait_set();
        let Ok(ready) = user_runtime::wait_any(set.handles(), FOREVER) else {
            return ControlFlow::Break(EXIT_FAILURE);
        };
        match set.member(ready) {
            Some(Source::Entry) => match self.accept() {
                Ok(()) | Err(AxiomError::Busy) => {}
                Err(AxiomError::PeerClosed) => return ControlFlow::Break(0),
                Err(_) => return ControlFlow::Break(EXIT_FAILURE),
            },
            Some(Source::Client(index)) => {
                self.next_client = (index + 1) % MAX_CLIENTS;
                if let Some(slot) = self.clients.get_mut(index)
                    && let Some(client) = slot
                    && !serve_client(client, &self.space)
                {
                    *slot = None;
                }
            }
            None => return ControlFlow::Break(EXIT_FAILURE),
        }

        ControlFlow::Continue(())
    }

    /// The connect endpoint, then clients starting after the one served last.
    fn wait_set(&self) -> WaitSet {
        let mut set = WaitSet {
            handles: [Handle::from_raw(0); MAX_WAIT],
            sources: [Source::Entry; MAX_WAIT],
            len: 0,
        };

        let entry = self
            .entry
            .as_handle()
            .ok()
            .map(|handle| (handle, Source::Entry));
        let clients = self
            .clients
            .iter()
            .enumerate()
            .cycle()
            .skip(self.next_client)
            .take(MAX_CLIENTS)
            .filter_map(|(index, client)| {
                client
                    .as_ref()
                    .and_then(|client| client.endpoint.as_handle().ok())
                    .map(|handle| (handle, Source::Client(index)))
            });

        // The set has room for slot 0 and every client slot, so the zip
        // never cuts a member off.
        let slots = set.handles.iter_mut().zip(set.sources.iter_mut());
        for ((handle_slot, source_slot), (handle, source)) in
            slots.zip(entry.into_iter().chain(clients))
        {
            *handle_slot = handle;
            *source_slot = source;
            set.len += 1;
        }

        set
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
            accept_service(&self.entry, VERSION, (Counts::SIZE, room))?,
        ) {
            *slot = Some(Client { endpoint, version });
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

/// Lines, words, and bytes of the file, read from its current offset.
fn count_file(file: Handle) -> Result<Counts, Failure> {
    let mut buffer = [0u8; 1024];
    let mut tally = Tally::new();

    loop {
        let length = user_runtime::read(file, &mut buffer).map_err(|_| {
            if tally.counts.bytes == 0 {
                Failure::ReadFailed
            } else {
                Failure::OutcomeUnknown
            }
        })?;
        if length == 0 {
            return Ok(tally.counts);
        }

        for &byte in buffer.get(..length).unwrap_or(&[]) {
            tally.add(byte);
        }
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

    Ok(tally.counts)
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

struct Tally {
    counts: Counts,
    in_word: bool,
}

impl Tally {
    fn new() -> Self {
        Self {
            counts: Counts {
                lines: 0,
                words: 0,
                bytes: 0,
            },
            in_word: false,
        }
    }

    fn add(&mut self, byte: u8) {
        self.counts.bytes += 1;
        if byte == b'\n' {
            self.counts.lines += 1;
        }

        let space = byte.is_ascii_whitespace();
        if !space && !self.in_word {
            self.counts.words += 1;
        }
        self.in_word = !space;
    }
}
