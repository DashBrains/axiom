//! `wcd`: the counting service (M17, M18; ADR 0020, ADR 0021), reached
//! only through channels. Its one grant (slot 0) is its endpoint; it has no
//! console and no directory, only the handles clients send it.
//!
//! - **Clients:** on slot 0, a client either asks directly (M17: a parent
//!   that started its own `wcd`), or *connects* by sending one end of a
//!   fresh channel; it is then served on that channel. Up to
//!   [`MAX_CLIENTS`] connected clients are served at once: the service
//!   waits on slot 0 and every client channel together (`wait_any`), and
//!   answers one request at a time.
//! - **Protocol** (version 1):
//!   - **count:** `[1, 1]` and one handle, a file with `READ`. The reply is
//!     26 bytes: `[1, status]`, then lines, words, and bytes as
//!     little-endian `u64`s. Status 0 is success; otherwise it is the
//!     `AxiomError` code, and the counts are zero.
//!   - **connect** (slot 0 only): `[1, 2]` and one handle, a channel
//!     endpoint with `READ` and `WRITE`. No reply: a refused connection
//!     (no room, or a bad endpoint) is closed, which the client sees as
//!     `PeerClosed`.
//! - **Failures:** a client that is gone (`PeerClosed`) is dropped. A
//!   client that does not read its replies (its queue full: `Busy`) is
//!   disconnected, so it cannot stall the others. Every received handle is
//!   closed once its request is answered.
//! - **End:** once slot 0's peer is gone and no client is connected, it
//!   exits with status 0. A service started at boot keeps slot 0's peer in
//!   the kernel, so it runs until it is stopped.

#![no_std]
#![no_main]

use user_runtime::Start;
use user_runtime::abi::channel::{FOREVER, MAX_BYTES, MAX_HANDLES, MAX_WAIT};
use user_runtime::abi::{AxiomError, Handle};

user_runtime::main!(run);

const VERSION: u8 = 1;
const COUNT: u8 = 1;
const CONNECT: u8 = 2;
const REPLY_BYTES: usize = 26;
/// Connected clients served at once: every channel but slot 0 in one wait.
pub const MAX_CLIENTS: usize = MAX_WAIT - 1;

fn run(start: &Start) -> u64 {
    let Some(entry) = start.handle(0) else {
        return 2;
    };
    let mut entry_open = true;
    let mut clients: [Option<Handle>; MAX_CLIENTS] = [None; MAX_CLIENTS];
    let mut request = [0u8; MAX_BYTES];
    let mut handles = [Handle::from_raw(0); MAX_HANDLES];
    loop {
        // The wait set: slot 0 (while its peer lives), then every client.
        let mut set = [Handle::from_raw(0); MAX_WAIT];
        let mut owners = [None; MAX_WAIT];
        let mut size = 0;
        if entry_open {
            set[0] = entry;
            size = 1;
        }
        for (index, client) in clients.iter().enumerate() {
            if let Some(handle) = *client {
                set[size] = handle;
                owners[size] = Some(index);
                size += 1;
            }
        }
        if size == 0 {
            return 0;
        }
        let ready = match user_runtime::wait_any(&set[..size], FOREVER) {
            Ok(ready) => ready,
            Err(_) => return 1,
        };
        let channel = set[ready];
        let owner = owners[ready];
        let (length, count) = match user_runtime::receive(channel, &mut request, &mut handles) {
            Ok(received) => received,
            Err(AxiomError::PeerClosed) => {
                match owner {
                    Some(index) => disconnect(&mut clients, index),
                    None => entry_open = false,
                }
                continue;
            }
            Err(_) => return 1,
        };
        let received = &handles[..count];
        let message = &request[..length];
        if owner.is_none() && message == [VERSION, CONNECT] {
            connect(&mut clients, received);
            continue;
        }
        let reply = answer(message, received);
        for &handle in received {
            let _ = user_runtime::close(handle);
        }
        // Gone, or not reading: drop it so it stalls no one else.
        if user_runtime::send(channel, &reply, &[]).is_err()
            && let Some(index) = owner
        {
            disconnect(&mut clients, index);
        }
    }
}

/// Takes the endpoint a client sent as its own channel, or refuses it.
fn connect(clients: &mut [Option<Handle>; MAX_CLIENTS], received: &[Handle]) {
    let mut taken = false;
    if let [endpoint] = received
        && let Some(slot) = clients.iter_mut().find(|slot| slot.is_none())
    {
        *slot = Some(*endpoint);
        taken = true;
    }
    if !taken {
        // Closing it is the refusal: the client sees PeerClosed.
        for &handle in received {
            let _ = user_runtime::close(handle);
        }
    }
}

fn disconnect(clients: &mut [Option<Handle>; MAX_CLIENTS], index: usize) {
    if let Some(handle) = clients[index].take() {
        let _ = user_runtime::close(handle);
    }
}

fn answer(request: &[u8], handles: &[Handle]) -> [u8; REPLY_BYTES] {
    let mut reply = [0u8; REPLY_BYTES];
    reply[0] = VERSION;
    let counted = match (request, handles) {
        ([VERSION, COUNT], &[file]) => count(file),
        _ => Err(AxiomError::InvalidArgument),
    };
    match counted {
        Ok(counts) => {
            let (slots, _) = reply[2..].as_chunks_mut::<8>();
            for (value, slot) in counts.iter().zip(slots.iter_mut()) {
                *slot = value.to_le_bytes();
            }
        }
        Err(error) => reply[1] = error.code() as u8,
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
