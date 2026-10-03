//! The controlled test peer for Axiom's network cases (M19; ADR 0023).
//!
//! QEMU's `dgram` netdev carries each Ethernet frame as one UDP datagram on
//! 127.0.0.1, so a host process can be the guest's only neighbor: no root,
//! no host network, the same on macOS and Linux.
//!
//! Usage: `netpeer --listen ADDR --guest ADDR --log FILE [--seconds N]`
//!
//! Test frames use the IEEE local-experimental EtherType 0x88B5. The first
//! payload byte is a command:
//! - `B` count(u16 LE) size(u16 LE): send `count` frames of `size` bytes to
//!   the sender, each carrying `b` and its index (u16 LE);
//! - `Q`: log and exit;
//! - anything else (or an empty payload): echo the frame back with the
//!   MAC addresses swapped and a leading `E` turned into `e`.
//!
//! Frames of any other EtherType are counted and ignored. Every action is
//! logged, one line each, for the harness; the peer exits on `Q` or after
//! `--seconds` (default 60), so it never outlives a run.

use std::fs::File;
use std::io::Write;
use std::net::UdpSocket;
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// The peer's own MAC address (locally administered).
pub const PEER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
pub const ETHERTYPE: u16 = 0x88b5;
const MAX_FRAME: usize = 1514;

/// What to do with one received frame.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Reply(Vec<Vec<u8>>),
    Quit,
    Ignore,
}

fn respond(frame: &[u8]) -> Action {
    if frame.len() < 14 || u16::from_be_bytes([frame[12], frame[13]]) != ETHERTYPE {
        return Action::Ignore;
    }
    let guest: [u8; 6] = frame[6..12].try_into().unwrap_or([0; 6]);
    let payload = &frame[14..];
    match payload.first() {
        Some(b'Q') => Action::Quit,
        Some(b'B') if payload.len() >= 5 => {
            let count = u16::from_le_bytes([payload[1], payload[2]]);
            let size =
                usize::from(u16::from_le_bytes([payload[3], payload[4]])).clamp(17, MAX_FRAME);
            let frames = (0..count)
                .map(|index| {
                    let mut out = header(guest);
                    out.push(b'b');
                    out.extend_from_slice(&index.to_le_bytes());
                    out.resize(size, index as u8);
                    out
                })
                .collect();
            Action::Reply(frames)
        }
        _ => {
            let mut out = header(guest);
            out.extend_from_slice(payload);
            if out.get(14) == Some(&b'E') {
                out[14] = b'e';
            }
            Action::Reply(vec![out])
        }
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
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    let usage = "usage: netpeer --listen ADDR --guest ADDR --log FILE [--seconds N]";
    let (listen, guest, log) = match (listen, guest, log) {
        (Some(l), Some(g), Some(f)) => (l, g, f),
        _ => return Err(usage.into()),
    };
    let socket = UdpSocket::bind(&listen).map_err(|e| format!("bind {listen}: {e}"))?;
    let mut log = File::create(&log).map_err(|e| format!("{log}: {e}"))?;
    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut frames_in, mut frames_out, mut other) = (0u64, 0u64, 0u64);
    let mut buffer = [0u8; 65536];
    let _ = writeln!(log, "netpeer: listening");
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let _ = writeln!(log, "netpeer: time limit");
            break;
        }
        socket
            .set_read_timeout(Some(left.min(Duration::from_millis(500))))
            .map_err(|e| e.to_string())?;
        let Ok((length, _)) = socket.recv_from(&mut buffer) else {
            continue;
        };
        frames_in += 1;
        let frame = &buffer[..length];
        match respond(frame) {
            Action::Quit => {
                let _ = writeln!(log, "quit");
                break;
            }
            Action::Ignore => {
                other += 1;
                let _ = writeln!(log, "other {length}");
            }
            Action::Reply(replies) => {
                let kind = match frame.get(14) {
                    Some(b'B') => "burst",
                    _ => "echo",
                };
                let _ = writeln!(log, "{kind} {length} -> {} frames", replies.len());
                for reply in replies {
                    socket
                        .send_to(&reply, &guest)
                        .map_err(|e| format!("send: {e}"))?;
                    frames_out += 1;
                }
            }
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
        let Action::Reply(replies) = respond(&frame(b"Ehello")) else {
            panic!("an echo");
        };
        assert_eq!(replies.len(), 1);
        assert_eq!(&replies[0][..6], &GUEST);
        assert_eq!(&replies[0][6..12], &PEER_MAC);
        assert_eq!(&replies[0][14..], b"ehello");
        let Action::Reply(empty) = respond(&frame(b"")) else {
            panic!("an echo");
        };
        assert_eq!(empty[0].len(), 14);
    }

    #[test]
    fn bursts_number_their_frames() {
        let mut command = vec![b'B'];
        command.extend_from_slice(&3u16.to_le_bytes());
        command.extend_from_slice(&64u16.to_le_bytes());
        let Action::Reply(frames) = respond(&frame(&command)) else {
            panic!("a burst");
        };
        assert_eq!(frames.len(), 3);
        for (index, frame) in frames.iter().enumerate() {
            assert_eq!(frame.len(), 64);
            assert_eq!(&frame[14..17], &[b'b', index as u8, 0]);
        }
    }

    #[test]
    fn quits_and_ignores_other_traffic() {
        assert_eq!(respond(&frame(b"Q")), Action::Quit);
        let mut ipv4 = frame(b"E");
        ipv4[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        assert_eq!(respond(&ipv4), Action::Ignore);
        assert_eq!(respond(&[0; 10]), Action::Ignore);
    }
}
