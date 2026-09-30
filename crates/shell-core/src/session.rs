//! The interactive session: banner, prompt, input, dispatch, errors.

use core::fmt;

use crate::command::{Command, Dispatch, Fallback, dispatch_or};
use crate::editor::{Input, LineEditor};

/// A byte-oriented terminal.
pub trait Console {
    fn write_str(&mut self, text: &str);
    fn try_read_byte(&mut self) -> Option<u8>;
}

/// Adapts a [`Console`] to `fmt::Write`.
struct Output<'a, K: Console>(&'a mut K);

impl<K: Console> fmt::Write for Output<'_, K> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.write_str(text);
        Ok(())
    }
}

/// A shell session with room for `N` characters per line.
pub struct Shell<C: 'static, const N: usize> {
    editor: LineEditor<N>,
    commands: &'static [Command<C>],
    banner: &'static str,
    prompt: &'static str,
    started: bool,
    fallback: Option<Fallback<C>>,
    quit: bool,
}

impl<C: 'static, const N: usize> Shell<C, N> {
    pub const fn new(
        banner: &'static str,
        prompt: &'static str,
        commands: &'static [Command<C>],
    ) -> Self {
        Self {
            editor: LineEditor::new(),
            commands,
            banner,
            prompt,
            started: false,
            fallback: None,
            quit: false,
        }
    }

    /// Sends names that match no command to `fallback` first.
    pub const fn with_fallback(mut self, fallback: Fallback<C>) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Whether a command ended the session; `poll` then does nothing.
    pub fn has_quit(&self) -> bool {
        self.quit
    }

    /// Prints the banner and first prompt on the first call, then handles
    /// at most `max_bytes` pending input bytes, stopping after the first
    /// complete line: a command may change who owns the input (a kernel
    /// shell's foreground job), so the caller decides again before the next
    /// line. Returns the bytes consumed.
    pub fn poll(&mut self, console: &mut impl Console, ctx: &mut C, max_bytes: usize) -> usize {
        if !self.started {
            self.started = true;
            console.write_str(self.banner);
            console.write_str("\n");
            console.write_str(self.prompt);
        }
        let mut consumed = 0;
        while consumed < max_bytes && !self.quit {
            let Some(byte) = console.try_read_byte() else {
                break;
            };
            consumed += 1;
            if self.handle(byte, console, ctx) {
                break;
            }
        }
        consumed
    }

    /// Feeds one byte; returns whether it completed a line.
    fn handle(&mut self, byte: u8, console: &mut impl Console, ctx: &mut C) -> bool {
        let commands = self.commands;
        let capacity = self.editor.capacity();
        let mut out = Output(console);
        match self.editor.feed(byte, &mut out) {
            Input::Pending => return false,
            Input::TooLong => {
                let _ = fmt::Write::write_fmt(
                    &mut out,
                    format_args!("error: line too long (max {capacity} characters)\n"),
                );
            }
            Input::Line(line) => match dispatch_or(commands, line, &mut out, ctx, self.fallback) {
                Dispatch::Unknown(name) => {
                    let _ = fmt::Write::write_fmt(
                        &mut out,
                        format_args!("unknown command: {name} (try 'help')\n"),
                    );
                }
                Dispatch::Quit => {
                    self.quit = true;
                    return true;
                }
                Dispatch::Empty | Dispatch::Ran => {}
            },
        }
        out.0.write_str(self.prompt);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::command::{Invocation, echo, help};

    #[derive(Default)]
    struct FakeConsole {
        input: VecDeque<u8>,
        output: String,
    }

    impl Console for FakeConsole {
        fn write_str(&mut self, text: &str) {
            self.output.push_str(text);
        }

        fn try_read_byte(&mut self) -> Option<u8> {
            self.input.pop_front()
        }
    }

    fn bump(inv: &mut Invocation<'_, u32>) {
        *inv.ctx += 1;
    }

    static COMMANDS: [Command<u32>; 3] = [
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
            name: "bump",
            summary: "increment",
            run: bump,
        },
    ];

    fn session(input: &[u8]) -> (String, u32) {
        let mut shell: Shell<u32, 8> = Shell::new("Banner", "> ", &COMMANDS);
        let mut console = FakeConsole {
            input: input.iter().copied().collect(),
            ..FakeConsole::default()
        };
        let mut ctx = 0;
        while shell.poll(&mut console, &mut ctx, 3) > 0 {}
        (console.output, ctx)
    }

    #[test]
    fn banner_and_prompt_come_first() {
        assert_eq!(session(b"").0, "Banner\n> ");
    }

    #[test]
    fn command_output_then_new_prompt() {
        assert_eq!(session(b"echo hi\r").0, "Banner\n> echo hi\nhi\n> ");
    }

    #[test]
    fn empty_line_reprompts() {
        assert_eq!(session(b"\r").0, "Banner\n> \n> ");
    }

    #[test]
    fn unknown_command_is_reported() {
        assert_eq!(
            session(b"nope\r").0,
            "Banner\n> nope\nunknown command: nope (try 'help')\n> "
        );
    }

    #[test]
    fn overlong_line_is_rejected_and_next_line_works() {
        let (output, ctx) = session(b"bump bump bump\rbump\r");
        assert_eq!(
            output,
            "Banner\n> bump bum\nerror: line too long (max 8 characters)\n> bump\n> "
        );
        assert_eq!(ctx, 1, "the overlong line must not run");
    }

    #[test]
    fn repeated_commands_run_each_time() {
        assert_eq!(session(b"bump\rbump\r\nbump\n").1, 3);
    }

    fn stop(inv: &mut Invocation<'_, u32>) {
        inv.quit();
    }

    static STOPPING: [Command<u32>; 2] = [
        Command {
            name: "bump",
            summary: "increment",
            run: bump,
        },
        Command {
            name: "exit",
            summary: "quit",
            run: stop,
        },
    ];

    #[test]
    fn quitting_stops_input_and_prompts() {
        let mut shell: Shell<u32, 8> = Shell::new("B", "> ", &STOPPING);
        let mut console = FakeConsole {
            input: b"bump
exit
bump
"
            .iter()
            .copied()
            .collect(),
            ..FakeConsole::default()
        };
        let mut ctx = 0;
        while shell.poll(&mut console, &mut ctx, 100) > 0 {}
        assert!(shell.has_quit());
        assert_eq!(ctx, 1, "nothing after exit runs");
        assert_eq!(console.output, "B\n> bump\n> exit\n");
        assert_eq!(console.input.len(), 5, "input after exit is left unread");
        assert_eq!(shell.poll(&mut console, &mut ctx, 100), 0);
    }

    fn run_named(inv: &mut Invocation<'_, u32>, name: &str) -> bool {
        let _ = writeln_args(inv, name);
        name == "prog"
    }

    fn writeln_args(inv: &mut Invocation<'_, u32>, name: &str) -> fmt::Result {
        fmt::Write::write_fmt(inv.out, format_args!("[{name}:{}]\n", inv.args))
    }

    #[test]
    fn the_fallback_runs_unknown_names() {
        let mut shell: Shell<u32, 16> = Shell::new("B", "> ", &STOPPING).with_fallback(run_named);
        let mut console = FakeConsole {
            input: b"prog a
nope
"
            .iter()
            .copied()
            .collect(),
            ..FakeConsole::default()
        };
        let mut ctx = 0;
        while shell.poll(&mut console, &mut ctx, 100) > 0 {}
        assert_eq!(
            console.output,
            "B\n> prog a\n[prog:a]\n> nope\n[nope:]\nunknown command: nope (try 'help')\n> "
        );
    }

    #[test]
    fn a_poll_stops_after_each_line() {
        let mut shell: Shell<u32, 8> = Shell::new("B", "> ", &COMMANDS);
        let mut console = FakeConsole {
            input: b"bump\rbump\r".iter().copied().collect(),
            ..FakeConsole::default()
        };
        let mut ctx = 0;
        assert_eq!(shell.poll(&mut console, &mut ctx, 100), 5);
        assert_eq!((ctx, console.input.len()), (1, 5), "the second line waits");
        assert_eq!(shell.poll(&mut console, &mut ctx, 100), 5);
        assert_eq!(ctx, 2);
        assert_eq!(shell.poll(&mut console, &mut ctx, 100), 0);
    }

    #[test]
    fn poll_respects_byte_budget() {
        let mut shell: Shell<u32, 8> = Shell::new("B", "> ", &COMMANDS);
        let mut console = FakeConsole {
            input: b"bump\r".iter().copied().collect(),
            ..FakeConsole::default()
        };
        let mut ctx = 0;
        assert_eq!(shell.poll(&mut console, &mut ctx, 2), 2);
        assert_eq!(ctx, 0);
        assert_eq!(shell.poll(&mut console, &mut ctx, 10), 3);
        assert_eq!(ctx, 1);
    }
}
