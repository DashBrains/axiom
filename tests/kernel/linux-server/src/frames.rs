//! Canonical Linux fixture frames emitted on the test console.

use alloc::format;
use core::fmt::Write as _;
use linux_core::files::CaptureSinks;
use linux_core::lifecycle::ExitStatus;
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::write_all;

/// Writes a settled fixture's canonical output and exit frames.
///
/// # Errors
///
/// Returns the native console write error if the frames cannot be written.
pub fn emit(
    console: Handle,
    (case, status): (&str, ExitStatus),
    output: &CaptureSinks,
) -> Result<(), AxiomError> {
    let mut sequence = 0;
    for (stream, bytes) in [
        ("out", output.stdout.bytes()),
        ("err", output.stderr.bytes()),
    ] {
        for chunk in bytes.chunks(128) {
            let mut frame = format!("LINUX_FRAME case={case} stream={stream} seq={sequence} hex=");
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
            "LINUX_FRAME case={case} stream=result seq={sequence} hex=00{:02x}\n",
            status.code()
        )
        .as_bytes(),
    )
}
