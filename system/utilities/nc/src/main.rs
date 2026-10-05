//! `nc <host> <port> [text...]`: a TCP client (M22). It connects to `host`
//! (an address, or a name it resolves) on `port` through the network
//! service (`netd`, slot 3; ADR 0026), sends `text` and a newline if given,
//! closes its side, and prints everything the peer sends until the peer
//! closes.
//!
//! - **The connection** is a channel of its own: `nc` creates it, gives the
//!   service one end with `OPEN`, and speaks `net_protocol::stream` on the
//!   other.
//! - **Exit status:** 0 when the peer closed normally, 1 on any failure
//!   (refused, reset, timed out, unreachable, not found), 2 for usage.

#![no_std]
#![no_main]

use core::fmt::Write;

use net_protocol::{
    CONNECT, MAX_MESSAGE, OpenReply, Request, ResolveReply, Status, VERSION, stream,
};
use user_runtime::abi::process::{self, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start};

user_runtime::main!(run);

/// Ticks to wait for the connection (and for a lookup).
const TIMEOUT: u32 = 500;
/// How much longer than a timeout to wait for the service's answer.
const SLACK: u64 = 100;
/// Ticks to keep retrying data the service has no room for yet.
const SEND_PATIENCE: u64 = 1000;

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    let args = start.args().unwrap_or("").trim();
    let mut words = args.splitn(3, ' ');
    let host = words.next().filter(|host| !host.is_empty());
    let port = words
        .next()
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|&p| p != 0);
    let text = words.next().map(str::trim).filter(|text| !text.is_empty());
    let (Some(host), Some(port)) = (host, port) else {
        let _ = writeln!(out, "usage: nc <host> <port> [text]");
        return 2;
    };
    let Some(network) = start.handle(process::NETWORK_SLOT) else {
        let _ = writeln!(out, "nc: no network service");
        return 1;
    };
    let control = match connect(network) {
        Ok(control) => control,
        Err(error) => {
            let _ = writeln!(out, "nc: the network service: {error:?}");
            return 1;
        }
    };
    let status = session(&mut out, control, host, port, text);
    let _ = user_runtime::close(control);
    status
}

fn session(out: &mut Out, control: Handle, host: &str, port: u16, text: Option<&str>) -> u64 {
    let address = match net_protocol::parse_ipv4(host) {
        Some(address) => address,
        None => match resolve(control, host) {
            Ok(reply) if reply.status == Status::Ok => reply.address,
            Ok(reply) => {
                let _ = writeln!(out, "nc: {host}: {}", why(reply.status));
                return 1;
            }
            Err(error) => {
                let _ = writeln!(out, "nc: the network service: {error:?}");
                return 1;
            }
        },
    };
    let connection = match open(control, address, port) {
        Ok(Ok(connection)) => connection,
        Ok(Err(status)) => {
            let _ = writeln!(out, "nc: {host} {port}: {}", why(status));
            return 1;
        }
        Err(error) => {
            let _ = writeln!(out, "nc: the network service: {error:?}");
            return 1;
        }
    };
    let status = exchange(out, connection, text);
    let _ = user_runtime::close(connection);
    match status {
        Ok(Status::Ok) => 0,
        Ok(status) => {
            let _ = writeln!(out, "nc: {host} {port}: {}", why(status));
            1
        }
        Err(error) => {
            let _ = writeln!(out, "nc: the connection: {error:?}");
            1
        }
    }
}

fn why(status: Status) -> &'static str {
    match status {
        Status::Refused => "connection refused",
        Status::Reset => "connection reset",
        Status::TimedOut => "timed out",
        Status::Unreachable => "unreachable",
        Status::NoRoute => "no route (not on the local network)",
        Status::Busy => "too many connections",
        Status::NotFound => "not found",
        Status::NoAddress => "no IPv4 address",
        Status::NotConfigured => "no address yet (DHCP)",
        Status::DeviceFailed => "the network device has failed",
        _ => "failed",
    }
}

/// Sends `text` (and a newline), closes our side, and prints what comes
/// back until the connection ends; returns how it ended.
fn exchange(out: &mut Out, connection: Handle, text: Option<&str>) -> Result<Status, AxiomError> {
    if let Some(text) = text {
        let mut line = [0u8; 256];
        let bytes = text.as_bytes();
        let mut message = [0u8; MAX_MESSAGE];
        message[0] = stream::DATA;
        for chunk in bytes.chunks(stream::MAX_DATA - 1) {
            let n = chunk.len();
            message[1..1 + n].copy_from_slice(chunk);
            send_patiently(connection, &message[..1 + n])?;
        }
        line[0] = stream::DATA;
        line[1] = b'\n';
        send_patiently(connection, &line[..2])?;
        send_patiently(connection, &[stream::SHUTDOWN])?;
    }
    let mut message = [0u8; MAX_MESSAGE];
    loop {
        let (length, _) = match user_runtime::receive(connection, &mut message, &mut []) {
            Ok(received) => received,
            Err(AxiomError::PeerClosed) => return Ok(Status::Reset),
            Err(error) => return Err(error),
        };
        match message.get(..length) {
            Some([stream::DATA, data @ ..]) => {
                let _ = user_runtime::write_all(out.0, data);
            }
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

/// A channel whose other end the network service now serves.
fn connect(network: Handle) -> Result<Handle, AxiomError> {
    let (client, service) = user_runtime::channel()?;
    let sent = user_runtime::send(network, &[VERSION, CONNECT], &[grant(service)]);
    let _ = user_runtime::close(service);
    match sent {
        Ok(()) => Ok(client),
        Err(error) => {
            let _ = user_runtime::close(client);
            Err(error)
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
///
/// A request carrying an endpoint is retried while `Busy`: until the
/// service has taken our connect message, our channel's other end is
/// itself in a queue, and an endpoint cannot be sent to it yet (the
/// transfer rules, invariant X5).
fn ask(
    control: Handle,
    request: &[u8],
    grants: &[Grant],
    reply: &mut [u8; MAX_MESSAGE],
) -> Result<usize, AxiomError> {
    let deadline = user_runtime::ticks() + SLACK;
    loop {
        match user_runtime::send(control, request, grants) {
            Err(AxiomError::Busy) if !grants.is_empty() && user_runtime::ticks() < deadline => {
                user_runtime::sleep(1)
            }
            result => break result?,
        }
    }
    user_runtime::wait_any(&[control], u64::from(TIMEOUT) + SLACK)?;
    let (length, _) = user_runtime::receive(control, reply, &mut [])?;
    Ok(length)
}

fn resolve(control: Handle, name: &str) -> Result<ResolveReply, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let length = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    }
    .encode(&mut message);
    let mut reply = [0u8; MAX_MESSAGE];
    let length = ask(control, &message[..length], &[], &mut reply)?;
    let bytes = &reply[..length];
    ResolveReply::decode(bytes)
        .or_else(|| {
            net_protocol::reply_status(bytes)
                .map(|status| ResolveReply::failed(status, net_protocol::Problem::None))
        })
        .ok_or(AxiomError::InvalidArgument)
}

/// Opens a connection: its channel, or why there is none.
fn open(control: Handle, to: [u8; 4], port: u16) -> Result<Result<Handle, Status>, AxiomError> {
    let (mine, theirs) = user_runtime::channel()?;
    let mut message = [0u8; MAX_MESSAGE];
    let length = Request::Open {
        to,
        port,
        timeout: TIMEOUT,
    }
    .encode(&mut message);
    let mut reply = [0u8; MAX_MESSAGE];
    let asked = ask(control, &message[..length], &[grant(theirs)], &mut reply);
    let _ = user_runtime::close(theirs);
    let length = match asked {
        Ok(length) => length,
        Err(error) => {
            let _ = user_runtime::close(mine);
            return Err(error);
        }
    };
    let bytes = &reply[..length];
    let status = OpenReply::decode(bytes)
        .map(|reply| reply.status)
        .or_else(|| net_protocol::reply_status(bytes))
        .ok_or(AxiomError::InvalidArgument)?;
    if status == Status::Ok {
        Ok(Ok(mine))
    } else {
        let _ = user_runtime::close(mine);
        Ok(Err(status))
    }
}
