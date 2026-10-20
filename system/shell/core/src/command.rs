//! Command table and dispatch, plus the generic built-in commands.

use core::fmt::{self, Write};

/// One shell command. `C` is the context handed to handlers (kernel services
/// in the kernel, a fake in tests).
pub struct Command<C: 'static> {
    /// The word that selects the command.
    pub name: &'static str,
    /// One-line description shown by `help <name>`.
    pub summary: &'static str,
    /// The handler, called with the text after the name.
    pub run: fn(&mut Invocation<'_, C>),
}

/// What a line runs against: where output goes (or, for a session, the
/// console it reads and writes) and the context the commands act on.
pub struct Host<'a, W: ?Sized, C> {
    /// The output sink or console.
    pub io: &'a mut W,
    /// The context handed to command handlers.
    pub ctx: &'a mut C,
}

/// Everything a handler may use.
pub struct Invocation<'a, C: 'static> {
    /// Text after the command name, with leading spaces removed.
    pub args: &'a str,
    /// Where the command writes; prefer [`Invocation::print`].
    pub out: &'a mut dyn Write,
    /// The context the session was started with.
    pub ctx: &'a mut C,
    /// The full command table (used by `help`).
    pub commands: &'static [Command<C>],
    quit: bool,
}

impl<C> Invocation<'_, C> {
    /// Ends the session after this command: the shell prints no further
    /// prompt and reads no more input.
    pub fn quit(&mut self) {
        self.quit = true;
    }

    /// Writes formatted text to the session's output. A failed write loses
    /// only text and leaves nothing to recover, so it is ignored.
    pub fn print(&mut self, args: fmt::Arguments<'_>) {
        emit(self.out, args);
    }
}

/// Runs a line whose name matches no command (for example, by starting a
/// program with that name). Returns `false` if it does not know the name
/// either, so the shell reports an unknown command.
pub type Fallback<C> = fn(&mut Invocation<'_, C>, &str) -> bool;

/// Outcome of [`CommandTable::dispatch`].
#[derive(Debug, PartialEq, Eq)]
pub enum Dispatch<'a> {
    /// The line was empty or only spaces.
    Empty,
    /// A command ran.
    Ran,
    /// A command ran and ended the session.
    Quit,
    /// No command has this name.
    Unknown(&'a str),
}

/// The commands a session runs, and what takes names that match none.
pub struct CommandTable<C: 'static> {
    commands: &'static [Command<C>],
    fallback: Option<Fallback<C>>,
}

impl<C> CommandTable<C> {
    /// A table of `commands` with no fallback.
    pub const fn new(commands: &'static [Command<C>]) -> Self {
        Self {
            commands,
            fallback: None,
        }
    }

    /// Sends names that match no command to `fallback` first.
    pub const fn with_fallback(mut self, fallback: Fallback<C>) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Runs the command named on `line`, if any. Commands take precedence
    /// over the fallback.
    pub fn dispatch<'a, 'l>(
        &self,
        line: &'l str,
        host: &mut Host<'a, dyn Write + 'a, C>,
    ) -> Dispatch<'l> {
        let Some((name, args)) = split(line) else {
            return Dispatch::Empty;
        };

        let mut invocation = Invocation {
            args,
            out: &mut *host.io,
            ctx: &mut *host.ctx,
            commands: self.commands,
            quit: false,
        };
        let known = match self.commands.iter().find(|command| command.name == name) {
            Some(command) => {
                (command.run)(&mut invocation);
                true
            }
            None => self
                .fallback
                .is_some_and(|fallback| fallback(&mut invocation, name)),
        };

        if !known {
            return Dispatch::Unknown(name);
        }
        if invocation.quit {
            return Dispatch::Quit;
        }

        Dispatch::Ran
    }
}

/// Splits a line into a command name and its arguments. Surrounding spaces
/// are ignored; spacing inside the arguments is kept.
pub fn split(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_matches(' ');
    if line.is_empty() {
        return None;
    }

    Some(match line.split_once(' ') {
        Some((name, args)) => (name, args.trim_start_matches(' ')),
        None => (line, ""),
    })
}

/// Writes `args` to `out`, ignoring a failed write: output only loses text
/// and nothing can recover it.
#[expect(
    clippy::let_underscore_must_use,
    reason = "the single, deliberate discard of an output failure nothing can act on"
)]
pub(crate) fn emit(out: &mut dyn Write, args: fmt::Arguments<'_>) {
    let _ = out.write_fmt(args);
}

/// `help`: lists command names; `help <name>` describes one command.
pub fn help<C>(inv: &mut Invocation<'_, C>) {
    if inv.args.is_empty() {
        for (index, command) in inv.commands.iter().enumerate() {
            let separator = if index == 0 { "" } else { "  " };
            inv.print(format_args!("{separator}{}", command.name));
        }
        inv.print(format_args!("\n"));
        return;
    }

    let name = inv.args;
    match inv.commands.iter().find(|command| command.name == name) {
        Some(command) => inv.print(format_args!("{}: {}\n", command.name, command.summary)),
        None => inv.print(format_args!("help: no command named {name}\n")),
    }
}

/// `echo <text>`: prints its arguments.
pub fn echo<C>(inv: &mut Invocation<'_, C>) {
    let text = inv.args;
    inv.print(format_args!("{text}\n"));
}

/// `clear`: clears an ANSI terminal and homes the cursor.
pub fn clear<C>(inv: &mut Invocation<'_, C>) {
    inv.print(format_args!("\x1b[2J\x1b[H"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Counter {
        calls: u32,
        last_args: String,
    }

    /// A table's output and context, run against one line at a time.
    #[derive(Default)]
    struct Rig {
        out: String,
        ctx: Counter,
    }

    impl Rig {
        fn dispatch<'l>(&mut self, table: &CommandTable<Counter>, line: &'l str) -> Dispatch<'l> {
            let out: &mut dyn Write = &mut self.out;
            let mut host = Host {
                io: out,
                ctx: &mut self.ctx,
            };

            table.dispatch(line, &mut host)
        }
    }

    fn count(inv: &mut Invocation<'_, Counter>) {
        inv.ctx.calls += 1;
        inv.ctx.last_args = inv.args.to_string();
    }

    static COMMANDS: [Command<Counter>; 4] = [
        Command {
            name: "help",
            summary: "list commands",
            run: help,
        },
        Command {
            name: "echo",
            summary: "print text",
            run: echo,
        },
        Command {
            name: "clear",
            summary: "clear screen",
            run: clear,
        },
        Command {
            name: "count",
            summary: "count calls",
            run: count,
        },
    ];

    const TABLE: CommandTable<Counter> = CommandTable::new(&COMMANDS);

    /// Runs `line` against the full table and returns its output.
    fn output_of(line: &str) -> String {
        let mut rig = Rig::default();
        rig.dispatch(&TABLE, line);

        rig.out
    }

    #[test]
    fn split_separates_name_and_args() {
        assert_eq!(split("echo hello"), Some(("echo", "hello")));
        assert_eq!(split("  echo   a  b "), Some(("echo", "a  b")));
        assert_eq!(split("mem"), Some(("mem", "")));
        assert_eq!(split(""), None);
        assert_eq!(split("   "), None);
    }

    #[test]
    fn empty_and_unknown_lines() {
        let mut rig = Rig::default();

        assert_eq!(rig.dispatch(&TABLE, "   "), Dispatch::Empty);
        assert_eq!(rig.dispatch(&TABLE, "frob x"), Dispatch::Unknown("frob"));
        assert_eq!(rig.out, "");
        assert_eq!(rig.ctx.calls, 0);
    }

    #[test]
    fn commands_match_whole_names_only() {
        let mut rig = Rig::default();

        assert_eq!(
            rig.dispatch(&TABLE, "counter"),
            Dispatch::Unknown("counter")
        );
        assert_eq!(rig.ctx.calls, 0);
    }

    #[test]
    fn handler_receives_args_and_context() {
        let mut rig = Rig::default();

        assert_eq!(rig.dispatch(&TABLE, "count  a b"), Dispatch::Ran);
        assert_eq!(rig.ctx.calls, 1);
        assert_eq!(rig.ctx.last_args, "a b");
    }

    fn quit(inv: &mut Invocation<'_, Counter>) {
        inv.quit();
    }

    fn fallback(inv: &mut Invocation<'_, Counter>, name: &str) -> bool {
        if name != "prog" {
            return false;
        }

        inv.ctx.calls += 10;
        inv.ctx.last_args = inv.args.to_string();
        true
    }

    static QUITTING: [Command<Counter>; 1] = [Command {
        name: "exit",
        summary: "quit",
        run: quit,
    }];

    #[test]
    fn a_command_can_end_the_session() {
        let mut rig = Rig::default();

        assert_eq!(
            rig.dispatch(&CommandTable::new(&QUITTING), "exit"),
            Dispatch::Quit
        );
        assert_eq!(rig.dispatch(&TABLE, "count"), Dispatch::Ran);
    }

    #[test]
    fn unknown_names_go_to_the_fallback() {
        let table = CommandTable::new(&COMMANDS).with_fallback(fallback);
        let mut rig = Rig::default();

        assert_eq!(rig.dispatch(&table, "prog  a b"), Dispatch::Ran);
        assert_eq!((rig.ctx.calls, rig.ctx.last_args.as_str()), (10, "a b"));
        assert_eq!(rig.dispatch(&table, "other"), Dispatch::Unknown("other"));

        // Commands take precedence over the fallback.
        assert_eq!(rig.dispatch(&table, "count"), Dispatch::Ran);
        assert_eq!(rig.ctx.calls, 11);
    }

    #[test]
    fn help_lists_names_in_table_order() {
        assert_eq!(output_of("help"), "help  echo  clear  count\n");
    }

    #[test]
    fn help_describes_one_command() {
        assert_eq!(output_of("help echo"), "echo: print text\n");
        assert_eq!(output_of("help nope"), "help: no command named nope\n");
    }

    #[test]
    fn echo_prints_args() {
        assert_eq!(output_of("echo hello"), "hello\n");
        assert_eq!(output_of("echo"), "\n");
        assert_eq!(output_of("echo a  b"), "a  b\n");
    }

    #[test]
    fn clear_emits_ansi_sequence() {
        assert_eq!(output_of("clear"), "\x1b[2J\x1b[H");
    }
}
