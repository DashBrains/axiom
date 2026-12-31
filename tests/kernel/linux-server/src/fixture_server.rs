//! Runs one Linux applet or startup fixture through the native server.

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
use linux_core::files::{ByteSink, CaptureSinks, FixtureTree, OutputStream};
use linux_core::lifecycle::GuestOutcome;
use linux_core::memory::MemoryLedger;
use linux_probe_fixture::{Fixture, check_image_at, emit, ledger, tree};
use linux_server::{GuestAccess, Handler, RunOptions, serve};
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Deadline, Mutex, OwnedHandle, Start, write_all};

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
    let output = Arc::new(Mutex::new(CaptureSinks::new(16_384, 16_384)));
    let handler = FixtureHandler {
        bias: fixture.bias,
        image,
        files,
        state,
        output: Capture(Arc::clone(&output)),
        ledger: None,
    };
    let result = serve(
        launcher,
        handler,
        RunOptions {
            deadline: Deadline::after(Duration::from_secs(10)),
        },
    )?;
    let GuestOutcome::Exited(status) = result else {
        write_all(console, format!("linux fixture: {result:?}\n").as_bytes())?;
        return Err(AxiomError::InvalidArgument);
    };

    emit(console, (fixture.case, status), &output.lock())
}

struct Capture(Arc<Mutex<CaptureSinks>>);

impl ByteSink for Capture {
    fn write(&mut self, stream: OutputStream, bytes: &[u8]) -> Result<usize, Errno> {
        self.0.lock().write(stream, bytes)
    }
}

struct FixtureHandler {
    bias: u64,
    image: Vec<u8>,
    files: FixtureTree,
    state: GuestState,
    output: Capture,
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
