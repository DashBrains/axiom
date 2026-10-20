//! `edit [path]`: a full-screen editor for one file. The logic is in
//! `edit-core`; this program connects it to the console and the file
//! system:
//!
//! - the buffer is a static [`MAX_BYTES`] region (programs have no heap);
//! - the file is read whole at start and closed again, so a save can
//!   rename over it;
//! - console bytes are decoded as they arrive, and the screen is drawn once
//!   per read, and also right after any key that leaves a message, so a
//!   save's result or a warning is never skipped by keys typed ahead;
//! - saving goes through a temporary file, a rename, and a sync, all
//!   beneath the granted base directory.
//!
//! The editor owns the console until it exits; bytes still unread when it
//! quits are dropped with it. Exit status: 0 after quitting, 1 if the file
//! cannot be opened, 2 for bad arguments.

#![no_std]
#![no_main]

use core::fmt;

use edit_core::MAX_BYTES;
use edit_core::editor::{Editor, Request};
use edit_core::file::{self, LoadError, Loaded, Storage};
use edit_core::keys::{Decoder, Key};
use edit_core::screen;
use user_runtime::abi::fs::{CREATE, EXCLUSIVE, NodeKind};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Region, Start, println};

user_runtime::main!(run);

/// Exit status after quitting.
const EXIT_QUIT: u64 = 0;
/// Exit status when the file or the console failed.
const EXIT_FAILED: u64 = 1;
/// Exit status for bad arguments, or a program that cannot start.
const EXIT_USAGE: u64 = 2;

static BUFFER: Region<MAX_BYTES> = Region::new();

/// The file system beneath the base directory.
struct Files {
    base: Handle,
}

impl Storage for Files {
    type File = Handle;

    fn open(&mut self, path: &str) -> Result<(Handle, bool, u64), AxiomError> {
        let file = user_runtime::open(self.base, path, u64::from(Rights::READ.bits()))?;

        match user_runtime::stat(file) {
            Ok(stat) => Ok((file, stat.kind == NodeKind::Directory, stat.size)),
            Err(error) => {
                user_runtime::close_quietly(file);
                Err(error)
            }
        }
    }

    fn create_new(&mut self, path: &str) -> Result<Handle, AxiomError> {
        let flags = u64::from(Rights::WRITE.bits()) | CREATE | EXCLUSIVE;
        user_runtime::open(self.base, path, flags)
    }

    fn read(&mut self, file: Handle, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        user_runtime::read(file, buffer)
    }

    fn write(&mut self, file: Handle, bytes: &[u8]) -> Result<usize, AxiomError> {
        user_runtime::write(file, bytes)
    }

    fn close(&mut self, file: Handle) {
        user_runtime::close_quietly(file);
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), AxiomError> {
        user_runtime::rename(self.base, from, to)
    }

    fn unlink(&mut self, path: &str) -> Result<(), AxiomError> {
        user_runtime::unlink(self.base, path)
    }

    fn sync(&mut self) -> Result<(), AxiomError> {
        user_runtime::sync(self.base)
    }
}

/// Console output, gathered so a frame goes out in a few large writes.
struct Screen {
    console: Handle,
    bytes: [u8; 1024],
    len: usize,
}

impl Screen {
    const fn new(console: Handle) -> Self {
        Self {
            console,
            bytes: [0; 1024],
            len: 0,
        }
    }

    fn flush(&mut self) {
        let pending = self.bytes.get(..self.len).unwrap_or(&[]);
        Out(self.console).put(pending);
        self.len = 0;
    }
}

impl fmt::Write for Screen {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for &byte in text.as_bytes() {
            if self.len == self.bytes.len() {
                self.flush();
            }

            if let Some(slot) = self.bytes.get_mut(self.len) {
                *slot = byte;
                self.len += 1;
            }
        }

        Ok(())
    }
}

/// Drawing to a [`Screen`] cannot fail: its `write_str` always succeeds.
fn infallible(result: fmt::Result) {
    result.unwrap_or_default();
}

/// What the screen shows, relative to the keys handled so far.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// Every key handled so far is drawn.
    Drawn,
    /// Some key has not been drawn yet.
    Stale,
    /// A key asked to quit; the keys after it are ignored.
    Quit,
}

/// The editor, the file system it saves to, and the console it draws on.
struct Session<'a> {
    editor: Editor<'a>,
    files: Files,
    screen: Screen,
    progress: Progress,
}

impl Session<'_> {
    /// Edits until a key quits (0) or the console fails (1).
    fn edit(mut self) -> u64 {
        let console = self.screen.console;
        let mut decoder = Decoder::new();
        let mut input = [0u8; 64];

        infallible(screen::enter(&mut self.screen));
        self.draw();

        loop {
            let count = match user_runtime::read(console, &mut input) {
                Ok(count) => count,
                Err(error) => {
                    self.leave();
                    println!(Out(console), "edit: console: {:?}", error);
                    return EXIT_FAILED;
                }
            };

            self.handle_input(&mut decoder, input.get(..count).unwrap_or(&[]));

            match self.progress {
                Progress::Quit => {
                    self.leave();
                    return EXIT_QUIT;
                }
                Progress::Stale => self.draw(),
                Progress::Drawn => {}
            }
        }
    }

    /// Handles the keys in one read of console bytes.
    fn handle_input(&mut self, decoder: &mut Decoder, bytes: &[u8]) {
        self.progress = Progress::Stale;

        for &byte in bytes {
            decoder.feed(byte, &mut |key| self.handle_key(key));
        }
    }

    fn handle_key(&mut self, key: Key) {
        if self.progress == Progress::Quit {
            return;
        }
        self.progress = Progress::Stale;

        match self.editor.handle(key) {
            Request::None => {}
            Request::Save => {
                let outcome = file::save(&mut self.files, self.editor.target(), self.editor.text());
                self.editor.saved(outcome);
            }
            Request::Quit => {
                self.progress = Progress::Quit;
                return;
            }
        }

        // A message (a save's result, a warning) is shown before any key
        // typed after it is handled.
        if !self.editor.message().is_empty() {
            self.draw();
        }
    }

    fn draw(&mut self) {
        infallible(self.editor.render(&mut self.screen));
        self.screen.flush();
        self.progress = Progress::Drawn;
    }

    fn leave(&mut self) {
        infallible(screen::leave(&mut self.screen));
        self.screen.flush();
    }
}

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return EXIT_USAGE;
    };
    let mut out = Out(console);

    let Some((base, path)) = parse_arguments(start) else {
        println!(out, "usage: edit [path]");
        return EXIT_USAGE;
    };
    let Some(buffer) = BUFFER.take() else {
        return EXIT_USAGE;
    };

    let mut files = Files { base };
    let loaded = match load(&mut files, path, buffer) {
        Ok(loaded) => loaded,
        Err(error) => {
            report_load_error(&mut out, path, error);
            return EXIT_FAILED;
        }
    };

    let session = Session {
        editor: Editor::new(buffer, loaded, path),
        files,
        screen: Screen::new(console),
        progress: Progress::Stale,
    };
    session.edit()
}

/// The base directory and the path to edit (empty for none), or `None` for
/// a missing base directory or a path with spaces.
fn parse_arguments(start: &Start) -> Option<(Handle, &'static str)> {
    let path = start.args().map_or("", str::trim);
    if path.contains(' ') {
        return None;
    }

    Some((start.directory()?, path))
}

/// Loads `path` into `buffer`; no path is a new, unnamed buffer.
fn load(files: &mut Files, path: &str, buffer: &mut [u8]) -> Result<Loaded, LoadError> {
    if path.is_empty() {
        return Ok(Loaded::New);
    }

    file::load(files, path, buffer)
}

fn report_load_error(out: &mut Out, path: &str, error: LoadError) {
    match error {
        LoadError::TooLarge(size) => println!(
            out,
            "edit: {}: too large ({} bytes; the limit is {})", path, size, MAX_BYTES
        ),
        LoadError::IsDirectory => println!(out, "edit: {}: is a directory", path),
        LoadError::Failed(error) => println!(out, "edit: {}: {:?}", path, error),
    }
}
