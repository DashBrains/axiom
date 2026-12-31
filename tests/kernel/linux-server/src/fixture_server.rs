//! Runs one Linux applet or owned probe fixture through the native server.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use linux_core::calls::{
    AbortReason, CallContext, CallOutcome, GuestConfig, GuestState, LinuxCall, dispatch_syscall,
};
use linux_core::files::{CaptureSinks, FixtureTree};
use linux_core::lifecycle::{FaultDetails, FaultSource, GuestOutcome};
use linux_core::memory::MemoryLedger;
use linux_probe_fixture::{Capture, Fixture, Terminal, check_image_at, ledger, tree};
use linux_server::{GuestAccess, Handler, RunOptions, serve};
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Deadline, OwnedHandle, Start, write_all};

const MEMORY_FAULT: u32 = 1;
const UNMAPPED_ADDRESS: u32 = 1;
const WRITE_ACCESS: u32 = user_runtime::abi::memory::Permissions::WRITE.bits();

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let Some(console) = start.handle(1) else {
        return 2;
    };
    match run_fixture(start, console) {
        Ok(()) => 0,
        Err(error) => u64::from(error.code()),
    }
}

fn run_fixture(start: &Start, console: Handle) -> Result<(), AxiomError> {
    let launcher = OwnedHandle::adopt(start.handle(0).ok_or(AxiomError::InvalidHandle)?);
    let root = OwnedHandle::adopt(start.handle(2).ok_or(AxiomError::InvalidHandle)?);
    let fixture = Fixture::for_mode(start.arg_bytes()).ok_or(AxiomError::InvalidArgument)?;
    let recipe = fixture.recipe(&root)?;
    let image = fixture.read_program(&root)?;
    drop(root);
    let files = tree(&recipe, &image)?;
    let state = GuestState::new(GuestConfig::new(files.initial_cwd()))
        .map_err(|_| AxiomError::OutOfMemory)?;
    let output = Capture::new(CaptureSinks::new(16_384, 16_384));
    let first_stdout = fixture
        .case
        .starts_with("startup-")
        .then(|| Arc::new(AtomicU64::new(0)));
    let handler = FixtureHandler {
        bias: fixture.bias,
        image,
        files,
        state,
        output: output.clone(),
        first_stdout: first_stdout.clone(),
        ledger: None,
    };
    let result = serve(
        launcher,
        handler,
        RunOptions {
            deadline: Deadline::after(Duration::from_secs(10)),
        },
    )?;
    let terminal = match result {
        GuestOutcome::Exited(status) if fixture.case != "io-fault" => Terminal::Exit(status),
        GuestOutcome::Faulted {
            source: FaultSource::Reported,
            fault:
                FaultDetails {
                    address: Some(address),
                    class: MEMORY_FAULT,
                    cause: UNMAPPED_ADDRESS,
                    access: WRITE_ACCESS,
                    ..
                },
        } if fixture.case == "io-fault" => Terminal::UnmappedWrite(address),
        GuestOutcome::Exited(_)
        | GuestOutcome::Faulted { .. }
        | GuestOutcome::Ended(_)
        | GuestOutcome::PortClosed
        | GuestOutcome::TransportFailed(_) => {
            write_all(console, format!("linux fixture: {result:?}\n").as_bytes())?;
            return Err(AxiomError::InvalidArgument);
        }
    };

    if let Some(first_stdout) = first_stdout {
        let address = first_stdout.load(Ordering::Acquire);
        if address == 0 {
            return Err(AxiomError::InvalidArgument);
        }
        write_all(
            console,
            format!("linux-startup placement {} {address}\n", fixture.case).as_bytes(),
        )?;
    }
    output.emit(console, (fixture.case, terminal))
}

struct FixtureHandler {
    bias: u64,
    image: Vec<u8>,
    files: FixtureTree,
    state: GuestState,
    output: Capture,
    first_stdout: Option<Arc<AtomicU64>>,
    ledger: Option<MemoryLedger>,
}

impl Handler for FixtureHandler {
    fn accepted(&mut self, bounds: AddressSpaceInfo) -> Result<(), AxiomError> {
        let bytes = core::mem::take(&mut self.image);
        self.ledger = Some(ledger(&check_image_at(&bytes, self.bias)?, bounds)?);
        Ok(())
    }

    fn syscall(
        &mut self,
        call: LinuxCall,
        GuestAccess { memory, vm }: GuestAccess<'_, '_>,
    ) -> CallOutcome {
        let Some(ledger) = &mut self.ledger else {
            return CallOutcome::Abort(AbortReason::LedgerBroken);
        };
        // The startup probe's first write points into its live, rebased image.
        if let (Some(first_stdout), LinuxCall::Write { fd: 1, buf, .. }) =
            (&self.first_stdout, call)
            && first_stdout.load(Ordering::Relaxed) == 0
        {
            first_stdout.store(buf.raw(), Ordering::Release);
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
