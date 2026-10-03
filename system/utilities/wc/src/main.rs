//! `wc <path>`: prints a file's lines, words, and bytes, as counted by the
//! `wcd` service (M17, M18; ADR 0020, ADR 0021). It is the service's client:
//!
//! 1. it opens the file (`READ` and `DUPLICATE`, so it can pass it on);
//! 2. it creates a channel and gets the service to serve the other end:
//!    - if it was given the boot services' connect endpoint (slot 2), it
//!      sends that end there (a *connect* request), reaching the running
//!      service without being its parent;
//!    - otherwise (or if no service answers there), it starts `/bin/wcd`
//!      itself with that end (`READ` and `WRITE`; the service cannot pass
//!      it on);
//! 3. it sends a count request carrying the file with `READ` only;
//! 4. it prints the reply and closes its end. A service it started then
//!    ends, and it waits for that.

#![no_std]
#![no_main]

use core::fmt::Write;

use user_runtime::abi::fs::NodeKind;
use user_runtime::abi::process::{self, ExitStatus, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start};

user_runtime::main!(run);

const VERSION: u8 = 1;
const COUNT: u8 = 1;
const CONNECT: u8 = 2;
const REPLY_BYTES: usize = 26;

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    let path = start.args().map(str::trim).unwrap_or("");
    let (Some(directory), false) = (start.directory(), path.is_empty() || path.contains(' '))
    else {
        let _ = writeln!(out, "usage: wc <path>");
        return 2;
    };
    let rights = Rights::READ | Rights::DUPLICATE;
    let file = match user_runtime::open(directory, path, u64::from(rights.bits())) {
        Ok(file) => file,
        Err(error) => {
            let _ = writeln!(out, "wc: {path}: {error:?}");
            return 1;
        }
    };
    let result = ask(directory, start.handle(process::SERVICES_SLOT), file);
    let _ = user_runtime::close(file);
    match result {
        Ok([lines, words, bytes]) => {
            let _ = writeln!(out, "{lines} {words} {bytes} {path}");
            0
        }
        Err(Failure::Service(error)) => {
            let _ = writeln!(out, "wc: {path}: {error:?}");
            1
        }
        Err(Failure::Channel(error)) => {
            let _ = writeln!(out, "wc: the wcd service: {error:?}");
            1
        }
        Err(Failure::Exit(status)) => {
            let _ = writeln!(out, "wc: the wcd service ended with {status:?}");
            1
        }
    }
}

enum Failure {
    /// The service answered with an error.
    Service(AxiomError),
    /// Starting or talking to the service failed.
    Channel(AxiomError),
    /// The service did not exit cleanly.
    Exit(ExitStatus),
}

/// Asks the running service (through `services`), or a `wcd` of its own, to
/// count `file`.
fn ask(directory: Handle, services: Option<Handle>, file: Handle) -> Result<[u64; 3], Failure> {
    if user_runtime::stat(file).map_err(Failure::Channel)?.kind == NodeKind::Directory {
        // The service answers WrongKind for a directory too; say it plainly.
        return Err(Failure::Service(AxiomError::IsDirectory));
    }
    if let Some(services) = services {
        match connected(services) {
            Ok(client) => {
                let answer = request(client, file);
                let _ = user_runtime::close(client);
                return answer;
            }
            // No service behind the endpoint: start one below.
            Err(AxiomError::PeerClosed) => {}
            Err(error) => return Err(Failure::Channel(error)),
        }
    }
    let (client, service) = user_runtime::channel().map_err(Failure::Channel)?;
    let started = start_service(directory, service);
    let _ = user_runtime::close(service);
    let child = match started {
        Ok(child) => child,
        Err(error) => {
            let _ = user_runtime::close(client);
            return Err(Failure::Channel(error));
        }
    };
    let answer = request(client, file);
    // Closing our end tells the service to finish.
    let _ = user_runtime::close(client);
    let status = user_runtime::wait(child);
    let _ = user_runtime::close(child);
    let counts = answer?;
    match status {
        Ok(ExitStatus::Exited(0)) => Ok(counts),
        Ok(status) => Err(Failure::Exit(status)),
        Err(error) => Err(Failure::Channel(error)),
    }
}

/// A channel whose other end the running service now serves.
fn connected(services: Handle) -> Result<Handle, AxiomError> {
    let (client, service) = user_runtime::channel()?;
    let grant = Grant {
        handle: service,
        rights: Rights::READ | Rights::WRITE,
    };
    let sent = user_runtime::send(services, &[VERSION, CONNECT], &[grant]);
    let _ = user_runtime::close(service);
    match sent {
        Ok(()) => Ok(client),
        Err(error) => {
            let _ = user_runtime::close(client);
            Err(error)
        }
    }
}

fn start_service(directory: Handle, service: Handle) -> Result<Handle, AxiomError> {
    let program = user_runtime::open(directory, "bin/wcd", u64::from(Rights::READ.bits()))?;
    let grants = [Grant {
        handle: service,
        rights: Rights::READ | Rights::WRITE,
    }];
    let child = user_runtime::spawn(program, &grants, b"");
    let _ = user_runtime::close(program);
    child
}

fn request(client: Handle, file: Handle) -> Result<[u64; 3], Failure> {
    let grant = Grant {
        handle: file,
        rights: Rights::READ,
    };
    user_runtime::send(client, &[VERSION, COUNT], &[grant]).map_err(Failure::Channel)?;
    let mut reply = [0u8; REPLY_BYTES];
    let (length, _) =
        user_runtime::receive(client, &mut reply, &mut []).map_err(Failure::Channel)?;
    if length != REPLY_BYTES || reply[0] != VERSION {
        return Err(Failure::Channel(AxiomError::InvalidArgument));
    }
    if reply[1] != 0 {
        let error =
            AxiomError::from_code(u32::from(reply[1])).unwrap_or(AxiomError::InvalidArgument);
        return Err(Failure::Service(error));
    }
    let mut counts = [0u64; 3];
    let (words, _) = reply[2..].as_chunks::<8>();
    for (value, &word) in counts.iter_mut().zip(words.iter()) {
        *value = u64::from_le_bytes(word);
    }
    Ok(counts)
}
