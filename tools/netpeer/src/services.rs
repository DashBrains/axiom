//! The peer's UDP services: a DHCP server with one lease for the guest, and
//! a DNS server for the test zone `axiom.test`, both at `10.0.2.2`; the far
//! host behind the router runs the same DNS server. Every guest datagram is
//! checked (UDP checksum and length, the DHCP or DNS message); one that
//! fails logs `bad …`, which fails the case.
//!
//! - **DHCP:** offers `10.0.2.15/24` with router `10.0.2.2`, the DNS
//!   server set by `--dns` (default `10.0.2.2`), and the lease set by
//!   `--lease` (default 3600 s). A REQUEST for that address is ACKed
//!   whether selecting, renewing, or rebinding; one for another address is
//!   NAKed. Replies are broadcast when the request asks
//!   for it, and unicast otherwise. Log: `dhcp discover -> offer
//!   10.0.2.15`, `dhcp request 10.0.2.15 (selecting|renewing|rebinding) ->
//!   ack`.
//! - **DNS** answers by name (each logged `dns query NAME -> WHAT`, with
//!   ` (at 192.0.2.80)` when the far host answers):
//!   - `peer.axiom.test`: A `10.0.2.2`, TTL 60;
//!   - `far.axiom.test`: A `192.0.2.80`, TTL 60;
//!   - `alias.axiom.test`: a CNAME to `peer.axiom.test`, then its A record;
//!   - `short.axiom.test`: A `10.0.2.30`, TTL 1;
//!   - `empty.axiom.test`: no records (no address);
//!   - `servfail.axiom.test`: error code 2;
//!   - `truncated.axiom.test`: the truncation flag;
//!   - `cyclic.axiom.test`: an answer whose name is a pointer to itself;
//!   - `oversized.axiom.test`: 40 A records, over 512 bytes;
//!   - `mismatch.axiom.test`: first a response with another ID, then the
//!     right one (A `10.0.2.40`);
//!   - `silent.axiom.test`: no response at all;
//!   - anything else: `NXDOMAIN`.

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::ip::{
    Addresses, FAR_IP, GUEST_IP, Ipv4, PEER_IP, PROTOCOL_UDP, Response, TYPE_IPV4, ethernet,
    ip_text, ipv4, serves,
};
use crate::wire::{Reader, wire_u8, wire_u16};

/// The lease the DHCP server grants, in seconds (`--lease`).
pub(crate) static LEASE_SECONDS: AtomicU32 = AtomicU32::new(3600);
/// The DNS server the lease names (`--dns`): the peer, `10.0.2.2`.
pub(crate) static DNS_SERVER: AtomicU32 = AtomicU32::new(u32::from_be_bytes(PEER_IP));

const BROADCAST_IP: [u8; 4] = [255; 4];
const UNSPECIFIED_IP: [u8; 4] = [0; 4];
const BROADCAST_MAC: [u8; 6] = [0xff; 6];
const UDP_HEADER_LEN: usize = 8;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_CLIENT_PORT: u16 = 68;
const DNS_PORT: u16 = 53;
/// The first port of the range the guest's clients use.
const FIRST_EPHEMERAL_PORT: u16 = 49152;
const MAGIC: [u8; 4] = [99, 130, 83, 99];

/// A UDP datagram with its checksum.
fn datagram(addresses: Addresses, ports: (u16, u16), data: &[u8]) -> Vec<u8> {
    let length = wire_u16(UDP_HEADER_LEN + data.len());
    let mut datagram = ports.0.to_be_bytes().to_vec();
    datagram.extend_from_slice(&ports.1.to_be_bytes());
    datagram.extend_from_slice(&length.to_be_bytes());
    datagram.extend_from_slice(&[0, 0]);
    datagram.extend_from_slice(data);

    // A computed zero is sent as all ones: zero means "no checksum".
    let sum = match addresses.transport_checksum(PROTOCOL_UDP, &datagram) {
        0 => 0xffff,
        sum => sum,
    };
    datagram[6..8].copy_from_slice(&sum.to_be_bytes());

    datagram
}

/// A UDP datagram inside an IPv4 packet.
pub(crate) fn udp(addresses: Addresses, ports: (u16, u16), data: &[u8]) -> Vec<u8> {
    ipv4(addresses, PROTOCOL_UDP, &datagram(addresses, ports, data))
}

/// Why a guest's datagram failed a check.
enum UdpError {
    Short,
    Length,
    Checksum,
    Ports {
        source: u16,
        destination: u16,
        from: [u8; 4],
    },
}

impl fmt::Display for UdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Short => f.write_str("short"),
            Self::Length => f.write_str("length"),
            Self::Checksum => f.write_str("checksum"),
            Self::Ports {
                source,
                destination,
                from,
            } => write!(f, "ports {source}->{destination} from {}", ip_text(*from)),
        }
    }
}

/// A guest's datagram whose length and checksum are right.
struct Datagram<'a> {
    source_port: u16,
    destination_port: u16,
    data: &'a [u8],
}

impl<'a> Datagram<'a> {
    fn parse(packet: &Ipv4<'a>) -> Result<Self, UdpError> {
        let mut reader = Reader::new(packet.payload);
        let (Some(source_port), Some(destination_port), Some(length), Some(checksum)) =
            (reader.u16(), reader.u16(), reader.u16(), reader.u16())
        else {
            return Err(UdpError::Short);
        };

        if usize::from(length) != packet.payload.len() {
            return Err(UdpError::Length);
        }
        let verified = packet
            .addresses
            .transport_checksum(PROTOCOL_UDP, packet.payload)
            == 0;
        if checksum == 0 || !verified {
            return Err(UdpError::Checksum);
        }

        Ok(Self {
            source_port,
            destination_port,
            data: reader.rest(),
        })
    }
}

/// Handles a UDP packet from the guest (IPv4 header already checked).
pub(crate) fn respond_udp(guest_mac: [u8; 6], packet: &Ipv4<'_>) -> Response {
    let datagram = match Datagram::parse(packet) {
        Ok(datagram) => datagram,
        Err(error) => return Response::bad("udp", error),
    };
    let Addresses {
        source,
        destination,
    } = packet.addresses;

    match (datagram.source_port, datagram.destination_port) {
        (DHCP_CLIENT_PORT, DHCP_SERVER_PORT) => {
            respond_dhcp(guest_mac, packet.addresses, datagram.data)
        }
        (port, DNS_PORT)
            if source == GUEST_IP && serves(destination) && port >= FIRST_EPHEMERAL_PORT =>
        {
            respond_dns(&Query {
                guest_mac,
                server: destination,
                port,
                data: datagram.data,
            })
        }
        (source_port, destination_port) => Response::bad(
            "udp",
            UdpError::Ports {
                source: source_port,
                destination: destination_port,
                from: source,
            },
        ),
    }
}

/// Why a guest's DHCP message failed a check.
enum DhcpError {
    Header,
    OptionLength,
    OptionValue,
    NoEndOption,
    BadOption(u8),
    HardwareAddress,
    MessageType(u8),
}

impl fmt::Display for DhcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header => f.write_str("header"),
            Self::OptionLength => f.write_str("option length"),
            Self::OptionValue => f.write_str("option value"),
            Self::NoEndOption => f.write_str("no end option"),
            Self::BadOption(code) => write!(f, "option {code}"),
            Self::HardwareAddress => f.write_str("hardware address"),
            Self::MessageType(kind) => write!(f, "message type {kind}"),
        }
    }
}

const DHCP_DISCOVER: u8 = 1;
const DHCP_REQUEST: u8 = 3;

const OPTION_PAD: u8 = 0;
const OPTION_SUBNET_MASK: u8 = 1;
const OPTION_ROUTER: u8 = 3;
const OPTION_DNS_SERVER: u8 = 6;
const OPTION_REQUESTED_ADDRESS: u8 = 50;
const OPTION_LEASE_TIME: u8 = 51;
const OPTION_MESSAGE_TYPE: u8 = 53;
const OPTION_SERVER_IDENTIFIER: u8 = 54;
const OPTION_END: u8 = 255;

/// The fields of a guest's DHCP message the server looks at.
struct ClientMessage {
    kind: u8,
    xid: [u8; 4],
    broadcast: bool,
    ciaddr: [u8; 4],
    chaddr: [u8; 6],
    requested: Option<[u8; 4]>,
    server: Option<[u8; 4]>,
}

impl ClientMessage {
    fn parse(data: &[u8]) -> Result<Self, DhcpError> {
        let mut reader = Reader::new(data);
        let mut message = Self::read_fixed_fields(&mut reader).ok_or(DhcpError::Header)?;
        message.read_options(reader)?;

        Ok(message)
    }

    /// The fixed part: Ethernet over IPv4 (op, hardware type and length),
    /// then the magic cookie. `None` if it is short or wrong.
    fn read_fixed_fields(reader: &mut Reader<'_>) -> Option<Self> {
        if reader.array()? != [1, 1, 6] {
            return None;
        }
        let _hops = reader.u8()?;
        let xid = reader.array()?;
        let _seconds = reader.u16()?;
        let [flags, _] = reader.array()?;
        let ciaddr = reader.array()?;
        // yiaddr, siaddr, and giaddr.
        reader.take(12)?;
        let chaddr = reader.array()?;
        // The rest of chaddr, sname, and file.
        reader.take(202)?;
        if reader.array()? != MAGIC {
            return None;
        }

        Some(Self {
            kind: 0,
            xid,
            broadcast: flags & 0x80 != 0,
            ciaddr,
            chaddr,
            requested: None,
            server: None,
        })
    }

    fn read_options(&mut self, mut reader: Reader<'_>) -> Result<(), DhcpError> {
        loop {
            let code = reader.u8().ok_or(DhcpError::NoEndOption)?;
            match code {
                OPTION_END => return Ok(()),
                OPTION_PAD => continue,
                _ => {}
            }

            let length = reader.u8().ok_or(DhcpError::OptionLength)?;
            let value = reader
                .take(usize::from(length))
                .ok_or(DhcpError::OptionValue)?;
            match (code, value) {
                (OPTION_MESSAGE_TYPE, &[kind]) => self.kind = kind,
                (OPTION_REQUESTED_ADDRESS, &[a, b, c, d]) => self.requested = Some([a, b, c, d]),
                (OPTION_SERVER_IDENTIFIER, &[a, b, c, d]) => self.server = Some([a, b, c, d]),
                (OPTION_MESSAGE_TYPE | OPTION_REQUESTED_ADDRESS | OPTION_SERVER_IDENTIFIER, _) => {
                    return Err(DhcpError::BadOption(code));
                }
                _ => {}
            }
        }
    }
}

/// The server's answer to a guest's message.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DhcpAnswer {
    Offer,
    Ack,
    Nak,
}

impl DhcpAnswer {
    /// The DHCP message type (option 53).
    fn code(self) -> u8 {
        match self {
            Self::Offer => 2,
            Self::Ack => 5,
            Self::Nak => 6,
        }
    }
}

/// What the server answers to `message` sent from `addresses`, with the log
/// line, or why the message is wrong.
fn decide_dhcp(
    message: &ClientMessage,
    addresses: Addresses,
) -> Result<(DhcpAnswer, String), DhcpError> {
    let Addresses {
        source,
        destination,
    } = addresses;
    let unconfigured = source == UNSPECIFIED_IP;

    match (
        message.kind,
        message.requested,
        message.server,
        message.ciaddr,
    ) {
        (DHCP_DISCOVER, None, None, UNSPECIFIED_IP) if unconfigured => Ok((
            DhcpAnswer::Offer,
            format!("dhcp discover -> offer {}", ip_text(GUEST_IP)),
        )),
        // Selecting: for our offer.
        (DHCP_REQUEST, Some(requested), Some(server), UNSPECIFIED_IP)
            if unconfigured && server == PEER_IP =>
        {
            let (answer, word) = match requested == GUEST_IP {
                true => (DhcpAnswer::Ack, "ack"),
                false => (DhcpAnswer::Nak, "nak"),
            };

            Ok((
                answer,
                format!("dhcp request {} (selecting) -> {word}", ip_text(requested)),
            ))
        }
        // Renewing (unicast to us) or rebinding (broadcast).
        (DHCP_REQUEST, None, None, ciaddr) if source == ciaddr && ciaddr == GUEST_IP => {
            let how = match destination == BROADCAST_IP {
                true => "rebinding",
                false => "renewing",
            };

            Ok((
                DhcpAnswer::Ack,
                format!("dhcp request {} ({how}) -> ack", ip_text(ciaddr)),
            ))
        }
        _ => Err(DhcpError::MessageType(message.kind)),
    }
}

/// The DHCP message the server sends for `answer`.
fn dhcp_reply(message: &ClientMessage, answer: DhcpAnswer) -> Vec<u8> {
    let granted = answer != DhcpAnswer::Nak;
    let lease = LEASE_SECONDS.load(Ordering::Relaxed);

    // BOOTREPLY, Ethernet, hardware address length 6, no hops.
    let mut reply = vec![2, 1, 6, 0];
    reply.extend_from_slice(&message.xid);
    reply.extend_from_slice(&[0, 0]);
    reply.extend_from_slice(&[u8::from(message.broadcast) << 7, 0]);
    reply.extend_from_slice(&message.ciaddr);
    reply.extend_from_slice(&match granted {
        true => GUEST_IP,
        false => UNSPECIFIED_IP,
    });
    reply.extend_from_slice(&PEER_IP);
    reply.extend_from_slice(&UNSPECIFIED_IP);
    reply.extend_from_slice(&message.chaddr);
    // The rest of chaddr, sname, and file.
    reply.resize(236, 0);
    reply.extend_from_slice(&MAGIC);

    push_option(&mut reply, OPTION_MESSAGE_TYPE, &[answer.code()]);
    push_option(&mut reply, OPTION_SERVER_IDENTIFIER, &PEER_IP);
    if granted {
        push_option(&mut reply, OPTION_LEASE_TIME, &lease.to_be_bytes());
        push_option(&mut reply, OPTION_SUBNET_MASK, &[255, 255, 255, 0]);
        push_option(&mut reply, OPTION_ROUTER, &PEER_IP);
        let dns = DNS_SERVER.load(Ordering::Relaxed);
        push_option(&mut reply, OPTION_DNS_SERVER, &dns.to_be_bytes());
    }
    reply.push(OPTION_END);

    reply
}

fn push_option(reply: &mut Vec<u8>, code: u8, value: &[u8]) {
    reply.push(code);
    reply.push(wire_u8(value.len()));
    reply.extend_from_slice(value);
}

fn respond_dhcp(guest_mac: [u8; 6], addresses: Addresses, data: &[u8]) -> Response {
    let message = match ClientMessage::parse(data) {
        Ok(message) => message,
        Err(error) => return Response::bad("dhcp", error),
    };
    if message.chaddr != guest_mac {
        return Response::bad("dhcp", DhcpError::HardwareAddress);
    }
    let (answer, line) = match decide_dhcp(&message, addresses) {
        Ok(decision) => decision,
        Err(error) => return Response::bad("dhcp", error),
    };

    let reply = dhcp_reply(&message, answer);
    let (mac, to) = match message.broadcast || answer == DhcpAnswer::Nak {
        true => (BROADCAST_MAC, BROADCAST_IP),
        false => (guest_mac, GUEST_IP),
    };
    let addresses = Addresses {
        source: PEER_IP,
        destination: to,
    };
    let ports = (DHCP_SERVER_PORT, DHCP_CLIENT_PORT);

    Response {
        replies: vec![ethernet(mac, TYPE_IPV4, &udp(addresses, ports, &reply))],
        lines: vec![line],
        ..Response::default()
    }
}

/// Why a guest's DNS query failed a check.
enum DnsError {
    Header,
    Name,
    Label,
    QuestionType,
}

impl fmt::Display for DnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header => f.write_str("header"),
            Self::Name => f.write_str("name"),
            Self::Label => f.write_str("label"),
            Self::QuestionType => f.write_str("question type"),
        }
    }
}

/// A query's ID and lowercase name, if it is one the server takes: one
/// question, type A, class IN, no compression, nothing else.
fn parse_query(data: &[u8]) -> Result<(u16, String), DnsError> {
    let mut reader = Reader::new(data);
    let header = (|| {
        let id = reader.u16()?;
        let [flags, _] = reader.array()?;
        // One question, nothing else.
        let counts = reader.array::<8>()?;

        (flags & 0x80 == 0 && counts == [0, 1, 0, 0, 0, 0, 0, 0]).then_some(id)
    })();
    let id = header.ok_or(DnsError::Header)?;

    let mut labels = vec![];
    loop {
        let length = reader.u8().ok_or(DnsError::Name)?;
        if length == 0 {
            break;
        }
        let label = reader.take(usize::from(length)).ok_or(DnsError::Label)?;
        labels.push(String::from_utf8_lossy(label).to_lowercase());
    }
    if reader.rest() != [0, 1, 0, 1] {
        return Err(DnsError::QuestionType);
    }

    Ok((id, labels.join(".")))
}

fn wire(name: &str) -> Vec<u8> {
    let mut out = vec![];
    for label in name.split('.') {
        out.push(wire_u8(label.len()));
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);

    out
}

const RECORD_A: u16 = 1;
const RECORD_CNAME: u16 = 5;

/// A DNS resource record of class IN.
struct Record<'a> {
    owner: &'a [u8],
    kind: u16,
    ttl: u32,
    data: &'a [u8],
}

impl Record<'_> {
    fn encode(&self) -> Vec<u8> {
        let mut out = self.owner.to_vec();
        out.extend_from_slice(&self.kind.to_be_bytes());
        out.extend_from_slice(&[0, 1]);
        out.extend_from_slice(&self.ttl.to_be_bytes());
        out.extend_from_slice(&wire_u16(self.data.len()).to_be_bytes());
        out.extend_from_slice(self.data);

        out
    }
}

/// What a DNS response carries besides the question.
struct DnsAnswers<'a> {
    /// The truncation flag.
    truncated: bool,
    /// The error code.
    rcode: u8,
    records: &'a [Vec<u8>],
}

impl DnsAnswers<'_> {
    const NONE: DnsAnswers<'static> = DnsAnswers::with_rcode(0);

    const fn with_rcode(rcode: u8) -> DnsAnswers<'static> {
        DnsAnswers {
            truncated: false,
            rcode,
            records: &[],
        }
    }
}

/// A response to the question `name`.
fn dns_response(id: u16, name: &str, answers: &DnsAnswers<'_>) -> Vec<u8> {
    let mut out = id.to_be_bytes().to_vec();
    out.extend_from_slice(&[
        0x81 | u8::from(answers.truncated) << 1,
        0x80 | answers.rcode,
    ]);
    out.extend_from_slice(&[0, 1]);
    out.extend_from_slice(&wire_u16(answers.records.len()).to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend(wire(name));
    out.extend_from_slice(&[0, 1, 0, 1]);
    for record in answers.records {
        out.extend_from_slice(record);
    }

    out
}

/// A response with the records `records` and no error.
fn dns_records(id: u16, name: &str, records: &[Vec<u8>]) -> Vec<u8> {
    let answers = DnsAnswers {
        truncated: false,
        rcode: 0,
        records,
    };

    dns_response(id, name, &answers)
}

/// The question's name, compressed.
const TO_QUESTION: [u8; 2] = [0xc0, 12];

/// A query datagram from the guest to a DNS server.
struct Query<'a> {
    guest_mac: [u8; 6],
    /// The peer or the far host.
    server: [u8; 4],
    /// The guest's port.
    port: u16,
    data: &'a [u8],
}

/// Answers a query.
fn respond_dns(query: &Query<'_>) -> Response {
    let (id, name) = match parse_query(query.data) {
        Ok(parsed) => parsed,
        Err(error) => return Response::bad("dns", error),
    };
    let (responses, what) = zone_answers(id, &name);

    let from_server = Addresses {
        source: query.server,
        destination: GUEST_IP,
    };
    let ports = (DNS_PORT, query.port);
    let mut replies = vec![];
    for response in &responses {
        let packet = udp(from_server, ports, response);
        replies.push(ethernet(query.guest_mac, TYPE_IPV4, &packet));
    }
    let at = match query.server == PEER_IP {
        true => String::new(),
        false => format!(" (at {})", ip_text(query.server)),
    };

    Response {
        replies,
        lines: vec![format!("dns query {name} -> {what}{at}")],
        ..Response::default()
    }
}

/// The responses the test zone gives for `name`, and what the log says of
/// them.
fn zone_answers(id: u16, name: &str) -> (Vec<Vec<u8>>, String) {
    let a = |address: [u8; 4], ttl: u32| {
        Record {
            owner: &TO_QUESTION,
            kind: RECORD_A,
            ttl,
            data: &address,
        }
        .encode()
    };

    match name {
        "peer.axiom.test" => (
            vec![dns_records(id, name, &[a(PEER_IP, 60)])],
            "10.0.2.2".into(),
        ),
        "far.axiom.test" => (
            vec![dns_records(id, name, &[a(FAR_IP, 60)])],
            "192.0.2.80".into(),
        ),
        "alias.axiom.test" => {
            let target = wire("peer.axiom.test");
            let cname = Record {
                owner: &TO_QUESTION,
                kind: RECORD_CNAME,
                ttl: 300,
                data: &target,
            }
            .encode();
            // The A record's owner points at the CNAME's data.
            let data_at = 12 + wire(name).len() + 4 + 12;
            let owner = [0xc0, wire_u8(data_at)];
            let address = Record {
                owner: &owner,
                kind: RECORD_A,
                ttl: 60,
                data: &PEER_IP,
            }
            .encode();

            (
                vec![dns_records(id, name, &[cname, address])],
                "alias of peer.axiom.test, 10.0.2.2".into(),
            )
        }
        "short.axiom.test" => (
            vec![dns_records(id, name, &[a([10, 0, 2, 30], 1)])],
            "10.0.2.30, ttl 1".into(),
        ),
        "empty.axiom.test" => (
            vec![dns_response(id, name, &DnsAnswers::NONE)],
            "no records".into(),
        ),
        "servfail.axiom.test" => (
            vec![dns_response(id, name, &DnsAnswers::with_rcode(2))],
            "servfail".into(),
        ),
        "truncated.axiom.test" => {
            let answers = DnsAnswers {
                truncated: true,
                ..DnsAnswers::NONE
            };

            (vec![dns_response(id, name, &answers)], "truncated".into())
        }
        "cyclic.axiom.test" => {
            let at = wire_u8(12 + wire(name).len() + 4);
            let looping = Record {
                owner: &[0xc0, at],
                kind: RECORD_A,
                ttl: 60,
                data: &PEER_IP,
            }
            .encode();

            (vec![dns_records(id, name, &[looping])], "cyclic".into())
        }
        "oversized.axiom.test" => {
            let records: Vec<_> = (0..40).map(|i| a([10, 0, 3, i], 60)).collect();
            let response = dns_records(id, name, &records);
            let length = response.len();

            (vec![response], format!("oversized, {length} bytes"))
        }
        "mismatch.axiom.test" => (
            vec![
                dns_records(id.wrapping_add(1), name, &[a([6, 6, 6, 6], 60)]),
                dns_records(id, name, &[a([10, 0, 2, 40], 60)]),
            ],
            "another id, then 10.0.2.40".into(),
        ),
        "silent.axiom.test" => (vec![], "no response".into()),
        _ => (
            vec![dns_response(id, name, &DnsAnswers::with_rcode(3))],
            "nxdomain".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use net_stack::dhcp::{self, Change, Destination};
    use net_stack::dns::{self, Answer, Failure, Name};

    use super::*;
    use crate::ip::{self, Ethernet};

    const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

    fn between(source: [u8; 4], destination: [u8; 4]) -> Addresses {
        Addresses {
            source,
            destination,
        }
    }

    /// The guest's datagram as a frame, as its stack would send it.
    fn from_guest(addresses: Addresses, ports: (u16, u16), data: &[u8]) -> Vec<u8> {
        let packet = ip::guest_ipv4(addresses, PROTOCOL_UDP, &datagram(addresses, ports, data));
        let destination_mac = match addresses.destination {
            [255, 255, 255, 255] => [0xff; 6],
            _ => crate::PEER_MAC,
        };
        let mut frame = destination_mac.to_vec();
        frame.extend_from_slice(&GUEST_MAC);
        frame.extend_from_slice(&TYPE_IPV4.to_be_bytes());
        frame.extend_from_slice(&packet);
        frame
    }

    fn respond(frame: &[u8]) -> Response {
        ip::respond(&Ethernet::parse(frame).unwrap())
    }

    /// The UDP data of a reply frame, after the guest's own UDP parser
    /// accepts its checksum.
    fn data_of(frame: &[u8]) -> &[u8] {
        let packet = &frame[14..];
        let source = packet[12..16].try_into().unwrap();
        let destination = packet[16..20].try_into().unwrap();

        net_stack::udp::parse(source, destination, &packet[20..])
            .expect("the peer's UDP datagram")
            .data
    }

    #[test]
    fn the_guest_client_gets_and_renews_its_lease() {
        let mut client = dhcp::Client::new(GUEST_MAC, 3);
        let mut now = 0;
        let mut step = client.poll(now);
        let mut lines = vec![];
        let lease = loop {
            if let Some(Change::Configured(lease)) = step.change {
                break lease;
            }
            let send = step.send.expect("a message");
            let (source, destination) = match send.to {
                Destination::Broadcast if client.lease().is_none() => ([0; 4], [255; 4]),
                Destination::Broadcast => (GUEST_IP, [255; 4]),
                Destination::Server(server) => (GUEST_IP, server),
            };
            let response = respond(&from_guest(
                between(source, destination),
                (68, 67),
                send.bytes(),
            ));
            lines.extend(response.lines);
            let reply = &response.replies[0];
            now += 1;
            step = client.receive(data_of(reply), now);
        };
        assert_eq!(
            (
                lease.address,
                lease.prefix,
                lease.server,
                lease.router,
                lease.dns,
                lease.seconds
            ),
            (GUEST_IP, 24, PEER_IP, Some(PEER_IP), Some(PEER_IP), 3600)
        );
        assert_eq!(
            lines,
            [
                "dhcp discover -> offer 10.0.2.15",
                "dhcp request 10.0.2.15 (selecting) -> ack"
            ]
        );
        // Renewing at T1: unicast, ACKed.
        let step = client.poll(now + 1800 * 100);
        let send = step.send.expect("a renewal");
        assert_eq!(send.to, Destination::Server(PEER_IP));
        let response = respond(&from_guest(
            between(GUEST_IP, PEER_IP),
            (68, 67),
            send.bytes(),
        ));
        assert_eq!(response.lines, ["dhcp request 10.0.2.15 (renewing) -> ack"]);
        let step = client.receive(data_of(&response.replies[0]), now + 1800 * 100);
        assert!(matches!(step.change, Some(Change::Configured(_))));
        assert_eq!(client.counters().renewals, 1);
    }

    #[test]
    fn bad_dhcp_from_the_guest_is_reported() {
        let mut message = vec![0u8; 240];
        message[..3].copy_from_slice(&[1, 1, 6]);
        message[28..34].copy_from_slice(&GUEST_MAC);
        message[236..240].copy_from_slice(&MAGIC);
        message.extend_from_slice(&[53, 1, 9, 255]);
        let response = respond(&from_guest(between([0; 4], [255; 4]), (68, 67), &message));
        assert!(response.replies.is_empty());
        assert!(
            response.lines[0].starts_with("bad dhcp"),
            "{:?}",
            response.lines
        );
        let mut no_end = message.clone();
        no_end.pop();
        no_end[242] = 1;
        assert!(
            respond(&from_guest(between([0; 4], [255; 4]), (68, 67), &no_end)).lines[0]
                .starts_with("bad dhcp")
        );
        // A bad UDP checksum is caught before anything else.
        let mut frame = from_guest(between([0; 4], [255; 4]), (68, 67), &message);
        let last = frame.len() - 1;
        frame[last] ^= 1;
        assert_eq!(respond(&frame).lines, ["bad udp from the guest: checksum"]);
    }

    /// Looks `name` up against the server; every response it sends, parsed.
    fn lookup(name: &str) -> (Vec<Result<Answer, Failure>>, Vec<String>) {
        lookup_at(PEER_IP, name)
    }

    /// Looks `name` up against the server at `server`.
    fn lookup_at(server: [u8; 4], name: &str) -> (Vec<Result<Answer, Failure>>, Vec<String>) {
        let parsed = Name::parse(name.as_bytes()).unwrap();
        let mut query = [0u8; dns::MAX_MESSAGE];
        let length = dns::write_query(&mut query, 0x5151, &parsed).unwrap();
        let response = respond(&from_guest(
            between(GUEST_IP, server),
            (50000, 53),
            &query[..length],
        ));
        for reply in &response.replies {
            assert_eq!(&reply[26..30], &server, "answered from the server asked");
        }
        let results = response
            .replies
            .iter()
            .map(|reply| dns::parse_response(data_of(reply), 0x5151, &parsed))
            .collect();
        (results, response.lines)
    }

    #[test]
    fn the_far_host_answers_dns_too() {
        let far = Ok(Answer {
            address: FAR_IP,
            ttl: 60,
        });
        assert_eq!(lookup("far.axiom.test").0, [far]);
        let (results, lines) = lookup_at(FAR_IP, "far.axiom.test");
        assert_eq!(results, [far]);
        assert_eq!(
            lines,
            ["dns query far.axiom.test -> 192.0.2.80 (at 192.0.2.80)"]
        );
        // Off the network and not the far host: the router drops it.
        let response = respond(&from_guest(
            between(GUEST_IP, [198, 51, 100, 1]),
            (50000, 53),
            b"x",
        ));
        assert_eq!(response.lines, ["router: nothing at 198.51.100.1, dropped"]);
        assert!(response.replies.is_empty());
    }

    #[test]
    fn the_test_zone_answers_by_name() {
        let address = |a, ttl| Ok(Answer { address: a, ttl });
        for (name, want) in [
            ("peer.axiom.test", vec![address(PEER_IP, 60)]),
            ("PEER.Axiom.Test", vec![address(PEER_IP, 60)]),
            ("alias.axiom.test", vec![address(PEER_IP, 60)]),
            ("short.axiom.test", vec![address([10, 0, 2, 30], 1)]),
            ("empty.axiom.test", vec![Err(Failure::NoAddress)]),
            ("servfail.axiom.test", vec![Err(Failure::ServerFailure)]),
            ("truncated.axiom.test", vec![Err(Failure::Truncated)]),
            ("cyclic.axiom.test", vec![Err(Failure::Malformed)]),
            ("oversized.axiom.test", vec![Err(Failure::Oversized)]),
            (
                "mismatch.axiom.test",
                vec![Err(Failure::Mismatched), address([10, 0, 2, 40], 60)],
            ),
            ("nope.axiom.test", vec![Err(Failure::NotFound)]),
            ("silent.axiom.test", vec![]),
            ("example.com", vec![Err(Failure::NotFound)]),
        ] {
            let (results, lines) = lookup(name);
            assert_eq!(results, want, "{name}");
            assert!(
                lines[0].starts_with(&format!("dns query {} -> ", name.to_lowercase())),
                "{lines:?}"
            );
        }
        // A query from a privileged port, or that is not one, is reported.
        let response = respond(&from_guest(between(GUEST_IP, PEER_IP), (53, 53), b"x"));
        assert!(response.lines[0].starts_with("bad udp"));
        let response = respond(&from_guest(
            between(GUEST_IP, PEER_IP),
            (50000, 53),
            &[0; 12],
        ));
        assert!(response.lines[0].starts_with("bad dns"));
    }
}
