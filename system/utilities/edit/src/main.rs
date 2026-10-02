//! `edit [path]`: a full-screen editor for one file (M16, ADR 0019). The
//! logic is in `edit-core`; this program connects it to the console and
//! the file system:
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

use core::fmt::{self, Write};

use edit_core::MAX_BYTES;
use edit_core::editor::{Editor, Request};
use edit_core::file::{self, LoadError, Loaded, Storage};
use edit_core::keys::Decoder;
use edit_core::screen;
use user_runtime::abi::fs::{CREATE, EXCLUSIVE};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Region, Start};

user_runtime::main!(run);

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
            Ok(stat) => Ok((
                file,
                stat.kind == user_runtime::abi::fs::NodeKind::Directory,
                stat.size,
            )),
            Err(error) => {
                let _ = user_runtime::close(file);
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
        let _ = user_runtime::close(file);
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
    fn flush(&mut self) {
        let _ = user_runtime::write_all(self.console, self.bytes.get(..self.len).unwrap_or(&[]));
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

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    let path = start.args().map(str::trim).unwrap_or("");
    let (Some(base), false) = (start.directory(), path.contains(' ')) else {
        let _ = writeln!(out, "usage: edit [path]");
        return 2;
    };
    let Some(buffer) = BUFFER.take() else {
        return 2;
    };
    let mut files = Files { base };
    let (len, existing) = if path.is_empty() {
        (0, false)
    } else {
        match file::load(&mut files, path, buffer) {
            Ok(Loaded::Existing(len)) => (len, true),
            Ok(Loaded::New) => (0, false),
            Err(LoadError::TooLarge(size)) => {
                let _ = writeln!(
                    out,
                    "edit: {path}: too large ({size} bytes; the limit is {MAX_BYTES})"
                );
                return 1;
            }
            Err(LoadError::IsDirectory) => {
                let _ = writeln!(out, "edit: {path}: is a directory");
                return 1;
            }
            Err(LoadError::Failed(error)) => {
                let _ = writeln!(out, "edit: {path}: {error:?}");
                return 1;
            }
        }
    };
    let mut editor = Editor::new(buffer, len, path, existing);
    let mut screen = Screen {
        console,
        bytes: [0; 1024],
        len: 0,
    };
    let _ = screen::enter(&mut screen);
    let _ = editor.render(&mut screen);
    screen.flush();
    let mut decoder = Decoder::new();
    let mut input = [0u8; 64];
    loop {
        let count = match user_runtime::read(console, &mut input) {
            Ok(count) => count,
            Err(error) => {
                let _ = screen::leave(&mut screen);
                screen.flush();
                let _ = writeln!(out, "edit: console: {error:?}");
                return 1;
            }
        };
        let mut quit = false;
        // Whether the screen already shows every key handled so far.
        let mut drawn = false;
        for &byte in input.get(..count).unwrap_or(&[]) {
            decoder.feed(byte, &mut |key| {
                if quit {
                    return;
                }
                drawn = false;
                match editor.handle(key) {
                    Request::None => {}
                    Request::Save => {
                        let outcome = file::save(&mut files, editor.target(), editor.text());
                        editor.saved(outcome);
                    }
                    Request::Quit => {
                        quit = true;
                        return;
                    }
                }
                // A message (a save's result, a warning) is shown before
                // any key typed after it is handled.
                if !editor.message().is_empty() {
                    let _ = editor.render(&mut screen);
                    screen.flush();
                    drawn = true;
                }
            });
        }
        if quit {
            let _ = screen::leave(&mut screen);
            screen.flush();
            return 0;
        }
        if !drawn {
            let _ = editor.render(&mut screen);
            screen.flush();
        }
    }
}
