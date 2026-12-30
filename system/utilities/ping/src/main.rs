//! `ping <address> [count]`: sends ICMP echo requests to a host and prints
//! each reply. Hosts off the local network are reached through the router.
//! It is a client of the network service (`netd`), reached through the
//! connect endpoint in slot 3; it never touches the network device.
//!
//! - **Requests:** `count` (default 3, at most 10) echo requests of 32 data
//!   bytes, one second apart, each with a 3 s timeout.
//! - **Output:** one line per request (`32 bytes from … time 10 ms`, timed
//!   out, or unreachable), then a summary. An address with no route (not
//!   a host address, or off the network without a router) or a failed
//!   device ends it at once.
//! - **Exit status:** 0 if any reply came back, 1 otherwise, 2 for usage.

#![no_std]
#![no_main]

use core::time::Duration;

use net_protocol::{Ipv4, MAX_MESSAGE, PingReply, Reply, ReplyError, Request, Status, VERSION};
use user_runtime::abi::AxiomError;
use user_runtime::abi::process;
use user_runtime::{
    Deadline, Out, OwnedHandle, ServiceRequestError, Start, duration_of_ticks, println,
};

user_runtime::main!(run);

const DATA_BYTES: usize = 32;
const DEFAULT_COUNT: u16 = 3;
const MAX_COUNT: u16 = 10;
/// Each request's timeout, in ticks.
const TIMEOUT: u16 = 300;
/// Ticks between requests.
const INTERVAL: u64 = 100;
/// How much longer than the timeout to wait for the service's answer.
const SLACK: Duration = Duration::from_secs(1);
/// Milliseconds per tick.
const TICK_MS: u32 = 10;

/// The host to ping and the connection to the network service that does it.
struct Pinger {
    client: OwnedHandle,
    address: [u8; 4],
    data: [u8; DATA_BYTES],
}

/// What a reply means for the rest of the run.
enum Outcome {
    Answered,
    Missed,
    Stop,
}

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

    let Some((address, count)) = parse_arguments(start) else {
        println!(out, "usage: ping <address> [count]");
        return 2;
    };
    let Some(network) = start.handle(process::NETWORK_SLOT) else {
        println!(out, "ping: no network service");
        return 1;
    };
    let client = match user_runtime::connect_service(network, VERSION, Deadline::after(SLACK)) {
        Ok(client) => client,
        Err(error) => {
            println!(out, "ping: the network service: {}", error);
            return 1;
        }
    };

    Pinger::new(client, address).run(&mut out, count)
}

/// The address and request count, if the arguments are `<address> [count]`.
fn parse_arguments(start: &Start) -> Option<([u8; 4], u16)> {
    let mut words = start.args().unwrap_or("").split_whitespace();
    let address = words.next().and_then(net_protocol::parse_ipv4);
    let count = match words.next() {
        None => Some(DEFAULT_COUNT),
        Some(word) => word
            .parse::<u16>()
            .ok()
            .filter(|count| (1..=MAX_COUNT).contains(count)),
    };
    let (Some(address), Some(count), None) = (address, count, words.next()) else {
        return None;
    };

    Some((address, count))
}

impl Pinger {
    fn new(client: OwnedHandle, address: [u8; 4]) -> Self {
        let mut data = [0u8; DATA_BYTES];
        for (byte, letter) in data.iter_mut().zip((b'a'..=b'z').cycle()) {
            *byte = letter;
        }

        Self {
            client,
            address,
            data,
        }
    }

    /// Sends `count` requests and prints the summary; returns the exit
    /// status.
    fn run(&self, out: &mut Out, count: u16) -> u64 {
        let shown = Ipv4(self.address);
        println!(out, "PING {}: {} data bytes", shown, DATA_BYTES);

        let (mut sent, mut received) = (0u16, 0u16);
        for seq in 1..=count {
            let reply = match self.ask(seq) {
                Ok(reply) => reply,
                Err(error) => {
                    println!(out, "ping: the network service: {}", error);
                    return 1;
                }
            };
            sent += 1;

            match self.show(out, &reply) {
                Outcome::Answered => received += 1,
                Outcome::Missed => {}
                Outcome::Stop => return 1,
            }
            if seq < count {
                user_runtime::sleep(INTERVAL);
            }
        }

        println!(out, "--- {}: {} sent, {} received", shown, sent, received);
        u64::from(received == 0)
    }

    /// Prints the line for one reply.
    fn show(&self, out: &mut Out, reply: &PingReply) -> Outcome {
        let shown = Ipv4(self.address);
        let seq = reply.seq;

        match reply.status {
            Status::Ok => {
                println!(
                    out,
                    "{} bytes from {}: seq {}, ttl {}, time {} ms{}",
                    reply.length,
                    shown,
                    seq,
                    reply.ttl,
                    reply.rtt.saturating_mul(TICK_MS),
                    if reply.matched { "" } else { ", wrong data" }
                );
                Outcome::Answered
            }
            Status::TimedOut => {
                println!(out, "{}: seq {}: timed out", shown, seq);
                Outcome::Missed
            }
            Status::Unreachable => {
                println!(out, "{}: seq {}: unreachable (no ARP reply)", shown, seq);
                Outcome::Missed
            }
            Status::Busy => {
                println!(out, "{}: seq {}: the network service is busy", shown, seq);
                Outcome::Missed
            }
            Status::NoRoute => {
                println!(out, "ping: {}: no route", shown);
                Outcome::Stop
            }
            Status::DeviceFailed => {
                println!(out, "ping: the network device has failed");
                Outcome::Stop
            }
            Status::NotConfigured => {
                println!(out, "ping: no address yet (DHCP)");
                Outcome::Stop
            }
            status @ (Status::BadRequest
            | Status::Unsupported
            | Status::NotFound
            | Status::ServerFailure
            | Status::BadResponse
            | Status::NoAddress
            | Status::Refused
            | Status::Reset
            | Status::OutcomeUnknown) => {
                println!(out, "ping: {}: {}", shown, status);
                Outcome::Stop
            }
        }
    }

    /// One echo request and the service's answer to it.
    fn ask(&self, seq: u16) -> Result<PingReply, Failure> {
        let mut message = [0u8; MAX_MESSAGE];
        let request = Request::Ping {
            to: self.address,
            seq,
            timeout: TIMEOUT,
            data: &self.data,
        };
        let length = request.encode(&mut message).map_err(|_| {
            Failure::Request(ServiceRequestError::Channel(AxiomError::InvalidArgument))
        })?;
        let mut reply = [0u8; MAX_MESSAGE];
        let (length, count) = user_runtime::request_service(
            &self.client,
            user_runtime::ServiceCall {
                request: message.get(..length).unwrap_or(&[]),
                transfers: &mut [],
                deadline: Deadline::after(duration_of_ticks(TIMEOUT.into()) + SLACK),
            },
            &mut reply,
        )
        .map_err(Failure::Request)?;
        let mut reply =
            PingReply::decode(reply.get(..length).unwrap_or(&[]), count).map_err(Failure::Reply)?;
        if reply.status == Status::Ok && reply.seq != seq {
            return Err(Failure::Request(ServiceRequestError::OutcomeUnknown));
        }
        reply.seq = seq;

        Ok(reply)
    }
}
