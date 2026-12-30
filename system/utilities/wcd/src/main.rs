//! Counts files and shared memory for connected clients.
//! See the word-count crate for the format and the effects of COUNT.

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "reading and unmapping client memory")]

use core::ops::ControlFlow;

use user_runtime::Start;
use user_runtime::abi::channel::{FOREVER, MAX_BYTES, MAX_HANDLES, MAX_WAIT};
use user_runtime::abi::fs::NodeKind;
use user_runtime::abi::memory::{KIND_ANONYMOUS, MapRequest, Permissions};
use user_runtime::abi::{AxiomError, Handle, user};
use user_runtime::memory::{self, AddressSpace, Afterward};
use word_count::{
    ClientRoom, Count, CountMemory, Counts, Error, Failure, Hello, HelloReply, RequestHeader,
    UNSUPPORTED, VERSION, Version,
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

    Service::new(entry, space).serve()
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
    fn member(&self, index: usize) -> Option<(Handle, Source)> {
        if index >= self.len {
            return None;
        }

        Some((*self.handles.get(index)?, *self.sources.get(index)?))
    }
}

#[derive(Clone, Copy)]
struct Client {
    endpoint: Handle,
    version: Version,
}

struct Service {
    entry: Handle,
    /// Whether slot 0's peer is still alive.
    entry_open: bool,
    clients: [Option<Client>; MAX_CLIENTS],
    space: AddressSpace,
    next_client: usize,
}

impl Service {
    fn new(entry: Handle, space: AddressSpace) -> Self {
        Self {
            entry,
            entry_open: true,
            clients: [None; MAX_CLIENTS],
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
        if set.len == 0 {
            return ControlFlow::Break(0);
        }

        let Ok(ready) = user_runtime::wait_any(set.handles(), FOREVER) else {
            return ControlFlow::Break(EXIT_FAILURE);
        };
        let Some((channel, source)) = set.member(ready) else {
            return ControlFlow::Break(EXIT_FAILURE);
        };

        let mut request = [0u8; MAX_BYTES];
        let mut handles = [Handle::from_raw(0); MAX_HANDLES];
        let received = user_runtime::receive(channel, &mut request, &mut handles);
        let (length, count) = match (received, source) {
            (Ok(received), _) => received,
            (Err(AxiomError::PeerClosed), _) => {
                self.drop_source(source);
                return ControlFlow::Continue(());
            }
            // A client's endpoint that cannot be read (a device, say)
            // fails that client alone.
            (Err(_), Source::Client(index)) => {
                self.disconnect(index);
                return ControlFlow::Continue(());
            }
            (Err(_), Source::Entry) => return ControlFlow::Break(EXIT_FAILURE),
        };
        let (Some(message), Some(received)) = (request.get(..length), handles.get(..count)) else {
            return ControlFlow::Break(EXIT_FAILURE);
        };

        match source {
            Source::Entry => self.accept(message, received),
            Source::Client(index) => {
                self.next_client = (index + 1) % MAX_CLIENTS;
                let answered = self
                    .clients
                    .get(index)
                    .copied()
                    .flatten()
                    .is_some_and(|client| answer(client, (message, received), &self.space));
                close_all(received);
                if !answered {
                    self.disconnect(index);
                }
            }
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

        let entry = self.entry_open.then_some((self.entry, Source::Entry));
        let clients = self
            .clients
            .iter()
            .enumerate()
            .cycle()
            .skip(self.next_client)
            .take(MAX_CLIENTS)
            .filter_map(|(index, client)| {
                client.map(|client| (client.endpoint, Source::Client(index)))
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

    /// Forgets a channel whose peer is gone.
    fn drop_source(&mut self, source: Source) {
        match source {
            Source::Entry => self.entry_open = false,
            Source::Client(index) => self.disconnect(index),
        }
    }

    fn disconnect(&mut self, index: usize) {
        let Some(client) = self.clients.get_mut(index).and_then(Option::take) else {
            return;
        };

        user_runtime::close_quietly(client.endpoint);
    }

    /// Answers on the new channel and keeps it only after successful negotiation.
    fn accept(&mut self, message: &[u8], received: &[Handle]) {
        let hello = Hello::decode(message, received.len());
        if let (Ok(hello), [endpoint]) = (hello, received)
            && user_runtime::is_waitable(*endpoint)
        {
            let slot = self.clients.iter_mut().find(|slot| slot.is_none());
            let room = if slot.is_some() {
                ClientRoom::Available
            } else {
                ClientRoom::Full
            };
            let reply = HelloReply::negotiate(hello, VERSION, room);
            let sent = user_runtime::send(*endpoint, &reply.encode(hello), &[]);
            if let (Ok(()), true, Some(slot)) = (sent, reply.accepted(), slot) {
                *slot = Some(Client {
                    endpoint: *endpoint,
                    version: hello.version,
                });
                return;
            }
        }

        close_all(received);
    }
}

fn close_all(handles: &[Handle]) {
    for &handle in handles {
        user_runtime::close_quietly(handle);
    }
}

/// Returns whether the client's channel can stay open.
fn answer(client: Client, (message, handles): (&[u8], &[Handle]), space: &AddressSpace) -> bool {
    let endpoint = client.endpoint;
    let Ok((header, body)) = RequestHeader::read(message) else {
        return false;
    };
    let mut out = [0; Counts::SIZE];
    let result = match (Count::decode(header, body, handles.len()), handles) {
        (Ok(Count), &[file]) => count_file(file),
        (Err(Error::UnknownTag), _) => {
            let request = if client.version.supports(CountMemory::VERSION) {
                CountMemory::decode(header, body, handles.len())
            } else {
                Err(Error::UnknownTag)
            };
            match (request, handles) {
                (Ok(request), &[object]) => count_memory(space, object, request.length),
                (Err(Error::UnknownTag), _) => {
                    return user_runtime::send(endpoint, &header.reply_bytes(UNSUPPORTED), &[])
                        .is_ok();
                }
                _ => Err(Failure::BadRequest),
            }
        }
        _ => Err(Failure::BadRequest),
    };

    match result {
        Ok(counts) => {
            counts.encode(header, &mut out).is_ok()
                && user_runtime::send(endpoint, &out, &[]).is_ok()
        }
        Err(failure) => {
            user_runtime::send(endpoint, &header.reply_bytes(failure as u8), &[]).is_ok()
        }
    }
}

/// Lines, words, and bytes of the file, read from its current offset.
fn count_file(file: Handle) -> Result<Counts, Failure> {
    if !user_runtime::stat(file).is_ok_and(|stat| stat.kind == NodeKind::File) {
        return Err(Failure::BadRequest);
    }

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
