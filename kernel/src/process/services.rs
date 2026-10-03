//! Boot services (M18, ADR 0021): long-lived user-space services the kernel
//! starts with its shell, and the one way an unrelated program reaches
//! them.
//!
//! - **Start:** `start` creates a channel in the kernel's table, spawns
//!   `/bin/wcd` (the counting service) holding one end, and keeps the other:
//!   the *connect endpoint*.
//! - **Reach:** `usermode` grants the connect endpoint in
//!   `abi::process::SERVICES_SLOT` (`WRITE` and `DUPLICATE`), and `sh` passes
//!   it on. A client creates a channel of its own and sends one end to the
//!   connect endpoint; the service serves it there. No naming service.
//! - **End:** the kernel shell polls `reap`. A service that exited or
//!   faulted is reported and closed, which destroys its endpoints, so its
//!   clients see `PeerClosed` instead of waiting forever. Nothing restarts
//!   it.
//!
//! The service is a user process like any other: it holds a ring-0 stack
//! slot and its pages while it runs.

use abi::{Handle, Rights};
use spin::Mutex;

use crate::arch::ring3::UserReturn;
use crate::console;
use crate::ipc;
use crate::objects;
use crate::process::loader::{self, LoadError};
use crate::process::{self, ProgramImage};

/// The program started at boot.
pub const SERVICE: &str = "wcd";

struct Running {
    process: Handle,
    connect: Handle,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

/// Starts the boot service, once. `Ok(false)` if it is already running.
pub fn start() -> Result<bool, LoadError> {
    if RUNNING.lock().is_some() {
        return Ok(false);
    }
    let image = loader::program_image(SERVICE)?;
    let (connect, end) = ipc::kernel_pair().map_err(LoadError::Map)?;
    let spawned = process::spawn_with_args(
        ProgramImage::Elf(&image),
        &[(end, Rights::READ | Rights::WRITE)],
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
            *RUNNING.lock() = Some(Running { process, connect });
            Ok(true)
        }
        Err(error) => {
            let _ = objects::close_kernel_handle(connect);
            Err(error)
        }
    }
}

/// The connect endpoint, while the service runs.
pub fn connect() -> Option<Handle> {
    RUNNING.lock().as_ref().map(|running| running.connect)
}

/// Reports and closes a service that has ended. Returns how it ended.
/// Lock order: `RUNNING`, then `OBJECTS` (inside `try_wait`).
pub fn reap() -> Option<UserReturn> {
    let (running, ended) = {
        let mut guard = RUNNING.lock();
        let ended = match guard
            .as_ref()
            .map(|running| process::try_wait(running.process))
        {
            Some(Ok(Some(result))) => result,
            _ => return None,
        };
        (guard.take()?, ended)
    };
    console::write_fmt(format_args!("\nservices: {SERVICE} ended: {ended:?}\n"));
    // Destroying it destroys its endpoints: clients see `PeerClosed`.
    for handle in [running.connect, running.process] {
        if let Err(error) = objects::close_kernel_handle(handle) {
            console::write_fmt(format_args!("services: close failed: {error:?}\n"));
        }
    }
    Some(ended)
}

/// Stops the boot service (test kernels): closing its process handle
/// destroys it, and its endpoints with it.
#[cfg(feature = "qemu-test")]
pub fn stop() -> Result<(), abi::AxiomError> {
    let running = RUNNING.lock().take().ok_or(abi::AxiomError::NotFound)?;
    objects::close_kernel_handle(running.connect)?;
    process::close(running.process)
}

/// The service's process handle (test kernels).
#[cfg(feature = "qemu-test")]
pub fn process() -> Option<Handle> {
    RUNNING.lock().as_ref().map(|running| running.process)
}
