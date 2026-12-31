//! Boot services: long-lived user-space services the kernel starts with its
//! shell, and the one way an unrelated program reaches them.
//!
//! - **Start:** for each service, `start` creates a channel in the kernel's
//!   table, spawns its program holding one end, and keeps the other: the
//!   service's *connect endpoint*. The services are `wcd` (counting) and
//!   `netd` (the network service, only with a network device).
//! - **Reach:** `usermode` grants the connect endpoints in
//!   `abi::process::SERVICES_SLOT` and `NETWORK_SLOT` (`WRITE`, `DUPLICATE`,
//!   and `TRANSFER`), and `sh` passes them on. A client creates a channel of
//!   its own and sends one end to a connect endpoint; the service serves it
//!   there. Each service has its own slot, so authority to reach it is
//!   granted separately; there is no broker or naming service (ADR 0024).
//! - **End:** the kernel shell polls `reap`. A service that exited or
//!   faulted is reported and closed, which destroys its endpoints, so its
//!   clients see `PeerClosed` instead of waiting forever. Nothing restarts
//!   it.
//!
//! A service is a user process like any other: it holds a kernel stack
//! slot and its pages while it runs.

use abi::process::Name;
use abi::{AxiomError, Handle, Rights};

use crate::console;
use crate::ipc;
use crate::objects;
use crate::process::UserReturn;
use crate::process::loader::{self, LoadError};
use crate::process::{self, GrantSource, NewProcess, ProgramImage};
use crate::synchronization::{Lock, LockName};

// HELLO has a two-byte ID, one operation byte and four version bytes.
const HELLO_BYTES: u32 = 7;

/// The boot services, in the order they start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service {
    /// `wcd`, the counting service, reached through
    /// `abi::process::SERVICES_SLOT`.
    Counting,
    /// `netd`, the network service, reached through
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

/// Each service's running instance, if it has one.
struct RunningServices {
    counting: Option<Running>,
    network: Option<Running>,
}

impl RunningServices {
    fn entry(&mut self, service: Service) -> &mut Option<Running> {
        match service {
            Service::Counting => &mut self.counting,
            Service::Network => &mut self.network,
        }
    }
}

static RUNNING: Lock<RunningServices> = Lock::new(
    LockName::Services,
    RunningServices {
        counting: None,
        network: None,
    },
);

/// Starts `service`, once. `Ok(false)` if it is already running.
///
/// Its grants: slot 0, its end of the connect channel (`READ` and
/// `WRITE`); for the network service, slot 1, the network device (`READ`
/// and `WRITE`, without `DUPLICATE`, so it cannot pass the device on).
pub(crate) fn start(service: Service) -> Result<bool, LoadError> {
    if RUNNING.lock().entry(service).is_some() {
        return Ok(false);
    }

    let device = match service {
        Service::Counting => None,
        Service::Network => {
            Some(objects::net_device().ok_or(LoadError::Map(AxiomError::NotFound))?)
        }
    };
    let image = loader::program_image(service.program())?;
    let name = Name::new(service.program())?;
    let (connect, end) = ipc::service_pair(HELLO_BYTES).map_err(LoadError::Map)?;

    let rights = Rights::READ | Rights::WRITE;
    let image = ProgramImage::Elf(&image);
    let source = GrantSource::BootService { reader: end };
    let spawn = |grants| {
        process::spawn_kernel(NewProcess {
            image,
            args: b"",
            source,
            grants,
            name,
        })
    };
    let spawned = match device {
        Some(device) => spawn(&[(end, rights), (device, rights)]),
        None => spawn(&[(end, rights)]),
    };
    if spawned.is_err() {
        // Creation may have failed before it moved the reader.
        process::close_quietly(end);
    }

    match spawned.and_then(process::start_owned) {
        Ok(process) => {
            *RUNNING.lock().entry(service) = Some(Running { process, connect });
            Ok(true)
        }
        Err(error) => {
            process::close_quietly(connect);
            Err(error)
        }
    }
}

/// The service's connect endpoint, while it runs.
pub(crate) fn connect(service: Service) -> Option<Handle> {
    let mut running = RUNNING.lock();
    let running = running.entry(service).as_ref()?;
    Some(running.connect)
}

/// Reports and closes every service that has ended.
pub(crate) fn reap() {
    for service in Service::ALL {
        if let Some((running, ended)) = take_ended(service) {
            report_end(service, running, ended);
        }
    }
}

/// Removes `service` from the running set if its process has finished.
/// Lock order: `RUNNING`, then `OBJECTS` (inside `try_wait`).
fn take_ended(service: Service) -> Option<(Running, UserReturn)> {
    let mut running_services = RUNNING.lock();
    let entry = running_services.entry(service);
    let running = entry.as_ref()?;
    let Ok(Some(ended)) = process::try_wait(running.process) else {
        return None;
    };

    entry.take().map(|running| (running, ended))
}

fn end_text<R>(
    service: Service,
    ended: UserReturn,
    output: impl FnOnce(core::fmt::Arguments<'_>) -> R,
) -> R {
    output(format_args!(
        "\nservices: {} ended: {ended:?}\n",
        service.program()
    ))
}

#[cfg(feature = "test-services")]
pub(crate) fn check_fault_log_width() {
    let ended = UserReturn::Fault(super::UserFault::for_log_test());
    for service in Service::ALL {
        assert!(end_text(service, ended, console::fits_for_test));
    }
}

fn report_end(service: Service, running: Running, ended: UserReturn) {
    end_text(service, ended, console::log);
    // The reaper has withdrawn the ended process's channel rights.
    for handle in [running.connect, running.process] {
        if let Err(error) = objects::close_kernel_handle(handle) {
            console::log(format_args!("services: close failed: {error:?}\n"));
        }
    }
}

/// Stops a service from the kernel thread (test kernels). Closing its last
/// process handle marks it and waits for the reaper to finish.
#[cfg(feature = "qemu-test")]
pub(crate) fn stop(service: Service) -> Result<(), AxiomError> {
    let running = RUNNING
        .lock()
        .entry(service)
        .take()
        .ok_or(AxiomError::NotFound)?;
    objects::close_kernel_handle(running.connect)?;
    process::close(running.process)
}

/// The service's process handle (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn process(service: Service) -> Option<Handle> {
    let mut running = RUNNING.lock();
    let running = running.entry(service).as_ref()?;
    Some(running.process)
}
