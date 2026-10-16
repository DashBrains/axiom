//! A client of the network service for the `netd` and `dns` cases: a
//! syscall proxy speaking `net-protocol` to `netd` (ADR 0024, ADR 0025).

use abi::{AxiomError, Handle, Rights};
use alloc::vec::Vec;
use core::fmt::Debug;
use net_protocol::{
    CONNECT, ConfigReply, MAX_MESSAGE, PingReply, Request, ResolveReply, StatusReply, VERSION,
};

use crate::console::println;
use crate::scheduler::{self, clock};
use crate::tests::proxy::Proxy;

pub const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
pub const PEER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
/// What `netpeer`'s DHCP server leases.
pub const ADDRESS: [u8; 4] = [10, 0, 2, 15];
pub const PEER: [u8; 4] = [10, 0, 2, 2];
pub const RW: Rights = Rights::READ.union(Rights::WRITE);
/// Ticks to wait for any answer.
pub const PATIENCE: u64 = 600;
/// A request's timeout: longer than ARP's three tries (150 ticks) and
/// than DNS's three sends (300).
pub const TIMEOUT: u32 = 400;

/// Checks, each printed as `CASE: NAME ok`.
pub struct Checks {
    pub case: &'static str,
    pub passed: u32,
}

impl Checks {
    pub fn expect<T: Debug + PartialEq>(&mut self, name: &str, got: T, want: T) {
        assert_eq!(got, want, "{name}");
        self.passed += 1;
        println!("{}: {name} ok", self.case);
    }
}

/// Connects through `entry`; returns the client's end of its channel.
pub fn connected(p: &mut Proxy, entry: Handle) -> Result<Handle, AxiomError> {
    let (mine, theirs) = p.channel()?;
    let sent = p.send(entry, &[VERSION, CONNECT], &[(theirs, RW)]);
    p.close(theirs)?;
    sent.map(|()| mine)
}

/// Sends `request` and returns the reply's bytes.
pub fn ask(p: &mut Proxy, channel: Handle, request: &[u8]) -> Result<Vec<u8>, AxiomError> {
    p.send(channel, request, &[])?;
    reply(p, channel)
}

pub fn reply(p: &mut Proxy, channel: Handle) -> Result<Vec<u8>, AxiomError> {
    p.wait_any(&[channel], PATIENCE)?;
    p.receive(channel, MAX_MESSAGE, 0).map(|(bytes, _)| bytes)
}

pub fn encode(request: &Request<'_>) -> Vec<u8> {
    let mut out = [0u8; MAX_MESSAGE];
    let length = request.encode(&mut out);
    out[..length].to_vec()
}

pub fn status(p: &mut Proxy, channel: Handle) -> StatusReply {
    let bytes = ask(p, channel, &encode(&Request::Status)).expect("status");
    StatusReply::decode(&bytes).expect("a status reply")
}

pub fn config(p: &mut Proxy, channel: Handle) -> ConfigReply {
    let bytes = ask(p, channel, &encode(&Request::Config)).expect("config");
    ConfigReply::decode(&bytes).expect("a config reply")
}

pub fn ping(p: &mut Proxy, channel: Handle, to: [u8; 4], seq: u16, data: &[u8]) -> PingReply {
    let request = Request::Ping {
        to,
        seq,
        timeout: TIMEOUT,
        data,
    };
    let bytes = ask(p, channel, &encode(&request)).expect("ping");
    PingReply::decode(&bytes).expect("a ping reply")
}

pub fn resolve(p: &mut Proxy, channel: Handle, name: &str) -> ResolveReply {
    let request = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    };
    let bytes = ask(p, channel, &encode(&request)).expect("resolve");
    ResolveReply::decode(&bytes)
        .or_else(|| {
            net_protocol::reply_status(&bytes)
                .map(|status| ResolveReply::failed(status, net_protocol::Problem::None))
        })
        .expect("a resolve reply")
}

/// Waits (up to `PATIENCE`) until DHCP has given the interface an address.
pub fn wait_configured(p: &mut Proxy, channel: Handle) -> ConfigReply {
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

pub fn idle(ticks: u64) {
    let until = clock::ticks() + ticks;
    while clock::ticks() < until {
        scheduler::kernel_yield();
    }
}

/// Opens a connection to `to:port` through `channel`: the status, and the
/// client's end of the connection's channel (closed unless `Ok`).
#[cfg(any(feature = "test-tcp", feature = "test-route"))]
pub fn open(
    p: &mut Proxy,
    channel: Handle,
    to: [u8; 4],
    port: u16,
    timeout: u32,
) -> (net_protocol::OpenReply, Handle) {
    let (mine, theirs) = p.channel().expect("channel");
    let request = Request::Open { to, port, timeout };
    p.send(channel, &encode(&request), &[(theirs, RW)])
        .expect("open");
    p.close(theirs).expect("close");
    let bytes = reply(p, channel).expect("open reply");
    let reply = net_protocol::OpenReply::decode(&bytes)
        .or_else(|| net_protocol::reply_status(&bytes).map(net_protocol::OpenReply::failed))
        .expect("an open reply");
    (reply, mine)
}

/// Sends `data` on a connection in `stream` messages, waiting while the
/// service has no room.
#[cfg(any(feature = "test-tcp", feature = "test-route"))]
pub fn send_data(p: &mut Proxy, connection: Handle, data: &[u8]) {
    for chunk in data.chunks(250) {
        let mut message = alloc::vec![net_protocol::stream::DATA];
        message.extend_from_slice(chunk);
        let deadline = clock::ticks() + PATIENCE;
        loop {
            match p.send(connection, &message, &[]) {
                Ok(()) => break,
                Err(AxiomError::Busy) if clock::ticks() < deadline => idle(1),
                Err(error) => panic!("send: {error:?}"),
            }
        }
    }
}

/// Reads a connection until `length` bytes have come, or it ends.
/// Returns the bytes and the `CLOSE` status, if one came.
#[cfg(any(feature = "test-tcp", feature = "test-route"))]
pub fn read_data(
    p: &mut Proxy,
    connection: Handle,
    length: usize,
) -> (Vec<u8>, Option<net_protocol::Status>) {
    let mut data = Vec::new();
    while data.len() < length {
        let Ok(message) = reply(p, connection) else {
            return (data, None);
        };
        match message.split_first() {
            Some((&net_protocol::stream::DATA, bytes)) => data.extend_from_slice(bytes),
            Some((&net_protocol::stream::CLOSE, &[code])) => {
                return (data, net_protocol::Status::from_code(code));
            }
            _ => panic!("a bad stream message"),
        }
    }
    (data, None)
}

/// The next message after the data: the `CLOSE` status.
#[cfg(any(feature = "test-tcp", feature = "test-route"))]
pub fn read_close(p: &mut Proxy, connection: Handle) -> Option<net_protocol::Status> {
    read_data(p, connection, usize::MAX).1
}

#[cfg(any(feature = "test-tcp", feature = "test-route"))]
pub fn connections(p: &mut Proxy, channel: Handle) -> net_protocol::ConnectionsReply {
    let bytes = ask(p, channel, &encode(&Request::Connections)).expect("connections");
    net_protocol::ConnectionsReply::decode(&bytes).expect("a connections reply")
}
