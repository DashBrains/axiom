//! Bring-up and stopping of xAPIC processors (ADR 0062).

mod page;
#[cfg(any(
    feature = "test-cpu-start",
    feature = "test-cpu-start-late",
    feature = "test-cpu-start-no-frame"
))]
pub(in crate::arch) mod testing;

use core::arch::{naked_asm, x86_64::__cpuid};
use core::mem::offset_of;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use acpi_tables::Madt;
use cpu_state::{CpuIndex, MAX_CPUS};
use spin::Once;
use x86_64::instructions::interrupts;
use x86_64::registers::control::{Cr0, Cr4, Efer};
use x86_64::registers::model_specific::Msr;

use super::{entry, gdt, halt_forever, local_apic::LocalApic, paging::roots, protection, vector};
use crate::{console, memory};

const ABSENT: u8 = 0;
const STARTING: u8 = 1;
const ENTERED: u8 = 2;
const UP: u8 = 3;
const DIFFERS: u8 = 4;
const GIVEN_UP: u8 = 5;
const NO_ID: u8 = 255;

const INIT: u32 = 5 << 8;
const STARTUP: u32 = 6 << 8;
const NMI: u32 = 4 << 8;

#[cfg(any(feature = "test-smp-unmap", feature = "test-udev-negative"))]
static TEST_SCHEDULING: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct Row {
    id: AtomicU8,
    state: AtomicU8,
    halted: AtomicBool,
    difference: AtomicU8,
    stack_top: AtomicU64,
    ticks: AtomicU64,
}

impl Row {
    const fn new(state: u8) -> Self {
        Self {
            id: AtomicU8::new(NO_ID),
            state: AtomicU8::new(state),
            halted: AtomicBool::new(false),
            difference: AtomicU8::new(0),
            stack_top: AtomicU64::new(0),
            ticks: AtomicU64::new(0),
        }
    }

    fn state(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }

    fn give_up(&self) -> u8 {
        let mut state = self.state();
        while matches!(state, STARTING | ENTERED) {
            match self
                .state
                .compare_exchange(state, GIVEN_UP, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return GIVEN_UP,
                Err(actual) => state = actual,
            }
        }
        state
    }
}

static ROWS: [Row; MAX_CPUS] = {
    let mut rows = [const { Row::new(ABSENT) }; MAX_CPUS];
    if let Some(boot) = rows.first_mut() {
        *boot = Row::new(UP);
    }
    rows
};

fn row(cpu: CpuIndex) -> &'static Row {
    match ROWS.get(cpu.get()) {
        Some(row) => row,
        None => halt_forever(),
    }
}

#[cfg(feature = "test-cpu-start-late")]
fn row_for_test(index: usize) -> &'static Row {
    match ROWS.get(index) {
        Some(row) => row,
        None => halt_forever(),
    }
}

static TIMER_COUNT: AtomicU32 = AtomicU32::new(0);
static BOOT_SETTINGS: Once<Settings> = Once::new();

#[derive(Clone, Copy, PartialEq, Eq)]
struct Features {
    leaf1_edx: u32,
    leaf1_ecx: u32,
    extended_edx: u32,
    address_widths: u32,
}

impl Features {
    fn read() -> Self {
        let base = __cpuid(1);
        let extended = __cpuid(0x8000_0000).eax;
        let ext = if extended >= 0x8000_0001 {
            __cpuid(0x8000_0001).edx
        } else {
            0
        };
        let widths = if extended >= 0x8000_0008 {
            __cpuid(0x8000_0008).eax
        } else {
            0
        };
        Self {
            // FPU, TSC, MSRs, PAE, MCE, APIC, SYSENTER, PAT, FXSR, SSE and SSE2.
            leaf1_edx: base.edx & 0x0701_0af1,
            // RDRAND and the instructions used by the x86-64 user target.
            leaf1_ecx: base.ecx & 0x4080_2201,
            // SYSCALL, NX, FFXSR, 1 GiB pages and long mode.
            extended_edx: ext & 0x2e10_0800,
            address_widths: widths & 0xffff,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Settings {
    features: Features,
    cr0: u64,
    cr4: u64,
    efer: u64,
    pat: u64,
    sysenter_cs: Option<u64>,
    star: Option<u64>,
    fmask: Option<u64>,
    mxcsr_mask: u32,
    apic: Option<u64>,
}

impl Settings {
    fn read(features: Features, mxcsr_mask: u32) -> Self {
        let sysenter_cs = (features.leaf1_edx & (1 << 11) != 0).then(|| {
            // SAFETY: CPUID reported the register. Reading it has no side effect.
            unsafe { Msr::new(entry::IA32_SYSENTER_CS).read() }
        });
        let has_syscall = features.extended_edx & (1 << 11) != 0;
        let star = has_syscall.then(|| {
            // SAFETY: CPUID reported SYSCALL support. Reading IA32_STAR has no side effect.
            unsafe { Msr::new(entry::IA32_STAR).read() }
        });
        let fmask = has_syscall.then(|| {
            // SAFETY: CPUID reported SYSCALL support. Reading IA32_FMASK has no side effect.
            unsafe { Msr::new(entry::IA32_FMASK).read() }
        });
        Self {
            features,
            cr0: Cr0::read_raw(),
            cr4: Cr4::read_raw(),
            efer: Efer::read_raw(),
            pat: protection::read_memory_types(),
            sysenter_cs,
            star,
            fmask,
            mxcsr_mask,
            apic: LocalApic::base_on_this_cpu(),
        }
    }

    fn difference(&self, boot: &Self) -> u8 {
        if (self.cr0, self.cr4, self.efer) != (boot.cr0, boot.cr4, boot.efer) {
            return 2;
        }
        if self.pat != boot.pat {
            return 3;
        }
        if self.sysenter_cs != boot.sysenter_cs {
            return 4;
        }
        if self.mxcsr_mask != boot.mxcsr_mask {
            return 5;
        }
        if (self.star, self.fmask) != (boot.star, boot.fmask) {
            return 8;
        }
        u8::from(self.apic != boot.apic) * 6
    }
}

/// Called on the boot CPU after installing the final IDT, before enabling interrupts.
pub(super) fn start(madt: &Madt, local: &LocalApic, (id, count): (u8, u32)) {
    row(CpuIndex::BOOT).id.store(id, Ordering::Relaxed);
    TIMER_COUNT.store(count, Ordering::Relaxed);
    let targets = || madt.processor_ids().filter(|&other| other != id);
    let slots = CpuIndex::all().skip(1).zip(targets());
    let found = madt.processor_entries();
    let eligible = targets().take(MAX_CPUS - 1).count();
    let boot_entries = usize::from(madt.processor_ids().any(|other| other == id));

    if eligible == 0 {
        memory::release_cpu_start();
        report(found, boot_entries, 1);
        return;
    }

    #[cfg(feature = "test-cpu-start-late")]
    let late_cpu: u8 = match found {
        4 => 1,
        5 => 2,
        _ => 0,
    };
    #[cfg(feature = "test-cpu-start-late")]
    {
        testing::LATE_CPU.store(late_cpu, Ordering::Relaxed);
        testing::PANIC_DURING_START.store(found == 5, Ordering::Relaxed);
    }
    let entry = page::Entry {
        address: enter as *const () as u64,
        apic_register: local.id_register(),
        apic_base: local.physical,
        kernel_root: roots::active(),
        #[cfg(feature = "test-cpu-start-late")]
        late_apic: if late_cpu == 1 {
            targets().next().unwrap_or(NO_ID)
        } else {
            NO_ID
        },
    };
    #[cfg(feature = "test-cpu-start")]
    testing::BOOT_ROOT.store(entry.kernel_root, Ordering::Relaxed);
    let Some(vector) =
        memory::prepare_cpu_start(|page, base, root| entry.write(page, (base, root)))
    else {
        crate::console::boot_log!("Axiom: CPUs: startup frames unavailable");
        report(found, boot_entries, 1);
        return;
    };

    BOOT_SETTINGS.call_once(|| Settings::read(Features::read(), vector::this_mxcsr_mask()));
    let startup = Startup {
        local,
        vector,
        count,
    };
    let mut up = 1;
    let mut keep_frames = false;
    for (cpu, destination) in slots {
        if STOP.load(Ordering::Acquire) != 0 {
            stop_here();
        }
        let row = row(cpu);
        row.id.store(destination, Ordering::Relaxed);
        #[cfg(feature = "qemu-test")]
        crate::process::stack_room::fill_idle_stack(cpu);
        row.stack_top.store(
            crate::process::usermode::idle_stack_top(cpu),
            Ordering::Relaxed,
        );
        row.state.store(STARTING, Ordering::Release);

        #[cfg(feature = "test-cpu-start-late")]
        if cpu.get() == 2 && late_cpu == 1 {
            testing::LATE_CONTINUE.store(true, Ordering::Release);
        }

        let state = startup.start_one(row);
        match state {
            UP => {
                #[cfg(feature = "qemu-test")]
                crate::process::stack_room::mark_idle_stack_used(cpu);
                up += 1;
                crate::console::boot_log!("Axiom: CPU {} APIC {destination}: up", cpu.get());
            }
            DIFFERS => {
                let reason = match row.difference.load(Ordering::Relaxed) {
                    1 => "features",
                    2 => "control registers",
                    3 => "PAT",
                    4 => "SYSENTER",
                    5 => "MXCSR",
                    7 => "APIC version",
                    8 => "SYSCALL",
                    _ => "local APIC",
                };
                crate::console::boot_log!(
                    "Axiom: CPU {} APIC {destination}: differs ({reason})",
                    cpu.get()
                );
            }
            _ => {
                keep_frames = true;
                crate::console::boot_log!("Axiom: CPU {} APIC {destination}: no report", cpu.get());
            }
        }
    }

    if !keep_frames {
        memory::release_cpu_start();
    }
    report(found, boot_entries, up);
}

fn report(found: usize, boot_entries: usize, up: usize) {
    let used_from_table = boot_entries + up - 1;
    let skipped = found.saturating_sub(used_from_table);
    crate::console::boot_log!("Axiom: CPUs: {found} entries, {up} up, {skipped} skipped");
}

fn delay(local: &LocalApic, count: u32) {
    local.start_oneshot(count);
    while local.current_count() != 0 {
        core::hint::spin_loop();
    }
}

struct Startup<'a> {
    local: &'a LocalApic,
    vector: u8,
    count: u32,
}

impl Startup<'_> {
    fn start_one(&self, row: &Row) -> u8 {
        let Self {
            local,
            vector,
            count,
        } = *self;
        let id = row.id.load(Ordering::Relaxed);

        if !local.send(id, INIT) {
            return row.give_up();
        }
        delay(local, count);
        if !local.send(id, STARTUP | u32::from(vector)) {
            return row.give_up();
        }
        delay(local, count.div_ceil(50));
        if row.state() == STARTING && !local.send(id, STARTUP | u32::from(vector)) {
            return row.give_up();
        }

        let timed = !cfg!(feature = "qemu-test");
        #[cfg(feature = "test-cpu-start-late")]
        let mut timed = timed;
        #[cfg(feature = "test-cpu-start-late")]
        if id
            == row_for_test(usize::from(testing::LATE_CPU.load(Ordering::Relaxed)))
                .id
                .load(Ordering::Relaxed)
        {
            let gate = if testing::PANIC_DURING_START.load(Ordering::Relaxed) {
                "finish"
            } else {
                "the low startup page"
            };
            console::force_write_fmt(format_args!("cpu-start: waiting for APIC {id} at {gate}\n"));
            while !testing::LATE_WAITING.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            if testing::PANIC_DURING_START.load(Ordering::Relaxed) {
                console::force_write_fmt(format_args!("cpu-start: waiting for CPU 1 to panic\n"));
                nudge(CpuIndex::new(1).unwrap_or(CpuIndex::BOOT));
                loop {
                    core::hint::spin_loop();
                }
            }
            timed = true;
        }
        #[cfg(any(feature = "test-cpu-start", feature = "test-cpu-start-late"))]
        console::force_write_fmt(format_args!("cpu-start: waiting for APIC {id} to report\n"));
        // Ordinary test boots let the harness time out if an expected CPU never reports.
        local.start_oneshot(count.saturating_mul(super::TICK_HZ));
        while matches!(row.state(), STARTING | ENTERED) {
            if timed && local.current_count() == 0 {
                return row.give_up();
            }
            core::hint::spin_loop();
        }
        row.state()
    }
}

/// Wins the row before writing a stack. RDI is the checked local ID register,
/// RSI the permanent kernel root, and RDX the boot CPU's APIC physical base.
#[unsafe(naked)]
extern "sysv64" fn enter() -> ! {
    macro_rules! enter_code {
        ($late_cpu:path, $late_rejected:path) => { naked_asm!(
        // Verify xAPIC before reading the memory-mapped ID. Preserve the three
        // incoming values across CPUID and RDMSR.
        "mov r8, rdx",
        "mov eax, 1",
        "cpuid",
        "test edx, 1 << 9",
        "jz 5f",
        "mov ecx, 0x1b",
        "rdmsr",
        "shl rdx, 32",
        "or rax, rdx",
        "and rax, -257",
        "or r8, 1 << 11",
        "cmp rax, r8",
        "jne 5f",
        "mov edx, [rdi]",
        "shr edx, 24",
        "cmp edx, {no_id}",
        "je 5f",
        "lea r8, [rip + {rows}]",
        "xor edi, edi",
        "2:",
        "cmp byte ptr [r8 + {id}], dl",
        "je 3f",
        "add r8, {stride}",
        "inc edi",
        "cmp edi, {max}",
        "jb 2b",
        "jmp 5f",
        "3:",
        "mov al, {starting}",
        "mov cl, {entered}",
        "lock cmpxchg byte ptr [r8 + {state}], cl",
        "je 7f",
        ".if {late}",
        "cmp dil, byte ptr [rip + {late_cpu}]",
        "jne 5f",
        "mov byte ptr [rip + {late_rejected}], 1",
        ".endif",
        "jmp 5f",
        "7:",
        "mov cr3, rsi",
        "mov rsp, [r8 + {stack_top}]",
        "call {on_stack}",
        "5:",
        "cli",
        "hlt",
        "jmp 5b",
        no_id = const NO_ID,
        rows = sym ROWS,
        id = const offset_of!(Row, id),
        stride = const size_of::<Row>(),
        max = const MAX_CPUS,
        starting = const STARTING,
        entered = const ENTERED,
        state = const offset_of!(Row, state),
        stack_top = const offset_of!(Row, stack_top),
        on_stack = sym on_stack,
        late = const cfg!(feature = "test-cpu-start-late") as u8,
        late_cpu = sym $late_cpu,
        late_rejected = sym $late_rejected,
    ) }; }
    #[cfg(feature = "test-cpu-start-late")]
    enter_code!(testing::LATE_CPU, testing::LATE_REJECTED);
    #[cfg(not(feature = "test-cpu-start-late"))]
    enter_code!(STOP, STOP);
}

extern "sysv64" fn on_stack(index: usize) -> ! {
    let Some(cpu) = CpuIndex::new(index) else {
        halt_forever();
    };
    gdt::load(cpu);
    super::interrupts::load_final_idt();
    roots::publish_active(cpu);
    #[cfg(feature = "test-cpu-start")]
    testing::check_entry();

    let Some(boot) = BOOT_SETTINGS.get() else {
        halt_forever();
    };
    let features = Features::read();
    #[cfg(feature = "test-cpu-start-late")]
    let features = Features {
        leaf1_edx: features.leaf1_edx
            ^ u32::from(cpu.get() == 3 && testing::LATE_CPU.load(Ordering::Relaxed) == 0),
        ..features
    };
    if boot.features != features {
        row(cpu).difference.store(1, Ordering::Relaxed);
        finish(cpu, DIFFERS);
    }
    protection::init();
    let mut settings = Settings::read(features, vector::init_secondary());
    if cfg!(feature = "test-cpu-start-late") && cpu.get() == 2 {
        settings.mxcsr_mask ^= 1;
    }
    let difference = settings.difference(boot);
    if difference != 0 {
        row(cpu).difference.store(difference, Ordering::Relaxed);
        finish(cpu, DIFFERS);
    }
    let Some(local) = super::interrupts::mapped_local() else {
        halt_forever();
    };
    let version = local.version_on_this_cpu();
    #[cfg(feature = "test-cpu-start-late")]
    let version = version
        ^ (u32::from(cpu.get() == 1 && testing::LATE_CPU.load(Ordering::Relaxed) == 0) << 16);
    if !local.compatible_version(version) {
        row(cpu).difference.store(7, Ordering::Relaxed);
        finish(cpu, DIFFERS);
    }
    local.prepare();
    local.start_periodic(TIMER_COUNT.load(Ordering::Relaxed));
    #[cfg(feature = "test-cpu-start")]
    testing::entered(local, cpu);
    finish(cpu, UP);
}

fn finish(cpu: CpuIndex, state: u8) -> ! {
    #[cfg(feature = "test-cpu-start-late")]
    if testing::PANIC_DURING_START.load(Ordering::Relaxed) && cpu.get() == 2 {
        testing::LATE_WAITING.store(true, Ordering::Release);
        while !testing::LATE_CONTINUE.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }
    if STOP.load(Ordering::Acquire) != 0 {
        #[cfg(feature = "test-cpu-start-late")]
        if cpu.get() == 2 && testing::PANIC_DURING_START.load(Ordering::Relaxed) {
            testing::LATE_REJECTED.store(true, Ordering::Release);
        }
        stop_here();
    }
    let reported =
        row(cpu)
            .state
            .compare_exchange(ENTERED, state, Ordering::AcqRel, Ordering::Acquire);
    if reported.is_err() || state != UP {
        halt_forever();
    }

    // These cases give the secondary stacks to their own fixtures.
    #[cfg(any(
        feature = "test-cpu-start",
        feature = "test-smp-unmap",
        feature = "test-udev-negative",
        feature = "test-serial-input"
    ))]
    reserved_peer(cpu);

    loop {
        let action = crate::scheduler::secondary_wait(|| idle_action(cpu));
        action(cpu);
    }
}

#[cfg(any(
    feature = "test-cpu-start",
    feature = "test-smp-unmap",
    feature = "test-udev-negative",
    feature = "test-serial-input"
))]
fn reserved_peer(cpu: CpuIndex) {
    loop {
        interrupts::disable();
        #[cfg(any(feature = "test-smp-unmap", feature = "test-udev-negative"))]
        if TEST_SCHEDULING.load(Ordering::Acquire) {
            return;
        }
        if let Some(action) = idle_action(cpu) {
            interrupts::enable();
            action(cpu);
            continue;
        }
        interrupts::enable_and_hlt();
        #[cfg(feature = "test-cpu-start")]
        testing::after_idle();
    }
}

#[cfg(any(feature = "test-smp-unmap", feature = "test-udev-negative"))]
pub(super) fn enable_test_scheduling() {
    TEST_SCHEDULING.store(true, Ordering::Release);
    for cpu in CpuIndex::all().skip(1) {
        nudge(cpu);
    }
}

fn idle_action(cpu: CpuIndex) -> Option<fn(CpuIndex)> {
    match cpu {
        #[cfg(feature = "test-smp")]
        cpu if crate::tests::smp_fixture::executor_wake_pending(cpu) => {
            Some(crate::tests::smp_fixture::wake_executor)
        }
        #[cfg(any(
            feature = "test-smp",
            feature = "test-smp-ipc",
            feature = "test-smp-files"
        ))]
        cpu if crate::tests::smp_fixture::timer_command_pending(cpu) => Some(|_| {
            super::interrupts::stop_timer();
            crate::tests::smp_fixture::timer_stopped();
        }),
        #[cfg(feature = "test-smp-unmap")]
        cpu if crate::tests::smp_unmap::confirmation::has_work(cpu) => {
            Some(crate::tests::smp_unmap::confirmation::run_work)
        }
        #[cfg(feature = "test-udev-negative")]
        cpu if crate::tests::devices::peer::has_work(cpu) => {
            Some(crate::tests::devices::peer::run_work)
        }
        #[cfg(feature = "test-serial-input")]
        cpu if crate::tests::serial_input::has_work(cpu) => {
            Some(|_| crate::tests::serial_input::run_work())
        }
        #[cfg(feature = "test-smp-lock")]
        cpu if crate::tests::smp_lock::has_work(cpu) => Some(crate::tests::smp_lock::run_work),
        _ => None,
    }
}

#[cfg(any(
    feature = "test-limits",
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-smp-files",
    feature = "test-udev-negative"
))]
pub(super) fn test_apic_id(cpu: CpuIndex) -> Option<u8> {
    let row = row(cpu);
    (row.state() == UP).then(|| row.id.load(Ordering::Relaxed))
}

/// Counts a local APIC tick without advancing the system clock.
pub(super) fn count_tick(cpu: CpuIndex) {
    row(cpu).ticks.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn ticks(cpu: CpuIndex) -> u64 {
    row(cpu).ticks.load(Ordering::Relaxed)
}

pub(super) fn boot_apic_id() -> u8 {
    row(CpuIndex::BOOT).id.load(Ordering::Relaxed)
}

#[cfg(any(
    feature = "test-delegate-smp",
    feature = "test-futex",
    feature = "test-linux-stop",
    feature = "test-performance",
    feature = "test-serial-input",
    feature = "test-tickets-stop",
    feature = "test-timers",
    feature = "test-udev-set"
))]
pub(super) fn test_cpu_is_up(cpu: CpuIndex) -> bool {
    row(cpu).state() == UP
}

/// A nudge has no payload. Its consumer finds the reason in memory.
pub(crate) fn nudge(cpu: CpuIndex) {
    let target = row(cpu);
    if target.state() == UP
        && cpu != gdt::cpu_index()
        && let Some(local) = super::interrupts::mapped_local()
    {
        #[cfg(feature = "test-performance")]
        crate::tests::performance::note_nudge(cpu);
        interrupts::without_interrupts(|| {
            local.send(
                target.id.load(Ordering::Relaxed),
                u32::from(super::interrupts::NUDGE_VECTOR),
            );
        });
    }
}

// Zero means the machine is still running. Bits 0..6 encode the initiator's
// CPU index plus one, and bit 7 distinguishes reboot from a panic.
static STOP: AtomicU8 = AtomicU8::new(0);
const REBOOT: u8 = 0x80;
const REBOOT_SHOTS: u32 = 100;

fn stop_here() -> ! {
    interrupts::disable();
    row(gdt::cpu_index()).halted.store(true, Ordering::Release);
    halt_forever()
}

/// Returns only for an unexpected NMI or an NMI on the CPU already stopping the machine.
pub(super) fn on_nmi() -> bool {
    let stopping = STOP.load(Ordering::Acquire);
    if stopping != 0 && usize::from(stopping & !REBOOT) != gdt::cpu_index().get() + 1 {
        #[cfg(feature = "test-cpu-start")]
        testing::before_stop_nmi();
        stop_here();
    }
    stopping != 0
}

pub(crate) fn stop_for_panic() -> bool {
    if !stop_others(0) {
        return false;
    }
    console::panic_log();
    true
}

pub(super) fn stop_for_reboot() {
    stop_others(REBOOT);
}

fn stop_others(reason: u8) -> bool {
    interrupts::disable();
    let here = gdt::cpu_index();
    let [own, ..] = (here.get() + 1).to_le_bytes();
    if let Err(winner) = STOP.compare_exchange(0, reason | own, Ordering::AcqRel, Ordering::Acquire)
    {
        if winner & !REBOOT != own {
            stop_here();
        }
        if reason == REBOOT || winner & REBOOT == 0 {
            return false;
        }

        // A fault on the reboot owner gets the panic report. A nested panic
        // sees that the panic already owns STOP and cannot report twice.
        STOP.store(own, Ordering::Release);
    }

    let Some(local) = super::interrupts::mapped_local() else {
        return true;
    };
    let mut waiting = CpuIndex::all()
        .filter(|&cpu| cpu != here && row(cpu).give_up() == UP)
        .fold(0, |mask, cpu| mask | (1 << cpu.get()));
    waiting = unacknowledged(waiting);
    let mut unsent = send_stop(local, waiting);
    #[cfg(feature = "test-cpu-start-late")]
    if testing::PANIC_DURING_START.load(Ordering::Relaxed) {
        console::force_write_fmt(format_args!("cpu-start: waiting for startup rejection\n"));
        testing::LATE_CONTINUE.store(true, Ordering::Release);
        while !testing::LATE_REJECTED.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        let late_cpu = usize::from(testing::LATE_CPU.load(Ordering::Relaxed));
        if row_for_test(late_cpu).state() == GIVEN_UP {
            console::force_write_fmt(format_args!(
                "cpu-start: starting CPU refused during halt\n"
            ));
        } else {
            console::force_write_fmt(format_args!(
                "cpu-start: startup row remained valid during halt\n"
            ));
        }
        console::force_write_fmt(format_args!(
            "cpu-start: waiting for the boot CPU to halt\n"
        ));
        while waiting & 1 != 0 && !row(CpuIndex::BOOT).halted.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }
    if waiting == 0 {
        return true;
    }

    #[cfg(feature = "test-cpu-start")]
    let requested = waiting;
    let limit = TIMER_COUNT.load(Ordering::Relaxed).saturating_mul(10);
    let shots = if reason == REBOOT { REBOOT_SHOTS } else { 1 };
    let mut reported = 0;
    for shot in 1..=shots {
        waiting = wait_for_stop(local, limit, waiting);
        #[cfg(feature = "test-cpu-start")]
        testing::after_stop_shot(shot, waiting);
        if reason != REBOOT {
            break;
        }
        waiting = unacknowledged(waiting);
        if waiting == 0 {
            break;
        }
        // Every retry must have an acknowledgment shot before device shutdown.
        if shot < shots {
            unsent = send_stop(local, unsent & waiting);
        }
        if shot == 10 {
            waiting = unacknowledged(waiting);
            report_unacknowledged(waiting);
            reported = waiting;
        }
    }

    waiting = unacknowledged(waiting);
    #[cfg(feature = "test-cpu-start")]
    if waiting == 0 {
        console::force_write_fmt(format_args!(
            "cpu-start: CPU {} halted {} peers\n",
            here.get(),
            requested.count_ones()
        ));
    }
    report_unacknowledged(waiting & !reported);
    if reason == REBOOT && unsent & waiting != 0 {
        console::force_write_fmt(format_args!(
            "Axiom: reboot stopped before device shutdown: could not send a stop NMI\n"
        ));
        #[cfg(feature = "test-cpu-start")]
        testing::before_unsent_halt();
        halt_forever();
    }
    true
}

fn unacknowledged(mut waiting: u64) -> u64 {
    for cpu in CpuIndex::all() {
        if waiting & (1 << cpu.get()) != 0 && row(cpu).halted.load(Ordering::Acquire) {
            waiting &= !(1 << cpu.get());
        }
    }
    waiting
}

fn send_stop(local: &LocalApic, targets: u64) -> u64 {
    let mut unsent = 0;
    for cpu in CpuIndex::all().filter(|cpu| targets & (1 << cpu.get()) != 0) {
        #[cfg(feature = "test-cpu-start")]
        if testing::fail_stop_send() {
            unsent |= 1 << cpu.get();
            continue;
        }
        if !local.send(row(cpu).id.load(Ordering::Relaxed), NMI) {
            unsent |= 1 << cpu.get();
        }
    }
    unsent
}

fn wait_for_stop(local: &LocalApic, limit: u32, mut waiting: u64) -> u64 {
    local.start_oneshot(limit);
    let mut last = limit;
    let mut unchanged = 0;
    loop {
        waiting = unacknowledged(waiting);
        let count = local.current_count();
        if waiting == 0 || count == 0 {
            return waiting;
        }

        // Bound a broken timer, without bounding the number of observations of
        // a timer that is counting down.
        if count == last {
            unchanged += 1;
            if unchanged == 1_000_000 {
                return waiting;
            }
        } else {
            last = count;
            unchanged = 0;
        }
        core::hint::spin_loop();
    }
}

fn report_unacknowledged(waiting: u64) {
    for cpu in CpuIndex::all().filter(|cpu| waiting & (1 << cpu.get()) != 0) {
        console::force_write_fmt(format_args!("Axiom: CPU {} did not halt\n", cpu.get()));
    }
}
