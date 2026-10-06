//! `net`: prints the network service's view of the interface (M21): its
//! address and DHCP lease, the router, DNS, and DHCP servers, the device's
//! state, and the frame, DHCP, DNS, and TCP counters, then the TCP
//! connections and the ARP cache, and where its identifiers come from
//! (M24). It is a client of `netd` (ADR 0024–0026, ADR 0028), reached
//! through slot 3, and sends it `CONFIG`, `STATUS`, `CONNECTIONS`, and
//! `SEED`.

#![no_std]
#![no_main]

use core::fmt::Write;

use net_protocol::{
    ArpState, CONNECT, ConfigReply, ConnectionsReply, DropReason, Ipv4, MAX_MESSAGE, Mac, Request,
    SeedReply, SeedSource, StatusReply, VERSION,
};
use user_runtime::abi::process::{self, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start};

user_runtime::main!(run);

/// How long to wait for the service, in ticks.
const PATIENCE: u64 = 300;

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    if start.args().is_some_and(|args| !args.trim().is_empty()) {
        let _ = writeln!(out, "usage: net");
        return 2;
    }
    let Some(network) = start.handle(process::NETWORK_SLOT) else {
        let _ = writeln!(out, "net: no network service");
        return 1;
    };
    let shown = connect(network).and_then(|client| {
        let shown = show(&mut out, client);
        let _ = user_runtime::close(client);
        shown
    });
    match shown {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(out, "net: the network service: {error:?}");
            1
        }
    }
}

fn show(out: &mut Out, client: Handle) -> Result<(), AxiomError> {
    let mut reply = [0u8; MAX_MESSAGE];
    let length = ask(client, Request::Config, &mut reply)?;
    let config = ConfigReply::decode(&reply[..length]).ok_or(AxiomError::InvalidArgument)?;
    let length = ask(client, Request::Status, &mut reply)?;
    let status = StatusReply::decode(&reply[..length]).ok_or(AxiomError::InvalidArgument)?;
    let length = ask(client, Request::Connections, &mut reply)?;
    let tcp = ConnectionsReply::decode(&reply[..length]).ok_or(AxiomError::InvalidArgument)?;
    let length = ask(client, Request::Seed, &mut reply)?;
    let seed = SeedReply::decode(&reply[..length]).ok_or(AxiomError::InvalidArgument)?;
    if config.state.configured() {
        let _ = writeln!(
            out,
            "address {}/{} (DHCP {:?}, lease {} s, {} s left)",
            Ipv4(config.address),
            config.prefix,
            config.state,
            config.lease,
            config.remaining
        );
        let _ = writeln!(
            out,
            "router {}, DNS {}, DHCP server {}",
            Ipv4(config.router),
            Ipv4(config.dns),
            Ipv4(config.server)
        );
    } else {
        let _ = writeln!(out, "no address (DHCP {:?})", config.state);
    }
    let counters = status.counters;
    let _ = writeln!(
        out,
        "device {} ({}): {} frames in, {} out, {} send failures",
        Mac(status.mac),
        if status.device_ok { "ok" } else { "failed" },
        counters.received,
        counters.sent,
        counters.send_failed
    );
    let _ = writeln!(
        out,
        "identifiers: {}",
        match seed.source {
            SeedSource::Entropy => "from the kernel's entropy source",
            SeedSource::Predictable => "predictable (no entropy source)",
        }
    );
    let _ = write!(out, "dropped:");
    for reason in DropReason::ALL {
        let _ = write!(
            out,
            " {} {}",
            counters.dropped[reason.index()],
            reason.name()
        );
    }
    let _ = writeln!(out);
    let d = config.dhcp;
    let _ = writeln!(
        out,
        "dhcp: {} discovers, {} offers, {} requests, {} acks, {} naks, {} ignored, {} renewals",
        d.discovers, d.offers, d.requests, d.acks, d.naks, d.ignored, d.renewals
    );
    let n = config.dns_counters;
    let _ = writeln!(
        out,
        "dns: {} queries, {} answers, {} cache hits, {} mismatched, {} truncated, {} oversized, {} malformed, {} not found, {} server failures, {} without address",
        n.queries,
        n.answers,
        n.cache_hits,
        n.mismatched,
        n.truncated,
        n.oversized,
        n.malformed,
        n.not_found,
        n.server_failure,
        n.no_address
    );
    let t = tcp.counters;
    let _ = writeln!(
        out,
        "tcp: {} opened, {} established, {} refused, {} reset, {} timed out, {} aborted, {} retransmissions, {} invalid",
        t.opened,
        t.established,
        t.refused,
        t.reset,
        t.timed_out,
        t.aborted,
        t.retransmissions,
        t.invalid
    );
    for entry in tcp.connections.iter().flatten() {
        let _ = writeln!(
            out,
            "tcp {}:{} {:?}, {} bytes sent, {} received",
            Ipv4(entry.remote),
            entry.remote_port,
            entry.state,
            entry.sent,
            entry.received
        );
    }
    for entry in status.arp.iter().flatten() {
        match entry.state {
            ArpState::Reachable => {
                let _ = writeln!(out, "arp {} at {}", Ipv4(entry.address), Mac(entry.mac));
            }
            state => {
                let _ = writeln!(out, "arp {} {:?}", Ipv4(entry.address), state);
            }
        }
    }
    Ok(())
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

/// Sends `request` and receives its reply into `reply`; returns its length.
fn ask(
    client: Handle,
    request: Request<'_>,
    reply: &mut [u8; MAX_MESSAGE],
) -> Result<usize, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let length = request.encode(&mut message);
    user_runtime::send(client, message.get(..length).unwrap_or(&[]), &[])?;
    user_runtime::wait_any(&[client], PATIENCE)?;
    let (length, _) = user_runtime::receive(client, reply, &mut [])?;
    Ok(length)
}
