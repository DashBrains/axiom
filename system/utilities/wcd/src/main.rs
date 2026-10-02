//! `wcd`: the counting service (M17, ADR 0020), the first program reached
//! only through a channel. Its one grant (slot 0) is its endpoint; it has
//! no console and no directory, only the files clients send it.
//!
//! Protocol (version 1), one request at a time:
//! - **request:** `[1, 1]` (version, "count") and one handle: a file with
//!   `READ`;
//! - **reply:** 26 bytes: `[1, status]`, then lines, words, and bytes as
//!   little-endian `u64`s. Status 0 is success; otherwise it is the
//!   `AxiomError` code, and the counts are zero.
//!
//! It closes every handle it receives once it has answered. When its
//! client is gone (`PeerClosed`), it exits with status 0; if a reply finds
//! the client already gone, it goes on to the next receive, which ends it.

#![no_std]
#![no_main]

use user_runtime::Start;
use user_runtime::abi::channel::{MAX_BYTES, MAX_HANDLES};
use user_runtime::abi::{AxiomError, Handle};

user_runtime::main!(run);

pub const VERSION: u8 = 1;
pub const COUNT: u8 = 1;
pub const REPLY_BYTES: usize = 26;

fn run(start: &Start) -> u64 {
    let Some(endpoint) = start.handle(0) else {
        return 2;
    };
    let mut request = [0u8; MAX_BYTES];
    let mut handles = [Handle::from_raw(0); MAX_HANDLES];
    loop {
        let (length, count) = match user_runtime::receive(endpoint, &mut request, &mut handles) {
            Ok(received) => received,
            Err(AxiomError::PeerClosed) => return 0,
            Err(_) => return 1,
        };
        let received = handles.get(..count).unwrap_or(&[]);
        let reply = answer(request.get(..length).unwrap_or(&[]), received);
        for &handle in received {
            let _ = user_runtime::close(handle);
        }
        match user_runtime::send(endpoint, &reply, &[]) {
            Ok(()) | Err(AxiomError::PeerClosed) => {}
            Err(_) => return 1,
        }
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
