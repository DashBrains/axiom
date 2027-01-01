//! Native ring-3 performance probe.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "the probe reads the TSC and invokes the native trap"
)]

mod fault;
mod memory;
mod mixed;
mod probe;
mod words;

use core::arch::asm;
use core::fmt;
use core::hint::black_box;

use probe::{
    BYTES, CaseResult, Clock, Counter, EMPTY, EXCHANGES, MESSAGE, MESSAGE_BYTES, SAMPLES, Samples,
    Serial, Series, TAIL, WARM_UP, pair_cpu, payload, record, stamped,
};
use user_runtime::abi::channel::{CallRequest, FOREVER, HandleInfo, MessageInfo};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::{AxiomError, syscall};
use user_runtime::{Start, read, write_all};

user_runtime::main!(run);

const OK: (u64, u64) = (syscall::STATUS_OK, 0);
static TICKS: Samples<SAMPLES> = Samples::new();

fn run(start: &Start) -> u64 {
    if let [b't', phase] = start.arg_bytes() {
        return run_clock(start, *phase);
    }
    let Some(handle) = start.handle(1) else {
        return 1;
    };
    let end = u64::from(handle.to_raw());
    if let [
        mode @ (b'm' | b'g' | b'w'),
        pairs @ (b'1' | b'4'),
        cpu @ b'0'..=b'3',
        role,
    ] = start.arg_bytes()
    {
        mixed::run(
            start,
            end,
            (
                usize::from(*pairs - b'0'),
                u32::from(*cpu - b'0'),
                *role,
                *mode,
            ),
        );
        return 0;
    }
    let [cpus, b' ', role @ ..] = start.arg_bytes() else {
        return 1;
    };
    let cpus = cpus.saturating_sub(b'0');
    let clock = Clock::on_cpu(pair_cpu(cpus));
    match role {
        b"server" => serve(
            end,
            &clock,
            (EXCHANGES, || {
                wait(end, Conditions::READABLE | Conditions::CLOSED)
            }),
        ),
        b"client" => {
            let Some(console) = start.console() else {
                return 1;
            };
            if client(
                &mut serial(console, &mut || read_byte(console)),
                &clock,
                (end, u32::from(cpus)),
            )
            .is_err()
            {
                return 1;
            }
        }
        _ => return 1,
    }
    assert_eq!(native(syscall::CLOSE, [end, 0, 0, 0, 0, 0]), OK);
    check_closed(end);
    0
}

fn run_clock(start: &Start, phase: u8) -> u64 {
    let Some(console) = start.console() else {
        return 1;
    };
    let mut read = || read_byte(console);
    let mut output = serial(console, &mut read);
    if phase == b'b' {
        let command = output.command();
        if command == (b's', b'\n') {
            return 0;
        }
        assert_eq!(command, (b'c', b'\n'), "clock mode");
        assert!(output.calibrate("before").is_ok());
        return 42;
    }
    if phase == b'a' {
        assert!(output.calibrate("after").is_ok());
        return 0;
    }
    assert!(matches!(phase, b'0'..=b'3'));
    let Some(samples) = TICKS.take() else {
        return 1;
    };
    assert!(output.stamp_cost(u32::from(phase - b'0'), samples).is_ok());
    0
}

fn serial(
    console: user_runtime::abi::Handle,
    read: &mut dyn FnMut() -> u8,
) -> Serial<'_, impl FnMut(&[u8]) -> fmt::Result> {
    Serial(
        move |bytes: &[u8]| write_all(console, bytes).map_err(|_| fmt::Error),
        read,
    )
}

fn read_byte(console: user_runtime::abi::Handle) -> u8 {
    let mut byte = 0;
    assert_eq!(read(console, core::slice::from_mut(&mut byte)), Ok(1));
    byte
}

fn check_closed(handle: u64) {
    let mut info = HandleInfo::default();
    let address = core::ptr::from_mut(&mut info).expose_provenance() as u64;
    assert_eq!(
        native(syscall::HANDLE_INFO, [handle, address, 0, 0, 0, 0]),
        failure(AxiomError::InvalidHandle),
    );
}

fn client(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    clock: &Clock,
    (end, cpus): (u64, u32),
) -> fmt::Result {
    let samples = TICKS.take().ok_or(fmt::Error)?;
    output.case_start(EMPTY)?;
    record(WARM_UP, samples, |_| {
        let (ticks, result) = timed_native::<0, 0>(clock, 0, 0);
        assert_eq!(result, failure(AxiomError::InvalidArgument), "empty call");
        ticks
    });
    output.case_end(
        cpus,
        CaseResult {
            name: EMPTY,
            series: &[Series::new(clock.cpu, samples)],
            counts: &[],
        },
    )?;

    let mut request = [0u8; BYTES];
    let mut reply = [0u8; BYTES];
    let mut info = MessageInfo::default();
    black_box((&mut request, &mut reply, &mut info));
    let call = CallRequest {
        request_bytes: request.as_ptr().expose_provenance() as u64,
        reply_bytes: reply.as_mut_ptr().expose_provenance() as u64,
        info: core::ptr::from_mut(&mut info).expose_provenance() as u64,
        request_length: MESSAGE_BYTES,
        reply_capacity: MESSAGE_BYTES,
        ..CallRequest::default()
    };
    let args = [
        end,
        core::ptr::from_ref(&call).expose_provenance() as u64,
        FOREVER,
        0,
        0,
        0,
    ];
    let [_, call, ..] = args;
    output.case_start(MESSAGE)?;
    #[cfg(feature = "lock-study-counters")]
    words::fixture(8, 1, 0);
    record(WARM_UP, samples, |sequence| {
        request = payload(sequence);
        let (ticks, result) = timed_native::<{ syscall::CHANNEL_CALL }, -1>(clock, end, call);
        check_echo(result, &info, (&reply, &request));
        ticks
    });
    request = payload(EXCHANGES - 1);
    check_echo(
        native(syscall::CHANNEL_CALL, args),
        &info,
        (&reply, &request),
    );
    #[cfg(feature = "lock-study-counters")]
    words::fixture(9, 1, 0);
    let counts = [
        Counter {
            name: TAIL,
            cpu: clock.cpu,
            value: 1,
        },
        Counter {
            name: "inactive-nudges",
            cpu: 0,
            value: words::nudges(),
        },
    ];
    output.case_end(
        cpus,
        CaseResult {
            name: MESSAGE,
            series: &[Series::new(clock.cpu, samples)],
            counts: &counts[..if cpus == 4 { 2 } else { 1 }],
        },
    )?;
    assert_eq!(
        wait(end, Conditions::CLOSED),
        (0, Conditions::CLOSED.bits().into())
    );
    assert_eq!(
        native(syscall::CHANNEL_CALL, args),
        failure(AxiomError::PeerClosed),
        "missing peer"
    );
    probe::words::run::<words::Native>(output, cpus, samples)?;
    probe::memory::run::<words::Native, memory::Native>(output, cpus)?;
    if cpus == 1 {
        fault::run(output, clock, samples)?;
    }
    Ok(())
}

fn serve(end: u64, clock: &Clock, (exchanges, mut on_ready): (usize, impl FnMut() -> (u64, u64))) {
    let mut message = [0u8; BYTES];
    let mut info = MessageInfo::default();
    let address = message.as_mut_ptr().expose_provenance() as u64;
    let size = BYTES as u64;
    let receive = [
        end,
        address,
        size,
        0,
        0,
        core::ptr::from_mut(&mut info).expose_provenance() as u64,
    ];
    for _ in 0..exchanges {
        assert_eq!(on_ready(), (0, Conditions::READABLE.bits().into()));
        assert_eq!(native(syscall::CHANNEL_RECEIVE, receive), OK);
        assert_message(&info);
        // Echo the reply tag unchanged. The kernel restores the original
        // two bytes for the caller, which checks the full reply after its stamp.
        assert_eq!(
            native(syscall::CHANNEL_SEND, [end, address, size, 0, 0, 0]),
            OK
        );
    }
    clock.check_cpu();
}

fn check_echo(
    result: (u64, u64),
    info: &MessageInfo,
    (reply, request): (&[u8; BYTES], &[u8; BYTES]),
) {
    assert_eq!(result, OK, "channel call");
    assert_message(info);
    assert_eq!(reply, request, "echo");
}

fn timed_native<const NUMBER: u64, const DEADLINE: i64>(
    clock: &Clock,
    end: u64,
    request: u64,
) -> (u64, (u64, u64)) {
    let (status, value): (u64, u64);
    // SAFETY: Clock checked RDTSCP. The caller supplies the live CallRequest
    // for CHANNEL_CALL or zero arguments for the empty call. The ABI preserves
    // the other registers across int 0x80.
    let (before, after) = unsafe {
        stamped!(clock, [
            "mov rax, {number}", "mov rdx, {deadline}", "int 0x80",
            "mov {status}, rax", "mov {value}, rdx",
        ],
            number = const NUMBER, deadline = const DEADLINE,
            status = lateout(reg) status, value = lateout(reg) value,
            in("rdi") end, in("rsi") request, in("r10") 0_u64, in("r8") 0_u64, in("r9") 0_u64,
        )
    };
    (before.elapsed(after, clock.cpu), (status, value))
}

fn assert_message(info: &MessageInfo) {
    assert_eq!((info.byte_count, info.handle_count), (MESSAGE_BYTES, 0));
}

fn wait(end: u64, conditions: Conditions) -> (u64, u64) {
    native(
        syscall::OBJECT_WAIT,
        [end, conditions.bits().into(), FOREVER, 0, 0, 0],
    )
}

fn failure(error: AxiomError) -> (u64, u64) {
    (u64::from(error.code()), 0)
}

#[inline]
fn native(number: u64, [first, second, third, fourth, fifth, sixth]: [u64; 6]) -> (u64, u64) {
    let (status, value);
    // SAFETY: these native calls access only live buffers of the declared lengths.
    unsafe {
        asm!("int 0x80", inlateout("rax") number => status, in("rdi") first, in("rsi") second,
            inlateout("rdx") third => value, in("r10") fourth, in("r8") fifth, in("r9") sixth,
            options(nostack));
    }
    (status, value)
}
