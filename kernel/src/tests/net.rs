//! `test-net`: the network device, from ring 3 through syscall proxies
//! holding the kernel's `NetDevice` handle, against `netpeer` (the harness's
//! controlled peer on QEMU's `dgram` netdev).
//!
//! - **Frames:** the device reports the harness's MAC; echoes of a short, a
//!   minimum, and a full-size frame come back exactly.
//! - **Refusals:** frames under 14 or over 1,514 bytes, bad pointers, wrong
//!   kinds, and missing rights are refused; nothing waiting reads as 0; a
//!   frame larger than the reader's buffer stays.
//! - **Waiting:** `wait_any` returns the device beside a channel, and a
//!   waiter blocked on the device is woken when a frame arrives (polled).
//! - **Backpressure:** a 40-frame burst left unread fills exactly the 16
//!   receive buffers; QEMU holds the rest, and all 40 then arrive in order.
//! - **Faults:** a malformed completion (injected) fails the device (`Io`);
//!   after re-initialization frames flow again.
//! - **Leaks:** every count returns to its baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::channel::FOREVER;
use abi::net::{MAX_FRAME, MIN_FRAME};
use abi::{AxiomError, Handle, Rights, syscall};
use alloc::vec::Vec;

use crate::devices::net;
use crate::objects;
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::Proxy;

use super::low_byte;

/// The MAC the harness gives the device, and `netpeer`'s.
const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const PEER: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
const ETHERTYPE: [u8; 2] = [0x88, 0xb5];
/// Ticks to wait for the peer.
const PATIENCE: u64 = 300;

/// The handles the proxy holds on the device.
#[derive(Clone, Copy)]
struct Handles {
    /// The device, readable and writable.
    dev: Handle,
    /// A directory, which is not a device.
    root: Handle,
    read_only: Handle,
    write_only: Handle,
}

/// A frame to the peer carrying `payload`.
fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = PEER.to_vec();
    out.extend_from_slice(&MAC);
    out.extend_from_slice(&ETHERTYPE);
    out.extend_from_slice(payload);
    out
}

/// What the peer sends back for `sent`: addresses swapped, `E` -> `e`.
fn echo_of(sent: &[u8]) -> Vec<u8> {
    let mut out = MAC.to_vec();
    out.extend_from_slice(&PEER);
    out.extend_from_slice(&sent[12..]);

    if out.get(14) == Some(&b'E') {
        out[14] = b'e';
    }

    out
}

/// Waits (in `wait_any`) for a frame, then reads it.
fn next_frame(p: &mut Proxy, device: Handle) -> Vec<u8> {
    assert_eq!(p.wait_any(&[device], PATIENCE), Ok(0), "a frame arrives");
    p.net_receive(device, MAX_FRAME).expect("receive")
}

pub(super) fn run() {
    let device = objects::net_device().expect("a network device is bound");
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let mut c = Checks::new("net");

    {
        let rights = Rights::READ | Rights::WRITE;
        let (mut p, handles) = Proxy::new(&[
            (device, rights),
            (boot.root, rights),
            (device, Rights::READ),
            (device, Rights::WRITE),
        ]);
        let handles = Handles {
            dev: handles[0],
            root: handles[1],
            read_only: handles[2],
            write_only: handles[3],
        };

        frames(&mut c, &mut p, handles);
        rights_checks(&mut c, &mut p, handles);
        backpressure(&mut c, &mut p, handles.dev);
        faults(&mut c, &mut p, handles.dev);

        // Tell the peer it is done.
        p.net_send(handles.dev, &frame(b"Q")).expect("quit");
    }

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    c.finish();
}

fn frames(c: &mut Checks, p: &mut Proxy, handles: Handles) {
    let Handles { dev, root, .. } = handles;

    c.check("the device has the harness's MAC")
        .equals(p.net_info(dev).map(|info| info.mac), Ok(MAC));

    for (name, payload) in [
        ("a short frame is echoed exactly", {
            let mut payload = b"E".to_vec();
            payload.extend((0..45u8).collect::<Vec<_>>());
            payload
        }),
        ("a minimum frame (header only) is echoed", Vec::new()),
        ("a full-size frame is echoed exactly", {
            let mut payload = b"E".to_vec();
            payload.extend((0..MAX_FRAME - MIN_FRAME - 1).map(low_byte));
            payload
        }),
    ] {
        let sent = frame(&payload);
        p.net_send(dev, &sent).expect("send");
        c.check(name).equals(next_frame(p, dev), echo_of(&sent));
    }

    c.check("nothing waiting reads as 0").equals(
        p.net_receive(dev, MAX_FRAME).map(|frame| frame.len()),
        Ok(0),
    );
    c.check("a frame under 14 bytes is refused").equals(
        p.net_send(dev, &[0; MIN_FRAME - 1]),
        Err(AxiomError::InvalidArgument),
    );
    c.check("so is one over 1,514").equals(
        p.net_send(dev, &[0; MAX_FRAME + 1]),
        Err(AxiomError::InvalidArgument),
    );
    c.check("and one outside the user window").equals(
        p.call(syscall::NET_SEND, [raw(dev), 0x1000, 60, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.check("a directory handle is WrongKind")
        .equals(p.net_send(root, &frame(b"E")), Err(AxiomError::WrongKind));

    let read_only = p.duplicate(dev, Rights::READ);

    // The handle was granted without DUPLICATE: no reduced copy to make.
    c.check("the delegated handle cannot be passed on")
        .equals(read_only.map(|_| ()), Err(AxiomError::AccessDenied));

    let sent = frame(b"E-stays-queued-until-the-buffer-fits");
    p.net_send(dev, &sent).expect("send");
    assert_eq!(p.wait_any(&[dev], PATIENCE), Ok(0));
    c.check("a frame larger than the buffer is refused").equals(
        p.net_receive(dev, 20).map(|_| ()),
        Err(AxiomError::InvalidArgument),
    );
    c.check("and stays")
        .equals(p.net_receive(dev, MAX_FRAME), Ok(echo_of(&sent)));

    // The device beside a channel in one wait.
    let (a, b) = p.channel().expect("channel");
    let sent = frame(b"E-beside-a-channel");
    p.net_send(dev, &sent).expect("send");
    c.check("wait_any returns the device beside a channel")
        .equals(p.wait_any(&[b, dev], PATIENCE), Ok(1));

    p.net_receive(dev, MAX_FRAME).expect("drain");
    p.send(a, b"m", &[]).expect("message");
    c.check("and the channel when it is the one ready")
        .equals(p.wait_any(&[b, dev], PATIENCE), Ok(0));

    p.receive(b, 8, 0).expect("drain");
    c.check("with nothing ready it times out")
        .equals(p.wait_any(&[b, dev], 3), Err(AxiomError::TimedOut));
    p.close(a).expect("close");
    p.close(b).expect("close");

    // A waiter blocked on the device; another process makes the peer answer.
    let (mut p2, h2) = Proxy::new(&[(
        objects::net_device().expect("device"),
        Rights::READ | Rights::WRITE,
    )]);

    let args = p.wait_any_args(&[dev], FOREVER);
    p.post(syscall::WAIT_ANY, args);
    let deadline = clock::ticks() + PATIENCE;
    while !matches!(
        scheduler::state(p.slot()),
        ThreadState::Blocked(Block::Message { .. })
    ) {
        assert!(clock::ticks() < deadline, "never blocked");
        scheduler::kernel_yield();
    }

    let sent = frame(b"E-from-another-process");
    p2.net_send(h2[0], &sent).expect("send");
    c.check("a waiter blocked on the device wakes when a frame arrives")
        .equals(p.finish(), Ok(0));
    c.check("and reads it")
        .equals(p.net_receive(dev, MAX_FRAME), Ok(echo_of(&sent)));

    drop(p2);
}

fn rights_checks(c: &mut Checks, p: &mut Proxy, handles: Handles) {
    let Handles {
        read_only,
        write_only,
        ..
    } = handles;

    c.check("net_send needs WRITE").equals(
        p.net_send(read_only, &frame(b"E")),
        Err(AxiomError::AccessDenied),
    );
    c.check("net_receive needs READ").equals(
        p.net_receive(write_only, MAX_FRAME).map(|_| ()),
        Err(AxiomError::AccessDenied),
    );
    c.check("and so do net_info and wait_any").equals(
        (
            p.net_info(write_only).map(|_| ()),
            p.wait_any(&[write_only], 0),
        ),
        (Err(AxiomError::AccessDenied), Err(AxiomError::AccessDenied)),
    );
}

fn backpressure(c: &mut Checks, p: &mut Proxy, dev: Handle) {
    let mut command = b"B".to_vec();
    command.extend_from_slice(&40u16.to_le_bytes());
    command.extend_from_slice(&64u16.to_le_bytes());
    p.net_send(dev, &frame(&command)).expect("burst request");

    let deadline = clock::ticks() + PATIENCE;
    while net::pending() < virtio_net::RX_BUFFERS {
        assert!(
            clock::ticks() < deadline,
            "the burst never filled the buffers"
        );
        scheduler::kernel_yield();
    }

    // Give the peer time to send the rest; nothing is read meanwhile.
    let settle = clock::ticks() + 20;
    while clock::ticks() < settle {
        scheduler::kernel_yield();
    }

    c.check("an unread burst fills exactly the 16 receive buffers")
        .equals(net::pending(), virtio_net::RX_BUFFERS);

    let mut order = Vec::new();
    for _ in 0..40 {
        let frame = next_frame(p, dev);
        assert_eq!((frame.len(), frame[14]), (64, b'b'));
        order.push(u16::from_le_bytes([frame[15], frame[16]]));
    }

    c.check("the device held the rest: all 40 arrive, in order")
        .equals(order, (0..40).collect::<Vec<_>>());
    c.check("and none was dropped")
        .equals(net::info().map(|info| info.stats.dropped), Some(0));
}

fn faults(c: &mut Checks, p: &mut Proxy, dev: Handle) {
    net::inject(virtio_net::Fault::BogusReceive);

    c.check("a malformed completion fails the device").equals(
        p.net_receive(dev, MAX_FRAME).map(|_| ()),
        Err(AxiomError::Io),
    );
    c.check("sending fails too until it is re-initialized")
        .equals(p.net_send(dev, &frame(b"E")), Err(AxiomError::Io));
    c.check("the device counts the violation").equals(
        net::info().map(|info| (info.failed, info.stats.malformed)),
        Some((true, 1)),
    );

    net::reinitialize().expect("reinitialize");
    let sent = frame(b"E-after-the-reset");
    p.net_send(dev, &sent).expect("send");
    c.check("after re-initialization frames flow again")
        .equals(next_frame(p, dev), echo_of(&sent));
}

fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}
