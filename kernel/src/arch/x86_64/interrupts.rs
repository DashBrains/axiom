//! The IDT, the handlers of its vectors, and the interrupt-controller takeover. The code
//! that calls a handler and returns from it is in `entry.rs`.

mod firmware;

use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use abi::memory::Permissions;
use acpi_tables::{Error as AcpiError, IoApicRoute, Madt, Trigger};
use cpu_state::CpuIndex;
use spin::Once;
use x86_64::instructions::interrupts as cpu_interrupts;
use x86_64::registers::control::Cr2;
use x86_64::structures::idt::{InterruptDescriptorTable, PageFaultErrorCode};
use x86_64::{PrivilegeLevel, VirtAddr};

use super::calibration::{self, Device};
use super::cpu_start;
use super::entry::{self, Frame};
use super::gdt::{self, DEBUG_IST_INDEX, DOUBLE_FAULT_IST_INDEX, NMI_IST_INDEX};
use super::io_apic::Controller;
use super::local_apic::LocalApic;
use super::message_interrupts;
use super::user::{self, FaultKind, FaultSite};
use super::{pic, serial as uart};
use crate::arch::FirmwareRanges;
use crate::memory::frame::{FRAME_BYTES, FRAME_SIZE};
use crate::memory::{MemoryError, mmio};
use crate::scheduler::{self, clock, task};
use crate::synchronization;

pub(super) const DEBUG_VECTOR: u8 = 1;
pub(super) const NMI_VECTOR: u8 = 2;
pub(super) const BREAKPOINT_VECTOR: u8 = 3;
pub(super) const DOUBLE_FAULT_VECTOR: u8 = 8;
pub(super) const PAGE_FAULT_VECTOR: u8 = 14;
pub(super) const MACHINE_CHECK_VECTOR: u8 = 18;
pub(super) const COM1_VECTOR: u8 = 48;
pub(super) const TIMER_VECTOR: u8 = 240;
pub(super) const ERROR_VECTOR: u8 = 241;
pub(super) const NUDGE_VECTOR: u8 = 242;
pub(super) const SPURIOUS_VECTOR: u8 = 255;
const COM1_SOURCE: u8 = 4;
const MAX_CONTROLLERS: usize = 8;

static TAKEOVER_IDT: Once<InterruptDescriptorTable> = Once::new();
static FINAL_IDT: Once<InterruptDescriptorTable> = Once::new();
static LOCAL: Once<LocalApic> = Once::new();
static STARTED: AtomicBool = AtomicBool::new(false);
static FIRMWARE_RANGES: Once<FirmwareRanges> = Once::new();
static TAKEOVER_COUNTS: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];
static ERROR_BITS: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptError {
    NoAcpiRoot,
    UnsupportedAcpiRevision,
    BadAcpiRoot,
    NoMadt,
    BadMadt,
    OutOfMemory,
    NoLocalApic,
    LocalApicDisabled,
    X2ApicMode,
    BadApicId,
    BadControllerPage,
    BadIoApic,
    NoIoApicForCom1,
    ReservedCom1Flags,
    LevelCom1,
    DeliveryPending,
    TakeoverFailed,
    NoClockReference,
}

pub(super) fn init() {
    TAKEOVER_IDT.call_once(idt::<true>).load();
}

/// The address of an entry, for its gate.
fn address(entry: unsafe extern "sysv64" fn()) -> VirtAddr {
    VirtAddr::new(entry as usize as u64)
}

/// Every gate is an interrupt gate, so an entry starts with interrupts off (E2).
fn idt<const TAKEOVER: bool>() -> InterruptDescriptorTable {
    let mut idt = InterruptDescriptorTable::new();

    macro_rules! exceptions {
        ($($gate:ident => $entry:path;)*) => { $(
            // SAFETY: the entry is for this vector, saves every register, and returns with
            // `iretq` if its handler returns.
            unsafe { idt.$gate.set_handler_addr(address($entry)) };
        )* };
    }
    exceptions! {
        divide_error => entry::exception::<0>;
        overflow => entry::exception::<4>;
        bound_range_exceeded => entry::exception::<5>;
        invalid_opcode => entry::exception::<6>;
        device_not_available => entry::exception::<7>;
        invalid_tss => entry::exception_with_error::<10>;
        segment_not_present => entry::exception_with_error::<11>;
        stack_segment_fault => entry::exception_with_error::<12>;
        general_protection_fault => entry::exception_with_error::<13>;
        page_fault => entry::page_fault;
        x87_floating_point => entry::exception::<16>;
        alignment_check => entry::exception_with_error::<17>;
        simd_floating_point => entry::exception::<19>;
    }

    // SAFETY: as for the other exceptions. The handler looks at where the breakpoint comes
    // from, so ring 3 can use the gate (E8).
    unsafe { idt.breakpoint.set_handler_addr(address(entry::breakpoint)) }
        .set_privilege_level(PrivilegeLevel::Ring3);

    // These can come while the stack pointer is not the kernel's (E9).
    macro_rules! on_own_stack {
        ($($gate:ident => $entry:path, $stack:expr;)*) => { $(
            // SAFETY: as for the other exceptions, and `gdt::init` gave each CPU this
            // stack. A handler that shares it with another one never returns on it.
            unsafe { idt.$gate.set_handler_addr(address($entry)).set_stack_index($stack) };
        )* };
    }
    on_own_stack! {
        double_fault => entry::double_fault, DOUBLE_FAULT_IST_INDEX;
        non_maskable_interrupt => entry::nmi, NMI_IST_INDEX;
        debug => entry::debug, DEBUG_IST_INDEX;
        machine_check => entry::machine_check, DEBUG_IST_INDEX;
    }

    macro_rules! vectors {
        ($base:literal, $($offset:literal),+ $(,)?) => { $({
            let entry = if TAKEOVER {
                entry::takeover::<{ $base + $offset }>
            } else {
                entry::message::<{ $base + $offset }>
            };
            // SAFETY: as for the exceptions.
            unsafe { idt[$base + $offset].set_handler_addr(address(entry)) };
        })+ };
    }
    macro_rules! vector_blocks {
        ($($base:literal),+ $(,)?) => { $(
            vectors!($base, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        )+ };
    }
    vector_blocks!(
        32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 240
    );

    if !TAKEOVER {
        install_runtime_gates(&mut idt);
    }
    idt
}

fn install_runtime_gates(idt: &mut InterruptDescriptorTable) {
    // SAFETY: the entry saves every register, and returns with `iretq` to ring 3, which is
    // the only caller that its handler accepts.
    unsafe { idt[abi::syscall::VECTOR].set_handler_addr(address(entry::system_call)) }
        .set_privilege_level(PrivilegeLevel::Ring3);

    macro_rules! interrupts {
        ($($vector:expr => $entry:path;)*) => { $(
            // SAFETY: the entry is for this vector, saves every register, and returns with
            // `iretq`.
            unsafe { idt[$vector].set_handler_addr(address($entry)) };
        )* };
    }
    interrupts! {
        TIMER_VECTOR => entry::timer;
        COM1_VECTOR => entry::serial;
        ERROR_VECTOR => entry::apic_error;
        NUDGE_VECTOR => entry::nudge;
    }
}

/// Every external vector while the kernel takes the controllers over.
pub(super) extern "sysv64" fn takeover_interrupt(frame: &mut Frame) {
    let vector = frame.vector();
    let _handler = synchronization::enter_handler();
    if let Some(count) = TAKEOVER_COUNTS.get(usize::from(vector)) {
        count.fetch_add(1, Ordering::Relaxed);
    }
    #[cfg(feature = "test-apic")]
    if vector == HELD_VECTOR && HOLD_INTERRUPT.swap(false, Ordering::Relaxed) {
        return;
    }
    if vector != SPURIOUS_VECTOR && local().in_service(vector) {
        local().acknowledge();
    }
}

/// Every external vector that has no handler of its own: the messages of devices, and the
/// spurious vector.
pub(super) extern "sysv64" fn message(frame: &mut Frame) {
    let vector = frame.vector();
    let _handler = synchronization::enter_handler();
    if vector != SPURIOUS_VECTOR {
        if !message_interrupts::deliver(vector) {
            panic!("unexpected interrupt vector {vector}");
        }
        wake_for_device();
        local().acknowledge();
        #[cfg(feature = "test-apic")]
        assert!(!local().in_service(vector), "message interrupt missed EOI");
    }

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(vector);
}

/// Wakes whoever waits for what a device has just reported: the kernel thread, and one
/// idle CPU for the threads.
pub(super) fn wake_for_device() {
    task::wake();
    scheduler::wake_one_cpu();
}

pub(super) extern "sysv64" fn nmi(frame: &mut Frame) {
    if cpu_start::on_nmi() {
        return;
    }
    #[cfg(feature = "test-cpu-data")]
    if super::testing::cpu_data::takes_nmi() {
        return;
    }
    #[cfg(feature = "test-exceptions")]
    if super::testing::exceptions::takes_nmi(frame) {
        return;
    }
    #[cfg(not(feature = "test-exceptions"))]
    let _ = frame;

    panic!("EXCEPTION: NMI");
}

/// `protection::init` turns machine checks on. The kernel recovers from none, so this only
/// names one that comes.
pub(super) extern "sysv64" fn machine_check(frame: &mut Frame) {
    panic!(
        "EXCEPTION: MACHINE CHECK, ip {:#x}, sp {:#x}",
        frame.instruction_pointer(),
        frame.stack_pointer()
    );
}

/// `int3`, which any ring can use. In a program it is a fault, and one of the kernel is
/// only reported.
pub(super) extern "sysv64" fn breakpoint(frame: &mut Frame) {
    if frame.is_from_user() {
        let site = FaultSite::of(frame);
        user::contain_fault(frame, FaultKind::Breakpoint, site);
        return;
    }

    let _handler = synchronization::enter_handler();
    uart::write_breakpoint(format_args!(
        "EXCEPTION: BREAKPOINT at {:#x}\n",
        frame.instruction_pointer()
    ));

    #[cfg(feature = "test-exceptions")]
    super::testing::exceptions::after_breakpoint(frame);
    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(BREAKPOINT_VECTOR);
}

/// Contains an exception taken at CPL 3, and one of the return to it. Any other one is
/// fatal, also a debug trap, which no program can cause in the kernel (E10).
pub(super) extern "sysv64" fn exception(frame: &mut Frame) {
    let vector = frame.vector();
    let Some(kind) = FaultKind::from_vector(vector) else {
        panic!("exception vector {vector} has no fault kind");
    };
    if frame.is_from_user() {
        let site = FaultSite::of(frame);
        user::contain_fault(frame, kind, site);
        return;
    }
    // Only these three say that the CPU has refused the frame, and they have no stack of the
    // CPU. The thread stops below, which it must not do on such a stack (E10).
    let is_refusal = matches!(
        kind,
        FaultKind::GeneralProtection | FaultKind::SegmentNotPresent | FaultKind::StackSegment
    );
    if is_refusal && frame.instruction_pointer() == entry::return_to_user() {
        user::contain_refused_return(kind, frame.error());
    }

    panic!(
        "EXCEPTION: {}, error {:#x}, ip {:#x}, sp {:#x}",
        kind.name(),
        frame.error(),
        frame.instruction_pointer(),
        frame.stack_pointer()
    );
}

/// What a page fault of a program needed, by its raw error code. `None` if the reason is
/// not only the access: another bit is set, such as the one for a reserved bit in an entry,
/// or the CPU did not access the page for the program. No change of the page tables by the
/// kernel answers such a fault, so nobody compares them, and the program does not repeat it.
pub(super) const fn needed_access(error: u64) -> Option<Permissions> {
    const USER: u64 = PageFaultErrorCode::USER_MODE.bits();
    const WRITE: u64 = PageFaultErrorCode::CAUSED_BY_WRITE.bits();
    const FETCH: u64 = PageFaultErrorCode::INSTRUCTION_FETCH.bits();
    const KNOWN: u64 = PageFaultErrorCode::PROTECTION_VIOLATION.bits() | USER | WRITE | FETCH;

    if error & !KNOWN != 0 || error & USER == 0 {
        return None;
    }
    Some(if error & FETCH != 0 {
        Permissions::EXECUTE
    } else if error & WRITE != 0 {
        Permissions::WRITE
    } else {
        Permissions::READ
    })
}

/// A page fault of the kernel is always fatal, also at the return to ring 3: it says
/// nothing about the frame there, but that the stack or the GDT is not mapped.
pub(super) extern "sysv64" fn page_fault(frame: &mut Frame) {
    if frame.is_from_user() {
        let site = FaultSite {
            address: Some(Cr2::read_raw()),
            ..FaultSite::of(frame)
        };
        match needed_access(frame.error()) {
            Some(access) => user::page_fault(frame, site, access),
            None => user::contain_fault(frame, FaultKind::PageFault, site),
        }
        return;
    }

    let error = PageFaultErrorCode::from_bits_truncate(frame.error());

    match Cr2::read() {
        Ok(addr) => panic!(
            "EXCEPTION: PAGE FAULT accessing {:#x}, error {:?}, ip {:#x}, sp {:#x}",
            addr.as_u64(),
            error,
            frame.instruction_pointer(),
            frame.stack_pointer()
        ),
        Err(_) => panic!(
            "EXCEPTION: PAGE FAULT at non-canonical address, error {:?}, ip {:#x}",
            error,
            frame.instruction_pointer()
        ),
    }
}

pub(super) extern "sysv64" fn double_fault(frame: &mut Frame) {
    #[cfg(feature = "test-cpu-data")]
    super::testing::cpu_data::nmi_in_double_fault();

    panic!(
        "EXCEPTION: DOUBLE FAULT, ip {:#x}, sp {:#x}",
        frame.instruction_pointer(),
        frame.stack_pointer()
    );
}

/// Counts and acknowledges a tick before any ring-3 preemption. After that the
/// code is no longer part of a handler, so it can take the scheduler lock: no
/// kernel code was interrupted.
pub(super) extern "sysv64" fn timer(frame: &mut Frame) {
    #[cfg(feature = "linux-cost-hooks")]
    crate::tests::linux_cost::interrupt(if frame.is_from_user() { 3 } else { 0 });
    count_tick();

    if frame.is_from_user() {
        scheduler::charge_tick();
        #[cfg(feature = "test-tickets-stop")]
        crate::tests::tickets_stop::before_preempt();
        scheduler::preempt();
    }
}

pub(super) extern "sysv64" fn nudge(_frame: &mut Frame) {
    #[cfg(feature = "linux-cost-hooks")]
    crate::tests::linux_cost::interrupt(if _frame.is_from_user() { 3 } else { 0 });
    let _handler = synchronization::enter_handler();
    local().acknowledge();
    entry::answer_kernel_entry(gdt::cpu_index());
    super::paging::answer_confirmation();
    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(NUDGE_VECTOR);
    #[cfg(any(feature = "test-cpu-start", feature = "test-cpu-start-late"))]
    {
        assert!(
            !local().in_service(NUDGE_VECTOR),
            "the nudge was not acknowledged"
        );
        cpu_start::testing::note_nudge();
    }
}

fn count_tick() {
    let _handler = synchronization::enter_handler();
    let cpu = gdt::cpu_index();
    cpu_start::count_tick(cpu);
    entry::answer_kernel_entry(cpu);
    super::paging::answer_confirmation();
    if cpu == CpuIndex::BOOT {
        clock::tick();
        task::wake_here();
    }

    let local = local();
    #[cfg(feature = "test-apic")]
    if cpu == CpuIndex::BOOT {
        check_spurious(local);
    }
    local.acknowledge();
    #[cfg(feature = "qemu-test")]
    assert!(
        !local.in_service(TIMER_VECTOR),
        "timer interrupt was not acknowledged before switching"
    );

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(TIMER_VECTOR);
    #[cfg(feature = "test-cpu-start")]
    cpu_start::testing::note_tick(cpu, local);
}

pub(super) extern "sysv64" fn serial(_frame: &mut Frame) {
    let _handler = synchronization::enter_handler();
    uart::receive_interrupt();
    // The performance harness receives serial commands only on the boot CPU.
    #[cfg(not(feature = "test-performance"))]
    wake_for_device();
    #[cfg(feature = "test-performance")]
    task::wake();
    local().acknowledge();

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(COM1_VECTOR);
}

pub(super) extern "sysv64" fn apic_error(_frame: &mut Frame) {
    let _handler = synchronization::enter_handler();
    let local = local();
    ERROR_BITS.fetch_or(local.collect_error(), Ordering::Relaxed);
    local.acknowledge();
    #[cfg(feature = "test-apic")]
    ERROR_ENTRIES.fetch_add(1, Ordering::Relaxed);

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(ERROR_VECTOR);
}

/// Whether this CPU, which the messages of all devices name, still has a message of
/// `vector` to take, or is in its handler.
pub(super) fn is_outstanding(vector: u8) -> bool {
    assert_eq!(
        gdt::cpu_index(),
        CpuIndex::BOOT,
        "another CPU looks for a message to the boot CPU (I6)"
    );

    // In this order: a message goes from the first state to the second one.
    local().pending(vector) || local().in_service(vector)
}

pub(super) fn mapped_local() -> Option<&'static LocalApic> {
    LOCAL.get()
}

pub(super) fn load_final_idt() {
    if let Some(idt) = FINAL_IDT.get() {
        idt.load();
    } else {
        super::halt_forever();
    }
}

fn local() -> &'static LocalApic {
    match LOCAL.get() {
        Some(local) => local,
        None => panic!("interrupt entered before the local APIC was mapped"),
    }
}

pub(super) fn map_controller(physical: u64) -> Result<mmio::MmioRegion, InterruptError> {
    if physical == 0 {
        return Err(InterruptError::BadControllerPage);
    }
    mmio::map(physical, FRAME_SIZE)
        .map_err(|error| match error {
            MemoryError::OutOfFrames | MemoryError::OutOfHeap | MemoryError::WindowFull => {
                InterruptError::OutOfMemory
            }
            MemoryError::AlreadyInitialized
            | MemoryError::NotInitialized
            | MemoryError::MissingPhysicalMemoryMapping
            | MemoryError::InvalidFramebufferMapping
            | MemoryError::Map(_)
            | MemoryError::NotDeviceMemory => InterruptError::BadControllerPage,
        })?
        .region(0, FRAME_BYTES)
        .ok_or(InterruptError::BadControllerPage)
}

/// The boot CPU, which takes the interrupts of all devices. It becomes visible only
/// when the final interrupt path is ready.
pub(super) fn interrupt_destination() -> Option<u8> {
    STARTED
        .load(Ordering::Acquire)
        .then(cpu_start::boot_apic_id)
}

/// Runs once with IRQs masked after the heap and scheduler are ready.
/// The first success enables IRQs. A failure is fatal to boot.
pub(crate) fn start_interrupts(root: Option<u64>) -> Result<(), InterruptError> {
    if STARTED.load(Ordering::Acquire) {
        return Ok(());
    }

    #[cfg(feature = "test-apic")]
    message_interrupts::verify_before_start();

    let root = if cfg!(feature = "test-apic-no-acpi") {
        None
    } else {
        root
    };
    let tables = firmware::read(root)?;
    let local_apic = LocalApic::map()?;
    let id = local_apic.id()?;
    let wiring = Wiring::map(&tables.madt, local_apic.physical)?;
    let controllers = tables.config_space.map(|mut memory| {
        memory.extend(wiring.pages());
        memory.push(page(local_apic.physical));
        memory
    });
    FIRMWARE_RANGES.call_once(|| FirmwareRanges {
        controllers,
        ports: tables.ports,
    });
    let local = LOCAL.call_once(|| local_apic);

    takeover(local, &wiring)?;
    FINAL_IDT.call_once(idt::<false>).load();

    let rate = calibrate(local, tables.pm_timer_port)?;
    let count = calibration::periodic_count(rate);
    wiring.route_serial(id);
    cpu_start::start(&tables.madt, local, (id, count));
    local.start_periodic(count);

    #[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
    check_start(local, tables.pm_timer_port, count);

    STARTED.store(true, Ordering::Release);
    cpu_interrupts::enable();
    Ok(())
}

/// The ranges that the firmware tables name. Before [`start_interrupts`] none
/// of them is known.
pub(crate) fn firmware_ranges() -> &'static FirmwareRanges {
    static UNKNOWN: FirmwareRanges = FirmwareRanges {
        controllers: None,
        ports: None,
    };
    FIRMWARE_RANGES.get().unwrap_or(&UNKNOWN)
}

/// The page that holds the registers at `physical`.
fn page(physical: u64) -> Range<u64> {
    let start = physical & !(FRAME_SIZE - 1);
    start..start.saturating_add(FRAME_SIZE)
}

struct Wiring {
    controllers: [Option<Controller>; MAX_CONTROLLERS],
    serial: IoApicRoute,
}

impl Wiring {
    fn map(madt: &Madt, local_address: u64) -> Result<Self, InterruptError> {
        let mut controllers = [None; MAX_CONTROLLERS];
        let mut last_pins = [0; MAX_CONTROLLERS];
        for ((slot, last_pin), descriptor) in controllers
            .iter_mut()
            .zip(&mut last_pins)
            .zip(madt.io_apics())
        {
            let controller = Controller::map(descriptor, local_address)?;
            *last_pin = controller.last_pin;
            *slot = Some(controller);
        }
        let pins = last_pins
            .get(..madt.io_apics().count())
            .ok_or(InterruptError::BadIoApic)?;
        let serial = madt.io_apic_route(COM1_SOURCE, pins).map_err(|error| {
            if matches!(error, AcpiError::NoIoApicForGsi(_)) {
                InterruptError::NoIoApicForCom1
            } else if matches!(
                error,
                AcpiError::ReservedPolarity(_) | AcpiError::ReservedTrigger(_)
            ) {
                InterruptError::ReservedCom1Flags
            } else {
                InterruptError::BadIoApic
            }
        })?;
        if serial.trigger == Trigger::Level {
            return Err(InterruptError::LevelCom1);
        }

        Ok(Self {
            controllers,
            serial,
        })
    }

    fn pages(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        self.controllers
            .iter()
            .flatten()
            .map(|controller| page(u64::from(controller.descriptor.address)))
    }

    fn route_serial(&self, destination: u8) {
        let route = self.serial;
        for controller in self.controllers.iter().flatten() {
            if controller.descriptor == route.controller {
                controller.route_serial(route, destination);
            }
            #[cfg(feature = "test-apic")]
            controller
                .check_masks((controller.descriptor == route.controller).then_some(route.pin));
        }
    }
}

fn takeover(local: &LocalApic, wiring: &Wiring) -> Result<(), InterruptError> {
    // SAFETY: startup has masked CPU interrupts and only this boot CPU
    // programs the legacy interrupt controllers.
    if !unsafe { pic::disable() } {
        return Err(InterruptError::TakeoverFailed);
    }
    #[cfg(feature = "test-apic")]
    let (seeded_controller, seeded_pin) = {
        let seeded = wiring.controllers.iter().flatten().find_map(|controller| {
            let serial = wiring.serial;
            let serial_pin = (controller.descriptor == serial.controller).then_some(serial.pin);
            controller
                .seed_unused_pin(serial_pin)
                .map(|pin| (controller, pin))
        });
        let Some(seeded) = seeded else {
            panic!("test requires an unused I/O APIC pin");
        };
        seeded
    };
    for controller in wiring.controllers.iter().flatten() {
        controller.mask_pins();
    }
    for controller in wiring.controllers.iter().flatten() {
        controller.wait_for_delivery_idle()?;
    }
    #[cfg(feature = "test-apic")]
    seeded_controller.check_takeover_pin(seeded_pin);

    #[cfg(feature = "test-apic")]
    local.seed_extint();
    local.prepare();
    #[cfg(feature = "test-apic")]
    stage_takeover(local);

    for _ in 0..256 {
        if !local.has_in_service() {
            break;
        }
        local.acknowledge();
    }
    if local.has_in_service() || local.exception_pending() {
        return Err(InterruptError::TakeoverFailed);
    }

    // A forwarded PIC interrupt can be waiting without setting an IRR bit.
    deliver_pending();
    for _ in 0..256 {
        if local.exception_pending() {
            return Err(InterruptError::TakeoverFailed);
        }
        if !local.has_pending() {
            break;
        }
        deliver_pending();
    }
    if local.has_pending() || local.has_in_service() {
        return Err(InterruptError::TakeoverFailed);
    }

    #[cfg(feature = "test-apic")]
    check_takeover(local);

    Ok(())
}

fn deliver_pending() {
    // SAFETY: the takeover table is loaded, its handlers return, and the
    // boot CPU holds no locks. The nop ends STI's interrupt shadow. CLI
    // restores the caller's masked state before the loop reads the APIC.
    unsafe { core::arch::asm!("sti", "nop", "cli") };
}

enum SourceFailure {
    Absent,
    Disabled,
    Calibration(calibration::Failure),
}

impl core::fmt::Display for SourceFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Absent => f.write_str("absent"),
            Self::Disabled => f.write_str("disabled"),
            Self::Calibration(failure) => failure.fmt(f),
        }
    }
}

fn calibrate(local: &LocalApic, pm_port: Option<u16>) -> Result<u32, InterruptError> {
    let pm = if cfg!(any(
        feature = "test-apic-pit",
        feature = "test-apic-no-reference"
    )) {
        Err(SourceFailure::Disabled)
    } else {
        match pm_port {
            Some(port) => Device::PowerManagement(port)
                .calibrate(local)
                .map_err(SourceFailure::Calibration),
            None => Err(SourceFailure::Absent),
        }
    };
    let pm_failure = match pm {
        Ok(rate) => {
            #[cfg(feature = "test-apic")]
            check_reference_agreement(local, rate);
            return Ok(rate);
        }
        Err(failure) => failure,
    };

    let pit = if cfg!(feature = "test-apic-no-reference") {
        Err(SourceFailure::Disabled)
    } else {
        Device::Pit
            .calibrate(local)
            .map_err(SourceFailure::Calibration)
    };
    match pit {
        Ok(rate) => Ok(rate),
        Err(pit_failure) => {
            crate::console::boot_log!(
                "Axiom: timer calibration failed: PM {pm_failure}, PIT {pit_failure}"
            );
            Err(InterruptError::NoClockReference)
        }
    }
}

#[cfg(feature = "test-apic")]
const HELD_VECTOR: u8 = 96;
#[cfg(feature = "test-apic")]
const PENDING_VECTORS: [u8; 4] = [32, 81, 144, TIMER_VECTOR];
#[cfg(feature = "test-apic")]
static HOLD_INTERRUPT: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-apic")]
static SPURIOUS_TESTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-apic")]
static ERROR_ENTRIES: AtomicU32 = AtomicU32::new(0);
#[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
static TEST_PM_PORT: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);

#[cfg(feature = "test-apic")]
fn stage_takeover(local: &LocalApic) {
    HOLD_INTERRUPT.store(true, Ordering::Relaxed);
    local.send_to_self(HELD_VECTOR);
    cpu_interrupts::enable();
    core::hint::spin_loop();
    cpu_interrupts::disable();
    assert!(
        local.in_service(HELD_VECTOR),
        "test interrupt did not enter service"
    );

    for vector in PENDING_VECTORS {
        local.send_to_self(vector);
        assert!(local.pending(vector), "test vector {vector} is not pending");
    }
}

#[cfg(feature = "test-apic")]
fn check_takeover(local: &LocalApic) {
    for vector in core::iter::once(HELD_VECTOR).chain(PENDING_VECTORS) {
        let count = TAKEOVER_COUNTS
            .get(usize::from(vector))
            .map(|count| count.load(Ordering::Relaxed));
        assert_eq!(count, Some(1), "test vector {vector} was not drained once");
    }
    let errors = TAKEOVER_COUNTS
        .get(usize::from(ERROR_VECTOR))
        .map(|count| count.load(Ordering::Relaxed));
    assert_eq!(errors, Some(0), "APIC error during takeover");
    assert_eq!(pic::masks(), (0xff, 0xff));
    local.check_lint0();
    super::io_apic::check_redirection_builder();
    crate::console::println!("test apic: takeover drained one in-service and four pending vectors");
}

#[cfg(feature = "test-apic")]
fn check_reference_agreement(local: &LocalApic, pm_rate: u32) {
    let Ok(pit_rate) = Device::Pit.calibrate(local) else {
        panic!("PIT calibration failed in the timer comparison");
    };
    assert!(u64::from(pm_rate.abs_diff(pit_rate)) * 200 <= u64::from(pm_rate));
    crate::console::println!("test apic: reference rates {pm_rate} and {pit_rate} Hz");
}

#[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
fn check_start(local: &LocalApic, pm_port: Option<u16>, count: u32) {
    let Some(port) = pm_port else {
        panic!("test requires a power-management timer");
    };
    TEST_PM_PORT.store(port, Ordering::Relaxed);
    local.check_timer(count);
}

#[cfg(feature = "test-apic")]
fn check_spurious(local: &LocalApic) {
    if SPURIOUS_TESTED.swap(true, Ordering::Relaxed) {
        return;
    }

    assert!(local.in_service(TIMER_VECTOR));
    // SAFETY: vector 255 uses the final spurious handler. The frame returns
    // to this interrupted timer routine without acknowledging its IRQ.
    unsafe { core::arch::asm!("int {vector}", vector = const SPURIOUS_VECTOR) };
    assert!(
        local.in_service(TIMER_VECTOR),
        "spurious vector acknowledged a real interrupt"
    );
}

#[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
pub(super) fn verify_timer() {
    calibration::check_tick_rate(TEST_PM_PORT.load(Ordering::Relaxed));
    #[cfg(feature = "test-apic")]
    {
        assert!(SPURIOUS_TESTED.load(Ordering::Relaxed));
        check_error_delivery();
        assert_eq!(ERROR_BITS.load(Ordering::Relaxed), 0);
    }
}

#[cfg(feature = "test-apic")]
fn check_error_delivery() {
    let local = local();
    cpu_interrupts::disable();
    let before = ERROR_ENTRIES.load(Ordering::Relaxed);
    assert_eq!(before, 0, "APIC error before the test");
    local.send_to_self(ERROR_VECTOR);
    assert!(local.pending(ERROR_VECTOR));
    cpu_interrupts::enable();
    core::hint::spin_loop();
    cpu_interrupts::disable();

    assert_eq!(ERROR_ENTRIES.load(Ordering::Relaxed), before + 1);
    assert!(
        !local.in_service(ERROR_VECTOR),
        "APIC error handler missed EOI"
    );
    cpu_interrupts::enable();
}

/// Enters every handler that returns, one after the other: the breakpoint, the
/// spurious vector, the timer, COM1, the APIC error, and `device`, a bound message
/// vector. Returns the vectors.
#[cfg(all(feature = "test-smp-lock", debug_assertions))]
pub(super) fn enter_each_handler(device: u8) -> [u8; 6] {
    cpu_interrupts::int3();
    // SAFETY: the handler of vector 255 returns here and does nothing else.
    unsafe { core::arch::asm!("int {vector}", vector = const SPURIOUS_VECTOR) };
    let sent = [TIMER_VECTOR, COM1_VECTOR, ERROR_VECTOR, device];
    for vector in sent {
        enter_handler_of(vector);
    }

    let [timer, serial, error, device] = sent;
    [
        BREAKPOINT_VECTOR,
        SPURIOUS_VECTOR,
        timer,
        serial,
        error,
        device,
    ]
}

/// Sends `vector` to this CPU, which has interrupts on, and waits for its handler.
#[cfg(feature = "test-smp-lock")]
pub(super) fn enter_handler_of(vector: u8) {
    local().send_to_self(vector);
    // The request ends when the CPU enters the handler.
    while local().pending(vector) {
        core::hint::spin_loop();
    }
}

/// Sends `vector` to this CPU. The handler runs once interrupts are on.
#[cfg(any(
    feature = "test-exceptions",
    feature = "test-smp-ipc",
    feature = "device-hooks",
    feature = "test-serial-input"
))]
pub(super) fn send_to_self(vector: u8) {
    local().send_to_self(vector);
}

/// Masks the timer, and lets a tick that is pending arrive.
#[cfg(any(
    feature = "smp-user-hooks",
    feature = "test-smp-files",
    feature = "test-smp-ipc",
    feature = "test-smp-unmap",
    feature = "test-udev-negative",
    feature = "test-serial-input"
))]
pub(super) fn stop_timer() {
    local().mask_timer();
    while local().pending(TIMER_VECTOR) {
        core::hint::spin_loop();
    }
}

#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-files",
    feature = "test-smp-ipc",
    feature = "test-smp-unmap",
    feature = "test-udev-negative",
    feature = "test-serial-input"
))]
pub(super) fn resume_timer() {
    local().unmask_timer();
}
