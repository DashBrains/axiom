//! Native empty call and message round trip in two ring-3 processes.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "the probe reads the TSC and invokes the native trap"
)]

mod probe;

use core::arch::asm;
use core::fmt;
use core::hint::black_box;

use probe::{
    BYTES, Clock, EMPTY, EXCHANGES, MESSAGE, MESSAGE_BYTES, Probe, SAMPLES, Serial, payload,
};
use user_runtime::abi::channel::{CallRequest, FOREVER, HandleInfo, MessageInfo};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::{AxiomError, syscall};
use user_runtime::{Start, Static, write_all};

user_runtime::main!(run);

const OK: (u64, u64) = (syscall::STATUS_OK, 0);

fn run(start: &Start) -> u64 {
    let Some(handle) = start.handle(1) else {
        return 1;
    };
    let end = u64::from(handle.to_raw());
    let clock = Clock::on_cpu_zero();
    match start.arg_bytes() {
        b"server" => serve(end),
        b"client" => {
            let Some(console) = start.console() else {
                return 1;
            };
            if client(
                &mut Serial(|bytes: &[u8]| write_all(console, bytes).map_err(|_| fmt::Error)),
                &clock,
                end,
            )
            .is_err()
            {
                return 1;
            }
        }
        _ => return 1,
    }
    assert_eq!(native(syscall::CLOSE, [end, 0, 0, 0, 0, 0]), OK);
    let mut info = HandleInfo::default();
    let address = core::ptr::from_mut(&mut info).expose_provenance() as u64;
    assert_eq!(
        native(syscall::HANDLE_INFO, [end, address, 0, 0, 0, 0]),
        failure(AxiomError::InvalidHandle),
    );
    0
}

fn client(output: &mut impl fmt::Write, clock: &Clock, end: u64) -> fmt::Result {
    static TICKS: Static<[u64; SAMPLES]> = Static::new([0; SAMPLES]);
    let samples = TICKS.take().ok_or(fmt::Error)?;
    // The native console polls the UART when writing each byte.
    let mut probe = Probe {
        output,
        samples,
        drain: || {},
    };
    probe.measure(EMPTY, |_| {
        let before = clock.stamp();
        let result = native(0, [0; 6]);
        let after = clock.stamp();
        assert_eq!(result, failure(AxiomError::InvalidArgument), "empty call");
        before.elapsed(after)
    })?;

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
    probe.measure(MESSAGE, |sequence| {
        request = payload(sequence);
        let before = clock.stamp();
        let result = native(syscall::CHANNEL_CALL, args);
        let after = clock.stamp();
        assert_eq!(result, OK, "channel call");
        assert_message(&info);
        assert_eq!(reply, request, "echo");
        before.elapsed(after)
    })?;
    assert_eq!(
        wait(end, Conditions::CLOSED),
        (0, Conditions::CLOSED.bits().into())
    );
    assert_eq!(
        native(syscall::CHANNEL_CALL, args),
        failure(AxiomError::PeerClosed),
        "missing peer"
    );
    Ok(())
}

fn serve(end: u64) {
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
    for _ in 0..EXCHANGES {
        assert_eq!(
            wait(end, Conditions::READABLE | Conditions::CLOSED),
            (0, Conditions::READABLE.bits().into())
        );
        assert_eq!(native(syscall::CHANNEL_RECEIVE, receive), OK);
        assert_message(&info);
        // Echo the reply tag unchanged. The kernel restores the original
        // two bytes for the caller, which checks the full reply after its stamp.
        assert_eq!(
            native(syscall::CHANNEL_SEND, [end, address, size, 0, 0, 0]),
            OK
        );
    }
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
