//! The controlled test peer for Axiom's network cases (M19; ADR 0023).
//!
//! QEMU's `dgram` netdev carries each Ethernet frame as one UDP datagram on
//! 127.0.0.1, so a host process can be the guest's only neighbor: no root,
//! no host network, the same on macOS and Linux.
//!
//! Usage: `netpeer --listen ADDR --guest ADDR --log FILE [--seconds N] [--lease N]
//! [--dns A.B.C.D]`, or `netpeer --write-anchors FILE [--public]`
//!
//! Test frames use the IEEE local-experimental EtherType 0x88B5. The first
//! payload byte is a command:
//! - `B` count(u16 LE) size(u16 LE): send `count` frames of `size` bytes to
//!   the sender, each carrying `b` and its index (u16 LE);
//! - `Q`: log and exit;
//! - anything else (or an empty payload): echo the frame back with the
//!   MAC addresses swapped and a leading `E` turned into `e`.
//!
//! ARP and IPv4 frames go to the peer's IPv4 side (M20, [`ip`]): it is
//! `10.0.2.2`, answers ARP and ICMP echo, checks every guest frame, and
//! runs the commands a guest test sends in echo data. It is also the
//! guest's router, with one host behind it (M26, [`ip::FAR_IP`]). UDP goes
//! to its DHCP and DNS servers (M21, [`services`]); `--lease` sets the
//! DHCP lease, and `--dns` the DNS server it names (the peer, or the far
//! host, which serves DNS too). TCP
//! goes to its endpoint (M22, [`tcp`]), whose ports are scripted; port 80
//! is its HTTP server (M23, [`http`]).
//!
//! Frames of any other EtherType are counted as `other` and ignored, except
//! before the guest's first frame, where they are the firmware's and logged
//! as `before the guest: …` (see [`Peer::handle`]). Every
//! action is logged, one line each, for the harness; the peer exits on a
//! quit command or after `--seconds` (default 60), so it never outlives a
//! run.

use std::fs::File;
use std::io::Write;
use std::net::UdpSocket;
use std::process::ExitCode;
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
        let tcp =
            frame.len() >= 34 && frame[12..14] == ip::TYPE_IPV4.to_be_bytes() && frame[23] == 6;
        let mut response = match tcp {
            true => {
                let guest_mac: [u8; 6] = frame[6..12].try_into().unwrap_or([0; 6]);
                let packet = &frame[14..];
                ip::check_link(frame)
                    .or_else(|| ip::check_header(packet))
                    .or_else(|| ip::forward(packet))
                    .unwrap_or_else(|| self.tcp.respond(guest_mac, packet))
            }
            false => respond(frame),
        };
        if !response.other {
            self.guest_started = true;
        } else if !self.guest_started {
            response.other = false;
            for line in &mut response.lines {
                *line = format!("before the guest: {line}");
            }
        }
        response
    }
}

/// What to do with one received frame.
fn respond(frame: &[u8]) -> Response {
    let ethertype = match frame.get(12..14) {
        Some(&[high, low]) => u16::from_be_bytes([high, low]),
        _ => return other(frame),
    };
    match ethertype {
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
    let source = frame
        .get(6..12)
        .map(|mac| {
            mac.iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join(":")
        })
        .unwrap_or_else(|| "none".to_string());
    Response {
        lines: vec![format!(
            "other {} type {ethertype} from {source}",
            frame.len()
        )],
        other: true,
        ..Response::default()
    }
}

/// The M19 test frames (EtherType 0x88B5).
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
        Some(b'B') if payload.len() >= 5 => {
            let count = u16::from_le_bytes([payload[1], payload[2]]);
            let size =
                usize::from(u16::from_le_bytes([payload[3], payload[4]])).clamp(17, MAX_FRAME);
            let frames: Vec<Vec<u8>> = (0..count)
                .map(|index| {
                    let mut out = header(guest);
                    out.push(b'b');
                    out.extend_from_slice(&index.to_le_bytes());
                    out.resize(size, index as u8);
                    out
                })
                .collect();
            ("burst", frames)
        }
        _ => {
            let mut out = header(guest);
            out.extend_from_slice(payload);
            if out.get(14) == Some(&b'E') {
                out[14] = b'e';
            }
            ("echo", vec![out])
        }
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

fn header(guest: [u8; 6]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAX_FRAME);
    out.extend_from_slice(&guest);
    out.extend_from_slice(&PEER_MAC);
    out.extend_from_slice(&ETHERTYPE.to_be_bytes());
    out
}

fn run(args: &[String]) -> Result<(), String> {
    // Writes the guest's anchors: the test roots (`certs/anchors`, by
    // certs/make.sh), or with `--public` Mozilla's store too (the
    // interactive sessions' volume; ADR 0031).
    if let Some((flag, rest)) = args.split_first()
        && flag == "--write-anchors"
    {
        let (path, public) = match rest {
            [path] => (path, false),
            [path, public] if public == "--public" => (path, true),
            _ => return Err("usage: netpeer --write-anchors FILE [--public]".into()),
        };
        let anchors = tls::anchors_file(public)?;
        return std::fs::write(path, anchors).map_err(|e| format!("{path}: {e}"));
    }
    let mut listen = None;
    let mut guest = None;
    let mut log = None;
    let mut seconds = 60u64;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let value = iter.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--listen" => listen = Some(value.clone()),
            "--guest" => guest = Some(value.clone()),
            "--log" => log = Some(value.clone()),
            "--seconds" => seconds = value.parse().map_err(|_| "bad --seconds".to_string())?,
            "--lease" => services::LEASE_SECONDS.store(
                value.parse().map_err(|_| "bad --lease".to_string())?,
                std::sync::atomic::Ordering::Relaxed,
            ),
            "--dns" => services::DNS_SERVER.store(
                u32::from(
                    value
                        .parse::<std::net::Ipv4Addr>()
                        .map_err(|_| "bad --dns".to_string())?,
                ),
                std::sync::atomic::Ordering::Relaxed,
            ),
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    let usage = "usage: netpeer --listen ADDR --guest ADDR --log FILE [--seconds N] [--lease N] \
                 [--dns A.B.C.D]";
    let (listen, guest, log) = match (listen, guest, log) {
        (Some(l), Some(g), Some(f)) => (l, g, f),
        _ => return Err(usage.into()),
    };
    let socket = UdpSocket::bind(&listen).map_err(|e| format!("bind {listen}: {e}"))?;
    let mut log = File::create(&log).map_err(|e| format!("{log}: {e}"))?;
    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut frames_in, mut frames_out, mut other) = (0u64, 0u64, 0u64);
    let mut buffer = [0u8; 65536];
    let mut peer = Peer::default();
    let _ = writeln!(log, "netpeer: listening");
    let start = Instant::now();
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let _ = writeln!(log, "netpeer: time limit");
            break;
        }
        // Probes of closed guest windows (at least every 500 ms).
        let probes = peer.tcp.persist(start.elapsed().as_millis() as u64);
        for line in &probes.lines {
            let _ = writeln!(log, "{line}");
        }
        for reply in &probes.replies {
            socket
                .send_to(reply, &guest)
                .map_err(|e| format!("send: {e}"))?;
            frames_out += 1;
        }
        socket
            .set_read_timeout(Some(left.min(Duration::from_millis(500))))
            .map_err(|e| e.to_string())?;
        let Ok((length, _)) = socket.recv_from(&mut buffer) else {
            continue;
        };
        frames_in += 1;
        let response = peer.handle(&buffer[..length]);
        for line in &response.lines {
            let _ = writeln!(log, "{line}");
        }
        other += u64::from(response.other);
        for reply in &response.replies {
            socket
                .send_to(reply, &guest)
                .map_err(|e| format!("send: {e}"))?;
            frames_out += 1;
        }
        if response.quit {
            break;
        }
    }
    let _ = writeln!(
        log,
        "netpeer: {frames_in} frames in, {frames_out} out, {other} other"
    );
    Ok(())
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
