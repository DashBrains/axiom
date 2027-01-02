//! The kernel shell task: connects `shell-core` to the serial console and to
//! kernel data sources. Command logic lives here and in `shell-core`, never in
//! the entry point.
//!
//! `usermode <program> [args]` starts `/bin/<program>` and returns at once;
//! the task polls the child with `process::try_wait` and reports its exit.
//! The child is the foreground job: from the moment it starts until it is
//! reaped, console input is its own, and the kernel shell reads none (C1).
//! So `usermode sh` hands the console to the user shell, and its `exit` (or
//! crash) hands it back. Input also goes to any other process with a thread that
//! has blocked in `read`, until it loses its last console handle with `READ`. At
//! the latest that is in the teardown after its end, also if nobody waits for it.

use shell_core::{Command, Console, Host, Invocation, Shell};

use crate::scheduler::task::{Executor, Task, TaskContext};
use abi::{Handle, ObjectKind};

use crate::filesystem::turn::{Target, Turn};
use crate::process::UserReturn;
use crate::process::loader;
use crate::process::loader::LoadError;
use crate::scheduler::clock;
use crate::{arch, console, devices, filesystem, memory, objects, process};

/// Maximum characters per input line.
pub(crate) const LINE_CAPACITY: usize = 128;
/// Input bytes handled per poll, so one poll stays short even under a flood
/// of input.
const MAX_BYTES_PER_POLL: usize = 64;

/// Handler context: kernel services are global; this holds the kernel's
/// handle to the child started by `usermode`, until it is reaped.
pub(crate) struct Kernel {
    child: Option<Handle>,
}

static COMMANDS: [Command<Kernel>; 10] = [
    Command {
        name: "help",
        summary: "list commands, or describe one: help <command>",
        run: shell_core::help,
    },
    Command {
        name: "echo",
        summary: "print the arguments",
        run: shell_core::echo,
    },
    Command {
        name: "clear",
        summary: "clear the terminal",
        run: shell_core::clear,
    },
    Command {
        name: "mem",
        summary: "report physical memory and heap statistics",
        run: mem,
    },
    Command {
        name: "uptime",
        summary: "report timer ticks and time since the timer started",
        run: uptime,
    },
    Command {
        name: "objects",
        summary: "report handle table statistics",
        run: objects,
    },
    Command {
        name: "usermode",
        summary: "run a program from /bin: usermode <program> [arguments]",
        run: usermode_command,
    },
    Command {
        name: "devices",
        summary: "list PCI functions and the block device",
        run: devices_command,
    },
    Command {
        name: "sector",
        summary: "show the start of a block-device sector: sector <number>",
        run: sector_command,
    },
    Command {
        name: "reboot",
        summary: "reset the machine",
        run: reboot,
    },
];

fn mem(inv: &mut Invocation<'_, Kernel>) {
    match memory::stats() {
        Ok(stats) => {
            let spare = process::usermode::cached_stack_count() as u64
                * process::usermode::KERNEL_STACK_PAGES;
            inv.print(format_args!(
                "memory: {stats}, {spare} spare stack frames\n"
            ));
        }
        Err(error) => inv.print(format_args!("memory: unavailable ({error:?})\n")),
    }
}

fn uptime(inv: &mut Invocation<'_, Kernel>) {
    let now = clock::uptime();

    inv.print(format_args!(
        "uptime: {} ticks ({}.{:03} s)\n",
        now.ticks,
        now.millis / 1000,
        now.millis % 1000
    ));
}

fn objects(inv: &mut Invocation<'_, Kernel>) {
    let stats = objects::stats();
    let handles = stats.handles;

    inv.print(format_args!(
        "objects: {}/{} handles in use (console {}, task {}, memory {}, channel {}, process {}, thread {}, address space {}, file {}, directory {}, net device {}); {} objects live\n",
        handles.in_use,
        handles.capacity,
        handles.count(ObjectKind::Console),
        handles.count(ObjectKind::Task),
        handles.count(ObjectKind::MemoryRegion),
        handles.count(ObjectKind::Channel),
        handles.count(ObjectKind::Process),
        handles.count(ObjectKind::Thread),
        handles.count(ObjectKind::AddressSpace),
        handles.count(ObjectKind::File),
        handles.count(ObjectKind::Directory),
        handles.count(ObjectKind::NetDevice),
        stats.live_objects
    ));
}

fn usermode_command(inv: &mut Invocation<'_, Kernel>) {
    if inv.ctx.child.is_some() {
        inv.print(format_args!("usermode: a program is already running\n"));
        return;
    }
    let Some((name, args)) = shell_core::split(inv.args) else {
        inv.print(format_args!("usage: usermode <program> [arguments]\n"));
        return;
    };

    match loader::start_program(name, args.as_bytes()) {
        Ok(child) => {
            inv.ctx.child = Some(child);
            inv.print(format_args!("usermode: started\n"));
        }
        Err(LoadError::NotFound) => {
            inv.print(format_args!("usermode: no program named {name} in /bin\n"));
        }
        Err(LoadError::Invalid(error)) => inv.print(format_args!(
            "usermode: {name}: not a valid program ({error:?})\n"
        )),
        Err(LoadError::Map(error)) => inv.print(format_args!("usermode: {name}: {error:?}\n")),
    }
}

/// Reports and destroys the `usermode` child once it has finished.
fn reap_child(kernel: &mut Kernel) {
    let Some(child) = kernel.child else {
        return;
    };
    let Some(outcome) = process::try_wait(child).transpose() else {
        return;
    };

    kernel.child = None;
    if let Err(error) = process::close(child) {
        console::println!("usermode: close failed: {error:?}");
    }

    // The prompt was already printed when the command returned; report on a
    // fresh line and prompt again.
    match outcome {
        Ok(UserReturn::Exited(code)) => {
            console::write_fmt(format_args!("\nusermode: exited with {code}\n"));
        }
        Ok(UserReturn::Fault(fault)) => {
            let name = fault.diagnostic_name();
            let ip = fault.instruction_pointer;
            console::write_fmt(format_args!(
                "\nusermode: terminated by {name:?} at {ip:#x}\n"
            ));
        }
        Ok(UserReturn::Ended | UserReturn::FaultPortClosed) => {
            console::write_fmt(format_args!("\nusermode: ended\n"))
        }
        Err(error) => console::write_fmt(format_args!("\nusermode: {error:?}\n")),
    }
    console::write_str(PROMPT);
}

fn devices_command(inv: &mut Invocation<'_, Kernel>) {
    for function in devices::functions() {
        let pci::Address {
            bus,
            device,
            function: number,
        } = function.address;

        inv.print(format_args!(
            "pci {bus:02x}:{device:02x}.{number} {:04x}:{:04x} class {:02x}.{:02x}\n",
            function.vendor_id, function.device_id, function.class, function.subclass
        ));
    }

    match devices::block::info() {
        Some(info) => inv.print(format_args!("block: {info}\n")),
        None => inv.print(format_args!("block: none\n")),
    }
    if let Some(info) = devices::net::info() {
        inv.print(format_args!("net: {info}\n"));
    }
    if let Ok(stats) = memory::stats() {
        inv.print(format_args!(
            "device memory: {} MMIO pages mapped, {} DMA pages\n",
            stats.mmio_pages, stats.dma_pages
        ));
    }
}

fn sector_command(inv: &mut Invocation<'_, Kernel>) {
    let Ok(number) = inv.args.trim().parse::<u64>() else {
        inv.print(format_args!("usage: sector <number>\n"));
        return;
    };
    let mut bytes = [0u8; virtio_blk::SECTOR_SIZE];

    if let Err(error) = devices::block::read(number, &mut bytes) {
        inv.print(format_args!("sector: {error:?}\n"));
        return;
    }

    inv.print(format_args!("sector {number}:"));
    for byte in bytes.iter().take(16) {
        inv.print(format_args!(" {byte:02x}"));
    }
    inv.print(format_args!(" ...\n"));
}

fn reboot(inv: &mut Invocation<'_, Kernel>) {
    // Leave the disk clean; a failed sync leaves it marked unclean, so the
    // next boot mounts it read-only.
    let Ok(_turn) = Turn::take(Target::Disk) else {
        panic!("the kernel thread cannot be marked");
    };
    if let Err(error) = filesystem::on_disk(|fs| filesystem::sync_volume(fs)) {
        inv.print(format_args!("reboot: /disk sync failed ({error:?})\n"));
    }
    inv.print(format_args!("rebooting\n"));
    #[cfg(feature = "qemu-test")]
    process::stack_room::finish();
    #[cfg(feature = "test-smp-files")]
    crate::tests::smp_files::at(crate::tests::smp_files::Point::BeforeReset);
    arch::reboot();
}

/// The serial console as seen by `shell-core`.
struct SerialConsole;

impl Console for SerialConsole {
    fn write_str(&mut self, text: &str) {
        console::write_str(text);
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        #[cfg(feature = "test-smp-holds")]
        crate::tests::smp_holds::at(crate::tests::smp_holds::Point::ShellByte);

        console::try_read_byte()
    }
}

const PROMPT: &str = "axiom> ";

/// Polls serial input and runs commands.
pub(crate) struct ShellTask {
    shell: Shell<Kernel, LINE_CAPACITY>,
    kernel: Kernel,
}

impl ShellTask {
    pub(crate) const fn new() -> Self {
        Self {
            shell: Shell::new(
                concat!("Axiom ", env!("CARGO_PKG_VERSION")),
                PROMPT,
                &COMMANDS,
            ),
            kernel: Kernel { child: None },
        }
    }
}

impl ShellTask {
    pub(crate) fn poll_on(&mut self, io: &mut impl Console) {
        reap_child(&mut self.kernel);
        process::services::reap();
        // The foreground child owns the input until it is reaped. Any other
        // process that has read the console owns it until it has lost its last
        // console handle with `READ`, and `try_read_byte` looks for that (C1).
        let budget = if self.kernel.child.is_some() {
            0
        } else {
            MAX_BYTES_PER_POLL
        };
        let mut host = Host {
            io,
            ctx: &mut self.kernel,
        };
        self.shell.poll(&mut host, budget);
    }
}

impl Task for ShellTask {
    fn poll(&mut self, _cx: &mut TaskContext) -> bool {
        self.poll_on(&mut SerialConsole);
        false
    }
}

/// Runs the shell in a fresh executor, forever.
pub(crate) fn run() -> ! {
    start_boot_services();
    run_shell_task()
}

/// Starts the boot services the shell's session begins with: the network
/// service only if there is a network device.
fn start_boot_services() {
    for service in process::services::Service::ALL {
        if !service.available() {
            continue;
        }

        match process::services::start(service) {
            Ok(_) => console::write_boot_log(format_args!(
                "Axiom: services: {} started\n",
                service.program()
            )),
            Err(error) => console::write_boot_log(format_args!(
                "Axiom: services: {} not started ({error:?})\n",
                service.program()
            )),
        }
    }
}

/// Runs the shell as the kernel executor's task, forever.
fn run_shell_task() -> ! {
    let mut shell = ShellTask::new();
    let mut executor: Executor<'_, 4> = Executor::new();
    if let Err(error) = executor.spawn(&mut shell) {
        panic!("cannot start the shell task: {error:?}");
    }

    executor.run()
}
