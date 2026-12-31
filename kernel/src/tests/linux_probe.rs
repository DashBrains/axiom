//! Runs a source-built Linux probe through the native launcher and service.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::Rights;
use abi::process::Name;

use crate::ipc::{self, Limits};
use crate::objects;
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::tests::checks::Checks;
use crate::tests::hooks::{registrations, resources, warm_up};

pub(super) fn run() {
    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("linux-probe");
    for (mode, launcher, service) in [
        (b"".as_slice(), 0, 0),
        (b"before-handoff", 41, 0),
        (b"during-handoff", 42, 0),
        (b"after-handoff", 43, 0),
        (b"wrong-label", 0, 0),
        (
            b"reject-handoff",
            u64::from(abi::AxiomError::AccessDenied.code()),
            0,
        ),
        (b"worker-lost", 0, 0),
        (b"service-death", 0, 44),
        (b"external-end", 0, 0),
        (b"deadline", 0, 0),
        (b"ledger-broken", 0, 0),
    ] {
        let name = if mode.is_empty() {
            "write and exit release all guest and service resources"
        } else {
            core::str::from_utf8(mode).expect("test name")
        };
        checks.check(name).equals(
            boot_pair(mode),
            (UserReturn::Exited(launcher), UserReturn::Exited(service)),
        );
        assert_eq!(
            (resources(), registrations()),
            (baseline.clone(), 0),
            "{name} resource counts"
        );
    }
    checks.finish();
}

fn boot_pair(mode: &[u8]) -> (UserReturn, UserReturn) {
    let service = loader::boot_program("linux-server").expect("Linux service in initramfs");
    let launcher = loader::boot_program("linux-launcher").expect("Linux launcher in initramfs");
    let boot = objects::boot_handles().expect("boot handles");
    let (service_channel, launcher_channel) = objects::with_objects(|arena, kernel| {
        ipc::open_pair(
            arena,
            kernel,
            Some(Limits {
                bytes: 64,
                handles: 2,
            }),
        )
    })
    .expect("handoff channel");
    let rights = abi::channel::ENDPOINT_RIGHTS;
    let service = process::spawn_named_moving(
        ProgramImage::Elf(service),
        Name::new("linux-server").expect("service name"),
        (
            service_channel,
            &[
                (service_channel, rights),
                (boot.console, Rights::WRITE),
                (boot.root, Rights::READ),
            ],
            mode,
        ),
    )
    .expect("spawn Linux service");
    let launcher = process::spawn_named_moving(
        ProgramImage::Elf(launcher),
        Name::new("linux-launcher").expect("launcher name"),
        (
            launcher_channel,
            &[(launcher_channel, rights), (boot.root, Rights::READ)],
            mode,
        ),
    )
    .expect("spawn Linux launcher");

    process::start(service).expect("start Linux service");
    process::start(launcher).expect("start Linux launcher");
    let launcher_exit = process::wait(launcher).expect("launcher exit");
    let service_exit = process::wait(service).expect("service exit");
    process::close(launcher).expect("close Linux launcher");
    process::close(service).expect("close Linux service");

    (launcher_exit, service_exit)
}
