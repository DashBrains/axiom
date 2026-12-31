//! Exception entry, the interrupt-controller takeover, and the final IDT.

mod firmware;

use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use abi::memory::Permissions;
use acpi_tables::{Error as AcpiError, IoApicRoute, Madt, Trigger};
use cpu_state::{CpuIndex, MAX_CPUS, PerCpu};
use spin::Once;
use x86_64::instructions::interrupts as cpu_interrupts;
use x86_64::registers::control::Cr2;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};
use x86_64::{PrivilegeLevel, VirtAddr};

use super::calibration::{self, Device};
use super::gdt::{self, DOUBLE_FAULT_IST_INDEX, NMI_IST_INDEX};
use super::io_apic::Controller;
use super::local_apic::LocalApic;
use super::message_interrupts;
use super::pic;
use super::user::{self, FaultKind, FaultSite, SyscallFrame};
use crate::arch::FirmwareRanges;
use crate::console;
use crate::memory::frame::{FRAME_BYTES, FRAME_SIZE};
use crate::memory::{MemoryError, mmio};
use crate::scheduler::{self, clock, task};
use crate::synchronization;

pub(super) const COM1_VECTOR: u8 = 48;
pub(super) const TIMER_VECTOR: u8 = 240;
pub(super) const ERROR_VECTOR: u8 = 241;
pub(super) const SPURIOUS_VECTOR: u8 = 255;
const COM1_SOURCE: u8 = 4;
const MAX_CONTROLLERS: usize = 8;

static TAKEOVER_IDT: Once<InterruptDescriptorTable> = Once::new();
static FINAL_IDT: Once<InterruptDescriptorTable> = Once::new();
static LOCAL: Once<LocalApic> = Once::new();
/// The ID of the local APIC of each CPU, once its interrupts are set up.
static APIC_IDS: PerCpu<AtomicU8> = PerCpu::new([const { AtomicU8::new(0) }; MAX_CPUS]);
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

fn idt<const TAKEOVER: bool>() -> InterruptDescriptorTable {
    let mut idt = InterruptDescriptorTable::new();
    idt.breakpoint.set_handler_fn(breakpoint_handler);
    idt.page_fault.set_handler_fn(page_fault_handler);
    idt.divide_error.set_handler_fn(divide_error_handler);
    idt.debug.set_handler_fn(debug_handler);
    idt.overflow.set_handler_fn(overflow_handler);
    idt.bound_range_exceeded.set_handler_fn(bound_range_handler);
    idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
    idt.device_not_available
        .set_handler_fn(device_not_available_handler);
    idt.invalid_tss.set_handler_fn(invalid_tss_handler);
    idt.segment_not_present
        .set_handler_fn(segment_not_present_handler);
    idt.stack_segment_fault
        .set_handler_fn(stack_segment_handler);
    idt.general_protection_fault
        .set_handler_fn(general_protection_handler);
    idt.x87_floating_point
        .set_handler_fn(x87_floating_point_handler);
    idt.alignment_check.set_handler_fn(alignment_check_handler);
    idt.simd_floating_point
        .set_handler_fn(simd_floating_point_handler);

    // SAFETY: gdt::init gave each CPU a stack for this handler.
    unsafe {
        idt.double_fault
            .set_handler_fn(double_fault_handler)
            .set_stack_index(DOUBLE_FAULT_IST_INDEX);
    }

    // SAFETY: as above, and it is another stack.
    unsafe {
        idt.non_maskable_interrupt
            .set_handler_fn(nmi_handler)
            .set_stack_index(NMI_IST_INDEX);
    }

    macro_rules! vectors {
        ($base:literal, $($offset:literal),+ $(,)?) => { $(
            idt[$base + $offset].set_handler_fn(external::<TAKEOVER, { $base + $offset }>);
        )+ };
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
    // SAFETY: syscall_entry saves registers, invokes the dispatcher and
    // returns with iretq. Ring 3 uses this trap gate with interrupts enabled.
    let gate = unsafe {
        idt[abi::syscall::VECTOR].set_handler_addr(VirtAddr::new(user::syscall_entry_address()))
    };
    gate.set_privilege_level(PrivilegeLevel::Ring3)
        .disable_interrupts(false);

    // SAFETY: timer_entry is an interrupt stub that saves registers,
    // calls the handler with IRQs masked, and returns with iretq.
    unsafe {
        idt[TIMER_VECTOR].set_handler_addr(VirtAddr::new(
            timer_entry as unsafe extern "sysv64" fn() as usize as u64,
        ));
    }
    idt[COM1_VECTOR].set_handler_fn(com1_handler);
    idt[ERROR_VECTOR].set_handler_fn(error_handler);
}

extern "x86-interrupt" fn external<const TAKEOVER: bool, const VECTOR: u8>(
    _frame: InterruptStackFrame,
) {
    let _handler = synchronization::enter_handler();
    if TAKEOVER {
        if let Some(count) = TAKEOVER_COUNTS.get(usize::from(VECTOR)) {
            count.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(feature = "test-apic")]
        if VECTOR == HELD_VECTOR && HOLD_INTERRUPT.swap(false, Ordering::Relaxed) {
            return;
        }
        if VECTOR != SPURIOUS_VECTOR && local().in_service(VECTOR) {
            local().acknowledge();
        }
    } else if VECTOR != SPURIOUS_VECTOR {
        if !message_interrupts::count_delivery(VECTOR) {
            panic!("unexpected interrupt vector {VECTOR}");
        }
        wake_for_device();
        local().acknowledge();
        #[cfg(feature = "test-apic")]
        assert!(!local().in_service(VECTOR), "message interrupt missed EOI");
    }

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(VECTOR);
}

/// Wakes whoever waits for what a device has just reported: the kernel thread, and one
/// idle CPU for the threads. All handlers of message vectors share this one copy.
#[inline(never)]
fn wake_for_device() {
    task::wake();
    scheduler::wake_one_cpu();
}

extern "x86-interrupt" fn nmi_handler(_frame: InterruptStackFrame) {
    #[cfg(feature = "test-cpu-data")]
    if super::testing::cpu_data::takes_nmi() {
        return;
    }

    panic!("EXCEPTION: NMI");
}

extern "x86-interrupt" fn breakpoint_handler(frame: InterruptStackFrame) {
    let _handler = synchronization::enter_handler();
    console::force_write_fmt(format_args!(
        "EXCEPTION: BREAKPOINT at {:#x}\n",
        frame.instruction_pointer.as_u64()
    ));

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(BREAKPOINT_VECTOR);
}

fn from_user(frame: &InterruptStackFrame) -> bool {
    frame.code_segment.rpl() == PrivilegeLevel::Ring3
}

/// Contains an exception taken at CPL 3; otherwise reports it fatally.
fn exception(frame: &InterruptStackFrame, kind: FaultKind, error: u64) {
    if from_user(frame) {
        let site = FaultSite {
            rip: frame.instruction_pointer.as_u64(),
            address: None,
            error,
        };
        user::contain_fault(kind, site);
    }

    panic!(
        "EXCEPTION: {}, error {error:#x}, ip {:#x}, sp {:#x}",
        kind.name(),
        frame.instruction_pointer.as_u64(),
        frame.stack_pointer.as_u64()
    );
}

macro_rules! exception_handlers {
    ($($handler:ident => $kind:ident;)*) => {$(
        extern "x86-interrupt" fn $handler(frame: InterruptStackFrame) {
            exception(&frame, FaultKind::$kind, 0);
        }
    )*};
}

macro_rules! exception_handlers_with_error {
    ($($handler:ident => $kind:ident;)*) => {$(
        extern "x86-interrupt" fn $handler(frame: InterruptStackFrame, error: u64) {
            exception(&frame, FaultKind::$kind, error);
        }
    )*};
}

exception_handlers! {
    divide_error_handler => DivideError;
    debug_handler => Debug;
    overflow_handler => Overflow;
    bound_range_handler => BoundRange;
    invalid_opcode_handler => InvalidOpcode;
    device_not_available_handler => DeviceNotAvailable;
    x87_floating_point_handler => X87FloatingPoint;
    simd_floating_point_handler => SimdFloatingPoint;
}

exception_handlers_with_error! {
    invalid_tss_handler => InvalidTss;
    segment_not_present_handler => SegmentNotPresent;
    stack_segment_handler => StackSegment;
    general_protection_handler => GeneralProtection;
    alignment_check_handler => AlignmentCheck;
}

extern "x86-interrupt" fn page_fault_handler(
    frame: InterruptStackFrame,
    error: PageFaultErrorCode,
) {
    if from_user(&frame) {
        let site = FaultSite {
            rip: frame.instruction_pointer.as_u64(),
            address: Some(Cr2::read_raw()),
            error: error.bits(),
        };
        if error.contains(PageFaultErrorCode::MALFORMED_TABLE) {
            user::contain_fault(FaultKind::PageFault, site);
        }
        let access = if error.contains(PageFaultErrorCode::INSTRUCTION_FETCH) {
            Permissions::EXECUTE
        } else if error.contains(PageFaultErrorCode::CAUSED_BY_WRITE) {
            Permissions::WRITE
        } else {
            Permissions::READ
        };
        user::page_fault(site, access);
        return;
    }

    match Cr2::read() {
        Ok(addr) => panic!(
            "EXCEPTION: PAGE FAULT accessing {:#x}, error {:?}, ip {:#x}, sp {:#x}",
            addr.as_u64(),
            error,
            frame.instruction_pointer.as_u64(),
            frame.stack_pointer.as_u64()
        ),
        Err(_) => panic!(
            "EXCEPTION: PAGE FAULT at non-canonical address, error {:?}, ip {:#x}",
            error,
            frame.instruction_pointer.as_u64()
        ),
    }
}

extern "x86-interrupt" fn double_fault_handler(frame: InterruptStackFrame, _error: u64) -> ! {
    #[cfg(feature = "test-cpu-data")]
    super::testing::cpu_data::nmi_in_double_fault();

    panic!(
        "EXCEPTION: DOUBLE FAULT, ip {:#x}, sp {:#x}",
        frame.instruction_pointer.as_u64(),
        frame.stack_pointer.as_u64()
    );
}

/// Timer interrupt entry: saves every general register (the same layout as
/// a syscall frame), calls `timer_interrupt`, restores, and returns. Entered
/// on a 16-byte-aligned stack: the CPU pushes 5 qwords and the stub 15, so
/// the `call` is aligned.
#[unsafe(naked)]
unsafe extern "sysv64" fn timer_entry() {
    core::arch::naked_asm!(
        "cld",
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push rbp",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov rdi, rsp",
        "call {handler}",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rbp",
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop rbx",
        "pop rax",
        "iretq",
        handler = sym timer_interrupt,
    )
}

/// Counts and acknowledges a tick before any ring-3 preemption. After that the
/// code is no longer part of a handler, so it can take the scheduler lock: no
/// kernel code was interrupted.
extern "sysv64" fn timer_interrupt(frame: &SyscallFrame) {
    count_tick();

    if frame.is_from_user() {
        scheduler::charge_tick();
        scheduler::preempt();
        scheduler::stop_if_marked();
    }
}

fn count_tick() {
    let _handler = synchronization::enter_handler();
    // The other CPUs have a tick of their own, which ends only their time slices.
    if gdt::cpu_index() == CpuIndex::BOOT {
        clock::tick();
        task::wake_here();
    }

    let local = local();
    #[cfg(feature = "test-apic")]
    check_spurious(local);
    local.acknowledge();
    #[cfg(feature = "qemu-test")]
    assert!(
        !local.in_service(TIMER_VECTOR),
        "timer interrupt was not acknowledged before switching"
    );

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(TIMER_VECTOR);
}

extern "x86-interrupt" fn com1_handler(_frame: InterruptStackFrame) {
    let _handler = synchronization::enter_handler();
    console::receive_interrupt();
    wake_for_device();
    local().acknowledge();

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(COM1_VECTOR);
}

extern "x86-interrupt" fn error_handler(_frame: InterruptStackFrame) {
    let _handler = synchronization::enter_handler();
    let local = local();
    ERROR_BITS.fetch_or(local.collect_error(), Ordering::Relaxed);
    local.acknowledge();
    #[cfg(feature = "test-apic")]
    ERROR_ENTRIES.fetch_add(1, Ordering::Relaxed);

    #[cfg(feature = "test-smp-lock")]
    crate::tests::smp_lock::in_handler(ERROR_VECTOR);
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
        .then(|| APIC_IDS.get(CpuIndex::BOOT).load(Ordering::Relaxed))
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
    APIC_IDS.get(CpuIndex::BOOT).store(id, Ordering::Relaxed);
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

fn calibrate(local: &LocalApic, pm_port: Option<u16>) -> Result<u32, InterruptError> {
    let pm_rate = if cfg!(any(
        feature = "test-apic-pit",
        feature = "test-apic-no-reference"
    )) {
        None
    } else {
        pm_port.and_then(|port| Device::PowerManagement(port).calibrate(local))
    };
    if let Some(rate) = pm_rate {
        #[cfg(feature = "test-apic")]
        check_reference_agreement(local, rate);
        return Ok(rate);
    }

    let pit_rate = if cfg!(feature = "test-apic-no-reference") {
        None
    } else {
        Device::Pit.calibrate(local)
    };
    pit_rate.ok_or(InterruptError::NoClockReference)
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
    let Some(pit_rate) = Device::Pit.calibrate(local) else {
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

#[cfg(feature = "test-smp-lock")]
const BREAKPOINT_VECTOR: u8 = 3;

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
        local().send_to_self(vector);
        // The request ends when the CPU enters the handler.
        while local().pending(vector) {
            core::hint::spin_loop();
        }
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

/// Sends `vector` to this CPU. The handler runs once interrupts are on.
#[cfg(feature = "test-smp-ipc")]
pub(super) fn send_to_self(vector: u8) {
    local().send_to_self(vector);
}

/// Masks the timer, and lets a tick that is pending arrive.
#[cfg(feature = "test-smp-ipc")]
pub(super) fn stop_timer() {
    local().mask_timer();
    while local().pending(TIMER_VECTOR) {
        core::hint::spin_loop();
    }
}

#[cfg(feature = "test-smp-ipc")]
pub(super) fn resume_timer() {
    local().unmask_timer();
}
