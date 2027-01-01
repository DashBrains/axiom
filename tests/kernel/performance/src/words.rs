//! Axiom thread setup and raw calls for the shared word workloads.

use core::arch::naked_asm;
use core::sync::atomic::AtomicU32;
use core::time::Duration;

use user_runtime::abi::arch::x86_64::ThreadStart;
use user_runtime::abi::atomic::{CHANGED, PRIVATE, WOKEN};
use user_runtime::abi::thread::ThreadExit;
use user_runtime::{Deadline, OwnedHandle, thread_create, thread_exit, thread_start, thread_wait};

use super::probe::words::{self, STACKS, Wait, Words};
use super::{Clock, FOREVER, OK, native, stamped, syscall};

pub(super) struct Native;

impl Words for Native {
    type Thread = OwnedHandle;

    fn start(index: usize, role: usize) -> OwnedHandle {
        start(
            (entry, role as u64),
            words::worker_cpu(role),
            STACKS.get(index).expect("thread stack"),
        )
    }

    fn join(thread: OwnedHandle) {
        join(thread);
    }

    fn participants(cpus: u32) {
        fixture(3, cpus.into(), 0);
    }

    fn drain() {}

    #[cfg(feature = "lock-study-counters")]
    fn profile_switch(operation: u64) {
        fixture(operation, 2, 0);
    }

    fn nudges() -> Option<u64> {
        Some(nudges())
    }

    fn wait(word: &AtomicU32, expected: u32) -> Wait {
        let (status, value) = native(
            syscall::ATOMIC_WAIT,
            [
                address(word),
                expected.into(),
                PRIVATE.into(),
                FOREVER,
                0,
                0,
            ],
        );
        assert_eq!(status, OK.0, "private wait status");
        match value {
            WOKEN => Wait::Woken,
            CHANGED => Wait::Changed,
            _ => panic!("private wait returned {value}"),
        }
    }

    fn wake(word: &AtomicU32) -> u32 {
        let (status, value) = native(
            syscall::ATOMIC_WAKE,
            [address(word), 1, PRIVATE.into(), 0, 0, 0],
        );
        wake_count(status, value)
    }

    fn yield_cpu() {
        assert_eq!(native(syscall::YIELD, [0; 6]), OK, "yield");
    }

    fn switches() -> u64 {
        fixture(0, 0, 0)
    }

    fn timed_wake(clock: &Clock, word: &AtomicU32) -> ((u64, u64), u32) {
        let (status, value): (u64, u64);
        // SAFETY: the clock checked RDTSCP and the private futex word is live and aligned.
        let (before, after) = unsafe {
            stamped!(clock, [
                "mov eax, {number}", "mov edx, {private}", "int 0x80",
                "mov {status}, rax", "mov {value}, rdx",
            ],
                number = const syscall::ATOMIC_WAKE, private = const PRIVATE,
                status = lateout(reg) status, value = lateout(reg) value,
                in("rdi") address(word), in("rsi") 1_u64, in("r10") 0_u64,
                in("r8") 0_u64, in("r9") 0_u64,
            )
        };
        let end = after.ticks;
        (
            (before.elapsed(after, clock.cpu), end),
            wake_count(status, value),
        )
    }
}

fn address(word: &AtomicU32) -> u64 {
    core::ptr::from_ref(word).expose_provenance() as u64
}

fn wake_count(status: u64, value: u64) -> u32 {
    assert_eq!(status, OK.0, "private wake status");
    u32::try_from(value).expect("private wake count")
}

pub(super) fn fixture(operation: u64, first: u64, second: u64) -> u64 {
    let (status, value) = native(u64::MAX, [operation, first, second, 0, 0, 0]);
    assert_eq!(status, OK.0, "performance fixture operation {operation}");
    value
}

pub(super) fn nudges() -> u64 {
    let count = fixture(4, 0, 0);
    assert_eq!(count, 0, "nudges to inactive CPUs");
    count
}

#[unsafe(naked)]
extern "C" fn entry() -> ! {
    naked_asm!("call {worker}", worker = sym worker);
}

extern "C" fn worker(role: usize) -> ! {
    words::worker::<Native>(role);
    thread_exit(0)
}

pub(super) fn start(
    (entry, argument): (extern "C" fn() -> !, u64),
    cpu: u32,
    stack: &words::Stack,
) -> OwnedHandle {
    let handle = thread_create().expect("create performance thread");
    fixture(1, raw(&handle), cpu.into());
    let entry = ThreadStart {
        entry: entry as *const () as u64,
        stack: stack.top() as u64,
        thread_pointer: 0,
        args: [argument, 0],
        flags: 0,
        reserved: 0,
    };
    // SAFETY: this worker owns the distinct static stack until joined, invokes
    // no TLS code, and exits without returning.
    unsafe { thread_start(&handle, &entry) }.expect("start performance thread");
    handle
}

pub(super) fn raw(handle: &OwnedHandle) -> u64 {
    u64::from(
        handle
            .as_handle()
            .expect("performance thread handle")
            .to_raw(),
    )
}

pub(super) fn join(handle: OwnedHandle) {
    assert_eq!(
        thread_wait(&handle, Deadline::after(Duration::from_secs(45))),
        Ok(ThreadExit::Exited(0)),
        "performance thread exit",
    );
    fixture(2, raw(&handle), 0);
    handle.close().expect("close performance thread");
}
