//! `nc <host> <port> [text...]`: a TCP client. It connects to `host` (an
//! address, or a name it resolves) on `port` through the network service
//! (`netd`, slot 3), sends `text` and a newline if given, closes its side,
//! and prints everything the peer sends until the peer closes.
//!
//! - **The connection** is a channel of its own: `nc` creates it, gives the
//!   service one end with `OPEN`, and speaks `net_protocol::stream` on the
//!   other.
//! - **Exit status:** 0 when the peer closed normally, 1 on any failure
//!   (refused, reset, timed out, unreachable, not found), 2 for usage.

#![no_std]
#![no_main]

use core::time::Duration;

use net_protocol::{
    MAX_MESSAGE, OpenReply, Reply, ReplyError, Request, ResolveReply, Status, VERSION, stream,
};
use user_runtime::abi::process;
use user_runtime::abi::{AxiomError, Rights};
use user_runtime::{
    Deadline, MessageTransfer, Out, OwnedHandle, ServiceRequestError, Start, duration_of_ticks,
    println,
};

user_runtime::main!(run);

/// Ticks to wait for the connection (and for a lookup).
const TIMEOUT: u16 = 500;
/// How much longer than a timeout to wait for the service's answer.
const SLACK: Duration = Duration::from_secs(1);
/// Ticks to keep retrying data the service has no room for yet.
const SEND_PATIENCE: u64 = 1000;

/// What the command line asks for.
struct Arguments<'a> {
    host: &'a str,
    port: u16,
    text: Option<&'a str>,
}

/// Why a session failed, and so which message to print.
enum Failure {
    /// The service could not be talked to.
    Service(AxiomError),
    Request(ServiceRequestError),
    Reply(ReplyError),
    /// The service could not resolve the host.
    Lookup(Status),
    /// The connection was refused or ended in failure.
    Connection(Status),
    /// The connection's channel broke.
    Stream(AxiomError),
}

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);

    let Some(arguments) = parse_arguments(start) else {
        println!(out, "usage: nc <host> <port> [text]");
        return 2;
    };
    let Some(network) = start.handle(process::NETWORK_SLOT) else {
        println!(out, "nc: no network service");
        return 1;
    };
    let control = match user_runtime::connect_service(network, VERSION, Deadline::after(SLACK)) {
        Ok(control) => control,
        Err(error) => {
            println!(out, "nc: the network service: {}", error);
            return 1;
        }
    };

    session(&mut out, &control, &arguments)
}

fn parse_arguments(start: &Start) -> Option<Arguments<'static>> {
    let args = start.args().unwrap_or("").trim();
    let mut words = args.splitn(3, ' ');
    let host = words.next().filter(|host| !host.is_empty());
    let port = words
        .next()
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|&port| port != 0);
    let text = words.next().map(str::trim).filter(|text| !text.is_empty());
    let (Some(host), Some(port)) = (host, port) else {
        return None;
    };

    Some(Arguments { host, port, text })
}

/// Runs one connection to the end; prints why it failed, if it did, and
/// returns the exit status.
fn session(out: &mut Out, control: &OwnedHandle, arguments: &Arguments<'_>) -> u64 {
    match connect_and_exchange(out, control, arguments) {
        Ok(()) => 0,
        Err(failure) => {
            report(out, &failure, arguments);
            1
        }
    }
}

fn connect_and_exchange(
    out: &mut Out,
    control: &OwnedHandle,
    arguments: &Arguments<'_>,
) -> Result<(), Failure> {
    let address = resolve_host(control, arguments.host)?;
    let connection = open(control, address, arguments.port)?;

    let status = exchange(out, &connection, arguments.text).map_err(Failure::Stream)?;
    if status != Status::Ok {
        return Err(Failure::Connection(status));
    }

    Ok(())
}

fn report(out: &mut Out, failure: &Failure, arguments: &Arguments<'_>) {
    let Arguments { host, port, .. } = *arguments;

    match failure {
        Failure::Request(error) => println!(out, "nc: the network service: {}", error),
        Failure::Reply(error) => println!(out, "nc: the network service: {}", error),
        Failure::Service(error) => println!(out, "nc: the network service: {:?}", error),
        Failure::Lookup(status) => println!(out, "nc: {}: {}", host, why(*status)),
        Failure::Connection(status) => println!(out, "nc: {} {}: {}", host, port, why(*status)),
        Failure::Stream(error) => println!(out, "nc: the connection: {:?}", error),
    }
}

fn why(status: Status) -> &'static str {
    match status {
        Status::Refused => "connection refused",
        Status::OutcomeUnknown => "connection outcome unknown",
        Status::Unsupported => "not supported by the service",
        Status::Reset => "connection reset",
        Status::TimedOut => "timed out",
        Status::Unreachable => "unreachable",
        Status::NoRoute => "no route",
        Status::Busy => "too many connections",
        Status::NotFound => "not found",
        Status::NoAddress => "no IPv4 address",
        Status::NotConfigured => "no address yet (DHCP)",
        Status::DeviceFailed => "the network device has failed",
        Status::Ok | Status::BadRequest | Status::ServerFailure | Status::BadResponse => "failed",
    }
}

/// The address `host` names: itself if it is one, else the service's DNS
/// answer.
fn resolve_host(control: &OwnedHandle, host: &str) -> Result<[u8; 4], Failure> {
    if let Some(address) = net_protocol::parse_ipv4(host) {
        return Ok(address);
    }

    let reply = resolve(control, host)?;
    if reply.status != Status::Ok {
        return Err(Failure::Lookup(reply.status));
    }

    Ok(reply.address)
}

/// Sends `text` (and a newline), closes our side, and prints what comes
/// back until the connection ends; returns how it ended.
fn exchange(
    out: &mut Out,
    connection: &OwnedHandle,
    text: Option<&str>,
) -> Result<Status, AxiomError> {
    if let Some(text) = text {
        send_text(connection, text)?;
    }

    receive_until_close(out, connection)
}

/// Sends `text`, a newline, and then our FIN.
fn send_text(connection: &OwnedHandle, text: &str) -> Result<(), AxiomError> {
    for chunk in text.as_bytes().chunks(stream::MAX_DATA - 1) {
        send_data(connection, chunk)?;
    }
    send_data(connection, b"\n")?;

    send_patiently(connection, &stream::shutdown())
}

/// Sends one `DATA` message carrying `data` (at most `MAX_DATA - 1` bytes).
fn send_data(connection: &OwnedHandle, data: &[u8]) -> Result<(), AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let length = (stream::Message::Data { bytes: data })
        .encode(&mut message)
        .map_err(|_| AxiomError::InvalidArgument)?;
    let sent = message.get(..length).ok_or(AxiomError::InvalidArgument)?;

    send_patiently(connection, sent)
}

/// Prints the peer's data until it closes; returns how the connection
/// ended.
fn receive_until_close(out: &mut Out, connection: &OwnedHandle) -> Result<Status, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];

    loop {
        user_runtime::wait_service(connection, Deadline::NEVER)?;
        let (length, count) = match user_runtime::receive_service(connection, &mut message) {
            Ok(received) => received,
            Err(AxiomError::PeerClosed) => return Ok(Status::OutcomeUnknown),
            Err(error) => return Err(error),
        };
        let bytes = message.get(..length).unwrap_or(&[]);
        match stream::Message::from_service(bytes, count, stream::InputState::Open) {
            Ok(stream::Message::Data { bytes }) => out.put(bytes),
            Ok(stream::Message::Close { status }) => return Ok(status),
            Ok(stream::Message::Shutdown) | Err(_) => return Err(AxiomError::InvalidArgument),
        }
    }
}

/// Sends a message, waiting while the service has no room for it or the
/// kernel has no memory left for messages.
fn send_patiently(connection: &OwnedHandle, message: &[u8]) -> Result<(), AxiomError> {
    let deadline = user_runtime::ticks() + SEND_PATIENCE;

    loop {
        match user_runtime::channel_send(connection, message, &mut []) {
            Err(AxiomError::Busy | AxiomError::OutOfMemory) if user_runtime::ticks() < deadline => {
                user_runtime::sleep(1);
            }
            result => return result,
        }
    }
}

/// Sends one control request and takes its correlated reply.
fn ask<T: Reply>(
    control: &OwnedHandle,
    request: Request<'_>,
    transfers: &mut [MessageTransfer<'_>],
) -> Result<T, Failure> {
    let mut message = [0; MAX_MESSAGE];
    let length = request
        .encode(&mut message)
        .map_err(|_| Failure::Service(AxiomError::InvalidArgument))?;
    let mut reply = [0; MAX_MESSAGE];
    let (length, count) = user_runtime::request_service(
        control,
        user_runtime::ServiceCall {
            request: message.get(..length).unwrap_or(&[]),
            transfers,
            deadline: Deadline::after(duration_of_ticks(TIMEOUT.into()) + SLACK),
        },
        &mut reply,
    )
    .map_err(Failure::Request)?;

    T::decode(reply.get(..length).unwrap_or(&[]), count).map_err(Failure::Reply)
}

fn resolve(control: &OwnedHandle, name: &str) -> Result<ResolveReply, Failure> {
    let request = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    };
    ask(control, request, &mut [])
}

/// Opens a connection and owns its handle until the service accepts it.
fn open(control: &OwnedHandle, address: [u8; 4], port: u16) -> Result<OwnedHandle, Failure> {
    let (mine, mut theirs) = user_runtime::stream_channel().map_err(Failure::Service)?;
    let request = Request::Open {
        to: address,
        port,
        timeout: TIMEOUT,
    };
    let rights = Rights::READ | Rights::WRITE;
    let reply: OpenReply = ask(
        control,
        request,
        &mut [MessageTransfer::Move(&mut theirs, rights)],
    )?;
    if reply.status == Status::Ok {
        return Ok(mine);
    }

    Err(Failure::Connection(reply.status))
}
