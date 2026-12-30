//! Counts a file using the boot counting service.

#![no_std]
#![no_main]

use core::num::NonZeroU16;

use user_runtime::abi::channel::FOREVER;
use user_runtime::abi::fs::NodeKind;
use user_runtime::abi::process;
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{MessageTransfer, Out, OwnedHandle, ServiceConnectError, Start, println};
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

    let Some(service) = start.handle(process::SERVICES_SLOT) else {
        println!(out, "wc: no counting service");
        return 1;
    };
    let rights = Rights::READ | Rights::TRANSFER;
    let file = match user_runtime::open(directory, path, u64::from(rights.bits())) {
        Ok(file) => OwnedHandle::adopt(file),
        Err(error) => {
            println!(out, "wc: {}: {:?}", path, error);
            return 1;
        }
    };
    let result = ask(service, file);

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
    }
}

enum Failure {
    /// The service answered with an error.
    Service(AxiomError),
    /// The service channel could not be used.
    Channel(AxiomError),
    Connect(ServiceConnectError),
    Refused(word_count::Outcome),
    Unsupported,
    OutcomeUnknown,
}

fn ask(service: Handle, mut file: OwnedHandle) -> Result<Counts, Failure> {
    reject_directory(file.as_handle().map_err(Failure::Channel)?)?;
    let client =
        user_runtime::connect_service(service, FILE_VERSION, FOREVER).map_err(Failure::Connect)?;
    request(&client, &mut file)
}

fn reject_directory(file: Handle) -> Result<(), Failure> {
    let stat = user_runtime::stat(file).map_err(Failure::Channel)?;
    if stat.kind == NodeKind::Directory {
        // The service answers WrongKind for a directory too; say it plainly.
        return Err(Failure::Service(AxiomError::IsDirectory));
    }

    Ok(())
}

/// Sends a count request for `file` on `client` and decodes the reply.
fn request(client: &OwnedHandle, file: &mut OwnedHandle) -> Result<Counts, Failure> {
    let id = NonZeroU16::new(2).ok_or(Failure::OutcomeUnknown)?;
    let header = Count::header(id).map_err(|_| Failure::OutcomeUnknown)?;
    let mut transfers = [MessageTransfer::Move(file, Rights::READ)];
    let request = header.request_bytes();
    let call = user_runtime::ServiceCall {
        request: &request,
        transfers: &mut transfers,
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
