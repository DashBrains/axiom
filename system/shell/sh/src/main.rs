//! `sh`: the user-space shell. It runs `shell-core` in ring 3 with a
//! console handle (slot 0) and a base directory handle (slot 1).
//!
//! - **Builtins:** `help`, `echo`, `clear`, and `exit`.
//! - **Programs:** any other name runs `/bin/<name>` beneath the base
//!   directory. The child gets the console and the base directory (READ,
//!   WRITE, DUPLICATE, and TRANSFER, so it can pass them on to helpers and
//!   services it starts) and the rest of the line as its arguments, plus the boot
//!   services' connect endpoints it has: the counting service's in slot 2
//!   and the network service's in slot 3. The shell waits for it and
//!   reports a non-zero exit or a fault.
//! - **Input:** the shell blocks in `read` only between commands, so a
//!   running child has the console to itself.

#![no_std]
#![no_main]

use shell_core::{Command, Console, Host, Invocation, Shell};
use user_runtime::abi::fs::MAX_NAME;
use user_runtime::abi::process::{self, ExitStatus, Grant, MAX_GRANTS};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start, println};

user_runtime::main!(run);

/// Characters per input line.
const LINE_CAPACITY: usize = 128;
const PROMPT: &str = "axiom$ ";

/// Exit status when `sh` cannot start or its console fails.
const EXIT_FAILURE: u64 = 1;
/// Exit status when `sh` was not given what it needs.
const EXIT_USAGE: u64 = 2;

/// Directory, beneath the base directory, that holds the programs.
const PROGRAM_DIRECTORY: &str = "bin/";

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

/// The path `bin/<name>` in a stack buffer.
struct ProgramPath {
    bytes: [u8; PROGRAM_DIRECTORY.len() + MAX_NAME],
    length: usize,
}

impl ProgramPath {
    /// The path for the program `name`, or `None` if `name` is not a single
    /// path component that fits.
    fn new(name: &str) -> Option<Self> {
        if name.len() > MAX_NAME || name.contains('/') {
            return None;
        }

        let mut bytes = [0; PROGRAM_DIRECTORY.len() + MAX_NAME];
        let (prefix, rest) = bytes.split_at_mut(PROGRAM_DIRECTORY.len());
        prefix.copy_from_slice(PROGRAM_DIRECTORY.as_bytes());
        rest.get_mut(..name.len())?.copy_from_slice(name.as_bytes());

        Some(Self {
            bytes,
            length: PROGRAM_DIRECTORY.len() + name.len(),
        })
    }

    fn as_str(&self) -> Option<&str> {
        let bytes = self.bytes.get(..self.length)?;

        core::str::from_utf8(bytes).ok()
    }
}

/// The handles a child is started with: the console, the base directory
/// (twice more in the slots the services may take), and the services'
/// connect endpoints that exist.
struct ChildGrants {
    grants: [Grant; MAX_GRANTS],
    count: usize,
}

impl ChildGrants {
    fn new(sh: &Sh) -> Self {
        let rights = Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER;
        let directory = Grant {
            handle: sh.directory,
            rights,
        };
        let mut grants = [
            Grant {
                handle: sh.console,
                rights,
            },
            directory,
            directory,
            directory,
        ];

        // Positional: the network service's endpoint follows the counting
        // service's.
        let reach = Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER;
        let mut count = 2;
        if let Some(services) = sh.services {
            grants[process::SERVICES_SLOT] = Grant {
                handle: services,
                rights: reach,
            };
            count = 3;

            if let Some(network) = sh.network {
                grants[process::NETWORK_SLOT] = Grant {
                    handle: network,
                    rights: reach,
                };
                count = 4;
            }
        }

        Self { grants, count }
    }

    fn as_slice(&self) -> &[Grant] {
        self.grants.get(..self.count).unwrap_or(&[])
    }
}

/// Runs `/bin/<name>`. Returns `false` if there is no such program.
fn run_program(inv: &mut Invocation<'_, Sh>, name: &str) -> bool {
    let Some(path) = ProgramPath::new(name) else {
        return false;
    };
    let Some(path) = path.as_str() else {
        return false;
    };

    let file = match user_runtime::open(inv.ctx.directory, path, u64::from(Rights::READ.bits())) {
        Ok(file) => file,
        Err(AxiomError::NotFound | AxiomError::InvalidPath) => return false,
        Err(error) => {
            inv.print(format_args!("sh: {name}: {error:?}\n"));
            return true;
        }
    };

    let grants = ChildGrants::new(inv.ctx);
    let spawned = user_runtime::spawn(file, grants.as_slice(), inv.args.as_bytes());
    user_runtime::close_quietly(file);

    match spawned {
        Ok(child) => {
            wait_and_report(inv, name, child);
            // Closing the only handle destroys the finished child.
            user_runtime::close_quietly(child);
        }
        Err(AxiomError::InvalidImage) => {
            inv.print(format_args!("sh: {name}: not a valid program\n"));
        }
        Err(AxiomError::AbiMismatch) => {
            inv.print(format_args!("sh: {name}: built for another kernel ABI\n"));
        }
        Err(error) => inv.print(format_args!("sh: {name}: {error:?}\n")),
    }

    true
}

/// Waits for `child` and reports a non-zero exit or a fault.
fn wait_and_report(inv: &mut Invocation<'_, Sh>, name: &str, child: Handle) {
    match user_runtime::wait(child) {
        Ok(ExitStatus::Exited(0)) => {}
        Ok(ExitStatus::Exited(code)) => {
            inv.print(format_args!("sh: {name} exited with {code}\n"));
        }
        Ok(ExitStatus::Faulted(vector)) => inv.print(format_args!(
            "sh: {name} terminated by {} (vector {vector})\n",
            process::vector_name(vector)
        )),
        Err(error) => inv.print(format_args!("sh: {name}: wait failed: {error:?}\n")),
    }
}

/// The console for `shell-core`: bytes already read, refilled by a
/// blocking `read` between polls.
struct Terminal {
    handle: Handle,
    buffer: [u8; 64],
    start: usize,
    end: usize,
}

impl Terminal {
    fn new(handle: Handle) -> Self {
        Self {
            handle,
            buffer: [0; 64],
            start: 0,
            end: 0,
        }
    }

    /// Blocks until input arrives and buffers it.
    fn refill(&mut self) -> Result<(), AxiomError> {
        let count = user_runtime::read(self.handle, &mut self.buffer)?;
        self.start = 0;
        self.end = count;

        Ok(())
    }
}

impl Console for Terminal {
    fn write_str(&mut self, text: &str) {
        Out(self.handle).put(text.as_bytes());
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
    let Some(mut context) = context_from(start) else {
        return EXIT_USAGE;
    };
    let mut terminal = Terminal::new(context.console);
    let mut shell: Shell<Sh, LINE_CAPACITY> =
        Shell::new("Axiom user shell", PROMPT, &COMMANDS).with_fallback(run_program);

    serve(&mut shell, &mut terminal, &mut context)
}

/// The handler context from what `sh` was started with. Without a base
/// directory it says so on the console and returns `None`.
fn context_from(start: &Start) -> Option<Sh> {
    let console = start.console()?;
    let Some(directory) = start.directory() else {
        println!(Out(console), "sh: no base directory handle");
        return None;
    };

    Some(Sh {
        console,
        directory,
        services: start.handle(process::SERVICES_SLOT),
        network: start.handle(process::NETWORK_SLOT),
    })
}

/// Runs the session until `exit` (status 0) or a console read fails.
fn serve(shell: &mut Shell<Sh, LINE_CAPACITY>, terminal: &mut Terminal, context: &mut Sh) -> u64 {
    loop {
        // One command per poll; block for input only once the buffer is
        // empty.
        let mut host = Host {
            io: &mut *terminal,
            ctx: &mut *context,
        };
        let consumed = shell.poll(&mut host, usize::MAX);

        if shell.has_quit() {
            return 0;
        }
        if consumed > 0 {
            continue;
        }

        if let Err(error) = terminal.refill() {
            println!(Out(terminal.handle), "sh: console: {:?}", error);
            return EXIT_FAILURE;
        }
    }
}
