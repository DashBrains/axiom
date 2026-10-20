//! `host <name>`: looks a name's IPv4 address up. It is a client of the
//! network service (`netd`), reached through slot 3, which asks the DNS
//! server it got from DHCP (or answers from its cache).
//!
//! - **Output:** `NAME has address A (ttl T s)`, with `cached` when the
//!   service answered from its cache; otherwise why there is none.
//! - **Exit status:** 0 with an address, 1 without, 2 for usage.

#![no_std]
#![no_main]

use net_protocol::{
    CONNECT, Ipv4, MAX_MESSAGE, MAX_NAME, Problem, Request, ResolveReply, Status, VERSION,
};
use user_runtime::abi::process;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Out, Start, println};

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

    let Some(name) = parse_name(start) else {
        println!(out, "usage: host <name>");
        return 2;
    };
    if name.len() > MAX_NAME {
        println!(out, "host: {}: not a valid name", name);
        return 1;
    }
    let Some(network) = start.handle(process::NETWORK_SLOT) else {
        println!(out, "host: no network service");
        return 1;
    };

    let reply = match lookup(network, name) {
        Ok(reply) => reply,
        Err(error) => {
            println!(out, "host: the network service: {:?}", error);
            return 1;
        }
    };

    report(&mut out, name, &reply)
}

/// The one name given as the argument, if there is exactly one.
fn parse_name(start: &Start) -> Option<&'static str> {
    let mut words = start.args().unwrap_or("").split_whitespace();
    let (Some(name), None) = (words.next(), words.next()) else {
        return None;
    };

    Some(name)
}

/// Asks the network service for `name` on a connection of its own.
fn lookup(network: Handle, name: &str) -> Result<ResolveReply, AxiomError> {
    let client = user_runtime::connect(network, &[VERSION, CONNECT])?;
    let reply = ask(client, name);
    user_runtime::close_quietly(client);

    reply
}

/// Prints the answer or why there is none; returns the exit status.
fn report(out: &mut Out, name: &str, reply: &ResolveReply) -> u64 {
    let Some(reason) = failure(reply) else {
        println!(
            out,
            "{} has address {} ({}ttl {} s)",
            name,
            Ipv4(reply.address),
            if reply.cached { "cached, " } else { "" },
            reply.ttl
        );
        return 0;
    };

    println!(out, "host: {}: {}", name, reason);
    1
}

/// Why a reply carries no address; `None` for an answer.
fn failure(reply: &ResolveReply) -> Option<&'static str> {
    let reason = match reply.status {
        Status::Ok => return None,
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
            Problem::Malformed | Problem::None => "bad response (malformed)",
        },
        Status::Unreachable
        | Status::NoRoute
        | Status::Busy
        | Status::Unsupported
        | Status::Refused
        | Status::Reset => "the network service refused",
    };

    Some(reason)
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
    if let Some(reply) = ResolveReply::decode(bytes) {
        return Ok(reply);
    }

    // A refusal carries only a status.
    net_protocol::reply_status(bytes)
        .map(|status| ResolveReply::failed(status, Problem::None))
        .ok_or(AxiomError::InvalidArgument)
}
