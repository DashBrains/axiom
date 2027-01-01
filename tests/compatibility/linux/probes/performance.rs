// SPDX-License-Identifier: MPL-2.0

#![no_std]
#![no_main]
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#![expect(
    unsafe_code,
    reason = "the probe defines its entry, stamps, and invokes Linux syscalls"
)]

#[path = "performance_fault.rs"]
mod fault;
#[path = "performance_memory.rs"]
mod memory;
#[path = "performance_mixed.rs"]
mod mixed;
#[path = "../../../kernel/performance/src/probe.rs"]
mod probe;
#[path = "performance_words.rs"]
mod words;

use core::arch::{asm, naked_asm};
use core::fmt::{self, Write};
use core::hint::black_box;
use core::panic::PanicInfo;
use probe::{
    BYTES, CaseResult, Clock, Counter, EMPTY, EXCHANGES, MESSAGE, SAMPLES, Samples, Serial, Series,
    TAIL, WARM_UP, pair_cpu, payload, record, stamped,
};

const AF_UNIX: usize = 1;
const SOCK_SEQPACKET: usize = 5;
const MSG_TRUNC: usize = 0x20;
const MSG_NOSIGNAL: usize = 0x4000;
const PACKET_LEN: isize = BYTES.cast_signed();
const ENOSYS: isize = -38;
const EPIPE: isize = -32;
const EBADF: isize = -9;
const READ: usize = 0;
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
const UID_CASE: &str = "forwarded-getuid";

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
    assert!(matches!(cpus, b'1' | b'4' | b'u'));
    // SAFETY: a nonzero first byte implies that the next byte exists.
    assert_eq!(unsafe { shape.wrapping_add(1).read() }, 0);

    static TICKS: Samples<SAMPLES> = Samples::new();
    let Some(samples) = TICKS.take() else {
        panic!("sample storage already in use");
    };
    let mut output = Serial(|bytes: &[u8]| {
        write(bytes)?;
        if bytes.starts_with(b"AXIOM_PERF case ") {
            assert_eq!(
                (read_byte(), read_byte()),
                (b'g', b'\n'),
                "case start command"
            );
        }
        Ok(())
    });
    if cpus == b'u' {
        assert!(forwarded_uid(&mut output, &Clock::on_cpu(0), samples).is_ok());
        exit(37);
    }
    // The echo server inherits CPU 0 across fork.
    pin(0);
    let online = u32::from(cpus - b'0');
    assert!(writeln!(output, "AXIOM_PERF 2 boot linux {}", char::from(cpus)).is_ok());
    let mode = (read_byte(), read_byte());
    assert!(matches!(mode, (b'c' | b's', b'\n')), "clock mode");
    if mode.0 == b'c' {
        assert!(output.calibrate("before", read_byte).is_ok());
        for cpu in 0..online {
            pin(cpu as usize);
            assert!(output.stamp_cost(cpu, samples).is_ok());
        }
        pin(0);
    }
    let clock = Clock::on_cpu(pair_cpu(cpus - b'0'));
    assert!(output.case_start(EMPTY).is_ok());
    drain();
    record(WARM_UP, samples, |_| timed_empty(&clock));
    assert!(
        output
            .case_end(
                online,
                CaseResult {
                    name: EMPTY,
                    series: &[Series::new(clock.cpu, samples)],
                    counts: &[]
                }
            )
            .is_ok()
    );

    let (client, server) = socket_pair();
    let child = linux(FORK, [0; 6]);
    if child == 0 {
        close(client);
        clock.check_cpu();
        serve(server, &clock, EXCHANGES);
        close(server);
        exit(0);
    }
    assert!(child > 0, "fork returned {child}");
    close(server);

    let mut reply = black_box([0u8; BYTES]);
    assert!(output.case_start(MESSAGE).is_ok());
    drain();
    record(WARM_UP, samples, |sequence| {
        let request = payload(sequence);
        let (ticks, result) = timed_exchange(&clock, client, (&request, &mut reply));
        check_echo(result, (&reply, &request));
        ticks
    });
    let request = payload(EXCHANGES - 1);
    let sent = linux(SENDTO, [client, ptr(&request), BYTES, MSG_NOSIGNAL, 0, 0]);
    let received = linux(
        RECVFROM,
        [client, mut_ptr(&mut reply), BYTES, MSG_TRUNC, 0, 0],
    );
    check_echo((sent, received), (&reply, &request));
    assert!(
        output
            .case_end(
                online,
                CaseResult {
                    name: MESSAGE,
                    series: &[Series::new(clock.cpu, samples)],
                    counts: &[Counter {
                        name: TAIL,
                        cpu: clock.cpu,
                        value: 1
                    }]
                }
            )
            .is_ok()
    );
    reap(child);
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
    assert!(probe::words::run::<words::Linux>(&mut output, online, samples).is_ok());
    assert!(probe::memory::run::<words::Linux, memory::Linux>(&mut output, online).is_ok());
    if online == 1 {
        assert!(fault::run(&mut output, &clock, samples).is_ok());
        assert!(output.case_start(UID_CASE).is_ok());
        drain();
        assert!(forwarded_uid(&mut output, &clock, samples).is_ok());
    } else {
        for pairs in [1, 4] {
            mixed::run(&mut output, pairs);
        }
    }
    if mode.0 == b'c' {
        assert!(output.calibrate("after", read_byte).is_ok());
    }
    assert!(writeln!(output, "AXIOM_PERF end").is_ok());
    exit(0)
}

#[inline(never)]
fn forwarded_uid(
    output: &mut Serial<impl FnMut(&[u8]) -> fmt::Result>,
    clock: &Clock,
    samples: &mut [u64],
) -> fmt::Result {
    let mut verified = 0;
    let mut sample = |sequence: usize| {
        let uid: u64;
        // SAFETY: Clock checked RDTSCP. Raw x86-64 getuid has no arguments.
        // The ignored first register lets Axiom check each service answer.
        let (before, after) = unsafe {
            stamped!(clock, ["mov eax, 102", "syscall", "mov {uid}, rax"],
                uid = lateout(reg) uid, in("rdi") sequence, out("r11") _,
            )
        };
        assert_eq!(uid, 0, "getuid");
        verified += 1;
        before.elapsed(after, clock.cpu)
    };
    record(WARM_UP, samples, &mut sample);
    sample(EXCHANGES - 1);
    output.case_end(
        1,
        CaseResult {
            name: UID_CASE,
            series: &[Series::new(0, samples)],
            counts: &[Counter {
                name: "uid-returns",
                cpu: 0,
                value: verified,
            }],
        },
    )
}

fn socket_pair() -> (usize, usize) {
    let mut sockets = [-1i32; 2];
    assert_eq!(
        linux(
            SOCKETPAIR,
            [AF_UNIX, SOCK_SEQPACKET, 0, mut_ptr(&mut sockets), 0, 0]
        ),
        0
    );
    let [client, server] = sockets.map(|fd| match usize::try_from(fd) {
        Ok(fd) => fd,
        Err(_) => panic!("invalid socket fd: {fd}"),
    });
    (client, server)
}

fn reap(child: isize) {
    let mut status = -1i32;
    assert_eq!(
        linux(
            WAIT4,
            [child.cast_unsigned(), mut_ptr(&mut status), 0, 0, 0, 0]
        ),
        child
    );
    assert_eq!(status, 0, "server exit status");
}

fn serve(end: usize, clock: &Clock, exchanges: usize) {
    let mut message = [0u8; BYTES];
    for _ in 0..exchanges {
        let received = linux(
            RECVFROM,
            [end, mut_ptr(&mut message), BYTES, MSG_TRUNC, 0, 0],
        );
        assert_eq!(received, PACKET_LEN, "server receive");
        let sent = linux(SENDTO, [end, ptr(&message), BYTES, MSG_NOSIGNAL, 0, 0]);
        assert_eq!(sent, PACKET_LEN, "server send");
    }
    clock.check_cpu();
}

fn check_echo(result: (isize, isize), (reply, request): (&[u8; BYTES], &[u8; BYTES])) {
    assert_eq!(result, (PACKET_LEN, PACKET_LEN), "message calls");
    assert_eq!(reply, request, "echo");
}

fn timed_empty(clock: &Clock) -> u64 {
    let result: isize;
    // SAFETY: Clock checked RDTSCP. An unassigned Linux syscall takes no
    // arguments. The assembly declares every clobbered register.
    let (before, after) = unsafe {
        stamped!(clock, ["mov rax, -1", "mov edx, 0", "syscall", "mov {result}, rax"],
            result = lateout(reg) result, out("r11") _,
            in("rdi") 0_usize, in("rsi") 0_usize, in("r10") 0_usize,
            in("r8") 0_usize, in("r9") 0_usize,
        )
    };
    assert_eq!(result, ENOSYS, "empty call");
    before.elapsed(after, clock.cpu)
}

fn timed_exchange(
    clock: &Clock,
    client: usize,
    (request, reply): (&[u8; BYTES], &mut [u8; BYTES]),
) -> (u64, (isize, isize)) {
    let (sent, received): (isize, isize);
    // SAFETY: Clock checked RDTSCP. These syscalls use the two live buffers
    // for the declared length and pass null addresses for the connected socket.
    // Each buffer register is reused for its result after the buffer is used.
    let (before, after) = unsafe {
        stamped!(clock, [
            "mov eax, {sendto}", "mov rsi, {send}", "mov edx, {bytes}", "mov r10d, {no_signal}",
            "syscall", "mov {send}, rax",
            "mov eax, {recvfrom}", "mov rsi, {receive}", "mov r10d, {trunc}",
            "syscall", "mov {receive}, rax",
        ],
            sendto = const SENDTO, recvfrom = const RECVFROM, bytes = const BYTES,
            no_signal = const MSG_NOSIGNAL, trunc = const MSG_TRUNC,
            send = inout(reg) ptr(request) => sent, receive = inout(reg) mut_ptr(reply) => received,
            in("rdi") client, out("rsi") _, out("r10") _, out("r11") _,
            in("r8") 0_usize, in("r9") 0_usize,
        )
    };
    (before.elapsed(after, clock.cpu), (sent, received))
}

fn pin(cpu: usize) {
    pin_task(0, cpu);
}

fn pin_task(pid: usize, cpu: usize) {
    let mask = 1_usize << cpu;
    assert_eq!(
        linux(
            SCHED_SETAFFINITY,
            [pid, size_of::<usize>(), ptr(&mask), 0, 0, 0]
        ),
        0,
        "affinity for CPU {cpu}",
    );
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

fn read_byte() -> u8 {
    let mut byte = 0u8;
    assert_eq!(
        linux(READ, [0, mut_ptr(&mut byte), 1, 0, 0, 0]),
        1,
        "serial input"
    );
    byte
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
fn panic(info: &PanicInfo<'_>) -> ! {
    struct Output;
    impl Write for Output {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            write(text.as_bytes())
        }
    }
    if writeln!(Output, "performance probe failed: {}", info.message()).is_err() {
        exit(2);
    }
    exit(1)
}

fn exit(status: usize) -> ! {
    // SAFETY: Linux syscall 231 terminates this process and never returns.
    unsafe { asm!("syscall", in("rax") 231_usize, in("rdi") status, options(noreturn, nostack)) }
}
