//! `net`: prints the network service's view of the interface: its address
//! and DHCP lease, the router, DNS, and DHCP servers, the device's state,
//! and the frame, DHCP, DNS, and TCP counters, then the TCP connections and
//! the ARP cache, and where its identifiers come from. It is a client of
//! `netd`, reached through slot 3, and sends it `CONFIG`, `STATUS`,
//! `CONNECTIONS`, and `SEED`.

#![no_std]
#![no_main]

use net_protocol::{
    ArpState, CONNECT, ConfigReply, ConnectionsReply, DropReason, Ipv4, MAX_MESSAGE, Mac, Request,
    SeedReply, SeedSource, StatusReply, VERSION,
};
use user_runtime::abi::process;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Out, Start, print, println};

user_runtime::main!(run);

/// How long to wait for the service, in ticks.
const PATIENCE: u64 = 300;

/// Everything the service reports.
struct Report {
    config: ConfigReply,
    status: StatusReply,
    tcp: ConnectionsReply,
    seed: SeedReply,
}

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);

    if start.args().is_some_and(|args| !args.trim().is_empty()) {
        println!(out, "usage: net");
        return 2;
    }
    let Some(network) = start.handle(process::NETWORK_SLOT) else {
        println!(out, "net: no network service");
        return 1;
    };

    match fetch(network) {
        Ok(report) => {
            show(&mut out, &report);
            0
        }
        Err(error) => {
            println!(out, "net: the network service: {:?}", error);
            1
        }
    }
}

/// Asks the network service for everything on a connection of its own.
fn fetch(network: Handle) -> Result<Report, AxiomError> {
    let client = user_runtime::connect(network, &[VERSION, CONNECT])?;
    let report = ask_all(client);
    user_runtime::close_quietly(client);

    report
}

fn ask_all(client: Handle) -> Result<Report, AxiomError> {
    Ok(Report {
        config: ask(client, Request::Config, ConfigReply::decode)?,
        status: ask(client, Request::Status, StatusReply::decode)?,
        tcp: ask(client, Request::Connections, ConnectionsReply::decode)?,
        seed: ask(client, Request::Seed, SeedReply::decode)?,
    })
}

/// Sends `request` and decodes the service's reply with `decode`.
fn ask<T>(
    client: Handle,
    request: Request<'_>,
    decode: fn(&[u8]) -> Option<T>,
) -> Result<T, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let length = request.encode(&mut message);
    user_runtime::send(client, message.get(..length).unwrap_or(&[]), &[])?;
    user_runtime::wait_any(&[client], PATIENCE)?;

    let mut reply = [0u8; MAX_MESSAGE];
    let (length, _) = user_runtime::receive(client, &mut reply, &mut [])?;
    let bytes = reply.get(..length).ok_or(AxiomError::InvalidArgument)?;

    decode(bytes).ok_or(AxiomError::InvalidArgument)
}

fn show(out: &mut Out, report: &Report) {
    show_address(out, &report.config);
    show_device(out, &report.status);
    show_identifiers(out, &report.seed);
    show_counters(out, report);
    show_connections(out, &report.tcp);
    show_arp(out, &report.status);
}

fn show_address(out: &mut Out, config: &ConfigReply) {
    if !config.state.configured() {
        println!(out, "no address (DHCP {:?})", config.state);
        return;
    }

    println!(
        out,
        "address {}/{} (DHCP {:?}, lease {} s, {} s left)",
        Ipv4(config.address),
        config.prefix,
        config.state,
        config.lease,
        config.remaining
    );
    println!(
        out,
        "router {}, DNS {}, DHCP server {}",
        Ipv4(config.router),
        Ipv4(config.dns),
        Ipv4(config.server)
    );
}

fn show_device(out: &mut Out, status: &StatusReply) {
    let counters = status.counters;

    println!(
        out,
        "device {} ({}): {} frames in, {} out, {} send failures",
        Mac(status.mac),
        if status.device_ok { "ok" } else { "failed" },
        counters.received,
        counters.sent,
        counters.send_failed
    );
}

fn show_identifiers(out: &mut Out, seed: &SeedReply) {
    let source = match seed.source {
        SeedSource::Entropy => "from the kernel's entropy source",
        SeedSource::Predictable => "predictable (no entropy source)",
    };

    println!(out, "identifiers: {}", source);
}

fn show_counters(out: &mut Out, report: &Report) {
    print!(out, "dropped:");
    for (reason, count) in DropReason::ALL
        .into_iter()
        .zip(report.status.counters.dropped)
    {
        print!(out, " {} {}", count, reason.name());
    }
    println!(out);

    let dhcp = report.config.dhcp;
    println!(
        out,
        "dhcp: {} discovers, {} offers, {} requests, {} acks, {} naks, {} ignored, {} renewals",
        dhcp.discovers,
        dhcp.offers,
        dhcp.requests,
        dhcp.acks,
        dhcp.naks,
        dhcp.ignored,
        dhcp.renewals
    );

    let dns = report.config.dns_counters;
    println!(
        out,
        "dns: {} queries, {} answers, {} cache hits, {} mismatched, {} truncated, {} oversized, {} malformed, {} not found, {} server failures, {} without address",
        dns.queries,
        dns.answers,
        dns.cache_hits,
        dns.mismatched,
        dns.truncated,
        dns.oversized,
        dns.malformed,
        dns.not_found,
        dns.server_failure,
        dns.no_address
    );

    let tcp = report.tcp.counters;
    println!(
        out,
        "tcp: {} opened, {} established, {} refused, {} reset, {} timed out, {} aborted, {} retransmissions, {} invalid",
        tcp.opened,
        tcp.established,
        tcp.refused,
        tcp.reset,
        tcp.timed_out,
        tcp.aborted,
        tcp.retransmissions,
        tcp.invalid
    );
}

fn show_connections(out: &mut Out, tcp: &ConnectionsReply) {
    for entry in tcp.connections.iter().flatten() {
        println!(
            out,
            "tcp {}:{} {:?}, {} bytes sent, {} received",
            Ipv4(entry.remote),
            entry.remote_port,
            entry.state,
            entry.sent,
            entry.received
        );
    }
}

fn show_arp(out: &mut Out, status: &StatusReply) {
    for entry in status.arp.iter().flatten() {
        match entry.state {
            ArpState::Reachable => {
                println!(out, "arp {} at {}", Ipv4(entry.address), Mac(entry.mac));
            }
            state @ (ArpState::Incomplete | ArpState::Failed) => {
                println!(out, "arp {} {:?}", Ipv4(entry.address), state);
            }
        }
    }
}
