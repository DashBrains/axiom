//! `test-http`: the HTTP client. The `/bin/fetch` program runs exactly as
//! `usermode` starts it (both boot services running, so it gets the network
//! service in slot 3), against `netpeer`'s HTTP server, on a writable FAT32
//! volume.
//!
//! - **Resources:** a small one to the console; 20,000 bytes (many
//!   segments) and a chunked body saved to `/disk` and read back exactly;
//!   a body that ends with the connection; a file by address, replacing
//!   an existing one.
//! - **Refusals** (each exits 1): 404, a redirect (not followed), a head
//!   over 4 KiB, too many header lines, conflicting lengths (two lengths,
//!   and a length with chunked coding), invalid chunked framing, a body
//!   cut short, a server that never answers (timed out), an `ftp://`
//!   URL, a malformed URL, an unknown host.
//! - **Saving safely:** a failed fetch leaves neither the target nor its
//!   `.part` file, and never changes an existing target.
//! - **Leaks:** every count returns to its baseline once the services
//!   stop. The harness then checks the volume on the host: the saved
//!   files' sizes, and a clean, consistent volume (the saves synced).

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::{AxiomError, Handle, Rights};
use alloc::vec::Vec;

use crate::console;
use crate::objects;
use crate::process::UserReturn;
use crate::process::services::{self, Service};
use crate::process::{self, loader};
use crate::scheduler::{self, clock};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::netclient::{connected, wait_configured};
use crate::tests::proxy::{DATA, Proxy};

use super::low_byte;

const READ: u64 = Rights::READ.bits() as u64;
const RWD: Rights = Rights::READ.union(Rights::WRITE).union(Rights::DUPLICATE);
pub(super) const SMALL: &[u8] = b"hello from netpeer\n";

pub(super) fn big() -> Vec<u8> {
    (0..20_000).map(|i| low_byte(i % 251)).collect()
}

/// Runs `/bin/fetch ARGS` as `usermode` would; returns how it ended and
/// how many ticks it took.
pub(super) fn fetch(args: &str) -> (UserReturn, u64) {
    let started = clock::ticks();
    let child = loader::start_program("fetch", args.as_bytes()).expect("start fetch");
    let deadline = started + 2000;

    let status = loop {
        if let Some(status) = process::try_wait(child).expect("try_wait") {
            break status;
        }
        assert!(clock::ticks() < deadline, "fetch {args} did not finish");
        scheduler::kernel_yield();
    };
    process::close(child).expect("close fetch");

    // Its last line may not end the line.
    console::write_str("\n");

    (status, clock::ticks() - started)
}

pub(super) fn exit(args: &str) -> UserReturn {
    fetch(args).0
}

/// A file's bytes, read through the proxy.
pub(super) fn read_file(p: &mut Proxy, root: Handle, path: &str) -> Result<Vec<u8>, AxiomError> {
    let file = p.open(root, path, READ)?;
    let mut bytes = Vec::new();

    loop {
        let piece = p.read_file(file, DATA, 1024)?;
        if piece.is_empty() {
            break;
        }
        bytes.extend_from_slice(&piece);
    }
    p.close(file)?;

    Ok(bytes)
}

pub(super) fn exists(p: &mut Proxy, root: Handle, path: &str) -> bool {
    match p.open(root, path, READ) {
        Ok(file) => {
            p.close(file).expect("close");
            true
        }
        Err(_) => false,
    }
}

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let mut c = Checks::new("http");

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
    p.mkdir(root, "disk/http").expect("mkdir");

    resources(&mut c, &mut p, root);
    refusals(&mut c, &mut p, root);
    drop(p);

    services::stop(Service::Network).expect("stop");
    services::stop(Service::Counting).expect("stop");

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    c.finish();
}

fn resources(c: &mut Checks, p: &mut Proxy, root: Handle) {
    c.check("a small resource is printed").equals(
        exit("http://peer.axiom.test/small.txt"),
        UserReturn::Exited(0),
    );
    c.check("20,000 bytes are saved to /disk, exactly").equals(
        (
            exit("http://peer.axiom.test/big.bin disk/http/big.bin"),
            read_file(p, root, "disk/http/big.bin").map(|bytes| bytes == big()),
            exists(p, root, "disk/http/big.bin.part"),
        ),
        (UserReturn::Exited(0), Ok(true), false),
    );
    c.check("a chunked body is saved, decoded").equals(
        (
            exit("http://peer.axiom.test/chunked.txt disk/http/chunked.txt"),
            read_file(p, root, "disk/http/chunked.txt"),
        ),
        (
            UserReturn::Exited(0),
            Ok(b"chunked body, in pieces\n".to_vec()),
        ),
    );
    c.check("a body that ends with the connection is printed")
        .equals(
            exit("http://peer.axiom.test/close.txt"),
            UserReturn::Exited(0),
        );
    c.check("a URL with an address works the same, and replaces an existing file")
        .equals(
            (
                exit("http://peer.axiom.test/close.txt disk/http/small.txt"),
                exit("http://10.0.2.2/small.txt disk/http/small.txt"),
                read_file(p, root, "disk/http/small.txt"),
                exists(p, root, "disk/http/small.txt.part"),
            ),
            (
                UserReturn::Exited(0),
                UserReturn::Exited(0),
                Ok(SMALL.to_vec()),
                false,
            ),
        );
}

fn refusals(c: &mut Checks, p: &mut Proxy, root: Handle) {
    c.check("a 404 and a redirect (not followed) fail").equals(
        [
            exit("http://peer.axiom.test/missing"),
            exit("http://peer.axiom.test/redirect"),
        ],
        [UserReturn::Exited(1); 2],
    );
    c.check("oversized heads and conflicting lengths are refused")
        .equals(
            [
                exit("http://peer.axiom.test/huge-header"),
                exit("http://peer.axiom.test/many-headers"),
                exit("http://peer.axiom.test/conflict"),
                exit("http://peer.axiom.test/te-and-length"),
            ],
            [UserReturn::Exited(1); 4],
        );
    c.check("invalid chunked framing is refused, and nothing is saved")
        .equals(
            (
                exit("http://peer.axiom.test/bad-chunk disk/http/bad.txt"),
                exists(p, root, "disk/http/bad.txt"),
                exists(p, root, "disk/http/bad.txt.part"),
            ),
            (UserReturn::Exited(1), false, false),
        );
    c.check("a body cut short fails, and the existing file is unchanged")
        .equals(
            (
                exit("http://peer.axiom.test/short disk/http/small.txt"),
                read_file(p, root, "disk/http/small.txt"),
                exists(p, root, "disk/http/small.txt.part"),
            ),
            (UserReturn::Exited(1), Ok(SMALL.to_vec()), false),
        );

    let (status, ticks) = fetch("http://peer.axiom.test/silent");

    c.check("a server that never answers times out (500 ticks without data)")
        .equals((status, ticks >= 500), (UserReturn::Exited(1), true));

    c.check("another scheme, a malformed URL, and an unknown host fail; no arguments is usage")
        .equals(
            [
                exit("ftp://peer.axiom.test/"),
                exit("http://peer.axiom.test:99999/"),
                exit("http://nope.axiom.test/"),
                exit(""),
            ],
            [
                UserReturn::Exited(1),
                UserReturn::Exited(1),
                UserReturn::Exited(1),
                UserReturn::Exited(2),
            ],
        );
}
