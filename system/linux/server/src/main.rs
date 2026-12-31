//! Test-image entry point for the owned Linux probe.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::time::Duration;
use linux_core::Errno;
use linux_core::calls::{
    AbortReason, CallContext, CallOutcome, GuestConfig, GuestState, LinuxCall, dispatch_syscall,
};
use linux_core::files::{ByteSink, CaptureSinks, FixtureTree, OutputStream};
use linux_core::guest_memory::{GuestCopyError, GuestMemory};
use linux_core::lifecycle::{EndCause, ExitStatus, GuestOutcome, TransportFailure};
use linux_core::memory::{GuestAddr, MemoryLedger};
use linux_server::probe_fixture::{read_program, recipe};
use linux_server::{GuestAccess, Handler, RunOptions, receive, serve};
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Deadline, Mutex, OwnedHandle, Start, channel_send, write_all};

mod probe;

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
    let image = read_program(&root)?;
    drop(root);
    let files = probe::tree(&recipe().map_err(|_| AxiomError::InvalidImage)?, &image)?;
    let state = GuestState::new(GuestConfig::new(files.initial_cwd()))
        .map_err(|_| AxiomError::OutOfMemory)?;
    let output = Arc::new(Mutex::new(CaptureSinks::new(16_384, 16_384)));
    let handler = Probe {
        mode,
        image,
        files,
        state,
        output: Capture(Arc::clone(&output)),
        ledger: None,
        launcher: None,
    };
    let duration = if mode == b"deadline" {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(10)
    };
    let result = serve(
        launcher,
        handler,
        RunOptions {
            deadline: Deadline::after(duration),
            wait_for_launcher_death: mode == b"during-handoff",
        },
    );
    let expected = match mode {
        b"before-handoff" => GuestOutcome::TransportFailed(TransportFailure::LauncherLost),
        b"during-handoff" | b"reject-handoff" => {
            GuestOutcome::TransportFailed(TransportFailure::IncompleteHandoff)
        }
        b"wrong-label" => GuestOutcome::TransportFailed(TransportFailure::LabelMismatch),
        b"worker-lost" => GuestOutcome::TransportFailed(TransportFailure::WorkerLost),
        b"external-end" => GuestOutcome::Ended(EndCause::External),
        b"deadline" => GuestOutcome::Ended(EndCause::Timeout),
        b"ledger-broken" => GuestOutcome::TransportFailed(TransportFailure::HandlerAbort),
        _ => GuestOutcome::Exited(ExitStatus::new(37)),
    };
    if result != Ok(expected) {
        let _diagnostic = write_all(console, format!("linux service: {result:?}\n").as_bytes());
        return Err(AxiomError::InvalidArgument);
    }
    if mode.is_empty()
        && let Ok(GuestOutcome::Exited(status)) = result
    {
        emit(console, &output.lock(), status)?;
    }
    Ok(())
}

fn emit(console: Handle, output: &CaptureSinks, status: ExitStatus) -> Result<(), AxiomError> {
    let mut sequence = 0;
    for (stream, bytes) in [
        ("out", output.stdout.bytes()),
        ("err", output.stderr.bytes()),
    ] {
        for chunk in bytes.chunks(128) {
            let mut frame =
                format!("LINUX_FRAME case=write-exit stream={stream} seq={sequence} hex=");
            for byte in chunk {
                write!(frame, "{byte:02x}").map_err(|_| AxiomError::Io)?;
            }
            frame.push('\n');
            write_all(console, frame.as_bytes())?;
            sequence += 1;
        }
    }
    write_all(
        console,
        format!(
            "LINUX_FRAME case=write-exit stream=result seq={sequence} hex=00{:02x}\n",
            status.code()
        )
        .as_bytes(),
    )
}

struct Capture(Arc<Mutex<CaptureSinks>>);

impl ByteSink for Capture {
    fn write(&mut self, stream: OutputStream, bytes: &[u8]) -> Result<usize, Errno> {
        self.0.lock().write(stream, bytes)
    }
}

struct Probe {
    mode: &'static [u8],
    image: Vec<u8>,
    files: FixtureTree,
    state: GuestState,
    output: Capture,
    ledger: Option<MemoryLedger>,
    launcher: Option<OwnedHandle>,
}

impl Handler for Probe {
    fn accepted(
        &mut self,
        launcher: OwnedHandle,
        bounds: AddressSpaceInfo,
    ) -> Result<(), AxiomError> {
        if self.mode == b"external-end" {
            self.launcher = Some(launcher);
        }
        let bytes = core::mem::take(&mut self.image);
        self.ledger = Some(probe::ledger(&bytes, bounds)?);
        Ok(())
    }

    fn syscall(
        &mut self,
        mut call: LinuxCall,
        GuestAccess { memory, vm }: GuestAccess<'_, '_>,
    ) -> CallOutcome {
        let Some(ledger) = &mut self.ledger else {
            return CallOutcome::Abort(AbortReason::LedgerBroken);
        };
        if let LinuxCall::Write { buf, .. } = call {
            match self.mode {
                b"worker-lost" => user_runtime::thread_exit(45),
                b"service-death" => user_runtime::exit(44),
                b"external-end" => return end_during_copy(self.launcher.as_ref(), memory, buf),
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
    launcher: Option<&OwnedHandle>,
    memory: &mut impl GuestMemory,
    address: GuestAddr,
) -> CallOutcome {
    let abort = CallOutcome::Abort(AbortReason::CopyBroken);
    let Some(launcher) = launcher else {
        return abort;
    };
    if channel_send(launcher, b"end", &mut []).is_err() {
        return abort;
    }
    let mut reply = [0; 3];
    let deadline = Deadline::after(Duration::from_secs(5));
    match receive(launcher, (&mut reply, &mut []), deadline) {
        Ok(message) if message.bytes == reply.len() && reply == *b"end" => {}
        _ => return abort,
    }
    if memory.copy_in(address, &mut [0]) == Err(GuestCopyError::TargetEnded) {
        CallOutcome::TargetEnded
    } else {
        abort
    }
}
