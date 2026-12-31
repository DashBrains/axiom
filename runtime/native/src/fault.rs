//! Receiving and answering user faults, foreign starts, and foreign system
//! calls (ADR 0050).

use abi::arch::x86_64::Registers;
use abi::fault::{END_THREAD, FaultAnswer, FaultReport, PASS, RESUME};
use abi::{AxiomError, syscall as numbers};

use crate::{OwnedHandle, address, address_mut, handle_from, raw, syscall};

/// Creates a fault port and returns its unique receiver.
///
/// # Errors
///
/// `OutOfMemory` if the kernel has no room for the object or the handle.
pub fn fault_port_create() -> Result<OwnedHandle, AxiomError> {
    let value = syscall(numbers::FAULT_PORT_CREATE, [0; 5])?;
    handle_from(value).map(OwnedHandle::adopt)
}

/// Binds a port with `WRITE`, or clears the binding with `None`. A missing
/// target means the caller's process. A target handle needs `ADMIN`.
///
/// # Errors
///
/// `InvalidHandle`, `WrongKind`, or `AccessDenied` for a bad handle.
/// `NotFound` if the target ended, `Unsupported` if the target is a foreign
/// process or thread, `PeerClosed` if the port closed, or `AlreadyExists` if
/// the target has a live binding.
pub fn fault_bind(
    target: Option<&OwnedHandle>,
    port: Option<&OwnedHandle>,
) -> Result<(), AxiomError> {
    let target = target
        .map(OwnedHandle::as_handle)
        .transpose()?
        .map_or(0, raw);
    let port = port.map(OwnedHandle::as_handle).transpose()?.map_or(0, raw);
    syscall(numbers::FAULT_BIND, [target, port, 0, 0, 0]).map(|_| ())
}

/// Receives the next report and optionally its saved registers.
///
/// # Errors
///
/// `InvalidHandle`, `WrongKind`, or `AccessDenied` for a bad receiver.
/// `Busy` if no report waits, or `OutOfMemory` if the kernel has no ticket left.
pub fn fault_receive(
    port: &OwnedHandle,
    registers: Option<&mut Registers>,
) -> Result<FaultReport, AxiomError> {
    let mut report = [0; FaultReport::SIZE];
    let mut saved = [0; Registers::SIZE];
    let (pointer, size) = if registers.is_some() {
        (address_mut(&mut saved), Registers::SIZE as u64)
    } else {
        (0, 0)
    };

    syscall(
        numbers::FAULT_RECEIVE,
        [
            raw(port.as_handle()?),
            address_mut(&mut report),
            pointer,
            size,
            0,
        ],
    )?;
    if let Some(registers) = registers {
        *registers = Registers::decode(&saved);
    }
    Ok(FaultReport::decode(&report))
}

/// What to do with a delivered fault.
pub enum FaultAction<'a> {
    /// Resumes the thread, optionally replacing its saved registers.
    Resume(Option<&'a Registers>),
    /// Sends the fault to the next binding outward (native threads only).
    Pass,
    /// Ends this thread (foreign threads only).
    EndThread,
}

/// Answers a delivered report.
///
/// # Errors
///
/// `InvalidHandle`, `WrongKind`, or `AccessDenied` for a bad receiver.
/// `NotFound` if this port has no such ticket, `Unsupported` if the action
/// does not apply to the thread's mode, or `InvalidArgument` if the proposed
/// registers are outside the thread's address limits.
pub fn fault_answer(
    port: &OwnedHandle,
    ticket: u64,
    action: FaultAction<'_>,
) -> Result<(), AxiomError> {
    let (action, registers) = match action {
        FaultAction::Resume(registers) => (RESUME, registers.copied().map(Registers::encode)),
        FaultAction::Pass => (PASS, None),
        FaultAction::EndThread => (END_THREAD, None),
    };
    let answer = FaultAnswer {
        ticket,
        registers: registers.as_ref().map_or(0, |bytes| address(bytes)),
        size: registers.as_ref().map_or(0, |_| Registers::WIRE_SIZE),
        action,
        reserved: 0,
    };
    let bytes = answer.encode();
    syscall(
        numbers::FAULT_ANSWER,
        [raw(port.as_handle()?), address(&bytes), 0, 0, 0],
    )
    .map(|_| ())
}

/// Requests a report from the live foreign thread with this label.
///
/// On success the thread has reported since this request or reports before
/// its next user instruction. The new report satisfies all pending requests.
/// The service coordinates the callers before it answers that report.
///
/// # Errors
///
/// `InvalidHandle`, `WrongKind`, or `AccessDenied` for a bad receiver.
/// `NotFound` if the thread is outside this port, has not started, or
/// ended, or if the port closed.
pub fn fault_stop(port: &OwnedHandle, thread: u64) -> Result<(), AxiomError> {
    syscall(
        numbers::FAULT_STOP,
        [raw(port.as_handle()?), thread, 0, 0, 0],
    )
    .map(|_| ())
}

/// An address in the stopped process named by a fault ticket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultAddress {
    pub ticket: u64,
    pub address: u64,
}

/// Reads 1 to 8,192 bytes from the stopped foreign process of a live ticket.
/// If the call fails, it writes no bytes. Other threads can still write to
/// either buffer while the copy runs.
///
/// # Errors
///
/// `InvalidHandle`, `WrongKind`, or `AccessDenied` for a bad receiver.
/// `InvalidArgument` for a bad length, overflowing range, or unusable local
/// buffer. `NotFound` for a ticket this port no longer holds. `Unsupported`
/// for a native thread. `AccessDenied` for unreadable target memory, and
/// `PageUnavailable` if a page cannot be supplied.
pub fn fault_memory_read(
    port: &OwnedHandle,
    remote: FaultAddress,
    output: &mut [u8],
) -> Result<(), AxiomError> {
    syscall(
        numbers::FAULT_MEMORY_READ,
        [
            raw(port.as_handle()?),
            remote.ticket,
            remote.address,
            address_mut(output),
            output.len() as u64,
        ],
    )
    .map(|_| ())
}

/// Writes 1 to 8,192 bytes to the stopped foreign process of a live ticket.
/// If the call fails, it writes no bytes. Other threads can still write to
/// either buffer while the copy runs.
///
/// # Errors
///
/// As for [`fault_memory_read`], with `AccessDenied` for unwritable target memory.
pub fn fault_memory_write(
    port: &OwnedHandle,
    remote: FaultAddress,
    input: &[u8],
) -> Result<(), AxiomError> {
    syscall(
        numbers::FAULT_MEMORY_WRITE,
        [
            raw(port.as_handle()?),
            remote.ticket,
            remote.address,
            address(input),
            input.len() as u64,
        ],
    )
    .map(|_| ())
}
