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
