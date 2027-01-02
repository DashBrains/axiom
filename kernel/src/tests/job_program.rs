//! Ordinary programs that do one job for each message (`tests/kernel/memtest` and
//! `tests/kernel/threadtest`). Between two jobs they wait, so a case can count
//! what they hold.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::{AxiomError, Handle, Rights, syscall};
use alloc::string::String;

use crate::process::usermode::UserContext;
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::tests::proxy::Proxy;
use crate::tests::{Counts, counts};
use crate::{ipc, objects, scheduler};

const RW: Rights = Rights::READ.union(Rights::WRITE);
/// Bytes of a reply.
const REPLY: usize = 256;
/// Exit status of a program that panicked.
pub(super) const PANICKED: u64 = 101;
/// Pages of the largest empty segment that the heap may keep.
const SPARE_PAGES: u64 = 16;

/// A running program, and the proxy that talks to it.
pub(super) struct JobProgram {
    program: UserContext,
    proxy: Proxy,
    channel: Handle,
}

impl JobProgram {
    pub(super) fn start(name: &str, args: &[u8]) -> Self {
        let boot = objects::boot_handles().expect("boot handles");
        let image = loader::boot_program(name).expect("a program of the boot archive");
        let (ours, theirs) = ipc::kernel_pair().expect("channel");
        let (proxy, handles) = Proxy::new(&[(ours, RW)]);
        let grants = [(boot.console, Rights::WRITE), (theirs, RW)];
        let program = process::spawn_with_args(ProgramImage::Elf(image), &grants, args)
            .and_then(process::start_owned)
            .expect("start the program");
        for handle in [ours, theirs] {
            objects::close_kernel_handle(handle).expect("close");
        }

        Self {
            program: UserContext::from_process(program),
            proxy,
            channel: *handles.first().expect("one handle"),
        }
    }

    /// Keeps slot exhaustion in this program independent of the arena limit.
    #[cfg(any(
        feature = "test-futex",
        feature = "test-mem-program",
        feature = "test-thread-program"
    ))]
    pub(super) fn refuse_handle_growth(&self) {
        process::refuse_handle_growth(self.program.handle(), true);
    }

    /// Gives the program a job and returns its reply, or `PeerClosed` if it ended
    /// without one.
    pub(super) fn ask(&mut self, job: &str) -> Result<String, AxiomError> {
        self.give(job);
        self.reply()
    }

    /// Gives the program a job, or a message that its present job waits for.
    pub(super) fn give(&mut self, job: &str) {
        self.proxy
            .send(self.channel, job.as_bytes(), &[])
            .expect("send");
    }

    /// Waits for the reply to the job that the program has, as [`ask`](Self::ask)
    /// does.
    pub(super) fn reply(&mut self) -> Result<String, AxiomError> {
        self.reply_with(scheduler::kernel_yield)
    }

    /// Gives a job that can finish with only runnable threads.
    #[cfg(feature = "test-futex")]
    pub(super) fn ask_cpu_work(&mut self, job: &str) -> Result<String, AxiomError> {
        self.give(job);
        self.reply_cpu_work(job)
    }

    #[cfg(feature = "test-futex")]
    pub(super) fn reply_cpu_work(&mut self, job: &str) -> Result<String, AxiomError> {
        // On one CPU the scheduler can say that nothing can make progress.
        if super::four_cpu_wait_boot() {
            return self.reply();
        }
        self.reply_with(|| {
            assert!(
                scheduler::run_ready(),
                "job {job:?} parked all its threads without a reply"
            );
        })
    }

    fn reply_with(&mut self, mut turn: impl FnMut()) -> Result<String, AxiomError> {
        let args = Proxy::receive_args(self.channel, REPLY, 0);
        self.proxy.post(syscall::RECEIVE, args);
        while !self.proxy.is_done() {
            turn();
        }
        let received = self.proxy.finish()?;
        let (bytes, _) = self.proxy.received(received);
        Ok(String::from_utf8(bytes).expect("a reply in UTF-8"))
    }

    /// The number of this program's live threads currently parked on a word.
    #[cfg(feature = "test-futex")]
    pub(super) fn word_waiters(&self) -> usize {
        let id = process::object_id(self.program.handle()).expect("the process");
        let mut waiting = 0;
        objects::with_objects(|arena, _| {
            process::for_each_live_batch(arena, id, |places| {
                waiting += places
                    .iter()
                    .filter(|place| {
                        matches!(
                            scheduler::state(place.index()),
                            scheduler::ThreadState::Blocked(scheduler::Block::Word { .. })
                        )
                    })
                    .count();
            });
        });
        waiting
    }

    #[cfg(feature = "test-futex")]
    pub(super) fn first_thread_state(&self) -> scheduler::ThreadState {
        scheduler::state(self.program.slot().expect("the first thread"))
    }

    /// How often the scheduler has chosen the first thread of the program, which
    /// must be running.
    pub(super) fn switch_ins(&self) -> u64 {
        assert_eq!(self.program.try_wait(), Ok(None), "the program ended early");
        scheduler::switch_ins(self.program.slot().expect("a slot"))
    }

    /// Closes the channel and returns how the program ended: with 0 if
    /// nothing else ended it before.
    pub(super) fn end(self) -> UserReturn {
        let Self {
            program,
            proxy,
            channel: _,
        } = self;
        drop(proxy);
        program.wait().expect("wait")
    }
}

/// The counts without the frames of the one empty segment that the heap may
/// keep. Its size depends on how much memory was free when the heap got it.
/// `own_pages` are the user pages before the heap had any.
pub(super) fn counts_without_spare(own_pages: u64) -> Counts {
    let counts = counts();
    let spare = counts.user_pages - own_pages;
    assert!(spare <= SPARE_PAGES, "the heap kept {spare} pages");
    Counts {
        frames_in_use: counts.frames_in_use - spare,
        object_frames: counts.object_frames - spare,
        user_pages: own_pages,
        ..counts
    }
}
