//! Counts a file using the boot counting service or a private instance.
//! Both paths negotiate using word-count before sending the file handle.

#![no_std]
#![no_main]

use core::num::NonZeroU16;

use user_runtime::abi::channel::FOREVER;
use user_runtime::abi::fs::NodeKind;
use user_runtime::abi::process::{self, ExitStatus, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, ServiceConnectError, Start, println};
use word_count::{Count, Counts, FILE_VERSION, Failure as CountFailure};

user_runtime::main!(run);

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

    let rights = Rights::READ | Rights::DUPLICATE | Rights::TRANSFER;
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
        Ok(Counts {
            lines,
            words,
            bytes,
        }) => {
            println!(out, "{} {} {} {}", lines, words, bytes, path);
            0
        }
        Err(Failure::Service(error)) => {
            println!(out, "wc: {}: {:?}", path, error);
            1
        }
        Err(Failure::Channel(AxiomError::PeerClosed)) => {
            println!(out, "wc: the wcd service is gone");
            1
        }
        Err(Failure::Channel(error)) => {
            println!(out, "wc: the wcd service: {:?}", error);
            1
        }
        Err(Failure::Connect(error)) => {
            println!(out, "wc: the wcd service: {}", error);
            1
        }
        Err(Failure::Unsupported) => {
            println!(out, "wc: {}: not supported by the service", path);
            1
        }
        Err(Failure::Refused(code)) => {
            println!(out, "wc: {}: {}", path, code);
            1
        }
        Err(Failure::OutcomeUnknown) => {
            println!(out, "wc: {}: count outcome unknown", path);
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
    Connect(ServiceConnectError),
    Refused(word_count::Outcome),
    Unsupported,
    OutcomeUnknown,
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
    let client = match user_runtime::connect_service(services, FILE_VERSION, FOREVER) {
        Ok(client) => client,
        Err(ServiceConnectError::Channel(AxiomError::PeerClosed)) => return Ok(None),
        Err(error) => return Err(Failure::Connect(error)),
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

    let connection = user_runtime::connect_service(client, FILE_VERSION, FOREVER);
    // The private service has no more potential clients.
    user_runtime::close_quietly(client);
    let answer = connection.map_err(Failure::Connect).and_then(|channel| {
        let answer = request(channel, file);
        user_runtime::close_quietly(channel);
        answer
    });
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
    let id = NonZeroU16::new(2).ok_or(Failure::OutcomeUnknown)?;
    let header = Count::header(id).map_err(|_| Failure::OutcomeUnknown)?;
    let grant = Grant {
        handle: file,
        rights: Rights::READ,
    };
    let request = header.request_bytes();
    let call = user_runtime::ServiceCall {
        request: &request,
        grants: &[grant],
        timeout: FOREVER,
    };
    let mut reply = [0u8; word_count::MAX_MESSAGE];
    let (length, count) =
        user_runtime::request_service(client, call, &mut reply).map_err(|error| match error {
            user_runtime::ServiceRequestError::Channel(error) => Failure::Channel(error),
            user_runtime::ServiceRequestError::Gone => Failure::Channel(AxiomError::PeerClosed),
            user_runtime::ServiceRequestError::OutcomeUnknown => Failure::OutcomeUnknown,
        })?;
    let result = Counts::decode(header, reply.get(..length).unwrap_or(&[]), count)
        .map_err(|_| Failure::OutcomeUnknown)?;

    match result {
        Ok(counts) => Ok(counts),
        Err(outcome) => match CountFailure::from_code(outcome.0) {
            Some(CountFailure::ReadFailed) => Err(Failure::Service(AxiomError::Io)),
            Some(CountFailure::BadRequest) => Err(Failure::Service(AxiomError::InvalidArgument)),
            Some(CountFailure::OutcomeUnknown) => Err(Failure::OutcomeUnknown),
            Some(CountFailure::Unsupported) => Err(Failure::Unsupported),
            None => Err(Failure::Refused(outcome)),
        },
    }
}
