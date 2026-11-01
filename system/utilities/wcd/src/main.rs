//! `wcd`: the counting service, reached only through channels. Its one
//! grant (slot 0) is its endpoint; it has no console and no directory, only
//! the handles clients send it.
//!
//! - **Clients:** on slot 0, a client either asks directly (a parent that
//!   started its own `wcd`), or *connects* by sending one end of a fresh
//!   channel; it is then served on that channel. Up to [`MAX_CLIENTS`]
//!   connected clients are served at once: the service waits on slot 0 and
//!   every client channel together (`wait_any`), and answers one request at
//!   a time.
//! - **Protocol** (version 1):
//!   - **count:** `[1, 1]` and one handle, a file with `READ`. The reply is
//!     26 bytes: `[1, status]`, then lines, words, and bytes as
//!     little-endian `u64`s. Status 0 is success; otherwise it is the
//!     `AxiomError` code, and the counts are zero.
//!   - **connect** (slot 0 only): `[1, 2]` and one handle, a channel
//!     endpoint with `READ` and `WRITE`. No reply: a refused connection
//!     (no room, or a bad endpoint: another kind of object, or a channel
//!     without `READ`) is closed, which the client sees as `PeerClosed`.
//! - **Failures:** a client that is gone (`PeerClosed`), whose endpoint
//!   cannot be read, or that does not read its replies (its queue full:
//!   `Busy`) is disconnected, so it cannot stall or stop the others. Every received handle is
//!   closed once its request is answered.
//! - **End:** once slot 0's peer is gone and no client is connected, it
//!   exits with status 0. A service started at boot keeps slot 0's peer in
//!   the kernel, so it runs until it is stopped.

#![no_std]
#![no_main]

use core::ops::ControlFlow;

use user_runtime::Start;
use user_runtime::abi::channel::{FOREVER, MAX_BYTES, MAX_HANDLES, MAX_WAIT};
use user_runtime::abi::{AxiomError, Handle};

user_runtime::main!(run);

const VERSION: u8 = 1;
const COUNT: u8 = 1;
const CONNECT: u8 = 2;
const REPLY_BYTES: usize = 26;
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

    Service::new(entry).serve()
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

struct Service {
    entry: Handle,
    /// Whether slot 0's peer is still alive.
    entry_open: bool,
    clients: [Option<Handle>; MAX_CLIENTS],
}

impl Service {
    fn new(entry: Handle) -> Self {
        Self {
            entry,
            entry_open: true,
            clients: [None; MAX_CLIENTS],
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

        if source == Source::Entry && message == [VERSION, CONNECT] {
            self.accept(received);
            return ControlFlow::Continue(());
        }

        let reply = answer(message, received);
        for &handle in received {
            user_runtime::close_quietly(handle);
        }

        // Gone, or not reading: drop it so it stalls no one else.
        if user_runtime::send(channel, &reply, &[]).is_err()
            && let Source::Client(index) = source
        {
            self.disconnect(index);
        }

        ControlFlow::Continue(())
    }

    /// Slot 0 (while its peer lives), then every connected client.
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
            .filter_map(|(index, client)| client.map(|handle| (handle, Source::Client(index))));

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
        let Some(handle) = self.clients.get_mut(index).and_then(Option::take) else {
            return;
        };

        user_runtime::close_quietly(handle);
    }

    /// Takes the endpoint a client sent as its own channel, or refuses it.
    fn accept(&mut self, received: &[Handle]) {
        if let [endpoint] = received
            && is_waitable(*endpoint)
            && let Some(slot) = self.clients.iter_mut().find(|slot| slot.is_none())
        {
            *slot = Some(*endpoint);
            return;
        }

        // Closing it is the refusal: the client sees PeerClosed.
        for &handle in received {
            user_runtime::close_quietly(handle);
        }
    }
}

/// Whether `endpoint` can join the wait set. `wait_any` refuses the whole
/// set if one member is of the wrong kind or lacks `READ`, so a client's
/// endpoint is polled alone before it is kept. A network device also
/// passes; receiving from it then fails, which drops only that client.
fn is_waitable(endpoint: Handle) -> bool {
    matches!(
        user_runtime::wait_any(&[endpoint], 0),
        Ok(_) | Err(AxiomError::TimedOut)
    )
}

/// The reply to one request that arrived with `handles`.
fn answer(request: &[u8], handles: &[Handle]) -> [u8; REPLY_BYTES] {
    let mut reply = [0u8; REPLY_BYTES];
    let [version, status, payload @ ..] = &mut reply;
    *version = VERSION;

    let counted = match (request, handles) {
        ([VERSION, COUNT], &[file]) => count(file),
        _ => Err(AxiomError::InvalidArgument),
    };
    match counted {
        Ok(counts) => {
            let (slots, _) = payload.as_chunks_mut::<8>();
            for (value, slot) in counts.iter().zip(slots) {
                *slot = value.to_le_bytes();
            }
        }
        Err(error) => {
            let [code, ..] = error.code().to_le_bytes();
            *status = code;
        }
    }

    reply
}

/// Lines, words, and bytes of the file, read from its current offset.
fn count(file: Handle) -> Result<[u64; 3], AxiomError> {
    let mut buffer = [0u8; 1024];
    let (mut lines, mut words, mut bytes) = (0u64, 0u64, 0u64);
    let mut in_word = false;

    loop {
        let length = user_runtime::read(file, &mut buffer)?;
        if length == 0 {
            return Ok([lines, words, bytes]);
        }

        for &byte in buffer.get(..length).unwrap_or(&[]) {
            bytes += 1;
            if byte == b'\n' {
                lines += 1;
            }

            let space = byte.is_ascii_whitespace();
            if !space && !in_word {
                words += 1;
            }
            in_word = !space;
        }
    }
}
