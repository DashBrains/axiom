//! `sh`: the user-space shell. It runs `shell-core` in ring 3 with a
//! console handle (slot 0) and a base directory handle (slot 1).
//!
//! - **Builtins:** `help`, `echo`, `clear`, and `exit`.
//! - **Programs:** any other name runs `/bin/<name>` beneath the base
//!   directory. The child gets the console and the base directory (READ,
//!   WRITE, and DUPLICATE, so it can pass them on to helpers and services
//!   it starts; ADR 0020) and the rest of the line as its arguments, plus
//!   the boot services' connect endpoints it has: the counting service's
//!   in slot 2 (ADR 0021) and the network service's in slot 3 (ADR 0024).
//!   The shell waits for it and reports a non-zero exit or a fault.
//! - **Input:** the shell blocks in `read` only between commands, so a
//!   running child has the console to itself.

#![no_std]
#![no_main]

use core::fmt::Write;

use shell_core::{Command, Console, Invocation, Shell};
use user_runtime::abi::fs::MAX_NAME;
use user_runtime::abi::process::{self, ExitStatus, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start};

user_runtime::main!(run);

/// Characters per input line.
const LINE_CAPACITY: usize = 128;
const PROMPT: &str = "axiom$ ";

/// Handler context.
struct Sh {
    console: Handle,
    directory: Handle,
    /// The boot services' connect endpoints, if `sh` was given them.
    services: Option<Handle>,
    network: Option<Handle>,
}

static COMMANDS: [Command<Sh>; 4] = [
    Command {
        name: "help",
        summary: "list builtins, or describe one; other names run /bin/<name>",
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
        name: "exit",
        summary: "end the shell",
        run: exit,
    },
];

fn exit(inv: &mut Invocation<'_, Sh>) {
    inv.quit();
}

/// Runs `/bin/<name>`. Returns `false` if there is no such program.
fn run_program(inv: &mut Invocation<'_, Sh>, name: &str) -> bool {
    if name.len() > MAX_NAME || name.contains('/') {
        return false;
    }
    let mut path = [0u8; 4 + MAX_NAME];
    let (prefix, rest) = path.split_at_mut(4);
    prefix.copy_from_slice(b"bin/");
    let Some(slot) = rest.get_mut(..name.len()) else {
        return false;
    };
    slot.copy_from_slice(name.as_bytes());
    let Some(path) = path
        .get(..4 + name.len())
        .and_then(|bytes| core::str::from_utf8(bytes).ok())
    else {
        return false;
    };
    let file = match user_runtime::open(inv.ctx.directory, path, u64::from(Rights::READ.bits())) {
        Ok(file) => file,
        Err(AxiomError::NotFound | AxiomError::InvalidPath) => return false,
        Err(error) => {
            let _ = writeln!(inv.out, "sh: {name}: {error:?}");
            return true;
        }
    };
    let rights = Rights::READ | Rights::WRITE | Rights::DUPLICATE;
    let mut grants = [
        Grant {
            handle: inv.ctx.console,
            rights,
        },
        Grant {
            handle: inv.ctx.directory,
            rights,
        },
        Grant {
            handle: inv.ctx.directory,
            rights,
        },
        Grant {
            handle: inv.ctx.directory,
            rights,
        },
    ];
    // The boot services' connect endpoints, passed on in the same slots
    // (positional: the network service's follows the counting service's).
    let reach = Rights::WRITE | Rights::DUPLICATE;
    let mut count = 2;
    if let Some(services) = inv.ctx.services {
        grants[process::SERVICES_SLOT] = Grant {
            handle: services,
            rights: reach,
        };
        count = 3;
        if let Some(network) = inv.ctx.network {
            grants[process::NETWORK_SLOT] = Grant {
                handle: network,
                rights: reach,
            };
            count = 4;
        }
    }
    let grants = grants.get(..count).unwrap_or(&[]);
    let spawned = user_runtime::spawn(file, grants, inv.args.as_bytes());
    let _ = user_runtime::close(file);
    let child = match spawned {
        Ok(child) => child,
        Err(AxiomError::InvalidImage) => {
            let _ = writeln!(inv.out, "sh: {name}: not a valid program");
            return true;
        }
        Err(error) => {
            let _ = writeln!(inv.out, "sh: {name}: {error:?}");
            return true;
        }
    };
    let _ = match user_runtime::wait(child) {
        Ok(ExitStatus::Exited(0)) => Ok(()),
        Ok(ExitStatus::Exited(code)) => writeln!(inv.out, "sh: {name} exited with {code}"),
        Ok(ExitStatus::Faulted(vector)) => writeln!(
            inv.out,
            "sh: {name} terminated by {} (vector {vector})",
            process::vector_name(vector)
        ),
        Err(error) => writeln!(inv.out, "sh: {name}: wait failed: {error:?}"),
    };
    // Closing the only handle destroys the finished child.
    let _ = user_runtime::close(child);
    true
}

/// The console for `shell-core`: bytes already read, refilled by a
/// blocking `read` between polls.
struct Terminal {
    handle: Handle,
    buffer: [u8; 64],
    start: usize,
    end: usize,
}

impl Console for Terminal {
    fn write_str(&mut self, text: &str) {
        let _ = user_runtime::write_all(self.handle, text.as_bytes());
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        if self.start >= self.end {
            return None;
        }
        let byte = self.buffer.get(self.start).copied();
        self.start += 1;
        byte
    }
}

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let Some(directory) = start.directory() else {
        let _ = writeln!(Out(console), "sh: no base directory handle");
        return 2;
    };
    let mut context = Sh {
        console,
        directory,
        services: start.handle(process::SERVICES_SLOT),
        network: start.handle(process::NETWORK_SLOT),
    };
    let mut terminal = Terminal {
        handle: console,
        buffer: [0; 64],
        start: 0,
        end: 0,
    };
    let mut shell: Shell<Sh, LINE_CAPACITY> =
        Shell::new("Axiom user shell", PROMPT, &COMMANDS).with_fallback(run_program);
    loop {
        // One command per poll; block for input only once the buffer is
        // empty.
        let consumed = shell.poll(&mut terminal, &mut context, usize::MAX);
        if shell.has_quit() {
            return 0;
        }
        if consumed > 0 {
            continue;
        }
        match user_runtime::read(console, &mut terminal.buffer) {
            Ok(count) => {
                terminal.start = 0;
                terminal.end = count;
            }
            Err(error) => {
                let _ = writeln!(Out(console), "sh: console: {error:?}");
                return 1;
            }
        }
    }
}
