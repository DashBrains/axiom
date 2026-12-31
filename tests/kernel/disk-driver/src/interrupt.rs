//! How a request waits for the interrupt of the disk.

use core::time::Duration;

use user_runtime::abi::AxiomError;
use user_runtime::{Deadline, OwnedHandle, interrupt_wait};
use virtio_blk::{Wait, WaitError};

/// Blocks in `interrupt_wait`, at most for the time limit of a request.
pub(crate) struct InterruptWait {
    interrupt: OwnedHandle,
    /// The entry of the interrupt table behind it.
    entry: u16,
    limit: Duration,
    /// The deliveries that the driver knows of.
    seen: u64,
    deadline: Deadline,
}

impl InterruptWait {
    pub(crate) fn new((interrupt, entry): (OwnedHandle, u16), limit: Duration) -> Self {
        Self {
            interrupt,
            entry,
            limit,
            seen: 0,
            deadline: Deadline::PASSED,
        }
    }

    /// Acknowledges the deliveries up to now and waits for the next one.
    fn next(&mut self, deadline: Deadline) -> Result<(), WaitError> {
        match interrupt_wait(&self.interrupt, self.seen, deadline) {
            Ok(seen) => {
                self.seen = seen;
                Ok(())
            }
            Err(AxiomError::TimedOut) => Err(WaitError::Expired),
            // The device is not running any more, and nothing else can go wrong here.
            Err(_) => Err(WaitError::Gone),
        }
    }
}

impl Wait for InterruptWait {
    fn vector(&self) -> Option<u16> {
        Some(self.entry)
    }

    /// Looks whether the device is still there, because its registers go with it, and an
    /// access to one of them would end the driver without a word to the client.
    fn begin(&mut self) -> Result<(), WaitError> {
        match self.next(Deadline::PASSED) {
            Ok(()) | Err(WaitError::Expired) => {}
            Err(WaitError::Gone) => return Err(WaitError::Gone),
        }

        self.deadline = Deadline::after(self.limit);
        Ok(())
    }

    fn wait(&mut self) -> Result<(), WaitError> {
        self.next(self.deadline)
    }
}
