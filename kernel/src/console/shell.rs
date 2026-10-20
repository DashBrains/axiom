//! The kernel shell task: connects `shell-core` to the serial console and to
//! kernel data sources. Command logic lives here and in `shell-core`, never in
//! the entry point.
//!
//! `usermode <program> [args]` starts `/bin/<program>` and returns at once;
//! the task polls the child with `process::try_wait` and reports its exit
//! (ADR 0012, ADR 0015). The child is the foreground job: from the moment
//! it starts until it is reaped, console input is its own, and the kernel
//! shell reads none (C1). So `usermode sh` hands the console to the user
//! shell, and its `exit` (or crash) hands it back. Input also goes to any
//! other user thread that has blocked in `read`, until it is reaped or
//! killed.

use shell_core::{Command, Console, Host, Invocation, Shell};

use crate::scheduler::task::{Executor, Task, TaskContext};
use abi::{Handle, ObjectKind};

use crate::arch::ring3::UserReturn;
use crate::process::loader;
use crate::process::loader::LoadError;
use crate::scheduler::clock;
use crate::{arch, console, devices, filesystem, memory, objects, process, scheduler};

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

// Output errors from `write!` only lose text; the serial console never fails.

fn mem(inv: &mut Invocation<'_, Kernel>) {
    let _ = match memory::stats() {
        Ok(stats) => writeln!(inv.out, "memory: {stats}"),
        Err(error) => writeln!(inv.out, "memory: unavailable ({error:?})"),
    };
}

fn uptime(inv: &mut Invocation<'_, Kernel>) {
    let now = clock::uptime();
    let _ = writeln!(
        inv.out,
        "uptime: {} ticks ({}.{:03} s)",
        now.ticks,
        now.millis / 1000,
        now.millis % 1000
    );
}

fn objects(inv: &mut Invocation<'_, Kernel>) {
    let stats = objects::stats();
    let handles = stats.handles;
    let _ = writeln!(
        inv.out,
        "objects: {}/{} handles in use (console {}, task {}, memory {}, channel {}, process {}, thread {}, address space {}, file {}, directory {}, net device {}); {} objects live",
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
    );
}

fn usermode_command(inv: &mut Invocation<'_, Kernel>) {
    if inv.ctx.child.is_some() {
        let _ = writeln!(inv.out, "usermode: a program is already running");
        return;
    }
    let Some((name, args)) = shell_core::split(inv.args) else {
        let _ = writeln!(inv.out, "usage: usermode <program> [arguments]");
        return;
    };
    let _ = match loader::start_program(name, args.as_bytes()) {
        Ok(child) => {
            inv.ctx.child = Some(child);
            writeln!(inv.out, "usermode: started")
        }
        Err(LoadError::NotFound) => writeln!(inv.out, "usermode: no program named {name} in /bin"),
        Err(LoadError::Invalid(error)) => {
            writeln!(inv.out, "usermode: {name}: not a valid program ({error:?})")
        }
        Err(LoadError::Map(error)) => writeln!(inv.out, "usermode: {name}: {error:?}"),
    };
}

/// Reports and destroys the `usermode` child once it has finished.
fn reap_child(kernel: &mut Kernel) {
    let Some(child) = kernel.child else {
        return;
    };
    let outcome = match process::try_wait(child) {
        Ok(None) => return,
        Ok(Some(result)) => Ok(result),
        Err(error) => Err(error),
    };
    kernel.child = None;
    if let Err(error) = process::close(child) {
        console::write_fmt(format_args!("usermode: close failed: {error:?}\n"));
    }
    // The prompt was already printed when the command returned; report on a
    // fresh line and prompt again.
    match outcome {
        Ok(UserReturn::Exited(code)) => {
            console::write_fmt(format_args!("\nusermode: exited with {code}\n"));
        }
        Ok(UserReturn::Faulted { kind, rip, .. }) => {
            console::write_fmt(format_args!(
                "\nusermode: terminated by {kind:?} at {rip:#x}\n"
            ));
        }
        Err(error) => console::write_fmt(format_args!("\nusermode: {error:?}\n")),
    }
    console::write_str(PROMPT);
}

fn devices_command(inv: &mut Invocation<'_, Kernel>) {
    let (functions, count) = devices::functions();
    for function in functions.iter().take(count).flatten() {
        let pci::Address {
            bus,
            device,
            function: number,
        } = function.address;
        let _ = writeln!(
            inv.out,
            "pci {bus:02x}:{device:02x}.{number} {:04x}:{:04x} class {:02x}.{:02x}",
            function.vendor_id, function.device_id, function.class, function.subclass
        );
    }
    let _ = match devices::block::info() {
        Some(info) => writeln!(inv.out, "block: {info}"),
        None => writeln!(inv.out, "block: none"),
    };
    if let Some(info) = devices::net::info() {
        let _ = writeln!(inv.out, "net: {info}");
    }
    if let Ok(stats) = memory::stats() {
        let _ = writeln!(
            inv.out,
            "device memory: {} MMIO pages mapped, {} DMA pages",
            stats.mmio_pages, stats.dma_pages
        );
    }
}

fn sector_command(inv: &mut Invocation<'_, Kernel>) {
    let Ok(number) = inv.args.trim().parse::<u64>() else {
        let _ = writeln!(inv.out, "usage: sector <number>");
        return;
    };
    let mut bytes = [0u8; virtio_blk::SECTOR_SIZE];
    match devices::block::read(number, &mut bytes) {
        Ok(()) => {
            let _ = write!(inv.out, "sector {number}:");
            for byte in bytes.iter().take(16) {
                let _ = write!(inv.out, " {byte:02x}");
            }
            let _ = writeln!(inv.out, " ...");
        }
        Err(error) => {
            let _ = writeln!(inv.out, "sector: {error:?}");
        }
    }
}

fn reboot(inv: &mut Invocation<'_, Kernel>) {
    // Leave the disk clean (ADR 0018); a failed sync leaves it marked
    // unclean, so the next boot mounts it read-only.
    if let Err(error) = filesystem::sync() {
        let _ = writeln!(inv.out, "reboot: /disk sync failed ({error:?})");
    }
    let _ = writeln!(inv.out, "rebooting");
    arch::reboot();
}

/// The serial console as seen by `shell-core`.
struct SerialConsole;

impl Console for SerialConsole {
    fn write_str(&mut self, text: &str) {
        console::write_str(text);
    }

    fn try_read_byte(&mut self) -> Option<u8> {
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

impl Task for ShellTask {
    fn poll(&mut self, _cx: &mut TaskContext) -> bool {
        reap_child(&mut self.kernel);
        process::services::reap();
        // The foreground child, and any user thread that reads the console,
        // owns its input until it is reaped or killed (ADR 0012, C1).
        let budget = if self.kernel.child.is_some() || scheduler::console_input_claimed() {
            0
        } else {
            MAX_BYTES_PER_POLL
        };
        let mut host = Host {
            io: &mut SerialConsole,
            ctx: &mut self.kernel,
        };
        self.shell.poll(&mut host, budget);
        false
    }
}

/// Runs the shell in a fresh executor, forever.
pub(crate) fn run() -> ! {
    // The shell's session begins with the boot services (ADR 0021, ADR
    // 0024); the network service only if there is a network device.
    for service in process::services::Service::ALL {
        if !service.available() {
            continue;
        }
        match process::services::start(service) {
            Ok(_) => console::write_fmt(format_args!(
                "Axiom: services: {} started\n",
                service.program()
            )),
            Err(error) => console::write_fmt(format_args!(
                "Axiom: services: {} not started ({error:?})\n",
                service.program()
            )),
        }
    }
    let mut shell = ShellTask::new();
    let mut executor: Executor<'_, 4> = Executor::new();
    if let Err(error) = executor.spawn(&mut shell) {
        panic!("cannot start the shell task: {error:?}");
    }
    executor.run()
}
