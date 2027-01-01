//! Canonical Linux fixture frames emitted on the test console.

use alloc::format;
use alloc::sync::Arc;
use core::fmt::Write as _;
use linux_core::Errno;
use linux_core::files::{ByteSink, CaptureSinks, OutputStream};
use linux_core::lifecycle::ExitStatus;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Mutex, write_all};

/// Shares fixture output between the service handler and the test reporter.
#[derive(Clone)]
pub struct Capture(Arc<Mutex<CaptureSinks>>);

impl Capture {
    pub fn new(sinks: CaptureSinks) -> Self {
        Self(Arc::new(Mutex::new(sinks)))
    }

    /// Relays performance frames after the foreign probe has exited.
    ///
    /// # Errors
    ///
    /// Returns an error for empty stdout, an unexpected stderr or a failed write.
    pub fn emit_performance(&self, console: Handle) -> Result<(), AxiomError> {
        let output = self.0.lock();
        let frames = output.stdout.bytes();
        if frames.is_empty() || !output.stderr.bytes().is_empty() {
            return Err(AxiomError::InvalidArgument);
        }
        write_all(console, frames)
    }

    /// Prints latency samples from the source-built batching probe.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed captures or a failed console write.
    pub fn emit_batch(&self, console: Handle) -> Result<(), AxiomError> {
        let output = self.0.lock();
        let (header, samples) = output
            .stdout
            .bytes()
            .split_first_chunk::<8>()
            .ok_or(AxiomError::InvalidArgument)?;
        let calls = u64::from_le_bytes(*header);
        let (samples, trailing) = samples.as_chunks::<16>();
        if calls != 256
            || samples.len() != 20
            || !trailing.is_empty()
            || !output.stderr.bytes().is_empty()
        {
            return Err(AxiomError::InvalidArgument);
        }
        let mut baseline = [0; 20];
        let mut timings = [0; 20];
        for ((sample, empty), elapsed) in samples.iter().zip(&mut baseline).zip(&mut timings) {
            let (empty_bytes, elapsed_bytes) = sample
                .split_first_chunk::<8>()
                .ok_or(AxiomError::InvalidArgument)?;
            *empty = u64::from_le_bytes(*empty_bytes);
            *elapsed = u64::from_le_bytes(
                elapsed_bytes
                    .try_into()
                    .map_err(|_| AxiomError::InvalidArgument)?,
            );
        }
        drop(output);
        baseline.sort_unstable();
        timings.sort_unstable();
        let [.., empty_p95, _] = baseline;
        let [.., p95, _] = timings;
        let empty_p50 = baseline
            .get(9)
            .copied()
            .ok_or(AxiomError::InvalidArgument)?;
        let p50 = timings.get(9).copied().ok_or(AxiomError::InvalidArgument)?;
        let total = timings
            .iter()
            .try_fold(0_u64, |total, ticks| total.checked_add(*ticks))
            .ok_or(AxiomError::InvalidArgument)?;
        write_all(console, format!(
            "linux-batch-timing batches=20 size={calls} total={total} p50={p50} p95={p95} empty_p50={empty_p50} empty_p95={empty_p95} unit=virtual-tsc-tick\n"
        ).as_bytes())
    }

    /// Writes the fixture's canonical frames after the service has settled.
    ///
    /// # Errors
    ///
    /// Returns the native console write error if the frames cannot be written.
    pub fn emit(
        &self,
        console: Handle,
        (case, terminal): (&str, Terminal),
    ) -> Result<(), AxiomError> {
        let output = self.0.lock();
        let mut sequence = 0;
        for (stream, bytes) in [
            ("out", output.stdout.bytes()),
            ("err", output.stderr.bytes()),
        ] {
            for chunk in bytes.chunks(128) {
                let mut frame =
                    format!("LINUX_FRAME case={case} stream={stream} seq={sequence} hex=");
                for byte in chunk {
                    write!(frame, "{byte:02x}").map_err(|_| AxiomError::Io)?;
                }
                frame.push('\n');
                write_all(console, frame.as_bytes())?;
                sequence += 1;
            }
        }
        let mut frame = format!("LINUX_FRAME case={case} stream=result seq={sequence} hex=");
        match terminal {
            Terminal::Exit(status) => {
                write!(frame, "00{:02x}", status.code()).map_err(|_| AxiomError::Io)?;
            }
            Terminal::UnmappedWrite(address) => {
                // SIGSEGV, SEGV_MAPERR in the Linux fixture frame format.
                frame.push_str("010b01000000");
                for byte in address.to_le_bytes() {
                    write!(frame, "{byte:02x}").map_err(|_| AxiomError::Io)?;
                }
            }
        }
        frame.push('\n');
        write_all(console, frame.as_bytes())
    }
}

impl ByteSink for Capture {
    fn write(&mut self, stream: OutputStream, bytes: &[u8]) -> Result<usize, Errno> {
        self.0.lock().write(stream, bytes)
    }
}

/// The terminal result encoded by the fixture harness.
pub enum Terminal {
    Exit(ExitStatus),
    UnmappedWrite(u64),
}
