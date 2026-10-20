//! The interactive session: banner, prompt, input, dispatch, errors.

use core::fmt;

use crate::command::{Command, CommandTable, Dispatch, Fallback, Host, emit};
use crate::editor::{Input, LineEditor};

/// A byte-oriented terminal.
pub trait Console {
    /// Writes `text` to the terminal.
    fn write_str(&mut self, text: &str);

    /// The next input byte, or `None` if none is pending. Never blocks.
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

/// Where a session is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The banner has not been printed yet.
    Fresh,
    Running,
    /// A command ended the session.
    Quit,
}

/// A shell session with room for `N` characters per line.
pub struct Shell<C: 'static, const N: usize> {
    editor: LineEditor<N>,
    table: CommandTable<C>,
    banner: &'static str,
    prompt: &'static str,
    phase: Phase,
}

impl<C: 'static, const N: usize> Shell<C, N> {
    /// A session that prints `banner` and `prompt` and runs `commands`.
    pub const fn new(
        banner: &'static str,
        prompt: &'static str,
        commands: &'static [Command<C>],
    ) -> Self {
        Self {
            editor: LineEditor::new(),
            table: CommandTable::new(commands),
            banner,
            prompt,
            phase: Phase::Fresh,
        }
    }

    /// Sends names that match no command to `fallback` first.
    pub const fn with_fallback(mut self, fallback: Fallback<C>) -> Self {
        self.table = self.table.with_fallback(fallback);
        self
    }

    /// Whether a command ended the session; `poll` then does nothing.
    pub fn has_quit(&self) -> bool {
        self.phase == Phase::Quit
    }

    /// Prints the banner and first prompt on the first call, then handles
    /// at most `max_bytes` pending input bytes, stopping after the first
    /// complete line: a command may change who owns the input (a kernel
    /// shell's foreground job), so the caller decides again before the next
    /// line. Returns the bytes consumed.
    pub fn poll(&mut self, host: &mut Host<'_, impl Console, C>, max_bytes: usize) -> usize {
        if self.phase == Phase::Fresh {
            self.phase = Phase::Running;
            host.io.write_str(self.banner);
            host.io.write_str("\n");
            host.io.write_str(self.prompt);
        }

        let mut consumed = 0;
        while consumed < max_bytes && self.phase == Phase::Running {
            let Some(byte) = host.io.try_read_byte() else {
                break;
            };
            consumed += 1;

            if self.handle(byte, host) {
                break;
            }
        }

        consumed
    }

    /// Feeds one byte; returns whether it completed a line.
    fn handle(&mut self, byte: u8, host: &mut Host<'_, impl Console, C>) -> bool {
        let capacity = self.editor.capacity();
        let mut out = Output(&mut *host.io);

        match self.editor.feed(byte, &mut out) {
            Input::Pending => return false,
            Input::TooLong => emit(
                &mut out,
                format_args!("error: line too long (max {capacity} characters)\n"),
            ),
            Input::Line(line) => {
                let mut line_host = Host {
                    io: &mut out as &mut dyn fmt::Write,
                    ctx: &mut *host.ctx,
                };

                match self.table.dispatch(line, &mut line_host) {
                    Dispatch::Unknown(name) => emit(
                        &mut out,
                        format_args!("unknown command: {name} (try 'help')\n"),
                    ),
                    Dispatch::Quit => {
                        self.phase = Phase::Quit;
                        return true;
                    }
                    Dispatch::Empty | Dispatch::Ran => {}
                }
            }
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

    /// A shell with its fake console and a counter as the command context.
    struct Bench<const N: usize> {
        shell: Shell<u32, N>,
        console: FakeConsole,
        ctx: u32,
    }

    impl<const N: usize> Bench<N> {
        fn new(shell: Shell<u32, N>, input: &[u8]) -> Self {
            Self {
                shell,
                console: FakeConsole {
                    input: input.iter().copied().collect(),
                    ..FakeConsole::default()
                },
                ctx: 0,
            }
        }

        fn poll(&mut self, max_bytes: usize) -> usize {
            let mut host = Host {
                io: &mut self.console,
                ctx: &mut self.ctx,
            };

            self.shell.poll(&mut host, max_bytes)
        }

        fn poll_until_idle(&mut self, max_bytes: usize) {
            while self.poll(max_bytes) > 0 {}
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
        let mut bench = Bench::new(Shell::<u32, 8>::new("Banner", "> ", &COMMANDS), input);
        bench.poll_until_idle(3);

        (bench.console.output, bench.ctx)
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
        let mut bench = Bench::new(
            Shell::<u32, 8>::new("B", "> ", &STOPPING),
            b"bump\nexit\nbump\n",
        );
        bench.poll_until_idle(100);

        assert!(bench.shell.has_quit());
        assert_eq!(bench.ctx, 1, "nothing after exit runs");
        assert_eq!(bench.console.output, "B\n> bump\n> exit\n");
        assert_eq!(
            bench.console.input.len(),
            5,
            "input after exit is left unread"
        );
        assert_eq!(bench.poll(100), 0);
    }

    fn run_named(inv: &mut Invocation<'_, u32>, name: &str) -> bool {
        let args = inv.args;
        inv.print(format_args!("[{name}:{args}]\n"));

        name == "prog"
    }

    #[test]
    fn the_fallback_runs_unknown_names() {
        let shell = Shell::<u32, 16>::new("B", "> ", &STOPPING).with_fallback(run_named);
        let mut bench = Bench::new(shell, b"prog a\nnope\n");
        bench.poll_until_idle(100);

        assert_eq!(
            bench.console.output,
            "B\n> prog a\n[prog:a]\n> nope\n[nope:]\nunknown command: nope (try 'help')\n> "
        );
    }

    #[test]
    fn a_poll_stops_after_each_line() {
        let mut bench = Bench::new(Shell::<u32, 8>::new("B", "> ", &COMMANDS), b"bump\rbump\r");

        assert_eq!(bench.poll(100), 5);
        assert_eq!(
            (bench.ctx, bench.console.input.len()),
            (1, 5),
            "the second line waits"
        );
        assert_eq!(bench.poll(100), 5);
        assert_eq!(bench.ctx, 2);
        assert_eq!(bench.poll(100), 0);
    }

    #[test]
    fn poll_respects_byte_budget() {
        let mut bench = Bench::new(Shell::<u32, 8>::new("B", "> ", &COMMANDS), b"bump\r");

        assert_eq!(bench.poll(2), 2);
        assert_eq!(bench.ctx, 0);
        assert_eq!(bench.poll(10), 3);
        assert_eq!(bench.ctx, 1);
    }
}
