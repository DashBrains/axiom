//! The kernel shell task: connects `shell-core` to the serial console and to
//! kernel data sources. Command logic lives here and in `shell-core`, never in
//! the entry point.

use shell_core::{Command, Console, Invocation, Shell};

use crate::task::{Executor, Task, TaskContext};
use abi::ObjectKind;

use crate::arch::ring3::UserReturn;
use crate::{arch, clock, console, loader, memory, objects};

/// Maximum characters per input line.
pub const LINE_CAPACITY: usize = 128;
/// Input bytes handled per poll, so one poll stays short (and so a missing
/// UART, which always reads as "ready", cannot monopolize the executor).
const MAX_BYTES_PER_POLL: usize = 64;

/// Handler context. Kernel services are global, so it carries no state.
pub struct Kernel;

static COMMANDS: [Command<Kernel>; 8] = [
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
        summary: "run the user-mode program from the boot ramdisk",
        run: usermode_command,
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
        "objects: {}/{} handles in use (console {}, task {}, memory {}, channel {}, process {}, thread {}, address space {}); {} objects live",
        handles.in_use,
        handles.capacity,
        handles.count(ObjectKind::Console),
        handles.count(ObjectKind::Task),
        handles.count(ObjectKind::MemoryRegion),
        handles.count(ObjectKind::Channel),
        handles.count(ObjectKind::Process),
        handles.count(ObjectKind::Thread),
        handles.count(ObjectKind::AddressSpace),
        stats.live_objects
    );
}

fn usermode_command(inv: &mut Invocation<'_, Kernel>) {
    let _ = match loader::run_ramdisk_program() {
        Ok(UserReturn::Exited(code)) => writeln!(inv.out, "usermode: exited with {code}"),
        Ok(UserReturn::Faulted { kind, rip, .. }) => {
            writeln!(inv.out, "usermode: terminated by {kind:?} at {rip:#x}")
        }
        Err(error) => writeln!(inv.out, "usermode: {error:?}"),
    };
}

fn reboot(inv: &mut Invocation<'_, Kernel>) {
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

/// Polls serial input and runs commands.
pub struct ShellTask {
    shell: Shell<Kernel, LINE_CAPACITY>,
}

impl ShellTask {
    pub const fn new() -> Self {
        Self {
            shell: Shell::new("Axiom 0.1", "axiom> ", &COMMANDS),
        }
    }
}

impl Task for ShellTask {
    fn poll(&mut self, _cx: &mut TaskContext) -> bool {
        self.shell
            .poll(&mut SerialConsole, &mut Kernel, MAX_BYTES_PER_POLL);
        false
    }
}

/// Runs the shell in a fresh executor, forever.
pub fn run() -> ! {
    let mut shell = ShellTask::new();
    let mut executor: Executor<'_, 4> = Executor::new();
    if let Err(error) = executor.spawn(&mut shell) {
        panic!("cannot start the shell task: {error:?}");
    }
    executor.run()
}
