//! Raw console bytes to keys. The console delivers bytes with no echo and
//! no line discipline, so arrows and the like arrive as escape sequences,
//! possibly split across reads. The decoder keeps its state between bytes,
//! never fails, and bounds what it buffers:
//!
//! - `ESC [` starts a control sequence: up to [`MAX_PARAMS`] parameter
//!   bytes, then a final byte. Known ones become keys; unknown or over-long
//!   ones are consumed and dropped. A byte that cannot belong to a sequence
//!   abandons it and is decoded on its own.
//! - `ESC O` starts a three-byte sequence (application-mode arrows).
//! - `ESC` followed by anything else is the Escape key ([`Key::Cancel`]),
//!   then that byte.
//! - Enter is CR, LF, or CR LF (one key). Printable ASCII and tab insert
//!   themselves. Other control bytes, and every byte above 0x7E, are
//!   ignored: the editor edits ASCII text.

/// A decoded key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// A printable ASCII byte or a tab.
    Char(u8),
    Enter,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    /// Ctrl-S.
    Save,
    /// Ctrl-W.
    SaveAs,
    /// Ctrl-Q.
    Quit,
    /// Ctrl-C, or Escape.
    Cancel,
}

/// Ctrl-C.
pub const CTRL_C: u8 = 0x03;
/// Ctrl-Q.
pub const CTRL_Q: u8 = 0x11;
/// Ctrl-S.
pub const CTRL_S: u8 = 0x13;
/// Ctrl-W.
pub const CTRL_W: u8 = 0x17;
/// Escape.
pub const ESC: u8 = 0x1b;

/// Parameter bytes kept for one control sequence.
pub const MAX_PARAMS: usize = 8;

/// The parameter bytes of a control sequence so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Params {
    bytes: [u8; MAX_PARAMS],
    len: usize,
}

impl Params {
    const fn new() -> Self {
        Self {
            bytes: [0; MAX_PARAMS],
            len: 0,
        }
    }

    /// These parameters and `byte`, or `None` if there is no room.
    fn pushed(mut self, byte: u8) -> Option<Self> {
        *self.bytes.get_mut(self.len)? = byte;
        self.len += 1;

        Some(self)
    }

    /// The key for `ESC [ <these parameters> <last>`, if it is one.
    fn key(&self, last: u8) -> Option<Key> {
        match last {
            // Arrows, Home, and End, with or without modifiers (`1;5A`).
            b'A'..=b'D' | b'H' | b'F' => cursor_key(last),
            b'~' => match self.bytes.get(..self.len)? {
                b"1" | b"7" => Some(Key::Home),
                b"4" | b"8" => Some(Key::End),
                b"3" => Some(Key::Delete),
                b"5" => Some(Key::PageUp),
                b"6" => Some(Key::PageDown),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    /// Just after a CR, which an LF now belongs to.
    AfterCr,
    Escape,
    /// In `ESC [`, with the parameters so far; `None` once there are more
    /// than are kept, and the sequence is skipped to its final byte.
    Csi(Option<Params>),
    Ss3,
}

/// Turns console bytes into keys, one byte at a time.
pub struct Decoder {
    state: State,
}

impl Decoder {
    /// A decoder between keys.
    pub const fn new() -> Self {
        Self {
            state: State::Ground,
        }
    }

    /// Decodes one byte, passing each completed key to `emit` (at most two).
    pub fn feed(&mut self, byte: u8, emit: &mut impl FnMut(Key)) {
        match self.state {
            State::Ground => self.ground(byte, emit),
            State::AfterCr => self.after_cr(byte, emit),
            State::Escape => self.escape(byte, emit),
            State::Csi(params) => match byte {
                0x20..=0x3f => {
                    self.state = State::Csi(params.and_then(|params| params.pushed(byte)));
                }
                0x40..=0x7e => {
                    self.state = State::Ground;
                    if let Some(key) = params.and_then(|params| params.key(byte)) {
                        emit(key);
                    }
                }
                // Not part of a sequence: abandon it.
                _ => self.ground(byte, emit),
            },
            State::Ss3 => self.ss3(byte, emit),
        }
    }

    fn ground(&mut self, byte: u8, emit: &mut impl FnMut(Key)) {
        self.state = State::Ground;

        match byte {
            b'\r' => {
                self.state = State::AfterCr;
                emit(Key::Enter);
            }
            b'\n' => emit(Key::Enter),
            b'\t' | 0x20..=0x7e => emit(Key::Char(byte)),
            0x7f | 0x08 => emit(Key::Backspace),
            CTRL_S => emit(Key::Save),
            CTRL_W => emit(Key::SaveAs),
            CTRL_Q => emit(Key::Quit),
            CTRL_C => emit(Key::Cancel),
            ESC => self.state = State::Escape,
            _ => {}
        }
    }

    /// The LF of a CR LF is part of the Enter already emitted.
    fn after_cr(&mut self, byte: u8, emit: &mut impl FnMut(Key)) {
        if byte == b'\n' {
            self.state = State::Ground;
            return;
        }

        self.ground(byte, emit);
    }

    fn escape(&mut self, byte: u8, emit: &mut impl FnMut(Key)) {
        match byte {
            b'[' => self.state = State::Csi(Some(Params::new())),
            b'O' => self.state = State::Ss3,
            ESC => emit(Key::Cancel),
            _ => {
                emit(Key::Cancel);
                self.ground(byte, emit);
            }
        }
    }

    fn ss3(&mut self, byte: u8, emit: &mut impl FnMut(Key)) {
        self.state = State::Ground;

        match byte {
            b'A'..=b'D' | b'H' | b'F' => {
                if let Some(key) = cursor_key(byte) {
                    emit(key);
                }
            }
            0x20..=0x7e => {}
            _ => self.ground(byte, emit),
        }
    }
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

fn cursor_key(byte: u8) -> Option<Key> {
    Some(match byte {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'H' => Key::Home,
        b'F' => Key::End,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Vec<Key> {
        let mut decoder = Decoder::new();
        let mut keys = Vec::new();
        for &byte in bytes {
            decoder.feed(byte, &mut |key| keys.push(key));
        }
        keys
    }

    #[test]
    fn plain_bytes_and_control_keys() {
        use Key::*;
        assert_eq!(
            decode(b"a Z~\t"),
            [Char(b'a'), Char(b' '), Char(b'Z'), Char(b'~'), Char(b'\t')]
        );
        assert_eq!(decode(b"\r\n\r\r\n\n"), [Enter, Enter, Enter, Enter]);
        assert_eq!(decode(b"\x7f\x08"), [Backspace, Backspace]);
        assert_eq!(
            decode(&[CTRL_S, CTRL_W, CTRL_Q, CTRL_C]),
            [Save, SaveAs, Quit, Cancel]
        );
        assert_eq!(
            decode(&[0x00, 0x01, 0x07, 0x80, 0xc3, 0xa9, 0xff]),
            [],
            "ignored"
        );
    }

    #[test]
    fn escape_sequences_in_both_forms() {
        use Key::*;
        assert_eq!(decode(b"\x1b[A\x1b[B\x1b[C\x1b[D"), [Up, Down, Right, Left]);
        assert_eq!(
            decode(b"\x1bOA\x1bOB\x1bOC\x1bOD\x1bOH\x1bOF"),
            [Up, Down, Right, Left, Home, End]
        );
        assert_eq!(
            decode(b"\x1b[H\x1b[F\x1b[1~\x1b[4~\x1b[7~\x1b[8~"),
            [Home, End, Home, End, Home, End]
        );
        assert_eq!(decode(b"\x1b[3~\x1b[5~\x1b[6~"), [Delete, PageUp, PageDown]);
        assert_eq!(decode(b"\x1b[1;5C"), [Right], "modifiers are ignored");
    }

    #[test]
    fn sequences_survive_any_split() {
        let input = b"x\x1b[3~y\x1b[1;5Dz\x1bOA";
        let whole = decode(input);
        for split in 0..=input.len() {
            let mut decoder = Decoder::new();
            let mut keys = Vec::new();
            for part in [&input[..split], &input[split..]] {
                for &byte in part {
                    decoder.feed(byte, &mut |key| keys.push(key));
                }
            }
            assert_eq!(keys, whole, "split at {split}");
        }
    }

    #[test]
    fn unknown_malformed_and_overlong_sequences_are_dropped() {
        use Key::*;
        assert_eq!(decode(b"\x1b[99~a"), [Char(b'a')], "unknown");
        assert_eq!(decode(b"\x1b[2Ja"), [Char(b'a')], "not a key");
        assert_eq!(decode(b"\x1b[123456789012A"), [], "over-long");
        assert_eq!(
            decode(b"\x1b[12\rb"),
            [Enter, Char(b'b')],
            "abandoned by a control byte"
        );
        assert_eq!(
            decode(b"\x1b[1\x1b[Ab"),
            [Up, Char(b'b')],
            "abandoned by a new escape"
        );
        assert_eq!(decode(b"\x1bOxq"), [Char(b'q')]);
        assert_eq!(decode(b"\x1bx"), [Cancel, Char(b'x')], "a lone Escape");
        assert_eq!(decode(b"\x1b\x1b[A"), [Cancel, Up]);
    }

    #[test]
    fn arbitrary_bytes_never_panic_and_stay_bounded() {
        let mut seed = 0x2545_f491_u32;
        let mut decoder = Decoder::new();
        let mut count = 0usize;
        for _ in 0..200_000 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            // Bias towards the interesting bytes.
            let byte = match seed % 4 {
                0 => ESC,
                1 => b"[O~;0123456789ABCDFH"[usize::try_from(seed >> 8).unwrap() % 20],
                _ => seed.to_le_bytes()[2],
            };
            decoder.feed(byte, &mut |_| count += 1);
            if let State::Csi(Some(params)) = decoder.state {
                assert!(params.len <= MAX_PARAMS);
            }
        }
        assert!(count > 0);
    }
}
