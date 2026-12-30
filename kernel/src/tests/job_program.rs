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
    program: Result<UserContext, UserReturn>,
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
            program: Ok(UserContext::from_process(program)),
            proxy,
            channel: *handles.first().expect("one handle"),
        }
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

    /// Gives a job that can finish without external interrupts. A lost wake
    /// fails as soon as the scheduler cannot run anything to make progress.
    #[cfg(feature = "test-futex")]
    pub(super) fn ask_without_interrupt(&mut self, job: &str) -> Result<String, AxiomError> {
        self.give(job);
        self.reply_without_interrupt(job)
    }

    #[cfg(feature = "test-futex")]
    pub(super) fn reply_without_interrupt(&mut self, job: &str) -> Result<String, AxiomError> {
        self.reply_with(|| {
            crate::arch::disable_interrupts();
            let progressed = scheduler::run_user_threads();
            if !progressed {
                crate::arch::enable_interrupts();
                panic!("job {job:?} parked all its threads without a reply");
            }
        })
    }

    fn reply_with(&mut self, mut turn: impl FnMut()) -> Result<String, AxiomError> {
        let args = Proxy::receive_args(self.channel, REPLY, 0);
        self.proxy.post(syscall::RECEIVE, args);
        while !self.proxy.is_done() {
            self.look_for_end();
            turn();
        }
        let received = self.proxy.finish()?;
        let (bytes, _) = self.proxy.received(received);
        Ok(String::from_utf8(bytes).expect("a reply in UTF-8"))
    }

    /// The number of this program's live threads currently parked on a word.
    #[cfg(feature = "test-futex")]
    pub(super) fn word_waiters(&self) -> usize {
        let program = self.program.as_ref().expect("a running program");
        let id = process::object_id(program.handle()).expect("the process");
        let live = objects::with_objects(|arena, _| process::live_threads(arena, id));
        (0..process::usermode::KERNEL_STACK_SLOTS)
            .filter(|&slot| {
                live.contains(slot)
                    && matches!(
                        scheduler::state(slot),
                        scheduler::ThreadState::Blocked(scheduler::Block::Word { .. })
                    )
            })
            .count()
    }

    #[cfg(feature = "test-futex")]
    pub(super) fn first_thread_state(&self) -> scheduler::ThreadState {
        let program = self.program.as_ref().expect("a running program");
        scheduler::state(program.slot().expect("the first thread"))
    }

    /// How often the scheduler has chosen the first thread of the program, which
    /// must be running.
    pub(super) fn switch_ins(&self) -> u64 {
        let program = self.program.as_ref().expect("a running program");
        assert_eq!(program.try_wait(), Ok(None), "the program ended early");
        scheduler::switch_ins(program.slot().expect("a slot"))
    }

    /// Closes the handle to the program if it has ended. Until then, its end of the
    /// channel stays open, and the proxy would wait forever.
    fn look_for_end(&mut self) {
        let Ok(program) = &self.program else {
            return;
        };
        if let Some(end) = process::try_wait(program.handle()).expect("the program") {
            self.program = Err(end);
        }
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
        match program {
            Ok(program) => program.wait().expect("wait"),
            Err(end) => end,
        }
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
