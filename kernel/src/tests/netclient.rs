//! A client of the network service for the network cases: a syscall proxy
//! speaking `net-protocol` to `netd`.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::{AxiomError, Handle, Rights};
use alloc::vec::Vec;
use net_protocol::{
    ConfigReply, Hello, HelloReply, HelloStatus, MAX_MESSAGE, PingReply, Reply, Request,
    ResolveReply, StatusReply, VERSION, Version,
};

use crate::scheduler::{self, clock};
#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
use crate::tests::msg::create_pair;
use crate::tests::msg::moving;
use crate::tests::proxy::Proxy;

pub(super) const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
pub(super) const PEER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
/// What `netpeer`'s DHCP server leases.
pub(super) const ADDRESS: [u8; 4] = [10, 0, 2, 15];
pub(super) const PEER: [u8; 4] = [10, 0, 2, 2];
pub(super) const RW: Rights = Rights::READ.union(Rights::WRITE);
/// Ticks to wait for any answer.
pub(super) const PATIENCE: u64 = 600;
/// A request's timeout: longer than ARP's three tries (150 ticks) and
/// than DNS's three sends (300).
pub(super) const TIMEOUT: u16 = 400;

/// Connects through `entry`; returns the client's end of its channel.
pub(super) fn connected(p: &mut Proxy, entry: Handle) -> Result<Handle, AxiomError> {
    let hello = Hello::new(VERSION);
    let mine = send_hello(p, entry, VERSION)?;
    let reply = receive_hello(p, mine, hello);
    match reply {
        Ok(answer) if answer.status == HelloStatus::Accepted.into() => Ok(mine),
        Ok(answer) if answer.status == HelloStatus::Busy.into() => {
            p.close(mine)?;
            Err(AxiomError::Busy)
        }
        Ok(_) => {
            p.close(mine)?;
            Err(AxiomError::InvalidArgument)
        }
        Err(error) => {
            p.close(mine)?;
            Err(error)
        }
    }
}

pub(super) fn send_hello(
    p: &mut Proxy,
    entry: Handle,
    version: Version,
) -> Result<Handle, AxiomError> {
    let (mine, theirs) = p.service_channel()?;
    let sent = p.send_native(entry, &Hello::new(version).encode(), &[moving(theirs, RW)]);
    if let Err(error) = sent {
        p.close(theirs)?;
        p.close(mine)?;
        return Err(error);
    }
    Ok(mine)
}

pub(super) fn receive_hello(
    p: &mut Proxy,
    mine: Handle,
    hello: Hello,
) -> Result<HelloReply, AxiomError> {
    let bytes = reply(p, mine)?;
    HelloReply::decode(hello, &bytes, 0).map_err(|_| AxiomError::InvalidArgument)
}

/// Sends `request` and returns the reply's bytes.
pub(super) fn ask(p: &mut Proxy, channel: Handle, request: &[u8]) -> Result<Vec<u8>, AxiomError> {
    p.send_native(channel, request, &[])?;
    reply(p, channel)
}

pub(super) fn reply(p: &mut Proxy, channel: Handle) -> Result<Vec<u8>, AxiomError> {
    p.wait_native(channel, PATIENCE)
}

pub(super) fn encode(request: &Request<'_>) -> Vec<u8> {
    let mut out = [0u8; MAX_MESSAGE];
    let length = request.encode(&mut out).expect("encode request");
    out[..length].to_vec()
}

pub(super) fn status(p: &mut Proxy, channel: Handle) -> StatusReply {
    let bytes = ask(p, channel, &encode(&Request::Status)).expect("status");
    StatusReply::decode(&bytes, 0).expect("a status reply")
}

pub(super) fn config(p: &mut Proxy, channel: Handle) -> ConfigReply {
    let bytes = ask(p, channel, &encode(&Request::Config)).expect("config");
    ConfigReply::decode(&bytes, 0).expect("a config reply")
}

/// An echo request: `data` to the host `to`, numbered `seq`.
pub(super) struct Echo<'a> {
    pub(super) to: [u8; 4],
    pub(super) seq: u16,
    pub(super) data: &'a [u8],
}

pub(super) fn ping(p: &mut Proxy, channel: Handle, echo: Echo<'_>) -> PingReply {
    let request = Request::Ping {
        to: echo.to,
        seq: echo.seq,
        timeout: TIMEOUT,
        data: echo.data,
    };
    let bytes = ask(p, channel, &encode(&request)).expect("ping");
    PingReply::decode(&bytes, 0).expect("a ping reply")
}

pub(super) fn resolve(p: &mut Proxy, channel: Handle, name: &str) -> ResolveReply {
    let request = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    };
    let bytes = ask(p, channel, &encode(&request)).expect("resolve");
    ResolveReply::decode(&bytes, 0).expect("a resolve reply")
}

/// Waits (up to `PATIENCE`) until DHCP has given the interface an address.
pub(super) fn wait_configured(p: &mut Proxy, channel: Handle) -> ConfigReply {
    let deadline = clock::ticks() + PATIENCE;
    loop {
        let reply = config(p, channel);
        if reply.state.configured() {
            return reply;
        }
        assert!(
            clock::ticks() < deadline,
            "DHCP never configured the interface"
        );
        idle(5);
    }
}

pub(super) fn idle(ticks: u64) {
    let until = clock::ticks() + ticks;
    while clock::ticks() < until {
        scheduler::kernel_yield();
    }
}

/// Where a connection goes, and how long opening it may take.
#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
pub(super) struct Destination {
    to: [u8; 4],
    port: u16,
    timeout: u16,
}

#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
impl Destination {
    pub(super) fn new(to: [u8; 4], port: u16, timeout: u16) -> Self {
        Self { to, port, timeout }
    }
}

/// A pair for a stream: room for its messages, and for no handles.
#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
pub(super) fn stream_channel(p: &mut Proxy) -> (Handle, Handle) {
    let bytes = u32::try_from(MAX_MESSAGE).expect("a message size");
    create_pair(p, bytes, 0).expect("stream channel")
}

/// Opens a connection to `destination` through `channel`: the status, and
/// the client's end of the connection's channel (closed unless `Ok`).
#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
pub(super) fn open(
    p: &mut Proxy,
    channel: Handle,
    destination: Destination,
) -> (net_protocol::OpenReply, Handle) {
    let request = Request::Open {
        to: destination.to,
        port: destination.port,
        timeout: destination.timeout,
    };
    let (mine, theirs) = stream_channel(p);
    p.send_native(channel, &encode(&request), &[moving(theirs, RW)])
        .expect("open");
    let bytes = reply(p, channel).expect("open reply");
    let reply = net_protocol::OpenReply::decode(&bytes, 0).expect("an open reply");
    (reply, mine)
}

/// Sends `data` on a connection in `stream` messages, waiting while the
/// service has no room.
#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
pub(super) fn send_data(p: &mut Proxy, connection: Handle, data: &[u8]) {
    for chunk in data.chunks(250) {
        let mut out = [0; MAX_MESSAGE];
        let length = (net_protocol::stream::Message::Data { bytes: chunk })
            .encode(&mut out)
            .expect("encode data");
        let message = &out[..length];
        let deadline = clock::ticks() + PATIENCE;
        loop {
            match p.send_native(connection, message, &[]) {
                Ok(()) => break,
                Err(AxiomError::Busy) if clock::ticks() < deadline => idle(1),
                Err(error) => panic!("send: {error:?}"),
            }
        }
    }
}

/// Reads a connection until `length` bytes have come, or it ends.
/// Returns the bytes and the `CLOSE` status, if one came.
#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
pub(super) fn read_data(
    p: &mut Proxy,
    connection: Handle,
    length: usize,
) -> (Vec<u8>, Option<net_protocol::Status>) {
    let mut data = Vec::new();
    while data.len() < length {
        let Ok(message) = reply(p, connection) else {
            return (data, None);
        };
        match net_protocol::stream::Message::from_service(
            &message,
            0,
            net_protocol::stream::InputState::Open,
        ) {
            Ok(net_protocol::stream::Message::Data { bytes }) => data.extend_from_slice(bytes),
            Ok(net_protocol::stream::Message::Close { status }) => return (data, Some(status)),
            _ => panic!("a bad stream message"),
        }
    }
    (data, None)
}

/// The next message after the data: the `CLOSE` status.
#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
pub(super) fn read_close(p: &mut Proxy, connection: Handle) -> Option<net_protocol::Status> {
    read_data(p, connection, usize::MAX).1
}

#[cfg(any(feature = "test-netd", feature = "test-tcp", feature = "test-route"))]
pub(super) fn connections(p: &mut Proxy, channel: Handle) -> net_protocol::ConnectionsReply {
    let bytes = ask(p, channel, &encode(&Request::Connections)).expect("connections");
    net_protocol::ConnectionsReply::decode(&bytes, 0).expect("a connections reply")
}
