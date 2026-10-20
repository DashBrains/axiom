//! Boot services (M18, ADR 0021): long-lived user-space services the kernel
//! starts with its shell, and the one way an unrelated program reaches
//! them.
//!
//! - **Start:** for each service, `start` creates a channel in the kernel's
//!   table, spawns its program holding one end, and keeps the other: the
//!   service's *connect endpoint*. The services are `wcd` (counting, M18)
//!   and `netd` (the network service, M20, only with a network device).
//! - **Reach:** `usermode` grants the connect endpoints in
//!   `abi::process::SERVICES_SLOT` and `NETWORK_SLOT` (`WRITE` and
//!   `DUPLICATE`), and `sh` passes them on. A client creates a channel of
//!   its own and sends one end to a connect endpoint; the service serves it
//!   there. Each service has its own slot, so authority to reach it is
//!   granted separately; there is no broker or naming service (ADR 0024).
//! - **End:** the kernel shell polls `reap`. A service that exited or
//!   faulted is reported and closed, which destroys its endpoints, so its
//!   clients see `PeerClosed` instead of waiting forever. Nothing restarts
//!   it.
//!
//! A service is a user process like any other: it holds a ring-0 stack
//! slot and its pages while it runs.

use abi::{AxiomError, Handle, Rights};
use spin::Mutex;

use crate::arch::ring3::UserReturn;
use crate::console;
use crate::ipc;
use crate::objects;
use crate::process::loader::{self, LoadError};
use crate::process::{self, ProgramImage};

/// The boot services, in the order they start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service {
    /// `wcd`, the counting service (M18), reached through
    /// `abi::process::SERVICES_SLOT`.
    Counting,
    /// `netd`, the network service (M20, ADR 0024), reached through
    /// `abi::process::NETWORK_SLOT`. It also holds the network device, so
    /// it starts only when one is bound.
    Network,
}

impl Service {
    pub(crate) const ALL: [Self; 2] = [Self::Counting, Self::Network];

    /// The `/bin` program.
    pub(crate) const fn program(self) -> &'static str {
        match self {
            Self::Counting => "wcd",
            Self::Network => "netd",
        }
    }

    const fn index(self) -> usize {
        self as usize
    }

    /// Whether what the service needs is there (the network service needs
    /// a network device).
    pub(crate) fn available(self) -> bool {
        match self {
            Self::Counting => true,
            Self::Network => objects::net_device().is_some(),
        }
    }
}

struct Running {
    process: Handle,
    connect: Handle,
}

static RUNNING: Mutex<[Option<Running>; Service::ALL.len()]> = Mutex::new([None, None]);

/// Starts `service`, once. `Ok(false)` if it is already running.
///
/// Its grants: slot 0, its end of the connect channel (`READ` and
/// `WRITE`); for the network service, slot 1, the network device (`READ`
/// and `WRITE`, without `DUPLICATE`, so it cannot pass the device on).
pub(crate) fn start(service: Service) -> Result<bool, LoadError> {
    if RUNNING.lock()[service.index()].is_some() {
        return Ok(false);
    }
    let device = match service {
        Service::Counting => None,
        Service::Network => {
            Some(objects::net_device().ok_or(LoadError::Map(AxiomError::NotFound))?)
        }
    };
    let image = loader::program_image(service.program())?;
    let (connect, end) = ipc::kernel_pair().map_err(LoadError::Map)?;
    let rights = Rights::READ | Rights::WRITE;
    let mut grants = [(end, rights), (end, rights)];
    let count = match device {
        Some(device) => {
            grants[1] = (device, rights);
            2
        }
        None => 1,
    };
    let spawned = process::spawn_with_args(
        ProgramImage::Elf(&image),
        grants.get(..count).unwrap_or(&[]),
        b"",
    );
    // The service holds its own reference now (or the spawn failed).
    let _ = objects::close_kernel_handle(end);
    let started = spawned.and_then(|process| match process::start(process) {
        Ok(()) => Ok(process),
        Err(error) => {
            let _ = process::close(process);
            Err(LoadError::Map(error))
        }
    });
    match started {
        Ok(process) => {
            RUNNING.lock()[service.index()] = Some(Running { process, connect });
            Ok(true)
        }
        Err(error) => {
            let _ = objects::close_kernel_handle(connect);
            Err(error)
        }
    }
}

/// The service's connect endpoint, while it runs.
pub(crate) fn connect(service: Service) -> Option<Handle> {
    RUNNING.lock()[service.index()]
        .as_ref()
        .map(|running| running.connect)
}

/// Reports and closes every service that has ended.
/// Lock order: `RUNNING`, then `OBJECTS` (inside `try_wait`).
pub(crate) fn reap() {
    for service in Service::ALL {
        let (running, ended) = {
            let mut guard = RUNNING.lock();
            let slot = &mut guard[service.index()];
            let ended = match slot
                .as_ref()
                .map(|running| process::try_wait(running.process))
            {
                Some(Ok(Some(result))) => result,
                _ => continue,
            };
            let Some(running) = slot.take() else {
                continue;
            };
            (running, ended)
        };
        report_end(service, running, ended);
    }
}

fn report_end(service: Service, running: Running, ended: UserReturn) {
    console::write_fmt(format_args!(
        "\nservices: {} ended: {ended:?}\n",
        service.program()
    ));
    // Destroying it destroys its endpoints: clients see `PeerClosed`.
    for handle in [running.connect, running.process] {
        if let Err(error) = objects::close_kernel_handle(handle) {
            console::write_fmt(format_args!("services: close failed: {error:?}\n"));
        }
    }
}

/// Stops a service (test kernels): closing its process handle destroys
/// it, and its endpoints with it.
#[cfg(feature = "qemu-test")]
pub(crate) fn stop(service: Service) -> Result<(), AxiomError> {
    let running = RUNNING.lock()[service.index()]
        .take()
        .ok_or(AxiomError::NotFound)?;
    objects::close_kernel_handle(running.connect)?;
    process::close(running.process)
}

/// The service's process handle (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn process(service: Service) -> Option<Handle> {
    RUNNING.lock()[service.index()]
        .as_ref()
        .map(|running| running.process)
}
