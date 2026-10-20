//! The controlled test peer for Axiom's network cases.
//!
//! QEMU's `dgram` netdev carries each Ethernet frame as one UDP datagram on
//! 127.0.0.1, so a host process can be the guest's only neighbor: no root,
//! no host network, the same on macOS and Linux.
//!
//! Usage:
//! - `netpeer --listen ADDR --guest ADDR --log FILE [--seconds N] [--lease N]
//!   [--dns A.B.C.D]` runs the peer;
//! - `netpeer --quit ADDR` sends a running peer at ADDR the quit frame and
//!   exits;
//! - `netpeer --write-anchors FILE [--public]` writes the guest's trust
//!   anchors.
//!
//! Test frames use the IEEE local-experimental EtherType 0x88B5. The first
//! payload byte is a command:
//! - `B` count(u16 LE) size(u16 LE): send `count` frames of `size` bytes to
//!   the sender, each carrying `b` and its index (u16 LE);
//! - `Q`: log and exit;
//! - anything else (or an empty payload): echo the frame back with the
//!   MAC addresses swapped and a leading `E` turned into `e`.
//!
//! ARP and IPv4 frames go to the peer's IPv4 side ([`ip`]): it is
//! `10.0.2.2`, answers ARP and ICMP echo, checks every guest frame, and
//! runs the commands a guest test sends in echo data. It is also the
//! guest's router, with one host behind it ([`ip::FAR_IP`]). UDP goes to
//! its DHCP and DNS servers ([`services`]); `--lease` sets the DHCP lease,
//! and `--dns` the DNS server it names (the peer, or the far host, which
//! serves DNS too). TCP goes to its endpoint ([`tcp`]), whose ports are
//! scripted; port 80 is its HTTP server ([`http`]).
//!
//! Frames of any other EtherType are counted as `other` and ignored, except
//! before the guest's first frame, where they are the firmware's and logged
//! as `before the guest: …` (see [`Peer::handle`]). Every action is logged,
//! one line each, for the harness; the peer exits on a quit command or after
//! `--seconds` (default 60), so it never outlives a run.

use std::fs::File;
use std::io::Write;
use std::net::{Ipv4Addr, UdpSocket};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ip::Response;

mod http;
mod ip;
mod services;
mod tcp;
mod tls;

/// The peer's own MAC address (locally administered).
pub const PEER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
pub const ETHERTYPE: u16 = 0x88b5;
const MAX_FRAME: usize = 1514;

/// The source address of the quit frame `--quit` sends; the peer does not
/// look at senders.
const QUIT_SENDER: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];

/// How long the receive loop waits for a frame before it probes the guest's
/// closed windows again.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

const USAGE: &str = "usage: netpeer --listen ADDR --guest ADDR --log FILE [--seconds N] \
                     [--lease N] [--dns A.B.C.D]\n       \
                     netpeer --quit ADDR\n       \
                     netpeer --write-anchors FILE [--public]";

/// The peer's state across frames.
#[derive(Default)]
struct Peer {
    /// Whether the guest kernel has sent a frame the peer speaks.
    guest_started: bool,
    /// The TCP endpoint, which keeps connections across frames.
    tcp: tcp::Endpoint,
}

impl Peer {
    /// Handles one frame. Frames of other EtherTypes that arrive before the
    /// guest's first frame come from the firmware, which may run its own
    /// network stack on the NIC (Ubuntu's OVMF sends IPv6 neighbor
    /// solicitations); the kernel resets the device before it sends
    /// anything, and the link keeps frames in order. They are logged as
    /// `before the guest: …` and not counted as `other`.
    fn handle(&mut self, frame: &[u8]) -> Response {
        let mut response = if is_tcp(frame) {
            self.handle_tcp(frame)
        } else {
            respond(frame)
        };

        if !response.other {
            self.guest_started = true;
            return response;
        }
        if !self.guest_started {
            response.other = false;
            for line in &mut response.lines {
                *line = format!("before the guest: {line}");
            }
        }

        response
    }

    fn handle_tcp(&mut self, frame: &[u8]) -> Response {
        let guest_mac: [u8; 6] = frame[6..12].try_into().unwrap_or([0; 6]);
        let packet = &frame[14..];

        ip::check_link(frame)
            .or_else(|| ip::check_header(packet))
            .or_else(|| ip::forward(packet))
            .unwrap_or_else(|| self.tcp.respond(guest_mac, packet))
    }
}

/// Whether `frame` is long enough to hold an Ethernet, IPv4, and TCP header
/// and carries TCP in IPv4.
fn is_tcp(frame: &[u8]) -> bool {
    frame.len() >= 34 && frame[12..14] == ip::TYPE_IPV4.to_be_bytes() && frame[23] == 6
}

/// What to do with one received frame.
fn respond(frame: &[u8]) -> Response {
    let Some(&[high, low]) = frame.get(12..14) else {
        return other(frame);
    };

    match u16::from_be_bytes([high, low]) {
        ETHERTYPE => test_frame(frame),
        ip::TYPE_ARP | ip::TYPE_IPV4 => ip::respond(frame),
        _ => other(frame),
    }
}

/// A frame the peer does not speak, logged with what identifies its
/// sender: `other LEN type TTTT from MAC`.
fn other(frame: &[u8]) -> Response {
    let ethertype = match frame.get(12..14) {
        Some(&[high, low]) => format!("{:04x}", u16::from_be_bytes([high, low])),
        _ => "none".to_string(),
    };
    let source = match frame.get(6..12) {
        Some(mac) => format_mac(mac),
        None => "none".to_string(),
    };

    Response {
        lines: vec![format!(
            "other {} type {ethertype} from {source}",
            frame.len()
        )],
        other: true,
        ..Response::default()
    }
}

fn format_mac(mac: &[u8]) -> String {
    let mut text = String::new();
    for (index, byte) in mac.iter().enumerate() {
        if index > 0 {
            text.push(':');
        }
        text.push_str(&format!("{byte:02x}"));
    }

    text
}

/// The test frames (EtherType 0x88B5).
fn test_frame(frame: &[u8]) -> Response {
    let guest: [u8; 6] = frame[6..12].try_into().unwrap_or([0; 6]);
    let payload = &frame[14..];

    let (kind, replies) = match payload.first() {
        Some(b'Q') => {
            return Response {
                lines: vec!["quit".to_string()],
                quit: true,
                ..Response::default()
            };
        }
        Some(b'B') if payload.len() >= 5 => ("burst", burst(guest, payload)),
        _ => ("echo", vec![echo(guest, payload)]),
    };

    Response {
        lines: vec![format!(
            "{kind} {} -> {} frames",
            frame.len(),
            replies.len()
        )],
        replies,
        ..Response::default()
    }
}

/// The frames a burst command asks for: `B` count(u16 LE) size(u16 LE).
fn burst(guest: [u8; 6], command: &[u8]) -> Vec<Vec<u8>> {
    let count = u16::from_le_bytes([command[1], command[2]]);
    let size = usize::from(u16::from_le_bytes([command[3], command[4]])).clamp(17, MAX_FRAME);

    let mut frames = Vec::new();
    for index in 0..count {
        let mut out = header(guest);
        out.push(b'b');
        out.extend_from_slice(&index.to_le_bytes());
        out.resize(size, index as u8);
        frames.push(out);
    }

    frames
}

fn echo(guest: [u8; 6], payload: &[u8]) -> Vec<u8> {
    let mut out = header(guest);
    out.extend_from_slice(payload);
    if out.get(14) == Some(&b'E') {
        out[14] = b'e';
    }

    out
}

/// The Ethernet header of a test frame from the peer to `guest`.
fn header(guest: [u8; 6]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAX_FRAME);
    out.extend_from_slice(&guest);
    out.extend_from_slice(&PEER_MAC);
    out.extend_from_slice(&ETHERTYPE.to_be_bytes());

    out
}

/// The frame that makes a peer log `quit` and exit.
fn quit_frame() -> Vec<u8> {
    let mut out = PEER_MAC.to_vec();
    out.extend_from_slice(&QUIT_SENDER);
    out.extend_from_slice(&ETHERTYPE.to_be_bytes());
    out.push(b'Q');

    out
}

/// What the command line asks for.
enum Command {
    WriteAnchors { path: String, public: bool },
    Quit { peer: String },
    Serve(Options),
}

/// The settings of a running peer.
struct Options {
    listen: String,
    guest: String,
    log: String,
    seconds: u64,
    lease: Option<u32>,
    dns: Option<Ipv4Addr>,
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    match args {
        [flag, path] if flag == "--write-anchors" => {
            return Ok(Command::WriteAnchors {
                path: path.clone(),
                public: false,
            });
        }
        [flag, path, public] if flag == "--write-anchors" && public == "--public" => {
            return Ok(Command::WriteAnchors {
                path: path.clone(),
                public: true,
            });
        }
        [flag, ..] if flag == "--write-anchors" => {
            return Err("usage: netpeer --write-anchors FILE [--public]".into());
        }
        [flag, peer] if flag == "--quit" => {
            return Ok(Command::Quit { peer: peer.clone() });
        }
        _ => {}
    }

    parse_options(args).map(Command::Serve)
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut listen = None;
    let mut guest = None;
    let mut log = None;
    let mut seconds = 60u64;
    let mut lease = None;
    let mut dns = None;

    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let value = iter.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--listen" => listen = Some(value.clone()),
            "--guest" => guest = Some(value.clone()),
            "--log" => log = Some(value.clone()),
            "--seconds" => seconds = value.parse().map_err(|_| "bad --seconds".to_string())?,
            "--lease" => lease = Some(value.parse().map_err(|_| "bad --lease".to_string())?),
            "--dns" => dns = Some(value.parse().map_err(|_| "bad --dns".to_string())?),
            _ => return Err(format!("unknown flag {flag}")),
        }
    }

    let (Some(listen), Some(guest), Some(log)) = (listen, guest, log) else {
        return Err(USAGE.into());
    };

    Ok(Options {
        listen,
        guest,
        log,
        seconds,
        lease,
        dns,
    })
}

/// Writes the guest's anchors: the test roots (`certs/anchors`, made by
/// `certs/make.sh`), or with `public` Mozilla's store too (the interactive
/// sessions' volume).
fn write_anchors(path: &str, public: bool) -> Result<(), String> {
    let anchors = tls::anchors_file(public)?;

    std::fs::write(path, anchors).map_err(|e| format!("{path}: {e}"))
}

/// Sends the quit frame to the peer at `peer`. If that peer has already
/// exited, the datagram goes nowhere, which is fine.
fn send_quit(peer: &str) -> Result<(), String> {
    let socket = UdpSocket::bind("127.0.0.1:0").map_err(|e| format!("bind: {e}"))?;

    socket
        .send_to(&quit_frame(), peer)
        .map_err(|e| format!("send to {peer}: {e}"))?;

    Ok(())
}

/// Counts of the frames a run handled.
#[derive(Default)]
struct Totals {
    frames_in: u64,
    frames_out: u64,
    other: u64,
}

/// A running peer: its socket, its log, and where the guest listens.
struct Session {
    socket: UdpSocket,
    guest: String,
    log: File,
    totals: Totals,
}

impl Session {
    /// Appends `lines` to the log. A log that cannot be written must not
    /// stop the peer from answering, so write errors are dropped.
    fn log_lines(&mut self, lines: &[String]) {
        for line in lines {
            writeln!(self.log, "{line}").ok();
        }
    }

    fn send_replies(&mut self, replies: &[Vec<u8>]) -> Result<(), String> {
        for reply in replies {
            self.socket
                .send_to(reply, &self.guest)
                .map_err(|e| format!("send: {e}"))?;
            self.totals.frames_out += 1;
        }

        Ok(())
    }
}

/// Runs the peer until a quit command or the time limit.
fn serve(options: Options) -> Result<(), String> {
    if let Some(lease) = options.lease {
        services::LEASE_SECONDS.store(lease, Ordering::Relaxed);
    }
    if let Some(dns) = options.dns {
        services::DNS_SERVER.store(u32::from(dns), Ordering::Relaxed);
    }

    let listen = &options.listen;
    let socket = UdpSocket::bind(listen).map_err(|e| format!("bind {listen}: {e}"))?;
    let log = File::create(&options.log).map_err(|e| format!("{}: {e}", options.log))?;
    let mut session = Session {
        socket,
        guest: options.guest,
        log,
        totals: Totals::default(),
    };
    session.log_lines(&["netpeer: listening".to_string()]);

    receive_until_done(&mut session, options.seconds)?;

    let totals = &session.totals;
    let summary = format!(
        "netpeer: {} frames in, {} out, {} other",
        totals.frames_in, totals.frames_out, totals.other
    );
    session.log_lines(&[summary]);

    Ok(())
}

/// The receive loop: handles each frame the guest sends, and probes closed
/// guest windows between frames.
fn receive_until_done(session: &mut Session, seconds: u64) -> Result<(), String> {
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut peer = Peer::default();
    let mut buffer = [0u8; 65536];

    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            session.log_lines(&["netpeer: time limit".to_string()]);
            return Ok(());
        }

        let probes = peer.tcp.persist(start.elapsed().as_millis() as u64);
        session.log_lines(&probes.lines);
        session.send_replies(&probes.replies)?;

        session
            .socket
            .set_read_timeout(Some(left.min(POLL_INTERVAL)))
            .map_err(|e| e.to_string())?;
        let Ok((length, _)) = session.socket.recv_from(&mut buffer) else {
            continue;
        };

        session.totals.frames_in += 1;
        let response = peer.handle(&buffer[..length]);
        session.log_lines(&response.lines);
        session.totals.other += u64::from(response.other);
        session.send_replies(&response.replies)?;

        if response.quit {
            return Ok(());
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    match parse_args(args)? {
        Command::WriteAnchors { path, public } => write_anchors(&path, public),
        Command::Quit { peer } => send_quit(&peer),
        Command::Serve(options) => serve(options),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("netpeer: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

    fn frame(payload: &[u8]) -> Vec<u8> {
        let mut out = PEER_MAC.to_vec();
        out.extend_from_slice(&GUEST);
        out.extend_from_slice(&ETHERTYPE.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn echoes_swap_addresses_and_mark_the_reply() {
        let response = respond(&frame(b"Ehello"));
        assert_eq!(response.lines, ["echo 20 -> 1 frames"]);
        let replies = response.replies;
        assert_eq!(replies.len(), 1);
        assert_eq!(&replies[0][..6], &GUEST);
        assert_eq!(&replies[0][6..12], &PEER_MAC);
        assert_eq!(&replies[0][14..], b"ehello");
        assert_eq!(respond(&frame(b"")).replies[0].len(), 14);
    }

    #[test]
    fn bursts_number_their_frames() {
        let mut command = vec![b'B'];
        command.extend_from_slice(&3u16.to_le_bytes());
        command.extend_from_slice(&64u16.to_le_bytes());
        let response = respond(&frame(&command));
        assert_eq!(response.lines, ["burst 19 -> 3 frames"]);
        assert_eq!(response.replies.len(), 3);
        for (index, frame) in response.replies.iter().enumerate() {
            assert_eq!(frame.len(), 64);
            assert_eq!(&frame[14..17], &[b'b', index as u8, 0]);
        }
    }

    #[test]
    fn quits_and_counts_other_traffic() {
        let quit = respond(&frame(b"Q"));
        assert!(quit.quit && quit.replies.is_empty());
        let mut ipv6 = frame(b"E");
        ipv6[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
        for other in [ipv6, vec![0; 10]] {
            let response = respond(&other);
            assert!(response.other && response.replies.is_empty());
            assert!(response.lines[0].starts_with(&format!("other {} type ", other.len())));
        }
    }

    #[test]
    fn the_quit_frame_makes_the_peer_quit() {
        let response = Peer::default().handle(&quit_frame());
        assert_eq!(response.lines, ["quit"]);
        assert!(response.quit && !response.other && response.replies.is_empty());
    }

    #[test]
    fn quit_sends_the_quit_frame_to_the_peer_address() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let address = peer.local_addr().unwrap().to_string();

        let command = parse_args(&["--quit".to_string(), address]);
        let Ok(Command::Quit { peer: target }) = command else {
            panic!("--quit ADDR is not the quit command");
        };
        send_quit(&target).unwrap();

        let mut buffer = [0u8; 64];
        let (length, _) = peer.recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], &quit_frame()[..]);
    }

    #[test]
    fn the_command_line_is_checked() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert!(matches!(
            parse_args(&args(&["--write-anchors", "f", "--public"])),
            Ok(Command::WriteAnchors { public: true, .. })
        ));
        assert!(parse_args(&args(&["--write-anchors"])).is_err());
        assert!(parse_args(&args(&["--quit"])).is_err());
        assert!(parse_args(&args(&["--listen", "a", "--guest", "b"])).is_err());
        assert!(parse_args(&args(&["--bogus", "x"])).is_err());
        assert!(matches!(
            parse_args(&args(&["--listen", "a", "--guest", "b", "--log", "c"])),
            Ok(Command::Serve(_))
        ));
    }

    #[test]
    fn foreign_frames_before_the_guest_are_the_firmware() {
        let mut peer = Peer::default();
        let mut ipv6 = frame(b"E");
        ipv6[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
        let early = peer.handle(&ipv6);
        assert!(!early.other);
        assert!(early.lines[0].starts_with("before the guest: other "));
        assert!(!peer.handle(&frame(b"E")).other);
        let late = peer.handle(&ipv6);
        assert!(late.other && late.lines[0].starts_with("other "));
    }

    fn from_guest(ethertype: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = PEER_MAC.to_vec();
        out.extend_from_slice(&GUEST);
        out.extend_from_slice(&ethertype.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn guest_ping(data: &[u8]) -> Vec<u8> {
        let mut packet = ip::ipv4(ip::GUEST_IP, ip::PEER_IP, 1, &ip::echo(8, 0x4e00, 1, data));
        // As the guest sends it: "don't fragment".
        packet[6] = 0x40;
        packet[10..12].copy_from_slice(&[0, 0]);
        let sum = ip::checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());
        from_guest(ip::TYPE_IPV4, &packet)
    }

    #[test]
    fn arp_is_answered_for_the_peer_only() {
        let request = |target| {
            from_guest(
                ip::TYPE_ARP,
                &ip::arp(1, (GUEST, ip::GUEST_IP), ([0; 6], target)),
            )
        };
        let response = respond(&request(ip::PEER_IP));
        assert_eq!(
            response.lines,
            ["arp request for 10.0.2.2 from 10.0.2.15: replied"]
        );
        assert_eq!(
            response.replies,
            [ip::ethernet(
                GUEST,
                ip::TYPE_ARP,
                &ip::arp(2, (PEER_MAC, ip::PEER_IP), (GUEST, ip::GUEST_IP))
            )]
        );
        let silent = respond(&request([10, 0, 2, 3]));
        assert_eq!(
            silent.lines,
            ["arp request for 10.0.2.3 from 10.0.2.15: no answer"]
        );
        assert!(silent.replies.is_empty());
    }

    fn guest_ping_to(destination: [u8; 4], data: &[u8]) -> Vec<u8> {
        let mut frame = guest_ping(data);
        let packet = &mut frame[14..];
        packet[16..20].copy_from_slice(&destination);
        packet[10..12].copy_from_slice(&[0, 0]);
        let sum = ip::checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());
        frame
    }

    #[test]
    fn the_router_reaches_the_far_host_and_drops_the_rest() {
        let response = respond(&guest_ping_to(ip::FAR_IP, b"far"));
        assert_eq!(
            response.lines,
            ["icmp echo request to 192.0.2.80 seq 1 len 3: replied"]
        );
        let reply = &response.replies[0];
        assert_eq!((&reply[..6], &reply[6..12]), (&GUEST[..], &PEER_MAC[..]));
        assert_eq!(&reply[26..34], &[ip::FAR_IP, ip::GUEST_IP].concat()[..]);
        assert_eq!(&reply[34..], &ip::echo(0, 0x4e00, 1, b"far")[..]);
        let dropped = respond(&guest_ping_to([198, 51, 100, 1], b"x"));
        assert_eq!(dropped.lines, ["router: nothing at 198.51.100.1, dropped"]);
        assert!(dropped.replies.is_empty());
    }

    #[test]
    fn frames_the_guest_misroutes_are_reported() {
        // An on-link address that is not the peer, sent to the router.
        let on_link = respond(&guest_ping_to([10, 0, 2, 3], b"x"));
        assert_eq!(
            on_link.lines,
            ["bad ipv4 from the guest: on-link 10.0.2.3 sent to the router"]
        );
        // IPv4 to any MAC but the router's (or the limited broadcast's).
        let mut elsewhere = guest_ping(b"x");
        elsewhere[..6].copy_from_slice(&[2, 0, 0, 0, 0, 0x99]);
        assert_eq!(
            respond(&elsewhere).lines,
            ["bad ipv4 from the guest: to MAC 02:00:00:00:00:99"]
        );
        let mut broadcast = guest_ping(b"x");
        broadcast[..6].copy_from_slice(&[0xff; 6]);
        assert!(respond(&broadcast).lines[0].starts_with("bad ipv4 from the guest: to MAC"));
        // TCP takes another path (`Peer::handle`): checked there too.
        let mut tcp = elsewhere.clone();
        tcp[23] = 6;
        tcp[24..26].copy_from_slice(&[0, 0]);
        let sum = ip::checksum(&tcp[14..34]);
        tcp[24..26].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(
            Peer::default().handle(&tcp).lines,
            ["bad ipv4 from the guest: to MAC 02:00:00:00:00:99"]
        );
        // ARP for an off-link address: the guest should ask for the router.
        let request = from_guest(
            ip::TYPE_ARP,
            &ip::arp(1, (GUEST, ip::GUEST_IP), ([0; 6], ip::FAR_IP)),
        );
        assert_eq!(
            respond(&request).lines,
            ["bad arp from the guest: request for off-link 192.0.2.80"]
        );
        assert!(respond(&request).replies.is_empty());
    }

    #[test]
    fn echo_requests_are_checked_and_answered() {
        let response = respond(&guest_ping(b"abc"));
        assert_eq!(response.lines, ["icmp echo request seq 1 len 3: replied"]);
        let reply = &response.replies[0];
        assert_eq!(&reply[..6], &GUEST);
        assert_eq!(ip::checksum(&reply[14..34]), 0);
        assert_eq!(&reply[34..], &ip::echo(0, 0x4e00, 1, b"abc")[..]);
        // A bad checksum from the guest is reported, not answered.
        let mut bad = guest_ping(b"abc");
        bad[25] ^= 1;
        let response = respond(&bad);
        assert!(response.replies.is_empty());
        assert!(
            response.lines[0].starts_with("bad ipv4"),
            "{:?}",
            response.lines
        );
        assert!(respond(&guest_ping(b"axiom:silent")).replies.is_empty());
        let quit = respond(&guest_ping(b"axiom:quit"));
        assert!(quit.quit && quit.replies.len() == 1);
    }

    #[test]
    fn commands_send_their_frames_before_the_reply() {
        let malformed = respond(&guest_ping(b"axiom:malformed"));
        assert_eq!(malformed.replies.len(), 15);
        assert_eq!(malformed.lines[0], "malformed: 14 frames");
        let ping_me = respond(&guest_ping(b"axiom:ping-me"));
        assert_eq!(ping_me.replies.len(), 3);
        assert_eq!(&ping_me.replies[0][..6], &[0xff; 6]);
        assert_eq!(ping_me.replies[1].len(), 60);
        // The guest's answer to the peer's request is recognized.
        let mut answer = ip::ipv4(
            ip::GUEST_IP,
            ip::PEER_IP,
            1,
            &ip::echo(0, ip::PEER_IDENT, 1, b"from the peer"),
        );
        answer[6] = 0x40;
        answer[10..12].copy_from_slice(&[0, 0]);
        let sum = ip::checksum(&answer[..20]);
        answer[10..12].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(
            respond(&from_guest(ip::TYPE_IPV4, &answer)).lines,
            ["icmp echo reply from 10.0.2.15 seq 1 len 13: ok"]
        );
    }

    /// Each malformed frame has exactly one defect: undone, it is a valid
    /// echo request to the guest.
    #[test]
    fn malformed_frames_differ_from_valid_ones_by_one_defect() {
        let frames = ip::malformed(GUEST);
        assert_eq!(frames.len(), 14);
        for (index, frame) in frames.iter().enumerate() {
            let seq = 900 + index as u16;
            let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
            let destination = &frame[..6];
            let defects =
                usize::from(destination != GUEST) + usize::from(ethertype != ip::TYPE_IPV4);
            if ethertype == ip::TYPE_ARP {
                assert_eq!(frame[18], 8, "the ARP hardware length");
                continue;
            }
            let packet = &frame[14..];
            if defects > 0 || packet.len() < 20 {
                assert!(defects == 1 || packet.len() == 10, "frame {index}");
                continue;
            }
            assert_ne!(
                *packet,
                ip::ipv4(
                    ip::PEER_IP,
                    ip::GUEST_IP,
                    1,
                    &ip::echo(8, ip::BAD_IDENT, seq, b"malformed")
                )[..],
                "frame {index} has a defect"
            );
        }
    }
}
