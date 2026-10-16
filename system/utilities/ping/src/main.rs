//! `ping <address> [count]`: sends ICMP echo requests to a host and prints
//! each reply (M20; hosts off the local network through the router since
//! M26). It is a client of the network service (`netd`, ADR 0024),
//! reached through the connect endpoint in slot 3; it never touches the
//! network device.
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

use core::fmt::Write;

use net_protocol::{CONNECT, Ipv4, MAX_MESSAGE, PingReply, Request, Status, VERSION};
use user_runtime::abi::process::{self, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start};

user_runtime::main!(run);

const DATA_BYTES: usize = 32;
const DEFAULT_COUNT: u16 = 3;
const MAX_COUNT: u16 = 10;
/// Each request's timeout, in ticks.
const TIMEOUT: u32 = 300;
/// Ticks between requests.
const INTERVAL: u64 = 100;
/// How much longer than the timeout to wait for the service's answer.
const SLACK: u64 = 100;
/// Milliseconds per tick.
const TICK_MS: u32 = 10;

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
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
        let _ = writeln!(out, "usage: ping <address> [count]");
        return 2;
    };
    let Some(network) = start.handle(process::NETWORK_SLOT) else {
        let _ = writeln!(out, "ping: no network service");
        return 1;
    };
    let client = match connect(network) {
        Ok(client) => client,
        Err(error) => {
            let _ = writeln!(out, "ping: the network service: {error:?}");
            return 1;
        }
    };
    let status = pings(&mut out, client, address, count);
    let _ = user_runtime::close(client);
    status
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

fn pings(out: &mut Out, client: Handle, address: [u8; 4], count: u16) -> u64 {
    let shown = Ipv4(address);
    let mut data = [0u8; DATA_BYTES];
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = b'a' + (index % 26) as u8;
    }
    let _ = writeln!(out, "PING {shown}: {DATA_BYTES} data bytes");
    let (mut sent, mut received) = (0u16, 0u16);
    for seq in 1..=count {
        let reply = match ask(client, address, seq, &data) {
            Ok(reply) => reply,
            Err(error) => {
                let _ = writeln!(out, "ping: the network service: {error:?}");
                return 1;
            }
        };
        sent += 1;
        match reply.status {
            Status::Ok => {
                received += 1;
                let _ = writeln!(
                    out,
                    "{} bytes from {shown}: seq {seq}, ttl {}, time {} ms{}",
                    reply.length,
                    reply.ttl,
                    reply.rtt.saturating_mul(TICK_MS),
                    if reply.matched { "" } else { ", wrong data" }
                );
            }
            Status::TimedOut => {
                let _ = writeln!(out, "{shown}: seq {seq}: timed out");
            }
            Status::Unreachable => {
                let _ = writeln!(out, "{shown}: seq {seq}: unreachable (no ARP reply)");
            }
            Status::Busy => {
                let _ = writeln!(out, "{shown}: seq {seq}: the network service is busy");
            }
            Status::NoRoute => {
                let _ = writeln!(out, "ping: {shown}: no route");
                return 1;
            }
            Status::DeviceFailed => {
                let _ = writeln!(out, "ping: the network device has failed");
                return 1;
            }
            Status::NotConfigured => {
                let _ = writeln!(out, "ping: no address yet (DHCP)");
                return 1;
            }
            status => {
                let _ = writeln!(out, "ping: {shown}: {status:?}");
                return 1;
            }
        }
        if seq < count {
            user_runtime::sleep(INTERVAL);
        }
    }
    let _ = writeln!(out, "--- {shown}: {sent} sent, {received} received");
    u64::from(received == 0)
}

/// One echo request and the service's answer to it.
fn ask(client: Handle, to: [u8; 4], seq: u16, data: &[u8]) -> Result<PingReply, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let request = Request::Ping {
        to,
        seq,
        timeout: TIMEOUT,
        data,
    };
    let length = request.encode(&mut message);
    user_runtime::send(client, message.get(..length).unwrap_or(&[]), &[])?;
    user_runtime::wait_any(&[client], u64::from(TIMEOUT) + SLACK)?;
    let mut reply = [0u8; MAX_MESSAGE];
    let (length, _) = user_runtime::receive(client, &mut reply, &mut [])?;
    let bytes = reply.get(..length).unwrap_or(&[]);
    match PingReply::decode(bytes) {
        Some(reply) if reply.seq == seq => Ok(reply),
        Some(_) => Err(AxiomError::InvalidArgument),
        // A refusal carries only a status.
        None => match net_protocol::reply_status(bytes) {
            Some(status) => Ok(PingReply::failed(status, seq)),
            None => Err(AxiomError::InvalidArgument),
        },
    }
}
