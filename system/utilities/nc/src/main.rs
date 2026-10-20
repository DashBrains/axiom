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

use net_protocol::{
    CONNECT, MAX_MESSAGE, OpenReply, Problem, Request, ResolveReply, Status, VERSION, stream,
};
use user_runtime::abi::process::{self, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start, println};

user_runtime::main!(run);

/// Ticks to wait for the connection (and for a lookup).
const TIMEOUT: u32 = 500;
/// How much longer than a timeout to wait for the service's answer.
const SLACK: u64 = 100;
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
    /// The service could not resolve the host.
    Lookup(Status),
    /// The connection was refused or ended in failure.
    Connection(Status),
    /// The connection's channel broke.
    Stream(AxiomError),
}

/// One reply message from the service.
struct Reply {
    bytes: [u8; MAX_MESSAGE],
    length: usize,
}

impl Reply {
    fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }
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
    let control = match user_runtime::connect(network, &[VERSION, CONNECT]) {
        Ok(control) => control,
        Err(error) => {
            println!(out, "nc: the network service: {:?}", error);
            return 1;
        }
    };

    let status = session(&mut out, control, &arguments);
    user_runtime::close_quietly(control);

    status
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
fn session(out: &mut Out, control: Handle, arguments: &Arguments<'_>) -> u64 {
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
    control: Handle,
    arguments: &Arguments<'_>,
) -> Result<(), Failure> {
    let address = resolve_host(control, arguments.host)?;
    let connection = open(control, address, arguments.port)?;

    let ended = exchange(out, connection, arguments.text).map_err(Failure::Stream);
    user_runtime::close_quietly(connection);

    let status = ended?;
    if status != Status::Ok {
        return Err(Failure::Connection(status));
    }

    Ok(())
}

fn report(out: &mut Out, failure: &Failure, arguments: &Arguments<'_>) {
    let Arguments { host, port, .. } = *arguments;

    match failure {
        Failure::Service(error) => println!(out, "nc: the network service: {:?}", error),
        Failure::Lookup(status) => println!(out, "nc: {}: {}", host, why(*status)),
        Failure::Connection(status) => println!(out, "nc: {} {}: {}", host, port, why(*status)),
        Failure::Stream(error) => println!(out, "nc: the connection: {:?}", error),
    }
}

fn why(status: Status) -> &'static str {
    match status {
        Status::Refused => "connection refused",
        Status::Reset => "connection reset",
        Status::TimedOut => "timed out",
        Status::Unreachable => "unreachable",
        Status::NoRoute => "no route",
        Status::Busy => "too many connections",
        Status::NotFound => "not found",
        Status::NoAddress => "no IPv4 address",
        Status::NotConfigured => "no address yet (DHCP)",
        Status::DeviceFailed => "the network device has failed",
        Status::Ok
        | Status::BadRequest
        | Status::Unsupported
        | Status::ServerFailure
        | Status::BadResponse => "failed",
    }
}

/// The address `host` names: itself if it is one, else the service's DNS
/// answer.
fn resolve_host(control: Handle, host: &str) -> Result<[u8; 4], Failure> {
    if let Some(address) = net_protocol::parse_ipv4(host) {
        return Ok(address);
    }

    let reply = resolve(control, host).map_err(Failure::Service)?;
    if reply.status != Status::Ok {
        return Err(Failure::Lookup(reply.status));
    }

    Ok(reply.address)
}

/// Sends `text` (and a newline), closes our side, and prints what comes
/// back until the connection ends; returns how it ended.
fn exchange(out: &mut Out, connection: Handle, text: Option<&str>) -> Result<Status, AxiomError> {
    if let Some(text) = text {
        send_text(connection, text)?;
    }

    receive_until_close(out, connection)
}

/// Sends `text`, a newline, and then our FIN.
fn send_text(connection: Handle, text: &str) -> Result<(), AxiomError> {
    for chunk in text.as_bytes().chunks(stream::MAX_DATA - 1) {
        send_data(connection, chunk)?;
    }
    send_data(connection, b"\n")?;

    send_patiently(connection, &[stream::SHUTDOWN])
}

/// Sends one `DATA` message carrying `data` (at most `MAX_DATA - 1` bytes).
fn send_data(connection: Handle, data: &[u8]) -> Result<(), AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let [tag, body @ ..] = &mut message;
    *tag = stream::DATA;
    body.get_mut(..data.len())
        .ok_or(AxiomError::InvalidArgument)?
        .copy_from_slice(data);

    let sent = message
        .get(..=data.len())
        .ok_or(AxiomError::InvalidArgument)?;

    send_patiently(connection, sent)
}

/// Prints the peer's data until it closes; returns how the connection
/// ended.
fn receive_until_close(out: &mut Out, connection: Handle) -> Result<Status, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];

    loop {
        let (length, _) = match user_runtime::receive(connection, &mut message, &mut []) {
            Ok(received) => received,
            Err(AxiomError::PeerClosed) => return Ok(Status::Reset),
            Err(error) => return Err(error),
        };

        match message.get(..length) {
            Some([stream::DATA, data @ ..]) => out.put(data),
            Some(&[stream::CLOSE, code]) => {
                return Ok(Status::from_code(code).unwrap_or(Status::BadRequest));
            }
            _ => return Err(AxiomError::InvalidArgument),
        }
    }
}

/// Sends a message, waiting while the service has no room for it.
fn send_patiently(connection: Handle, message: &[u8]) -> Result<(), AxiomError> {
    let deadline = user_runtime::ticks() + SEND_PATIENCE;

    loop {
        match user_runtime::send(connection, message, &[]) {
            Err(AxiomError::Busy) if user_runtime::ticks() < deadline => user_runtime::sleep(1),
            result => return result,
        }
    }
}

fn grant(handle: Handle) -> Grant {
    Grant {
        handle,
        rights: Rights::READ | Rights::WRITE,
    }
}

/// Asks the service and waits for its one reply.
fn ask(control: Handle, request: Request<'_>, grants: &[Grant]) -> Result<Reply, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let length = request.encode(&mut message);
    send_request(control, message.get(..length).unwrap_or(&[]), grants)?;
    user_runtime::wait_any(&[control], u64::from(TIMEOUT) + SLACK)?;

    let mut bytes = [0u8; MAX_MESSAGE];
    let (length, _) = user_runtime::receive(control, &mut bytes, &mut [])?;

    Ok(Reply { bytes, length })
}

/// Sends a request, retrying while `Busy` if it carries an endpoint.
///
/// Until the service has taken our connect message, our channel's other end
/// is itself in a queue, and an endpoint cannot be sent to it yet (the
/// transfer rules, invariant X5).
fn send_request(control: Handle, request: &[u8], grants: &[Grant]) -> Result<(), AxiomError> {
    let deadline = user_runtime::ticks() + SLACK;

    loop {
        match user_runtime::send(control, request, grants) {
            Err(AxiomError::Busy) if !grants.is_empty() && user_runtime::ticks() < deadline => {
                user_runtime::sleep(1);
            }
            result => return result,
        }
    }
}

fn resolve(control: Handle, name: &str) -> Result<ResolveReply, AxiomError> {
    let request = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    };
    let reply = ask(control, request, &[])?;
    let bytes = reply.bytes();
    if let Some(reply) = ResolveReply::decode(bytes) {
        return Ok(reply);
    }

    // A refusal carries only a status.
    net_protocol::reply_status(bytes)
        .map(|status| ResolveReply::failed(status, Problem::None))
        .ok_or(AxiomError::InvalidArgument)
}

/// Opens a connection to `address`: its channel, or why there is none.
fn open(control: Handle, address: [u8; 4], port: u16) -> Result<Handle, Failure> {
    let (mine, theirs) = user_runtime::channel().map_err(Failure::Service)?;
    let request = Request::Open {
        to: address,
        port,
        timeout: TIMEOUT,
    };

    let asked = ask(control, request, &[grant(theirs)]);
    user_runtime::close_quietly(theirs);

    match asked.and_then(|reply| open_status(&reply)) {
        Ok(Status::Ok) => Ok(mine),
        Ok(status) => {
            user_runtime::close_quietly(mine);
            Err(Failure::Connection(status))
        }
        Err(error) => {
            user_runtime::close_quietly(mine);
            Err(Failure::Service(error))
        }
    }
}

/// The status in the service's answer to `OPEN`.
fn open_status(reply: &Reply) -> Result<Status, AxiomError> {
    let bytes = reply.bytes();

    OpenReply::decode(bytes)
        .map(|reply| reply.status)
        .or_else(|| net_protocol::reply_status(bytes))
        .ok_or(AxiomError::InvalidArgument)
}
