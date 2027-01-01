// SPDX-License-Identifier: MPL-2.0

#![no_std]
#![no_main]
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#![expect(
    unsafe_code,
    reason = "the probe defines its entry, stamps, and invokes Linux syscalls"
)]

#[path = "../../../kernel/performance/src/probe.rs"]
mod probe;

use core::arch::{asm, naked_asm};
use core::fmt::{self, Write};
use core::hint::black_box;
use core::panic::PanicInfo;
use probe::{BYTES, Clock, EMPTY, EXCHANGES, MESSAGE, Probe, SAMPLES, Serial, payload};

const AF_UNIX: usize = 1;
const SOCK_SEQPACKET: usize = 5;
const MSG_TRUNC: usize = 0x20;
const MSG_NOSIGNAL: usize = 0x4000;
const ENOSYS: isize = -38;
const EPIPE: isize = -32;
const EBADF: isize = -9;
const WRITE: usize = 1;
const CLOSE: usize = 3;
const IOCTL: usize = 16;
const SENDTO: usize = 44;
const RECVFROM: usize = 45;
const SOCKETPAIR: usize = 53;
const FORK: usize = 57;
const WAIT4: usize = 61;
const FCNTL: usize = 72;
const SCHED_SETAFFINITY: usize = 203;
const F_GETFD: usize = 1;
const TCSBRK: usize = 0x5409;

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!("mov rdi, rsp", "call {main}", main = sym main);
}

extern "C" fn main(stack: *const usize) -> ! {
    // SAFETY: Linux builds [argc, argv[0], argv[1], ...] on the initial stack.
    let argc = unsafe { stack.read() };
    assert_eq!(argc, 2);
    // SAFETY: argc confirms that the second argument exists.
    let shape = unsafe { stack.wrapping_add(2).read() } as *const u8;
    // SAFETY: argv[1] is a non-null pointer to a NUL-terminated string.
    let cpus = unsafe { shape.read() };
    assert!(matches!(cpus, b'1' | b'4'));
    // SAFETY: a nonzero first byte implies that the next byte exists.
    assert_eq!(unsafe { shape.wrapping_add(1).read() }, 0);

    // PID 0 applies the mask to this thread. Its fork inherits the affinity.
    let cpu_mask = 1_usize;
    assert_eq!(
        linux(
            SCHED_SETAFFINITY,
            [0, size_of::<usize>(), ptr(&cpu_mask), 0, 0, 0]
        ),
        0
    );
    let clock = Clock::on_cpu_zero();
    let mut output = Serial(write);
    assert!(writeln!(output, "AXIOM_PERF 1 boot linux {}", char::from(cpus)).is_ok());
    let mut samples = black_box([0; SAMPLES]);
    let mut probe = Probe {
        output: &mut output,
        samples: &mut samples,
        drain,
    };
    assert!(
        probe
            .measure(EMPTY, |_| {
                let before = clock.stamp();
                let result = linux(usize::MAX, [0; 6]);
                let after = clock.stamp();
                assert_eq!(result, ENOSYS, "empty call");
                before.elapsed(after)
            })
            .is_ok()
    );

    let mut sockets = [-1i32; 2];
    assert_eq!(
        linux(
            SOCKETPAIR,
            [AF_UNIX, SOCK_SEQPACKET, 0, mut_ptr(&mut sockets), 0, 0]
        ),
        0
    );
    let [client, server] = sockets.map(|fd| usize::try_from(fd).expect("socket fd"));
    let child = linux(FORK, [0; 6]);
    if child == 0 {
        close(client);
        Clock::on_cpu_zero();
        serve(server);
        close(server);
        exit(0);
    }
    assert!(child > 0, "fork returned {child}");
    close(server);

    let mut reply = black_box([0u8; BYTES]);
    assert!(
        probe
            .measure(MESSAGE, |sequence| {
                let request = payload(sequence);
                let send = [client, ptr(&request), BYTES, MSG_NOSIGNAL, 0, 0];
                let receive = [client, mut_ptr(&mut reply), BYTES, MSG_TRUNC, 0, 0];
                let before = clock.stamp();
                let sent = linux(SENDTO, send);
                let received = linux(RECVFROM, receive);
                let after = clock.stamp();
                assert_eq!(
                    (sent, received),
                    (BYTES as isize, BYTES as isize),
                    "message calls"
                );
                assert_eq!(reply, request, "echo");
                before.elapsed(after)
            })
            .is_ok()
    );
    let mut status = -1i32;
    assert_eq!(
        linux(
            WAIT4,
            [child.cast_unsigned(), mut_ptr(&mut status), 0, 0, 0, 0]
        ),
        child
    );
    assert_eq!(status, 0, "server exit status");
    assert_eq!(
        linux(SENDTO, [client, ptr(&reply), BYTES, MSG_NOSIGNAL, 0, 0]),
        EPIPE,
        "missing peer"
    );
    assert_eq!(
        linux(
            RECVFROM,
            [client, mut_ptr(&mut reply), BYTES, MSG_TRUNC, 0, 0]
        ),
        0
    );
    close(client);
    assert!(writeln!(output, "AXIOM_PERF end").is_ok());
    exit(0)
}

fn serve(end: usize) {
    let mut message = [0u8; BYTES];
    for _ in 0..EXCHANGES {
        let received = linux(
            RECVFROM,
            [end, mut_ptr(&mut message), BYTES, MSG_TRUNC, 0, 0],
        );
        assert_eq!(received, BYTES as isize, "server receive");
        let sent = linux(SENDTO, [end, ptr(&message), BYTES, MSG_NOSIGNAL, 0, 0]);
        assert_eq!(sent, BYTES as isize, "server send");
    }
}

fn close(fd: usize) {
    assert_eq!(linux(CLOSE, [fd, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        linux(FCNTL, [fd, F_GETFD, 0, 0, 0, 0]),
        EBADF,
        "closed descriptor"
    );
}

fn drain() {
    // TCSBRK with a nonzero argument waits for pending tty output.
    assert_eq!(linux(IOCTL, [1, TCSBRK, 1, 0, 0, 0]), 0, "serial drain");
}

fn ptr<T>(value: &T) -> usize {
    core::ptr::from_ref(value).expose_provenance()
}

fn mut_ptr<T>(value: &mut T) -> usize {
    core::ptr::from_mut(value).expose_provenance()
}

fn write(mut bytes: &[u8]) -> fmt::Result {
    while !bytes.is_empty() {
        let written = linux(
            WRITE,
            [1, bytes.as_ptr().expose_provenance(), bytes.len(), 0, 0, 0],
        );
        let count = usize::try_from(written).map_err(|_| fmt::Error)?;
        if count == 0 {
            return Err(fmt::Error);
        }
        bytes = bytes.get(count..).ok_or(fmt::Error)?;
    }
    Ok(())
}

#[inline]
fn linux(number: usize, [first, second, third, fourth, fifth, sixth]: [usize; 6]) -> isize {
    let result: isize;
    // SAFETY: callers pass live buffers of the declared sizes to the Linux ABI.
    unsafe {
        asm!("syscall", inlateout("rax") number => result, in("rdi") first, in("rsi") second,
            in("rdx") third, in("r10") fourth, in("r8") fifth, in("r9") sixth,
            lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    result
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    if write(b"performance probe failed\n").is_err() {
        exit(2);
    }
    exit(1)
}

fn exit(status: usize) -> ! {
    // SAFETY: Linux syscall 231 terminates this process and never returns.
    unsafe { asm!("syscall", in("rax") 231_usize, in("rdi") status, options(noreturn, nostack)) }
}
