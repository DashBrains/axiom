//! COM1 work on the same secondary idle stack used by the access confirmation
//! tests. The boot CPU takes the real interrupt and schedules the reader.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use abi::device::{SERIAL_BREAK, SERIAL_FRAMING, SERIAL_OVERRUN, SERIAL_PARITY, SERIAL_PRESENT};
use abi::{Handle, Rights, syscall, version};
use cpu_state::CpuIndex;

use super::hooks::turns_until;
use super::proxy::{DATA, Proxy, raw};
use crate::arch::testing::{
    breakpoint, serial_interrupt, serial_loopback, serial_panic_boot,
    serial_test::{self, Point},
    with_timer_stopped,
};
use crate::arch::{self, InterruptSource, SourceSet};
use crate::console::{self, println};
use crate::objects::{self, device, with_objects};
use crate::process;
use crate::scheduler::{self, Block, ThreadState, clock, task};
use crate::synchronization::{Lock, LockName};

const ERRORS: u32 = SERIAL_OVERRUN | SERIAL_PARITY | SERIAL_FRAMING | SERIAL_BREAK;

static WORK: Lock<Option<fn()>> = Lock::new(LockName::Test, None);
static DONE: AtomicBool = AtomicBool::new(true);
static PROCESS: AtomicU32 = AtomicU32::new(0);
static INTERRUPT: AtomicU32 = AtomicU32::new(0);

const IDLE: u8 = 0;
const WAITING_FOR_HALT: u8 = 1;
const CLOSER_READY: u8 = 2;
static HALT: AtomicU8 = AtomicU8::new(IDLE);
static PANIC_HELD: AtomicBool = AtomicBool::new(false);
static CHECK_WAKE_ORDER: AtomicBool = AtomicBool::new(false);

fn peer() -> CpuIndex {
    CpuIndex::new(1).expect("secondary CPU")
}

fn submit(work: fn()) {
    assert!(DONE.swap(false, Ordering::AcqRel));
    *WORK.lock() = Some(work);
    arch::nudge(peer());
}

pub(crate) fn has_work(cpu: CpuIndex) -> bool {
    cpu == peer() && WORK.lock().is_some()
}

pub(crate) fn run_work() {
    let work = WORK.lock().take().expect("pending serial work");
    work();
    // The no-tick case relies on the production close to nudge the boot CPU.
    DONE.store(true, Ordering::Release);
}

fn spin_until(ready: impl Fn() -> bool) {
    while !ready() {
        core::hint::spin_loop();
    }
}

fn join() {
    spin_until(|| DONE.load(Ordering::Acquire));
}

fn claim(process: Handle) -> Handle {
    let owner = process::object_id(process).expect("serial driver process");
    with_objects(|arena, _| {
        process::with_handles_taken(arena, owner, |arena, handles| {
            device::create_serial_interrupt((arena, handles), owner, 0)
        })
    })
    .expect("claim the receiver")
}

fn claim_driver() {
    let handle = claim(driver());
    INTERRUPT.store(handle.to_raw(), Ordering::Relaxed);
}

fn driver() -> Handle {
    Handle::from_raw(PROCESS.load(Ordering::Relaxed))
}

fn interrupt() -> Handle {
    Handle::from_raw(INTERRUPT.load(Ordering::Relaxed))
}

fn close_driver() {
    process::close_in(driver(), interrupt()).expect("close the serial interrupt");
}

fn read(process: Handle) -> u32 {
    let owner = process::object_id(process).expect("serial driver process");
    with_objects(|arena, _| device::read_port(arena, owner, 0)).expect("read the receiver")
}

fn compete(point: Point, work: fn(), contender: impl FnOnce()) {
    serial_test::start(point);
    submit(work);
    spin_until(serial_test::waiting);
    contender();
    spin_until(serial_test::probed);
    serial_test::release();
    join();
    serial_test::finish();
}

fn count_and_signal() {
    // A previous delivery leaves the shared wait-set bit set. A synthetic IRQ
    // at the reset point must count for the next object and keep its bit.
    let old = claim(driver());
    let mut signals = SourceSet::EMPTY;
    signals.insert(InterruptSource::SERIAL);
    serial_interrupt();
    spin_until(|| signals.has_signal());
    process::close_in(driver(), old).expect("release previous receiver owner");
    assert!(
        signals.has_signal(),
        "fixture must leave a stale wait-set bit"
    );

    let quiet = claim(driver());
    assert!(
        !signals.has_signal(),
        "claim kept the previous wait-set bit"
    );
    process::close_in(driver(), quiet).expect("release quiet receiver owner");

    compete(Point::CountReset, claim_driver, serial_interrupt);
    assert_eq!(
        InterruptSource::SERIAL.deliveries(),
        1,
        "new delivery count"
    );
    assert!(signals.has_signal(), "new delivery lost its wait-set bit");
    process::close_in(driver(), interrupt()).expect("release new receiver owner");
    println!("serial-input: delivery count and wait-set bit passed");
}

fn drain_and_handler() {
    claim_driver();
    serial_loopback(b'a');
    serial_loopback(b'b');
    compete(Point::ByteRead, close_driver, serial_interrupt);

    assert_eq!(
        core::array::from_fn::<_, 3, _>(|_| console::try_read_byte()),
        [Some(b'a'), Some(b'b'), None],
        "close and handler must publish each byte once and in order"
    );
    println!("serial-input: concurrent drain passed");
}

fn output_on_peer() {
    console::write_str("serial-input: peer output\n");
}

fn output_errors(next: Handle) {
    claim_driver();
    serial_loopback(b'd');
    serial_test::inject_status_error();
    compete(Point::StatusRead, output_on_peer, serial_interrupt);
    assert_eq!(
        read(driver()),
        SERIAL_PRESENT | ERRORS | u32::from(b'd'),
        "counting the IRQ preserves the status of the waiting byte"
    );

    serial_loopback(b'e');
    serial_test::inject_status_error();
    compete(Point::StatusRead, output_on_peer, || {
        assert_eq!(
            read(driver()),
            SERIAL_PRESENT | ERRORS | u32::from(b'e'),
            "output errors belong to the byte read during polling"
        );
    });
    serial_loopback(b'f');
    assert_eq!(read(driver()), SERIAL_PRESENT | u32::from(b'f'));

    serial_loopback(b'i');
    serial_test::inject_status_error();
    breakpoint();
    assert_eq!(
        read(driver()),
        SERIAL_PRESENT | ERRORS | u32::from(b'i'),
        "the kernel breakpoint lost the input byte's errors"
    );

    serial_loopback(b'g');
    serial_test::inject_status_error();
    let mut handle = None;
    compete(Point::StatusOwner, output_on_peer, || {
        close_driver();
        handle = Some(claim(next));
    });
    assert_eq!(console::try_read_byte(), Some(b'g'));
    serial_loopback(b'h');
    assert_eq!(
        read(next),
        SERIAL_PRESENT | u32::from(b'h'),
        "the next owner sees no previous status errors"
    );
    process::close_in(next, handle.expect("new owner")).expect("release the receiver");
    println!("serial-input: output errors followed their byte and owner");
}

static DIAGNOSTIC_HELD: AtomicBool = AtomicBool::new(false);
static DIAGNOSTIC_RELEASE: AtomicBool = AtomicBool::new(false);
static DIAGNOSTIC_TAIL: AtomicBool = AtomicBool::new(false);

fn hold_for_diagnostic() {
    serial_test::hold(|| {
        DIAGNOSTIC_HELD.store(true, Ordering::Release);
        spin_until(|| DIAGNOSTIC_RELEASE.load(Ordering::Acquire));
    });
}

fn hold_for_diagnostic_tail() {
    spin_until(|| DIAGNOSTIC_TAIL.load(Ordering::Acquire));
    serial_test::hold_at(Point::DiagnosticTail);
}

struct DiagnosticLine;

impl fmt::Display for DiagnosticLine {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("serial-input: diagnostic ")?;
        DIAGNOSTIC_TAIL.store(true, Ordering::Release);
        spin_until(serial_test::waiting);
        out.write_str("line completed\n")
    }
}

fn diagnostic_contention() {
    submit(hold_for_diagnostic);
    spin_until(|| DIAGNOSTIC_HELD.load(Ordering::Acquire));
    let wrote = console::try_write_fmt(format_args!("serial-input: refused diagnostic\n"));
    DIAGNOSTIC_RELEASE.store(true, Ordering::Release);
    join();
    assert!(!wrote, "the first UART poll must decline a held receiver");

    serial_test::start(Point::DiagnosticTail);
    submit(hold_for_diagnostic_tail);
    let wrote = console::try_write_fmt(format_args!("{DiagnosticLine}"));
    serial_test::release();
    join();
    serial_test::finish();
    assert!(wrote && serial_test::probed(), "a started line must finish");
}

fn pulse_and_handler() {
    claim_driver();
    serial_loopback(b'a');
    serial_loopback(b'b');
    compete(Point::PulseLow, close_driver, serial_interrupt);

    assert_eq!(
        core::array::from_fn::<_, 4, _>(|_| console::try_read_byte()),
        [Some(b'a'), Some(b'b'), Some(b'c'), None],
        "a byte arrived during the pulse"
    );
    serial_test::mask_irq();
    println!("serial-input: receive pulse passed");
}

pub(crate) fn before_halt() {
    if arch::cpu_index() == CpuIndex::BOOT && HALT.load(Ordering::Relaxed) == WAITING_FOR_HALT {
        HALT.store(CLOSER_READY, Ordering::Release);
    }
}

fn close_at_halt() {
    spin_until(|| HALT.load(Ordering::Acquire) == CLOSER_READY);
    close_driver();
}

pub(crate) fn check_wake_order() {
    if CHECK_WAKE_ORDER.load(Ordering::Relaxed) {
        assert!(
            console::input_available(),
            "the return notified a CPU before publishing input"
        );
    }
}

fn wakes_idle_cpu() {
    claim_driver();
    serial_loopback(b'v');
    // CPU 2 is absent on this boot. Only the scheduler wake takes its bit.
    let idle_cpu = CpuIndex::new(2).expect("idle CPU fixture");
    let idle = scheduler::idle_mask();
    arch::without_interrupts(|| {
        assert!(!idle.set(idle_cpu));
        CHECK_WAKE_ORDER.store(true, Ordering::Relaxed);
        close_driver();
        CHECK_WAKE_ORDER.store(false, Ordering::Relaxed);
        assert!(
            !idle.contains(idle_cpu),
            "the return left the scheduler CPU asleep"
        );
    });
    assert_eq!(console::try_read_byte(), Some(b'v'));
}

fn wakes_reader(reader: &mut Proxy, console: Handle) {
    claim_driver();
    serial_loopback(b'w');
    reader.post(syscall::READ, [raw(console), DATA, 1, 0, 0]);
    assert!(
        turns_until(|| scheduler::state(reader.slot()) == ThreadState::Blocked(Block::Input)),
        "reader parked with the driver still holding input"
    );

    with_timer_stopped(|| {
        let tick = clock::ticks();
        task::take_wake();
        HALT.store(WAITING_FOR_HALT, Ordering::Relaxed);
        submit(close_at_halt);
        while !scheduler::kernel_wait(|| {
            HALT.load(Ordering::Acquire) == CLOSER_READY && task::take_wake()
        }) {}
        assert_eq!(HALT.swap(IDLE, Ordering::Relaxed), CLOSER_READY);
        join();

        assert_eq!(reader.finish(), Ok(1));
        let mut byte = [0];
        reader.read(DATA, &mut byte);
        assert_eq!(byte, *b"w");
        assert_eq!(clock::ticks(), tick, "the reader woke without a tick");
    });
    println!("serial-input: sleeping reader woke without a tick");
}

fn hold_for_panic() {
    serial_test::hold(|| {
        PANIC_HELD.store(true, Ordering::Release);
        loop {
            core::hint::spin_loop();
        }
    });
}

pub(super) fn run() {
    // The second boot adds a CPU to select the fatal path without a serial FIFO.
    if serial_panic_boot() {
        submit(hold_for_panic);
        spin_until(|| PANIC_HELD.load(Ordering::Acquire));
        panic!("serial-input: panic while a peer holds the receiver");
    }

    let driver = process::spawn(process::ProgramImage::Embedded, &[]).expect("driver process");
    let boot = objects::boot_handles().expect("boot handles");
    let (mut reader, handles) =
        Proxy::for_version(version::CURRENT, &[(boot.console, Rights::READ)]);
    let console = *handles.first().expect("console handle");
    PROCESS.store(driver.to_raw(), Ordering::Relaxed);

    serial_test::mask_irq();
    count_and_signal();
    drain_and_handler();
    output_errors(reader.process());
    diagnostic_contention();
    pulse_and_handler();
    wakes_idle_cpu();
    wakes_reader(&mut reader, console);
    process::close(driver).expect("close the driver process");
    println!("test serial-input: passed");
}
