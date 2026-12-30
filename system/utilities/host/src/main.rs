//! `host <name>`: looks a name's IPv4 address up. It is a client of the
//! network service (`netd`), reached through slot 3, which asks the DNS
//! server it got from DHCP (or answers from its cache).
//!
//! - **Output:** `NAME has address A (ttl T s)`, with `cached` when the
//!   service answered from its cache; otherwise why there is none.
//! - **Exit status:** 0 with an address, 1 without, 2 for usage.

#![no_std]
#![no_main]

use core::time::Duration;

use net_protocol::{
    Ipv4, MAX_MESSAGE, MAX_NAME, Problem, Reply, ReplyError, Request, ResolveReply, Status, VERSION,
};
use user_runtime::ServiceRequestError;
use user_runtime::abi::AxiomError;
use user_runtime::abi::process;
use user_runtime::{Deadline, Out, OwnedHandle, Start, duration_of_ticks, println};

user_runtime::main!(run);

/// The lookup's timeout, in ticks.
const TIMEOUT: u16 = 500;
/// How much longer than the timeout to wait for the service's answer.
const SLACK: Duration = Duration::from_secs(1);

enum Failure {
    Request(ServiceRequestError),
    Reply(ReplyError),
}

impl core::fmt::Display for Failure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Request(error) => error.fmt(f),
            Self::Reply(error) => error.fmt(f),
        }
    }
}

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

    let client = match user_runtime::connect_service(network, VERSION, Deadline::after(SLACK)) {
        Ok(client) => client,
        Err(error) => {
            println!(out, "host: the network service: {}", error);
            return 1;
        }
    };
    let reply = ask(&client, name);
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            println!(out, "host: the network service: {}", error);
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
        Status::OutcomeUnknown => "lookup outcome unknown",
        Status::Unsupported => "not supported by the service",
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
        Status::Unreachable | Status::NoRoute | Status::Busy | Status::Refused | Status::Reset => {
            "the network service refused"
        }
    };

    Some(reason)
}

fn ask(client: &OwnedHandle, name: &str) -> Result<ResolveReply, Failure> {
    let mut message = [0u8; MAX_MESSAGE];
    let request = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    };
    let length = request
        .encode(&mut message)
        .map_err(|_| Failure::Request(ServiceRequestError::Channel(AxiomError::InvalidArgument)))?;
    let mut reply = [0u8; MAX_MESSAGE];
    let (length, count) = user_runtime::request_service(
        client,
        user_runtime::ServiceCall {
            request: message.get(..length).unwrap_or(&[]),
            transfers: &mut [],
            deadline: Deadline::after(duration_of_ticks(TIMEOUT.into()) + SLACK),
        },
        &mut reply,
    )
    .map_err(Failure::Request)?;

    ResolveReply::decode(reply.get(..length).unwrap_or(&[]), count).map_err(Failure::Reply)
}
