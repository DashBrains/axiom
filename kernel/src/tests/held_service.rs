//! A service that waits after each of its system calls until the case lets it
//! go on. So a case decides what is ready when the service waits, however fast
//! the host is.

use abi::Handle;
use abi::channel::MAX_BYTES;

use super::hooks::HeldThread;
use super::proxy::Proxy;
use super::service_ipc::{queued, thread_slot};
use crate::process::services;

/// The most answers for a busy client. Far more than a fair service gives before
/// it turns to another one.
const PLENTY: usize = 20;

/// It stops after the next round of a call, at the latest when it is woken.
pub(super) struct HeldService {
    thread: HeldThread,
}

impl HeldService {
    pub(super) fn new(service: services::Service) -> Self {
        Self {
            thread: HeldThread::new(thread_slot(service)),
        }
    }

    /// Lets the service finish one more round of a call, and stops it there.
    pub(super) fn step(&self) {
        self.thread.step();
    }

    /// Lets the service go on, one call at a time, until `is_done` holds. The
    /// client behind `busy` always has a `request` waiting. Returns how many more
    /// answers it got, and at most [`PLENTY`].
    pub(super) fn answers_until(
        &self,
        (p, busy, request): (&mut Proxy, Handle, &[u8]),
        mut is_done: impl FnMut(&Proxy) -> bool,
    ) -> usize {
        let mut answers = 0;
        keep_busy(p, busy, request);
        while !is_done(p) && answers < PLENTY {
            self.step();
            answers += keep_busy(p, busy, request);
        }

        answers
    }
}

/// Reads the answers that are there and returns their number, and fills the queue
/// of the service.
fn keep_busy(p: &mut Proxy, busy: Handle, request: &[u8]) -> usize {
    let mut answers = 0;
    while p.receive_native(busy, MAX_BYTES, 0).is_ok() {
        answers += 1;
    }
    while p.send_native(busy, request, &[]).is_ok() {}
    assert!(queued(p, busy).there > 0, "the busy client has a request");

    answers
}
