//! `test-https`: HTTPS in `fetch`, run as `usermode` runs it, against
//! `netpeer`'s TLS server, on a writable FAT32 volume that holds the trust
//! anchors (`/disk/etc/anchors`). The harness pins the clock to
//! 2024-02-29 12:00:00 UTC and boots this image twice: `https` on a CPU
//! with RDRAND, `https-2` on one without.
//!
//! - **Boot 1:**
//!   - a small resource; 20,000 bytes saved to `/disk` and read back
//!     exactly; by address; through an intermediate CA; a body ended by
//!     the close, after `close_notify`;
//!   - the other algorithms: an RSA chain (RSA-PSS in the handshake, and
//!     20,000 bytes saved), a P-384 chain, and a deep chain of five
//!     certificates mixing them (three intermediates and an unused one);
//!   - refused, each exit 1: another name, expired, not yet valid, an
//!     unknown issuer, a bad signature, a leaf acting as a CA, a TLS 1.2
//!     downgrade, and a close-delimited body cut without `close_notify` (a
//!     framed one is complete without it); bad RSA and P-384 signatures,
//!     and six certificates; a refused save leaves no file and no `.part`;
//!   - fail-closed: with the clock hidden, or `random` failing, HTTPS
//!     refuses before connecting, while HTTP still works;
//!   - every count back at its baseline.
//! - **Boot 2, no RDRAND:** HTTPS refuses (no entropy source); HTTP works.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::Rights;

use crate::console::println;
use crate::devices::{entropy, wall_clock};
use crate::objects;
use crate::process::UserReturn;
use crate::process::services::{self, Service};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::http::{SMALL, big, exists, exit, read_file};
use crate::tests::netclient::{connected, wait_configured};
use crate::tests::proxy::Proxy;

const RWD: Rights = Rights::READ.union(Rights::WRITE).union(Rights::DUPLICATE);
const OK: UserReturn = UserReturn::Exited(0);
const FAILED: UserReturn = UserReturn::Exited(1);

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let present = entropy::present();
    let mut c = Checks::new("https");

    c.check("the boot services start (fetch gets the network service in slot 3)")
        .equals(
            (
                services::start(Service::Counting).map_err(|_| ()),
                services::start(Service::Network).map_err(|_| ()),
            ),
            (Ok(true), Ok(true)),
        );

    {
        let entry = services::connect(Service::Network).expect("connect endpoint");
        let (mut net, handles) =
            Proxy::for_version(abi::version::CURRENT, &[(entry, Rights::WRITE)]);
        let ch = connected(&mut net, handles[0]).expect("connect");
        wait_configured(&mut net, ch);
        net.close(ch).expect("close");
    }

    let (mut p, handles) = Proxy::new(&[(boot.root, RWD)]);
    let root = handles[0];

    if present {
        p.mkdir(root, "disk/https").expect("mkdir");
        served(&mut c, &mut p, root);
        refused(&mut c, &mut p, root);
        fail_closed(&mut c);
    } else {
        c.check("without RDRAND, HTTPS refuses before connecting, and HTTP still works")
            .equals(
                [
                    exit("https://peer.axiom.test/small.txt"),
                    exit("http://peer.axiom.test/small.txt"),
                ],
                [FAILED, OK],
            );
    }
    drop(p);

    services::stop(Service::Network).expect("stop");
    services::stop(Service::Counting).expect("stop");

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);

    println!(
        "test https: {} checks passed ({})",
        c.passed(),
        if present {
            crate::arch::entropy::SOURCE_NAME
        } else {
            crate::arch::entropy::MISSING_SOURCE_NAME
        }
    );
}

fn served(c: &mut Checks, p: &mut Proxy, root: abi::Handle) {
    c.check("a small resource over TLS 1.3")
        .equals(exit("https://peer.axiom.test/small.txt"), OK);
    c.check("20,000 bytes are saved to /disk over TLS, exactly")
        .equals(
            (
                exit("https://peer.axiom.test/big.bin disk/https/big.bin"),
                read_file(p, root, "disk/https/big.bin").map(|bytes| bytes == big()),
                exists(p, root, "disk/https/big.bin.part"),
            ),
            (OK, Ok(true), false),
        );
    c.check("by address, and through an intermediate CA")
        .equals(
            (
                exit("https://10.0.2.2/small.txt disk/https/small.txt"),
                read_file(p, root, "disk/https/small.txt"),
                exit("https://peer.axiom.test:4438/small.txt"),
            ),
            (OK, Ok(SMALL.to_vec()), OK),
        );
    c.check("a body ended by the close, after close_notify")
        .equals(exit("https://peer.axiom.test/close.txt"), OK);
    c.check("RSA (PSS in the handshake; 20,000 bytes saved), P-384, and a deep chain of five")
        .equals(
            (
                exit("https://peer.axiom.test:4440/big.bin disk/https/rsa.bin"),
                read_file(p, root, "disk/https/rsa.bin").map(|bytes| bytes == big()),
                exit("https://peer.axiom.test:4442/small.txt"),
                exit("https://peer.axiom.test:4444/small.txt"),
            ),
            (OK, Ok(true), OK, OK),
        );
}

fn refused(c: &mut Checks, p: &mut Proxy, root: abi::Handle) {
    c.check("another name, expired, not yet valid, and an unknown issuer are refused")
        .equals(
            [
                exit("https://peer.axiom.test:4431/small.txt"),
                exit("https://peer.axiom.test:4432/small.txt"),
                exit("https://peer.axiom.test:4433/small.txt"),
                exit("https://peer.axiom.test:4434/small.txt"),
            ],
            [FAILED; 4],
        );
    c.check("a bad signature, a leaf acting as a CA, and a TLS 1.2 downgrade are refused")
        .equals(
            [
                exit("https://peer.axiom.test:4435/small.txt"),
                exit("https://peer.axiom.test:4436/small.txt"),
                exit("https://peer.axiom.test:4437/small.txt"),
            ],
            [FAILED; 3],
        );
    c.check("bad RSA and P-384 signatures, and six certificates, are refused")
        .equals(
            [
                exit("https://peer.axiom.test:4441/small.txt"),
                exit("https://peer.axiom.test:4443/small.txt"),
                exit("https://peer.axiom.test:4445/small.txt"),
            ],
            [FAILED; 3],
        );
    c.check("a refused save leaves no file and no .part")
        .equals(
            (
                exit("https://peer.axiom.test:4432/small.txt disk/https/refused.txt"),
                exists(p, root, "disk/https/refused.txt"),
                exists(p, root, "disk/https/refused.txt.part"),
            ),
            (FAILED, false, false),
        );
    c.check(
        "without close_notify, a body ended by the close is refused, and a framed one is complete",
    )
    .equals(
        [
            exit("https://peer.axiom.test:4439/close.txt"),
            exit("https://peer.axiom.test:4439/small.txt"),
        ],
        [FAILED, OK],
    );
}

/// HTTPS refuses before connecting without a clock or random bytes.
fn fail_closed(c: &mut Checks) {
    wall_clock::HIDDEN.store(true, core::sync::atomic::Ordering::Release);
    let without_clock = [
        exit("https://peer.axiom.test/small.txt"),
        exit("http://peer.axiom.test/small.txt"),
    ];
    wall_clock::HIDDEN.store(false, core::sync::atomic::Ordering::Release);

    c.check("with the clock hidden, HTTPS refuses, and HTTP still works")
        .equals(without_clock, [FAILED, OK]);

    // Every attempt at fetch's first draw fails: `random` is Busy.
    entropy::fail_next(crate::arch::entropy::ATTEMPTS_PER_WORD);
    let without_random = exit("https://peer.axiom.test/small.txt");
    entropy::fail_next(0);
    c.check("with random failing, HTTPS refuses before connecting")
        .equals(without_random, FAILED);
}
