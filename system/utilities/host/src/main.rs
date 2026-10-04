//! `host <name>`: looks a name's IPv4 address up (M21). It is a client of
//! the network service (`netd`, ADR 0024, ADR 0025), reached through slot
//! 3, which asks the DNS server it got from DHCP (or answers from its
//! cache).
//!
//! - **Output:** `NAME has address A (ttl T s)`, with `cached` when the
//!   service answered from its cache; otherwise why there is none.
//! - **Exit status:** 0 with an address, 1 without, 2 for usage.

#![no_std]
#![no_main]

use core::fmt::Write;

use net_protocol::{
    CONNECT, Ipv4, MAX_MESSAGE, MAX_NAME, Problem, Request, ResolveReply, Status, VERSION,
};
use user_runtime::abi::process::{self, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start};

user_runtime::main!(run);

/// The lookup's timeout, in ticks.
const TIMEOUT: u32 = 500;
/// How much longer than the timeout to wait for the service's answer.
const SLACK: u64 = 100;

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    let mut words = start.args().unwrap_or("").split_whitespace();
    let (Some(name), None) = (words.next(), words.next()) else {
        let _ = writeln!(out, "usage: host <name>");
        return 2;
    };
    if name.len() > MAX_NAME {
        let _ = writeln!(out, "host: {name}: not a valid name");
        return 1;
    }
    let Some(network) = start.handle(process::NETWORK_SLOT) else {
        let _ = writeln!(out, "host: no network service");
        return 1;
    };
    let reply = connect(network).and_then(|client| {
        let reply = ask(client, name);
        let _ = user_runtime::close(client);
        reply
    });
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            let _ = writeln!(out, "host: the network service: {error:?}");
            return 1;
        }
    };
    let why = match reply.status {
        Status::Ok => {
            let _ = writeln!(
                out,
                "{name} has address {} ({}ttl {} s)",
                Ipv4(reply.address),
                if reply.cached { "cached, " } else { "" },
                reply.ttl
            );
            return 0;
        }
        Status::NotFound => "not found",
        Status::NoAddress => "no IPv4 address",
        Status::ServerFailure => "the DNS server failed",
        Status::TimedOut => "no answer",
        Status::BadRequest => "not a valid name",
        Status::NotConfigured => "no address yet (DHCP)",
        Status::DeviceFailed => "the network device has failed",
        Status::BadResponse => match reply.problem {
            Problem::Truncated => "bad response (truncated)",
            Problem::Oversized => "bad response (oversized)",
            _ => "bad response (malformed)",
        },
        _ => "the network service refused",
    };
    let _ = writeln!(out, "host: {name}: {why}");
    1
}

/// A channel whose other end the network service now serves.
fn connect(network: Handle) -> Result<Handle, AxiomError> {
    let (client, service) = user_runtime::channel()?;
    let grant = Grant {
        handle: service,
        rights: Rights::READ | Rights::WRITE,
    };
    let sent = user_runtime::send(network, &[VERSION, CONNECT], &[grant]);
    let _ = user_runtime::close(service);
    match sent {
        Ok(()) => Ok(client),
        Err(error) => {
            let _ = user_runtime::close(client);
            Err(error)
        }
    }
}

fn ask(client: Handle, name: &str) -> Result<ResolveReply, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let request = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    };
    let length = request.encode(&mut message);
    user_runtime::send(client, message.get(..length).unwrap_or(&[]), &[])?;
    user_runtime::wait_any(&[client], u64::from(TIMEOUT) + SLACK)?;
    let mut reply = [0u8; MAX_MESSAGE];
    let (length, _) = user_runtime::receive(client, &mut reply, &mut [])?;
    let bytes = reply.get(..length).unwrap_or(&[]);
    match ResolveReply::decode(bytes) {
        Some(reply) => Ok(reply),
        // A refusal carries only a status.
        None => net_protocol::reply_status(bytes)
            .map(|status| ResolveReply::failed(status, Problem::None))
            .ok_or(AxiomError::InvalidArgument),
    }
}
