//! Test-image entry point for the owned Linux probe.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;
use linux_core::Errno;
use linux_core::calls::{
    AbortReason, CallContext, CallOutcome, GuestConfig, GuestState, LinuxCall, dispatch_syscall,
};
use linux_core::files::{CaptureSinks, FixtureTree};
use linux_core::guest_memory::{GuestCopyError, GuestMemory};
use linux_core::lifecycle::{EndCause, ExitStatus, FaultSource, GuestOutcome, TransportFailure};
use linux_core::memory::{GuestAddr, MemoryLedger, VmEffect, VmExecError, VmExecutor};
use linux_probe_fixture::{
    Capture, FAULT_PROBE_ENTRY, REPEATS, Terminal, check_image, ledger, read_performance_probe,
    read_program, read_register_probe, read_stop_probe, recipe, tree,
};
use linux_server::{GuestAccess, Handler, RunOptions, serve};
use user_runtime::abi::channel::ENDPOINT_RIGHTS;
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{
    Deadline, MessageTransfer, OwnedHandle, Start, WaitSet, channel_create, channel_send,
    object_wait, write_all,
};

mod probe;
mod stops;

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.handle(1) else {
        return 2;
    };
    match run_probe(start, console) {
        Ok(()) => 0,
        Err(error) => u64::from(error.code()),
    }
}

fn run_probe(start: &Start, console: Handle) -> Result<(), AxiomError> {
    let launcher = OwnedHandle::adopt(start.handle(0).ok_or(AxiomError::InvalidHandle)?);
    let root = OwnedHandle::adopt(start.handle(2).ok_or(AxiomError::InvalidHandle)?);
    let mode = start.arg_bytes();
    let sync = OwnedHandle::adopt(start.handle(3).ok_or(AxiomError::InvalidHandle)?);
    if mode == b"repeat" {
        for _ in 0..REPEATS {
            let (service, mut next) = channel_create(64, 8)?;
            channel_send(
                &launcher,
                b"run",
                &mut [MessageTransfer::Move(&mut next, ENDPOINT_RIGHTS)],
            )?;
            serve_probe(service, &root, (console, None, mode))?;
            signal(sync.as_handle()?, b"ok")?;
            await_signal(sync.as_handle()?, b"go")?;
        }
        return Ok(());
    }
    serve_probe(launcher, &root, (console, Some(sync), mode))
}

fn serve_probe(
    launcher: OwnedHandle,
    root: &OwnedHandle,
    (console, sync, mode): (Handle, Option<OwnedHandle>, &'static [u8]),
) -> Result<(), AxiomError> {
    let image = match mode {
        b"fs-base" => read_register_probe(root)?,
        b"performance-uid" => read_performance_probe(root)?,
        mode if mode.starts_with(b"stop-") => read_stop_probe(root)?,
        _ => read_program(root)?,
    };
    let files = tree(&recipe().map_err(|_| AxiomError::InvalidImage)?, &image)?;
    let state = GuestState::new(GuestConfig::new(files.initial_cwd()))
        .map_err(|_| AxiomError::OutOfMemory)?;
    let stdout_capacity = if mode == b"performance-uid" {
        192 * 1024
    } else {
        16_384
    };
    let output = Capture::new(CaptureSinks::new(stdout_capacity, 16_384));
    let sync = sync.map(Arc::new);
    let fill = if mode == b"setup-error" {
        // Leave handles free, but deny the control wait set its entries.
        Some((WaitSet::new(1024)?, WaitSet::new(1024)?))
    } else {
        None
    };
    let handler = Probe {
        mode,
        image,
        files,
        state,
        output: output.clone(),
        ledger: None,
        sync: sync.clone(),
    };
    let duration = if matches!(mode, b"deadline" | b"call-deadline") {
        Duration::from_secs(1)
    } else if mode == b"stop-held-deadline" {
        Duration::from_secs(3)
    } else if matches!(mode, b"stop-batch" | b"performance-uid") {
        Duration::from_secs(45)
    } else {
        Duration::from_secs(10)
    };
    let deadline = if matches!(mode, b"expired-deadline" | b"stop-before-handoff") {
        Deadline::PASSED
    } else {
        Deadline::after(duration)
    };
    if mode == b"stop-batch" {
        let status = ExitStatus::new(37);
        if serve(launcher, handler, RunOptions { deadline })? != GuestOutcome::Exited(status) {
            return Err(AxiomError::InvalidArgument);
        }
        return output.emit_batch(console);
    }
    if mode.starts_with(b"stop-") {
        return stops::run(launcher, handler, (mode, sync, deadline));
    }
    let result = serve(launcher, handler, RunOptions { deadline });
    if mode == b"guest-fault"
        && matches!(
            result,
            Ok(GuestOutcome::Faulted {
                source: FaultSource::Reported,
                fault,
            }) if fault.address == Some(FAULT_PROBE_ENTRY) && fault.instruction == FAULT_PROBE_ENTRY
        )
    {
        return Ok(());
    }
    drop(fill);
    if mode == b"setup-error" {
        if result != Err(AxiomError::OutOfMemory) {
            return Err(AxiomError::InvalidArgument);
        }
        let sync = sync
            .as_ref()
            .ok_or(AxiomError::InvalidHandle)?
            .as_handle()?;
        signal(sync, b"end")?;
        return await_signal(sync, b"end");
    }
    let expected = match mode {
        b"before-handoff" => GuestOutcome::TransportFailed(TransportFailure::LauncherLost),
        mode if mode == b"during-handoff" || mode.starts_with(b"reject-") => {
            GuestOutcome::TransportFailed(TransportFailure::IncompleteHandoff)
        }
        b"wrong-label" => GuestOutcome::TransportFailed(TransportFailure::LabelMismatch),
        b"worker-lost" => GuestOutcome::TransportFailed(TransportFailure::WorkerLost),
        b"external-end" | b"vm-ended" | b"void-answer" => GuestOutcome::Ended(EndCause::External),
        b"deadline" | b"expired-deadline" | b"call-deadline" => {
            GuestOutcome::Ended(EndCause::Timeout)
        }
        b"ledger-broken" => GuestOutcome::TransportFailed(TransportFailure::HandlerAbort),
        b"answer-rejected" => GuestOutcome::TransportFailed(TransportFailure::AnswerRejected),
        _ => GuestOutcome::Exited(ExitStatus::new(37)),
    };
    if result != Ok(expected) {
        let _diagnostic = write_all(console, format!("linux service: {result:?}\n").as_bytes());
        return Err(AxiomError::InvalidArgument);
    }
    if mode.is_empty()
        && let Ok(GuestOutcome::Exited(status)) = result
    {
        output.emit(console, ("write-exit", Terminal::Exit(status)))?;
    }
    if mode == b"performance-uid" {
        output.emit_performance(console)?;
    }
    Ok(())
}

struct Probe {
    mode: &'static [u8],
    image: Vec<u8>,
    files: FixtureTree,
    state: GuestState,
    output: Capture,
    ledger: Option<MemoryLedger>,
    sync: Option<Arc<OwnedHandle>>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        if self.mode != b"join-worker" {
            return;
        }

        // Keep the worker alive after its run loop returns so the kernel test
        // can observe the service waiting in join before letting it finish.
        let result = self
            .sync
            .as_deref()
            .ok_or(AxiomError::InvalidHandle)
            .and_then(OwnedHandle::as_handle)
            .and_then(|sync| {
                signal(sync, b"ret")?;
                await_signal(sync, b"go")
            });
        if let Err(error) = result {
            user_runtime::exit(u64::from(error.code()));
        }
    }
}

impl Handler for Probe {
    fn accepted(&mut self, bounds: AddressSpaceInfo) -> Result<(), AxiomError> {
        if self.mode == b"worker-lost" {
            return Err(AxiomError::OutOfMemory);
        }
        let bytes = core::mem::take(&mut self.image);
        self.ledger = Some(ledger(&check_image(&bytes)?, bounds)?);
        Ok(())
    }

    fn syscall(
        &mut self,
        mut call: LinuxCall,
        GuestAccess { memory, vm }: GuestAccess<'_, '_>,
    ) -> CallOutcome {
        if self.mode == b"stop-batch"
            && matches!(call, LinuxCall::Getuid)
            && let Some(sync) = self.sync.take()
            && sync
                .as_handle()
                .and_then(|handle| {
                    signal(handle, b"at")?;
                    await_signal(handle, b"go")
                })
                .is_err()
        {
            return CallOutcome::Abort(AbortReason::CopyBroken);
        }
        let Some(ledger) = &mut self.ledger else {
            return CallOutcome::Abort(AbortReason::LedgerBroken);
        };
        if let LinuxCall::Write { buf, .. } = call {
            match self.mode {
                b"service-death" => user_runtime::exit(44),
                b"copy-bounds" => {
                    if memory.copy_in(GuestAddr::new(u64::MAX - 1), &mut [0; 4])
                        != Err(GuestCopyError::Refused)
                    {
                        return CallOutcome::Abort(AbortReason::CopyBroken);
                    }
                }
                b"external-end" | b"call-deadline" => {
                    return end_during_copy(self.sync.as_deref(), memory, buf);
                }
                b"void-answer" => {
                    return if sync_guest(self.sync.as_deref()).is_ok() {
                        CallOutcome::Return {
                            rax: 0,
                            fs_base: None,
                        }
                    } else {
                        CallOutcome::Abort(AbortReason::CopyBroken)
                    };
                }
                b"answer-rejected" => {
                    return CallOutcome::Return {
                        rax: 0,
                        fs_base: Some(u64::MAX),
                    };
                }
                b"vm-ended" => return end_during_vm(self.sync.as_deref(), vm),
                b"ledger-broken" => {
                    let Some(request) = probe::break_ledger(ledger, vm, memory) else {
                        return CallOutcome::Return {
                            rax: Errno::Eio.as_syscall_return(),
                            fs_base: None,
                        };
                    };
                    call = LinuxCall::Munmap(request);
                }
                _ => {}
            }
        }
        let mut ctx = CallContext {
            files: &self.files,
            memory,
            ledger,
            vm,
            output: &mut self.output,
        };
        dispatch_syscall(&mut self.state, call, &mut ctx)
    }
}

fn end_during_copy(
    sync: Option<&OwnedHandle>,
    memory: &mut impl GuestMemory,
    address: GuestAddr,
) -> CallOutcome {
    if sync_guest(sync).is_ok()
        && memory.copy_in(address, &mut [0]) == Err(GuestCopyError::TargetEnded)
    {
        CallOutcome::TargetEnded
    } else {
        CallOutcome::Abort(AbortReason::CopyBroken)
    }
}

fn end_during_vm(sync: Option<&OwnedHandle>, vm: &mut impl VmExecutor) -> CallOutcome {
    let mut check = || -> Result<bool, AxiomError> {
        let sync = sync_guest(sync)?;
        let span = probe::test_span().ok_or(AxiomError::InvalidArgument)?;
        let ended = vm.execute(VmEffect::Unmap { span }) == Err(VmExecError::TargetEnded);
        signal(sync, if ended { b"ok" } else { b"bad" })?;
        Ok(ended)
    };
    if check() == Ok(true) {
        CallOutcome::TargetEnded
    } else {
        CallOutcome::Abort(AbortReason::LedgerBroken)
    }
}

fn sync_guest(sync: Option<&OwnedHandle>) -> Result<Handle, AxiomError> {
    let sync = sync.ok_or(AxiomError::InvalidHandle)?.as_handle()?;
    signal(sync, b"end")?;
    await_signal(sync, b"end")?;
    Ok(sync)
}

fn signal(channel: Handle, bytes: &[u8]) -> Result<(), AxiomError> {
    user_runtime::send(channel, bytes, &[])
}

fn await_signal(channel: Handle, expected: &[u8]) -> Result<(), AxiomError> {
    let mut bytes = [0; 3];
    object_wait(
        channel,
        Conditions::READABLE,
        Deadline::after(Duration::from_secs(6)),
    )?;
    let (len, count) = user_runtime::receive(channel, &mut bytes, &mut [])?;
    if bytes.get(..len) == Some(expected) && count == 0 {
        Ok(())
    } else {
        Err(AxiomError::InvalidArgument)
    }
}
