//! The interactive session: banner, prompt, input, dispatch, errors.

use core::fmt;

use crate::command::{Command, Dispatch, dispatch};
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
        }
    }

    /// Prints the banner and first prompt on the first call, then handles
    /// at most `max_bytes` pending input bytes. Returns the bytes consumed.
    pub fn poll(&mut self, console: &mut impl Console, ctx: &mut C, max_bytes: usize) -> usize {
        if !self.started {
            self.started = true;
            console.write_str(self.banner);
            console.write_str("\n");
            console.write_str(self.prompt);
        }
        let mut consumed = 0;
        while consumed < max_bytes {
            let Some(byte) = console.try_read_byte() else {
                break;
            };
            consumed += 1;
            self.handle(byte, console, ctx);
        }
        consumed
    }

    fn handle(&mut self, byte: u8, console: &mut impl Console, ctx: &mut C) {
        let commands = self.commands;
        let capacity = self.editor.capacity();
        let mut out = Output(console);
        match self.editor.feed(byte, &mut out) {
            Input::Pending => return,
            Input::TooLong => {
                let _ = fmt::Write::write_fmt(
                    &mut out,
                    format_args!("error: line too long (max {capacity} characters)\n"),
                );
            }
            Input::Line(line) => {
                if let Dispatch::Unknown(name) = dispatch(commands, line, &mut out, ctx) {
                    let _ = fmt::Write::write_fmt(
                        &mut out,
                        format_args!("unknown command: {name} (try 'help')\n"),
                    );
                }
            }
        }
        out.0.write_str(self.prompt);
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
