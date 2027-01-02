//! QEMU test cases, selected at build time by at most one `test-*` feature
//! and run by `tools/test-serial.sh`. With no case selected, the image is the
//! plain boot test.

#[cfg(feature = "test-abi-version")]
mod abi_version;
#[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
mod apic;
#[cfg(feature = "test-block")]
mod block;
#[cfg(any(
    feature = "test-abi-version",
    feature = "test-block",
    feature = "test-clock",
    feature = "test-device-reset",
    feature = "test-dns",
    feature = "test-edit",
    feature = "test-fat",
    feature = "test-fat-write",
    feature = "test-fpu-preempt",
    feature = "test-fs-negative",
    feature = "test-handles",
    feature = "test-http",
    feature = "test-https",
    feature = "test-ipc",
    feature = "test-jobs-root",
    feature = "test-mem-negative",
    feature = "test-mem-objects",
    feature = "test-mem-program",
    feature = "test-net",
    feature = "test-netd",
    feature = "test-route",
    feature = "test-services",
    feature = "test-spawn",
    feature = "test-shm",
    feature = "test-shm-negative",
    feature = "test-msg",
    feature = "test-msg-negative",
    feature = "test-msg-call",
    feature = "test-tcp",
    feature = "test-thread-program",
    feature = "test-tls",
    feature = "test-user-copy",
    feature = "test-user-negative",
    feature = "test-cpu-data",
    feature = "test-exceptions",
    feature = "test-tickets",
    feature = "test-tickets-negative",
    feature = "thread-hooks"
))]
mod checks;
#[cfg(feature = "test-clock")]
mod clock;
#[cfg(feature = "test-cpu-data")]
mod cpu_data;
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-futex",
    feature = "test-ipc",
    feature = "test-services",
    feature = "test-shm",
    feature = "test-clock",
    feature = "test-dns",
    feature = "test-http",
    feature = "test-https",
    feature = "test-netd",
    feature = "test-route",
    feature = "test-tcp",
    feature = "test-msg",
    feature = "test-msg-call",
    feature = "test-stop",
    feature = "test-threads",
    feature = "test-udev-negative",
    feature = "test-udev-reset",
    feature = "test-udev-set",
    feature = "test-user-copy",
    feature = "test-timers",
    feature = "test-waitset"
))]
mod deadlines;
#[cfg(feature = "test-delegate-end")]
pub(crate) mod delegate_end;
#[cfg(feature = "test-delegate-negative")]
mod delegate_negative;
#[cfg(feature = "test-delegate-smp")]
pub(crate) mod delegate_smp;
#[cfg(feature = "test-delegate-spawn")]
pub(crate) mod delegate_spawn;
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-delegate-smp",
    feature = "test-exceptions",
    feature = "test-smp-ipc",
    feature = "test-tickets",
    feature = "test-tickets-stop",
    feature = "test-tickets-negative"
))]
mod delegated;
#[cfg(feature = "test-device-reset")]
mod device_reset;
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-driver",
    feature = "test-udev-reset",
    feature = "test-udev-negative",
    feature = "test-udev-restart",
    feature = "test-cpu-start",
    feature = "test-udev-set",
    feature = "test-udev-stop"
))]
pub(crate) mod devices;
#[cfg(feature = "test-dns")]
mod dns;
#[cfg(feature = "test-edit")]
mod edit;
#[cfg(feature = "test-elf")]
mod elf;
#[cfg(feature = "test-elf-malformed")]
mod elf_malformed;
#[cfg(feature = "test-exceptions")]
mod exceptions;
#[cfg(feature = "test-fat")]
mod fat;
#[cfg(feature = "test-fat-write")]
mod fat_write;
#[cfg(feature = "test-exceptions")]
mod fault_negative;
#[cfg(feature = "test-fault-wait")]
mod fault_wait;
#[cfg(feature = "test-fpu-preempt")]
mod fpu_preempt;
#[cfg(feature = "test-fs")]
mod fs;
#[cfg(feature = "test-fs-negative")]
mod fs_negative;
#[cfg(feature = "test-futex")]
pub(crate) mod futex;
#[cfg(feature = "test-handles")]
mod handles;
#[cfg(any(feature = "test-netd", feature = "test-services"))]
mod held_service;
#[cfg(feature = "user-page-hooks")]
pub(crate) mod hooks;
#[cfg(any(feature = "test-http", feature = "test-https"))]
mod http;
#[cfg(feature = "test-https")]
mod https;
#[cfg(feature = "test-input")]
mod input;
#[cfg(feature = "test-ipc")]
mod ipc;
#[cfg(any(
    feature = "test-futex",
    feature = "test-mem-program",
    feature = "test-thread-program",
    feature = "test-delegate-negative",
    feature = "test-tls",
    feature = "test-timers",
    feature = "test-waitset"
))]
mod job_program;
#[cfg(feature = "test-jobs-root")]
pub(crate) mod jobs_root;
#[cfg(feature = "test-last-close")]
mod last_close;
#[cfg(feature = "test-limits")]
pub(crate) mod limits;
#[cfg(feature = "linux-cost-hooks")]
pub(crate) mod linux_cost;
#[cfg(any(
    feature = "test-linux-probe",
    feature = "test-linux-applets",
    feature = "test-linux-startup",
    feature = "test-linux-io",
    feature = "test-performance",
    feature = "linux-cost-hooks"
))]
pub(crate) mod linux_probe;
#[cfg(any(
    feature = "test-mem-objects",
    feature = "test-mem-negative",
    feature = "thread-hooks"
))]
mod mem_client;
#[cfg(feature = "test-mem-negative")]
pub(crate) mod mem_negative;
#[cfg(feature = "test-mem-objects")]
mod mem_objects;
#[cfg(feature = "test-mem-program")]
mod mem_program;
#[cfg(feature = "test-memory")]
mod memory;
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-jobs-root",
    feature = "test-limits",
    feature = "test-futex",
    feature = "test-ipc",
    feature = "test-services",
    feature = "test-shm",
    feature = "test-clock",
    feature = "test-dns",
    feature = "test-http",
    feature = "test-https",
    feature = "test-netd",
    feature = "test-route",
    feature = "test-tcp",
    feature = "test-exceptions",
    feature = "test-tickets",
    feature = "test-tickets-stop",
    feature = "test-tickets-negative",
    feature = "test-msg",
    feature = "test-msg-negative",
    feature = "test-msg-call",
    feature = "test-delegate-spawn",
    feature = "test-delegate-smp",
    feature = "test-shm-negative",
    feature = "test-smp-files",
    feature = "test-smp-holds",
    feature = "test-smp-ipc",
    feature = "test-threads",
    feature = "test-udev-set",
    feature = "test-timers",
    feature = "test-waitset"
))]
mod msg;
#[cfg(feature = "test-msg-call")]
mod msg_call;
#[cfg(feature = "test-msg-call")]
pub(crate) use msg_call::record_local_start;
#[cfg(feature = "test-msg-negative")]
mod msg_negative;
#[cfg(feature = "test-net")]
mod net;
#[cfg(any(
    feature = "test-netd",
    feature = "test-dns",
    feature = "test-tcp",
    feature = "test-http",
    feature = "test-clock",
    feature = "test-https",
    feature = "test-route"
))]
mod netclient;
#[cfg(feature = "test-netd")]
mod netd;
#[cfg(feature = "test-performance")]
pub(crate) mod performance;
#[cfg(feature = "test-process")]
mod process;
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-last-close",
    feature = "test-stop",
    feature = "test-timers",
    feature = "test-waitset"
))]
mod processes;
#[cfg(any(
    feature = "test-abi-version",
    feature = "test-fs",
    feature = "test-fs-negative",
    feature = "test-spawn",
    feature = "test-fat",
    feature = "test-fat-write",
    feature = "test-edit",
    feature = "test-ipc",
    feature = "test-jobs-root",
    feature = "test-services",
    feature = "test-net",
    feature = "test-netd",
    feature = "test-dns",
    feature = "test-tcp",
    feature = "test-http",
    feature = "test-clock",
    feature = "test-https",
    feature = "test-route",
    feature = "user-page-hooks"
))]
mod proxy;
#[cfg(feature = "test-route")]
mod route;
#[cfg(feature = "test-sched")]
mod sched;
#[cfg(feature = "test-serial-input")]
pub(crate) mod serial_input;
#[cfg(any(
    feature = "test-ipc",
    feature = "test-services",
    feature = "test-shm",
    feature = "test-clock",
    feature = "test-dns",
    feature = "test-http",
    feature = "test-https",
    feature = "test-netd",
    feature = "test-route",
    feature = "test-tcp",
))]
mod service_ipc;
#[cfg(any(feature = "test-ipc", feature = "test-netd", feature = "test-services"))]
pub(crate) use service_ipc::stop::{after_call_commit, call_commit_needs_arena};
#[cfg(feature = "test-services")]
mod services;
#[cfg(any(
    feature = "test-timers",
    feature = "test-udev-set",
    feature = "test-waitset"
))]
mod set_client;
#[cfg(any(feature = "test-shm", feature = "test-shm-negative"))]
pub(crate) mod shm;
#[cfg(feature = "test-shm-negative")]
mod shm_negative;
#[cfg(feature = "test-smp")]
pub(crate) mod smp;
#[cfg(feature = "test-smp-files")]
pub(crate) mod smp_files;
#[cfg(feature = "smp-user-hooks")]
pub(crate) mod smp_fixture;
#[cfg(feature = "test-smp-holds")]
pub(crate) mod smp_holds;
#[cfg(feature = "test-smp-ipc")]
pub(crate) mod smp_ipc;
#[cfg(feature = "test-smp-lock")]
pub(crate) mod smp_lock;
#[cfg(feature = "test-smp-stress")]
mod smp_stress;
#[cfg(feature = "test-smp-unmap")]
pub(crate) mod smp_unmap;
#[cfg(feature = "test-spawn")]
mod spawn;
#[cfg(feature = "test-spawn")]
mod spawn_start;
#[cfg(feature = "test-stop")]
mod stop;
#[cfg(feature = "test-stop")]
mod stop_calls;
#[cfg(feature = "test-stop")]
mod stop_ends;
#[cfg(feature = "test-tcp")]
mod tcp;
#[cfg(feature = "test-thread-program")]
mod thread_program;
#[cfg(feature = "test-threads")]
pub(crate) mod threads;
#[cfg(feature = "test-threads")]
mod threads_beside;
#[cfg(feature = "test-threads-negative")]
mod threads_negative;
#[cfg(feature = "test-tickets")]
mod tickets;
#[cfg(feature = "test-tickets-negative")]
mod tickets_negative;
#[cfg(feature = "test-tickets-stop")]
pub(crate) mod tickets_stop;
#[cfg(feature = "test-timer")]
mod timer;
#[cfg(feature = "test-timers")]
mod timers;
#[cfg(feature = "test-tls")]
mod tls;
#[cfg(feature = "test-user")]
mod user;
#[cfg(feature = "test-user-copy")]
pub(crate) mod user_copy;
#[cfg(feature = "test-user-negative")]
mod user_negative;
#[cfg(feature = "test-waitset")]
pub(crate) mod waitset;

use crate::arch;
#[cfg(feature = "test-breakpoint")]
use crate::console::println;

/// Everything a process can hold, for leak checks.
#[cfg(any(
    feature = "test-abi-version",
    feature = "test-process",
    feature = "test-sched",
    feature = "test-fpu-preempt",
    feature = "test-fs",
    feature = "test-fs-negative",
    feature = "test-spawn",
    feature = "test-fat",
    feature = "test-fat-write",
    feature = "test-edit",
    feature = "test-ipc",
    feature = "test-jobs-root",
    feature = "test-services",
    feature = "test-net",
    feature = "test-netd",
    feature = "test-dns",
    feature = "test-tcp",
    feature = "test-http",
    feature = "test-clock",
    feature = "test-https",
    feature = "test-route",
    feature = "test-performance",
    feature = "user-page-hooks"
))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Counts {
    frames_in_use: u64,
    promised_frames: u64,
    table_promised_frames: u64,
    object_frames: u64,
    user_pages: u64,
    address_spaces: usize,
    live_objects: usize,
    processes: usize,
    threads: usize,
    spaces: usize,
    kernel_handles: usize,
    kernel_stacks: u32,
    files: usize,
    directories: usize,
    channels: usize,
    memory_objects: usize,
    fs: Option<vfs::Usage>,
    disk_pins: Option<usize>,
}

#[cfg(any(
    feature = "test-abi-version",
    feature = "test-process",
    feature = "test-sched",
    feature = "test-fpu-preempt",
    feature = "test-fs",
    feature = "test-fs-negative",
    feature = "test-spawn",
    feature = "test-fat",
    feature = "test-fat-write",
    feature = "test-edit",
    feature = "test-ipc",
    feature = "test-jobs-root",
    feature = "test-services",
    feature = "test-net",
    feature = "test-netd",
    feature = "test-dns",
    feature = "test-tcp",
    feature = "test-http",
    feature = "test-clock",
    feature = "test-https",
    feature = "test-route",
    feature = "test-performance",
    feature = "user-page-hooks"
))]
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
pub(crate) fn counts() -> Counts {
    use abi::ObjectKind;

    let memory = crate::memory::stats().expect("memory stats");
    let objects = crate::objects::stats();
    let cached_stack_frames = crate::process::usermode::spare_stack_count() as u64
        * crate::process::usermode::KERNEL_STACK_PAGES;
    Counts {
        frames_in_use: memory.frames_in_use - cached_stack_frames,
        promised_frames: memory.promised_frames,
        table_promised_frames: memory.table_promised_frames,
        object_frames: memory.object_frames,
        user_pages: memory.user_pages,
        address_spaces: memory.address_spaces,
        live_objects: objects.live_objects,
        processes: objects.live(ObjectKind::Process),
        threads: objects.live(ObjectKind::Thread),
        spaces: objects.live(ObjectKind::AddressSpace),
        kernel_handles: objects.handles.in_use,
        kernel_stacks: crate::process::usermode::kernel_stacks_in_use(),
        files: objects.live(ObjectKind::File),
        directories: objects.live(ObjectKind::Directory),
        channels: objects.live(ObjectKind::Channel),
        memory_objects: objects.live(ObjectKind::MemoryRegion),
        fs: crate::filesystem::usage(),
        disk_pins: crate::filesystem::disk_usage().map(|usage| usage.pins),
    }
}

/// Called directly before the machine resets, with interrupts masked.
#[cfg(any(feature = "test-udev-restart", feature = "test-cpu-start"))]
pub(crate) fn before_reset() {
    devices::restart::before_reset();
}

#[cfg(feature = "test-udev-restart")]
pub(crate) use devices::restart::load_reboot_port_probe;
#[cfg(feature = "test-cpu-start")]
pub(crate) use devices::restart::prepare_reboot_under_pci_lock;

/// Narrows a syscall result or address to an in-memory size.
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
fn to_usize(value: u64) -> usize {
    usize::try_from(value).expect("a 64-bit target")
}

/// The low byte of `value`: the repeating byte patterns wrap on purpose.
fn low_byte(value: usize) -> u8 {
    let [low, ..] = value.to_le_bytes();
    low
}

const SELECTED_CASES: usize = cfg!(feature = "test-breakpoint") as usize
    + cfg!(feature = "test-abi-version") as usize
    + cfg!(feature = "test-panic") as usize
    + cfg!(feature = "test-framebuffer-panic") as usize
    + cfg!(feature = "test-page-fault") as usize
    + cfg!(feature = "test-double-fault") as usize
    + cfg!(feature = "test-bad-root") as usize
    + cfg!(feature = "test-memory") as usize
    + cfg!(feature = "test-heap-oom") as usize
    + cfg!(feature = "test-timer") as usize
    + cfg!(feature = "test-apic") as usize
    + cfg!(feature = "test-apic-pit") as usize
    + cfg!(feature = "test-apic-no-reference") as usize
    + cfg!(feature = "test-apic-no-acpi") as usize
    + cfg!(feature = "test-shell") as usize
    + cfg!(feature = "test-user") as usize
    + cfg!(feature = "test-user-negative") as usize
    + cfg!(feature = "test-elf") as usize
    + cfg!(feature = "test-elf-malformed") as usize
    + cfg!(feature = "test-process") as usize
    + cfg!(feature = "test-handles") as usize
    + cfg!(feature = "test-sched") as usize
    + cfg!(feature = "test-fpu-preempt") as usize
    + cfg!(feature = "test-input") as usize
    + cfg!(feature = "test-serial-input") as usize
    + cfg!(feature = "test-fs") as usize
    + cfg!(feature = "test-fs-negative") as usize
    + cfg!(feature = "test-spawn") as usize
    + cfg!(feature = "test-userland") as usize
    + cfg!(feature = "test-block") as usize
    + cfg!(feature = "test-fat") as usize
    + cfg!(feature = "test-disk") as usize
    + cfg!(feature = "test-device-reset") as usize
    + cfg!(feature = "test-udev-reset") as usize
    + cfg!(feature = "test-udev-blk") as usize
    + cfg!(feature = "test-udev-driver") as usize
    + cfg!(feature = "test-udev-negative") as usize
    + cfg!(feature = "test-udev-stop") as usize
    + cfg!(feature = "test-udev-set") as usize
    + cfg!(feature = "test-udev-restart") as usize
    + cfg!(feature = "test-fat-write") as usize
    + cfg!(feature = "test-edit") as usize
    + cfg!(feature = "test-ipc") as usize
    + cfg!(feature = "test-services") as usize
    + cfg!(feature = "test-net") as usize
    + cfg!(feature = "test-netd") as usize
    + cfg!(feature = "test-dns") as usize
    + cfg!(feature = "test-tcp") as usize
    + cfg!(feature = "test-http") as usize
    + cfg!(feature = "test-clock") as usize
    + cfg!(feature = "test-https") as usize
    + cfg!(feature = "test-route") as usize
    + cfg!(feature = "test-user-copy") as usize
    + cfg!(feature = "test-mem-objects") as usize
    + cfg!(feature = "test-mem-negative") as usize
    + cfg!(feature = "test-mem-program") as usize
    + cfg!(feature = "test-shm") as usize
    + cfg!(feature = "test-shm-negative") as usize
    + cfg!(feature = "test-msg") as usize
    + cfg!(feature = "test-msg-negative") as usize
    + cfg!(feature = "test-stop") as usize
    + cfg!(feature = "test-last-close") as usize
    + cfg!(feature = "test-delegate-end") as usize
    + cfg!(feature = "test-delegate-negative") as usize
    + cfg!(feature = "test-delegate-spawn") as usize
    + cfg!(feature = "test-delegate-smp") as usize
    + cfg!(feature = "test-linux-probe") as usize
    + cfg!(feature = "test-linux-applets") as usize
    + cfg!(feature = "test-linux-startup") as usize
    + cfg!(feature = "test-linux-io") as usize
    + cfg!(feature = "test-linux-stop") as usize
    + cfg!(feature = "test-linux-batch") as usize
    + cfg!(feature = "test-jobs-root") as usize
    + cfg!(feature = "test-limits") as usize
    + cfg!(feature = "test-fault-wait") as usize
    + cfg!(feature = "test-msg-call") as usize
    + cfg!(feature = "test-performance") as usize
    + cfg!(feature = "test-threads") as usize
    + cfg!(feature = "test-threads-negative") as usize
    + cfg!(feature = "test-thread-program") as usize
    + cfg!(feature = "test-tls") as usize
    + cfg!(feature = "test-futex") as usize
    + cfg!(feature = "test-waitset") as usize
    + cfg!(feature = "test-timers") as usize
    + cfg!(feature = "test-smp-lock") as usize
    + cfg!(feature = "test-cpu-data") as usize
    + cfg!(feature = "test-cpu-start") as usize
    + cfg!(feature = "test-cpu-start-late") as usize
    + cfg!(feature = "test-cpu-start-no-frame") as usize
    + cfg!(feature = "test-exceptions") as usize
    + cfg!(feature = "test-tickets-stop") as usize
    + cfg!(feature = "test-smp") as usize
    + cfg!(feature = "test-smp-files") as usize
    + cfg!(feature = "test-smp-holds") as usize
    + cfg!(feature = "test-smp-ipc") as usize
    + cfg!(feature = "test-smp-stress") as usize
    + cfg!(feature = "test-smp-unmap") as usize;
const _: () = match SELECTED_CASES {
    _ if cfg!(feature = "lint-all-cases") => (),
    0 | 1 => (),
    _ => panic!("enable at most one test-* feature"),
};

/// Asks the harness for the step of this boot, for a case with one boot for each step.
#[cfg(any(
    feature = "test-cpu-data",
    feature = "test-cpu-start",
    feature = "test-exceptions",
    feature = "test-tickets",
    feature = "test-tickets-negative",
    feature = "test-smp-lock",
    feature = "test-smp-unmap",
    feature = "test-linux-batch"
))]
fn read_step(case: &str) -> u8 {
    crate::console::println!("test {case}: which step?");
    loop {
        if let Some(byte) = crate::console::try_read_byte() {
            return byte;
        }
        crate::scheduler::kernel_yield();
    }
}

/// Selects the real-clock program checks in a wait case's second boot.
#[cfg(any(
    feature = "test-futex",
    feature = "test-timers",
    feature = "test-udev-set"
))]
fn four_cpu_wait_boot() -> bool {
    cpu_state::CpuIndex::new(3).is_some_and(arch::testing::cpu_is_up)
}

/// Runs the selected case, then exits QEMU with success. Fatal cases end in
/// the panic path, which exits with failure.
pub(crate) fn run(acpi_root: Option<u64>) -> ! {
    run_selected_case(acpi_root);
    crate::process::stack_room::finish();

    arch::testing::exit(arch::testing::ExitCode::Success)
}

/// Runs the case the build selected. Cases driven over serial or ending in a
/// fault never return.
#[cfg_attr(
    feature = "lint-all-cases",
    expect(
        unreachable_code,
        reason = "every case in one sequence: the fatal ones diverge"
    )
)]
#[cfg_attr(
    any(not(feature = "test-memory"), feature = "lint-all-cases"),
    expect(
        unused_variables,
        reason = "only the memory case reads the ACPI root, and it is unreachable with every case"
    )
)]
fn run_selected_case(acpi_root: Option<u64>) {
    #[cfg(feature = "test-breakpoint")]
    {
        arch::testing::breakpoint();
        println!("test breakpoint: returned");
    }
    #[cfg(feature = "test-framebuffer-panic")]
    interrupt_framebuffer_writer();
    #[cfg(feature = "test-panic")]
    panic!("intentional test panic");
    #[cfg(feature = "test-page-fault")]
    arch::testing::page_fault();
    #[cfg(feature = "test-double-fault")]
    arch::testing::overflow_stack();
    #[cfg(feature = "test-bad-root")]
    arch::testing::activate_bad_root();
    #[cfg(feature = "test-memory")]
    memory::run(acpi_root);
    #[cfg(feature = "test-timer")]
    timer::run();
    #[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
    apic::run();
    #[cfg(feature = "test-user")]
    user::run();
    #[cfg(feature = "test-user-negative")]
    user_negative::run();
    #[cfg(feature = "test-abi-version")]
    abi_version::run();
    #[cfg(feature = "test-elf")]
    elf::run();
    #[cfg(feature = "test-elf-malformed")]
    elf_malformed::run();
    #[cfg(feature = "test-process")]
    process::run();
    #[cfg(feature = "test-handles")]
    handles::run_all();
    #[cfg(feature = "test-sched")]
    sched::run();
    #[cfg(feature = "test-fpu-preempt")]
    fpu_preempt::run();
    #[cfg(feature = "test-fs")]
    fs::run();
    #[cfg(feature = "test-fs-negative")]
    fs_negative::run();
    #[cfg(feature = "test-spawn")]
    spawn::run();
    #[cfg(feature = "test-block")]
    block::run();
    #[cfg(feature = "test-device-reset")]
    device_reset::run();
    #[cfg(feature = "test-udev-reset")]
    devices::reset::run();
    #[cfg(feature = "test-udev-blk")]
    devices::interrupts::run();
    #[cfg(feature = "test-udev-driver")]
    devices::driver::run();
    #[cfg(feature = "test-udev-negative")]
    devices::negative::run();
    #[cfg(feature = "test-udev-stop")]
    devices::stop::run();
    #[cfg(feature = "test-udev-set")]
    devices::sets::run();
    #[cfg(feature = "test-fat")]
    fat::run();
    #[cfg(feature = "test-fat-write")]
    fat_write::run();
    #[cfg(feature = "test-edit")]
    edit::run();
    #[cfg(feature = "test-ipc")]
    ipc::run();
    #[cfg(feature = "test-services")]
    services::run();
    #[cfg(feature = "test-net")]
    net::run();
    #[cfg(feature = "test-netd")]
    netd::run();
    #[cfg(feature = "test-dns")]
    dns::run();
    #[cfg(feature = "test-tcp")]
    tcp::run();
    #[cfg(feature = "test-http")]
    http::run();
    #[cfg(feature = "test-clock")]
    clock::run();
    #[cfg(feature = "test-https")]
    https::run();
    #[cfg(feature = "test-route")]
    route::run();
    #[cfg(feature = "test-user-copy")]
    user_copy::run();
    #[cfg(feature = "test-mem-objects")]
    mem_objects::run();
    #[cfg(feature = "test-mem-negative")]
    mem_negative::run();
    #[cfg(feature = "test-mem-program")]
    mem_program::run();
    #[cfg(feature = "test-shm")]
    shm::run();
    #[cfg(feature = "test-shm-negative")]
    shm_negative::run();
    #[cfg(feature = "test-msg")]
    msg::run();
    #[cfg(feature = "test-msg-negative")]
    msg_negative::run();
    #[cfg(feature = "test-stop")]
    stop::run();
    #[cfg(feature = "test-last-close")]
    last_close::run();
    #[cfg(feature = "test-delegate-end")]
    delegate_end::run();
    #[cfg(feature = "test-delegate-negative")]
    delegate_negative::run();
    #[cfg(feature = "test-delegate-spawn")]
    delegate_spawn::run();
    #[cfg(feature = "test-jobs-root")]
    jobs_root::run();
    #[cfg(feature = "test-delegate-smp")]
    delegate_smp::run();
    #[cfg(feature = "test-limits")]
    limits::run();
    #[cfg(feature = "test-fault-wait")]
    fault_wait::run();
    #[cfg(feature = "test-msg-call")]
    msg_call::run();
    #[cfg(feature = "test-performance")]
    performance::run();
    #[cfg(feature = "test-threads")]
    threads::run();
    #[cfg(feature = "test-threads-negative")]
    threads_negative::run();
    #[cfg(feature = "test-thread-program")]
    thread_program::run();
    #[cfg(feature = "test-tls")]
    tls::run();
    #[cfg(feature = "test-futex")]
    futex::run();
    #[cfg(feature = "test-waitset")]
    waitset::run();
    #[cfg(feature = "test-timers")]
    timers::run();
    #[cfg(feature = "test-smp-lock")]
    smp_lock::run();
    #[cfg(feature = "test-cpu-data")]
    cpu_data::run();
    #[cfg(feature = "test-cpu-start")]
    arch::test_cpu_start(read_step("cpu-start"));
    #[cfg(feature = "test-cpu-start-late")]
    arch::test_cpu_start_late();
    #[cfg(feature = "test-cpu-start-no-frame")]
    arch::test_cpu_start_no_frame();
    #[cfg(feature = "test-exceptions")]
    exceptions::run();
    #[cfg(feature = "test-linux-probe")]
    linux_probe::run();
    #[cfg(feature = "test-linux-applets")]
    linux_probe::run_fixtures("linux-applets", &["echo", "ls", "cat", "missing"]);
    #[cfg(feature = "test-linux-startup")]
    linux_probe::run_fixtures("linux-startup", &["startup-low", "startup-high"]);
    #[cfg(feature = "test-linux-io")]
    linux_probe::run_fixtures(
        "linux-io",
        &["io-files", "io-partial", "io-memory", "io-fault"],
    );
    #[cfg(feature = "test-linux-stop")]
    linux_probe::run_stop();
    #[cfg(feature = "test-linux-batch")]
    linux_probe::run_batch(read_step("linux-batch"));
    #[cfg(feature = "test-tickets")]
    tickets::run();
    #[cfg(feature = "test-tickets-stop")]
    tickets_stop::run();
    #[cfg(feature = "test-tickets-negative")]
    tickets_negative::run();
    #[cfg(feature = "test-smp")]
    smp::run();
    #[cfg(feature = "test-smp-files")]
    smp_files::run();
    #[cfg(feature = "test-smp-holds")]
    smp_holds::run();
    #[cfg(feature = "test-smp-ipc")]
    smp_ipc::run();
    #[cfg(feature = "test-smp-stress")]
    smp_stress::run();
    #[cfg(feature = "test-smp-unmap")]
    smp_unmap::run();

    #[cfg(feature = "test-serial-input")]
    serial_input::run();

    // Driven over serial; ends when `reboot` resets.
    #[cfg(feature = "test-input")]
    input::run();

    // Driven over serial; ends when `reboot` resets.
    #[cfg(feature = "test-udev-restart")]
    devices::restart::run();

    // Driven over serial by tools/test-serial.sh; ends when `reboot` resets.
    #[cfg(any(
        feature = "test-shell",
        feature = "test-userland",
        feature = "test-disk"
    ))]
    crate::console::shell::run();
    #[cfg(feature = "test-heap-oom")]
    {
        let too_big = alloc::vec![0u8; crate::memory::heap::BOOT_HEAP_BYTES * 2];
        core::hint::black_box(&too_big);
    }
}

#[cfg(feature = "test-framebuffer-panic")]
fn interrupt_framebuffer_writer() {
    use core::fmt;

    struct Fault;

    impl fmt::Display for Fault {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            panic!("intentional framebuffer panic");
        }
    }

    crate::console::boot_log!("test framebuffer: interrupted {}", Fault);
    panic!("framebuffer write did not panic");
}
