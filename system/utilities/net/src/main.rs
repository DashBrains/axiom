//! `net`: prints the network service's view of the interface: its address
//! and DHCP lease, the router, DNS, and DHCP servers, the device's state,
//! and the frame, DHCP, DNS, and TCP counters, then the TCP connections and
//! the ARP cache, and where its identifiers come from. It is a client of
//! `netd`, reached through slot 3, and sends it `CONFIG`, `STATUS`,
//! `CONNECTIONS`, and `SEED`.

#![no_std]
#![no_main]

use core::time::Duration;

use net_protocol::{
    ArpState, ConfigReply, ConnectionsReply, DropReason, Ipv4, MAX_MESSAGE, Mac, Reply, ReplyError,
    Request, SeedReply, SeedSource, StatusReply, VERSION,
};
use user_runtime::abi::process;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{
    Deadline, Out, OwnedHandle, ServiceConnectError, ServiceRequestError, Start, print, println,
};

user_runtime::main!(run);

/// How long to wait for the service.
const PATIENCE: Duration = Duration::from_secs(3);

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
            match error {
                Failure::Connect(error) => println!(out, "net: the network service: {}", error),
                Failure::Request(error) => println!(out, "net: the network service: {}", error),
                Failure::Reply(error) => println!(out, "net: the network service: {}", error),
            }
            1
        }
    }
}

enum Failure {
    Connect(ServiceConnectError),
    Request(ServiceRequestError),
    Reply(ReplyError),
}

/// Asks the network service for everything on a connection of its own.
fn fetch(network: Handle) -> Result<Report, Failure> {
    let client = user_runtime::connect_service(network, VERSION, Deadline::after(PATIENCE))
        .map_err(Failure::Connect)?;
    ask_all(&client)
}

fn ask_all(client: &OwnedHandle) -> Result<Report, Failure> {
    Ok(Report {
        config: ask(client, Request::Config)?,
        status: ask(client, Request::Status)?,
        tcp: ask(client, Request::Connections)?,
        seed: ask(client, Request::Seed)?,
    })
}

fn ask<T: Reply>(client: &OwnedHandle, request: Request<'_>) -> Result<T, Failure> {
    let mut message = [0u8; MAX_MESSAGE];
    let length = request
        .encode(&mut message)
        .map_err(|_| Failure::Request(ServiceRequestError::Channel(AxiomError::InvalidArgument)))?;
    let mut reply = [0u8; MAX_MESSAGE];
    let (length, count) = user_runtime::request_service(
        client,
        user_runtime::ServiceCall {
            request: message.get(..length).unwrap_or(&[]),
            transfers: &mut [],
            deadline: Deadline::after(PATIENCE),
        },
        &mut reply,
    )
    .map_err(Failure::Request)?;

    T::decode(reply.get(..length).unwrap_or(&[]), count).map_err(Failure::Reply)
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
