//! Linux thread setup and raw calls for the shared word workloads.

use core::arch::naked_asm;
use core::sync::atomic::{AtomicU32, Ordering::Acquire};

use super::probe::words::{self, STACKS, Wait, Words};
use super::{Clock, drain, linux, mut_ptr, pin, ptr, stamped};

const CLONE: usize = 56;
const EXIT: usize = 60;
const GETRUSAGE: usize = 98;
const SCHED_YIELD: usize = 24;
const FUTEX: usize = 202;
const PRIVATE_WAIT: usize = 128;
const PRIVATE_WAKE: usize = 129;
const EAGAIN: isize = -11;
const CLONE_FLAGS: usize = 0x100 | 0x200 | 0x400 | 0x800 | 0x10000 | 0x100000 | 0x200000;

pub(super) struct Linux;

impl Words for Linux {
    type Thread = &'static AtomicU32;

    fn start(index: usize, role: usize) -> Self::Thread {
        start(index, role)
    }

    fn join(thread: Self::Thread) {
        join(thread);
    }

    fn participants(_: u32) {}

    fn drain() {
        drain();
    }

    fn nudges() -> Option<u64> {
        None
    }

    fn wait(word: &AtomicU32, expected: u32) -> Wait {
        match linux(FUTEX, [ptr(word), PRIVATE_WAIT, expected as usize, 0, 0, 0]) {
            0 => Wait::Woken,
            EAGAIN => Wait::Changed,
            value => panic!("private wait returned {value}"),
        }
    }

    fn wake(word: &AtomicU32) -> u32 {
        wake_count(linux(FUTEX, [ptr(word), PRIVATE_WAKE, 1, 0, 0, 0]))
    }

    fn yield_cpu() {
        assert_eq!(linux(SCHED_YIELD, [0; 6]), 0, "sched_yield");
    }

    fn switches() -> u64 {
        // The last two fields count voluntary and involuntary switches out.
        let [.., voluntary, involuntary] = thread_usage();
        u64::try_from(voluntary + involuntary).expect("thread switch count")
    }

    fn timed_wake(clock: &Clock, word: &AtomicU32) -> ((u64, u64), u32) {
        let result: isize;
        // SAFETY: the clock checked RDTSCP and the private futex word is live and aligned.
        let (before, after) = unsafe {
            stamped!(clock, ["mov eax, {number}", "mov edx, 1", "syscall", "mov {result}, rax"],
                number = const FUTEX, result = lateout(reg) result, out("r11") _,
                in("rdi") ptr(word), in("rsi") PRIVATE_WAKE, in("r10") 0_usize,
                in("r8") 0_usize, in("r9") 0_usize,
            )
        };
        let end = after.ticks;
        ((before.elapsed(after, clock.cpu), end), wake_count(result))
    }
}

pub(super) fn thread_usage() -> [i64; 18] {
    // x86-64 Linux rusage has two timevals followed by fourteen longs.
    let mut usage = [0; 18];
    assert_eq!(
        linux(GETRUSAGE, [1, mut_ptr(&mut usage), 0, 0, 0, 0]),
        0,
        "getrusage"
    );
    usage
}

fn wake_count(value: isize) -> u32 {
    u32::try_from(value).expect("private wake result")
}

static TIDS: [AtomicU32; 7] = [const { AtomicU32::new(0) }; 7];

#[unsafe(naked)]
unsafe extern "C" fn clone_worker(stack: usize, tid: *mut u32, role: usize) -> isize {
    naked_asm!(
        "mov r9, rdx",
        "mov r10, rsi",
        "mov rdx, rsi",
        "mov rsi, rdi",
        "mov edi, {flags}",
        "xor r8d, r8d",
        "mov eax, {clone}",
        "syscall",
        "test rax, rax",
        "jnz 2f",
        "mov rdi, r9",
        "call {worker}",
        "ud2",
        "2: ret",
        flags = const CLONE_FLAGS, clone = const CLONE, worker = sym worker,
    );
}

extern "C" fn worker(role: usize) -> ! {
    pin(words::worker_cpu(role) as usize);
    words::worker::<Linux>(role);
    linux(EXIT, [0; 6]);
    panic!("thread exit returned")
}

fn start(index: usize, role: usize) -> &'static AtomicU32 {
    let stack = STACKS.get(index).expect("thread stack");
    let tid = TIDS.get(index).expect("thread ID slot");
    // SAFETY: the stack and ID slot belong to this worker until Linux clears the
    // ID at exit. The child entry uses no TLS and never returns.
    let result = unsafe { clone_worker(stack.top(), tid.as_ptr(), role) };
    assert!(result > 0, "clone returned {result}");
    tid
}

fn join(tid: &AtomicU32) {
    let expected = tid.load(Acquire);
    if expected != 0 {
        // Linux clears child_tid at exit with a non-private futex wake.
        let timeout = [45_i64, 0];
        let result = linux(FUTEX, [ptr(tid), 0, expected as usize, ptr(&timeout), 0, 0]);
        assert!(
            matches!(result, 0 | EAGAIN),
            "thread join returned {result}"
        );
        assert_eq!(tid.load(Acquire), 0, "thread joined before exit");
    }
}
