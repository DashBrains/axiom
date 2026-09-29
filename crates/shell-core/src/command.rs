//! Static command table and dispatch, plus the generic built-in commands.

use core::fmt::Write;

/// One shell command. `C` is the context handed to handlers (kernel services
/// in the kernel, a fake in tests).
pub struct Command<C: 'static> {
    pub name: &'static str,
    /// One-line description shown by `help <name>`.
    pub summary: &'static str,
    pub run: fn(&mut Invocation<'_, C>),
}

/// Everything a handler may use.
pub struct Invocation<'a, C: 'static> {
    /// Text after the command name, with leading spaces removed.
    pub args: &'a str,
    pub out: &'a mut dyn Write,
    pub ctx: &'a mut C,
    /// The full command table (used by `help`).
    pub commands: &'static [Command<C>],
}

/// Outcome of [`dispatch`].
#[derive(Debug, PartialEq, Eq)]
pub enum Dispatch<'a> {
    /// The line was empty or only spaces.
    Empty,
    /// A command ran.
    Ran,
    /// No command has this name.
    Unknown(&'a str),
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

/// Runs the command named on `line`, if any.
pub fn dispatch<'l, C>(
    commands: &'static [Command<C>],
    line: &'l str,
    out: &mut dyn Write,
    ctx: &mut C,
) -> Dispatch<'l> {
    let Some((name, args)) = split(line) else {
        return Dispatch::Empty;
    };
    let Some(command) = commands.iter().find(|command| command.name == name) else {
        return Dispatch::Unknown(name);
    };
    (command.run)(&mut Invocation {
        args,
        out,
        ctx,
        commands,
    });
    Dispatch::Ran
}

/// `help`: lists command names; `help <name>` describes one command.
pub fn help<C>(inv: &mut Invocation<'_, C>) {
    // Output errors only lose text; there is nothing to recover.
    if inv.args.is_empty() {
        for (index, command) in inv.commands.iter().enumerate() {
            let separator = if index == 0 { "" } else { "  " };
            let _ = write!(inv.out, "{separator}{}", command.name);
        }
        let _ = writeln!(inv.out);
        return;
    }
    match inv.commands.iter().find(|command| command.name == inv.args) {
        Some(command) => {
            let _ = writeln!(inv.out, "{}: {}", command.name, command.summary);
        }
        None => {
            let _ = writeln!(inv.out, "help: no command named {}", inv.args);
        }
    }
}

/// `echo <text>`: prints its arguments.
pub fn echo<C>(inv: &mut Invocation<'_, C>) {
    let _ = writeln!(inv.out, "{}", inv.args);
}

/// `clear`: clears an ANSI terminal and homes the cursor.
pub fn clear<C>(inv: &mut Invocation<'_, C>) {
    let _ = inv.out.write_str("\x1b[2J\x1b[H");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Counter {
        calls: u32,
        last_args: String,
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

    fn run(line: &str) -> (String, Counter, bool) {
        let mut out = String::new();
        let mut ctx = Counter::default();
        let known = dispatch(&COMMANDS, line, &mut out, &mut ctx)
            != Dispatch::Unknown(split(line).unwrap_or(("", "")).0);
        (out, ctx, known)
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
        let mut out = String::new();
        let mut ctx = Counter::default();
        assert_eq!(
            dispatch(&COMMANDS, "   ", &mut out, &mut ctx),
            Dispatch::Empty
        );
        assert_eq!(
            dispatch(&COMMANDS, "frob x", &mut out, &mut ctx),
            Dispatch::Unknown("frob")
        );
        assert_eq!(out, "");
        assert_eq!(ctx.calls, 0);
    }

    #[test]
    fn commands_match_whole_names_only() {
        let (_, ctx, known) = run("counter");
        assert!(!known);
        assert_eq!(ctx.calls, 0);
    }

    #[test]
    fn handler_receives_args_and_context() {
        let (_, ctx, known) = run("count  a b");
        assert!(known);
        assert_eq!(ctx.calls, 1);
        assert_eq!(ctx.last_args, "a b");
    }

    #[test]
    fn help_lists_names_in_table_order() {
        let (out, _, _) = run("help");
        assert_eq!(out, "help  echo  clear  count\n");
    }

    #[test]
    fn help_describes_one_command() {
        assert_eq!(run("help echo").0, "echo: print text\n");
        assert_eq!(run("help nope").0, "help: no command named nope\n");
    }

    #[test]
    fn echo_prints_args() {
        assert_eq!(run("echo hello").0, "hello\n");
        assert_eq!(run("echo").0, "\n");
        assert_eq!(run("echo a  b").0, "a  b\n");
    }

    #[test]
    fn clear_emits_ansi_sequence() {
        assert_eq!(run("clear").0, "\x1b[2J\x1b[H");
    }
}
