//! `wc <path>`: prints a file's lines, words, and bytes, as counted by the
//! `wcd` service. It is the service's client:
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

use user_runtime::abi::fs::NodeKind;
use user_runtime::abi::process::{self, ExitStatus, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start, println};

user_runtime::main!(run);

const VERSION: u8 = 1;
const COUNT: u8 = 1;
const CONNECT: u8 = 2;
const REPLY_BYTES: usize = 26;

/// Lines, words, and bytes.
type Counts = [u64; 3];

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);

    let path = start.args().map(str::trim).unwrap_or("");
    let is_single_path = !path.is_empty() && !path.contains(' ');
    let Some(directory) = start.directory().filter(|_| is_single_path) else {
        println!(out, "usage: wc <path>");
        return 2;
    };

    let rights = Rights::READ | Rights::DUPLICATE;
    let file = match user_runtime::open(directory, path, u64::from(rights.bits())) {
        Ok(file) => file,
        Err(error) => {
            println!(out, "wc: {}: {:?}", path, error);
            return 1;
        }
    };
    let result = ask(directory, start.handle(process::SERVICES_SLOT), file);
    user_runtime::close_quietly(file);

    match result {
        Ok([lines, words, bytes]) => {
            println!(out, "{} {} {} {}", lines, words, bytes, path);
            0
        }
        Err(Failure::Service(error)) => {
            println!(out, "wc: {}: {:?}", path, error);
            1
        }
        Err(Failure::Channel(error)) => {
            println!(out, "wc: the wcd service: {:?}", error);
            1
        }
        Err(Failure::Exit(status)) => {
            println!(out, "wc: the wcd service ended with {:?}", status);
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
fn ask(directory: Handle, services: Option<Handle>, file: Handle) -> Result<Counts, Failure> {
    reject_directory(file)?;

    if let Some(services) = services
        && let Some(counts) = ask_running_service(services, file)?
    {
        return Ok(counts);
    }

    ask_own_service(directory, file)
}

fn reject_directory(file: Handle) -> Result<(), Failure> {
    let stat = user_runtime::stat(file).map_err(Failure::Channel)?;
    if stat.kind == NodeKind::Directory {
        // The service answers WrongKind for a directory too; say it plainly.
        return Err(Failure::Service(AxiomError::IsDirectory));
    }

    Ok(())
}

/// Asks the service behind the `services` endpoint; `None` if no service
/// is behind it.
fn ask_running_service(services: Handle, file: Handle) -> Result<Option<Counts>, Failure> {
    let client = match user_runtime::connect(services, &[VERSION, CONNECT]) {
        Ok(client) => client,
        Err(AxiomError::PeerClosed) => return Ok(None),
        Err(error) => return Err(Failure::Channel(error)),
    };
    let answer = request(client, file);
    user_runtime::close_quietly(client);

    answer.map(Some)
}

/// Starts a `wcd` that serves one channel, asks it, and waits for it to end.
fn ask_own_service(directory: Handle, file: Handle) -> Result<Counts, Failure> {
    let (client, service) = user_runtime::channel().map_err(Failure::Channel)?;
    let started = start_service(directory, service);
    user_runtime::close_quietly(service);
    let child = match started {
        Ok(child) => child,
        Err(error) => {
            user_runtime::close_quietly(client);
            return Err(Failure::Channel(error));
        }
    };

    let answer = request(client, file);
    // Closing our end tells the service to finish.
    user_runtime::close_quietly(client);
    let status = user_runtime::wait(child);
    user_runtime::close_quietly(child);

    let counts = answer?;
    match status {
        Ok(ExitStatus::Exited(0)) => Ok(counts),
        Ok(status) => Err(Failure::Exit(status)),
        Err(error) => Err(Failure::Channel(error)),
    }
}

fn start_service(directory: Handle, service: Handle) -> Result<Handle, AxiomError> {
    let program = user_runtime::open(directory, "bin/wcd", u64::from(Rights::READ.bits()))?;
    let grants = [Grant {
        handle: service,
        rights: Rights::READ | Rights::WRITE,
    }];
    let child = user_runtime::spawn(program, &grants, b"");
    user_runtime::close_quietly(program);

    child
}

/// Sends a count request for `file` on `client` and decodes the reply.
fn request(client: Handle, file: Handle) -> Result<Counts, Failure> {
    let grant = Grant {
        handle: file,
        rights: Rights::READ,
    };
    user_runtime::send(client, &[VERSION, COUNT], &[grant]).map_err(Failure::Channel)?;

    let mut reply = [0u8; REPLY_BYTES];
    let (length, _) =
        user_runtime::receive(client, &mut reply, &mut []).map_err(Failure::Channel)?;
    if length != REPLY_BYTES {
        return Err(Failure::Channel(AxiomError::InvalidArgument));
    }

    let [version, status, payload @ ..] = reply;
    if version != VERSION {
        return Err(Failure::Channel(AxiomError::InvalidArgument));
    }
    if status != 0 {
        let error = AxiomError::from_code(u32::from(status)).unwrap_or(AxiomError::InvalidArgument);
        return Err(Failure::Service(error));
    }

    let mut counts = [0u64; 3];
    let (words, _) = payload.as_chunks::<8>();
    for (count, &word) in counts.iter_mut().zip(words) {
        *count = u64::from_le_bytes(word);
    }

    Ok(counts)
}
