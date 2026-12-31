//! The version of the kernel ABI, and the ELF note in which a program
//! records the version it was built for (ADR 0044).

use core::fmt;

/// A version of the kernel ABI.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Version {
    pub major: u16,
    pub minor: u16,
}

/// The version of this crate: what a kernel built with it serves, and what a
/// program built with it records.
pub const CURRENT: Version = Version::new(1, 25);

/// The version of a program without a note, and of every program built
/// before notes existed: the calls below [`crate::syscall::PROVISIONAL`].
pub const LEGACY: Version = Version::new(1, 0);

impl Version {
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// Whether a program of this version, which the kernel runs, reaches the
    /// provisional calls and can name rights newer than version 1.0.
    pub const fn has_provisional_calls(self) -> bool {
        self.major == 1 && self.minor != LEGACY.minor
    }

    /// Whether a kernel of this version runs a program built for `program`.
    ///
    /// - 1.0 programs run on every kernel of major version 1.
    /// - Provisional versions, 1.n with n above 0, must match exactly.
    /// - For major version 2, the kernel's minor must be the program's or
    ///   higher.
    /// - No rule exists for another major version, so it is refused.
    pub const fn serves(self, program: Self) -> bool {
        if self.major != program.major {
            return false;
        }

        match program.major {
            1 => program.minor == LEGACY.minor || program.minor == self.minor,
            2 => program.minor <= self.minor,
            _ => false,
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// What [`Note::name`] starts with. A note whose name begins with these
/// bytes claims to be the ABI note.
pub const NOTE_PREFIX: [u8; 5] = *b"Axiom";
/// The name, its zero byte, and the padding to four bytes.
pub const NOTE_NAME: [u8; 8] = *b"Axiom\0\0\0";
/// The name's size as the note records it: with the zero byte, without the
/// padding.
pub const NOTE_NAME_SIZE: u32 = 6;
/// The descriptor's size: major, minor, and flags.
pub const NOTE_DESCRIPTOR_SIZE: u32 = 8;
pub const NOTE_TYPE: u32 = 1;

/// The ELF note that records a program's ABI version. It lies in a
/// `PT_NOTE` segment with 4-byte alignment.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Note {
    pub name_size: u32,
    pub descriptor_size: u32,
    pub kind: u32,
    pub name: [u8; 8],
    pub major: u16,
    pub minor: u16,
    pub flags: u32,
}

/// The note of a program built with this crate.
pub const NOTE: Note = Note {
    name_size: NOTE_NAME_SIZE,
    descriptor_size: NOTE_DESCRIPTOR_SIZE,
    kind: NOTE_TYPE,
    name: NOTE_NAME,
    major: CURRENT.major,
    minor: CURRENT.minor,
    flags: 0,
};

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::*;

    #[test]
    fn the_note_layout_is_fixed() {
        assert_eq!(size_of::<Note>(), 28);
        assert_eq!(align_of::<Note>(), 4);
        assert_eq!(
            [
                offset_of!(Note, name_size),
                offset_of!(Note, descriptor_size),
                offset_of!(Note, kind),
                offset_of!(Note, name),
                offset_of!(Note, major),
                offset_of!(Note, minor),
                offset_of!(Note, flags),
            ],
            [0, 4, 8, 12, 20, 22, 24]
        );
        assert_eq!((NOTE.name_size, NOTE.descriptor_size, NOTE.kind), (6, 8, 1));
        assert_eq!(NOTE.name, *b"Axiom\0\0\0");
        assert_eq!((NOTE.major, NOTE.minor, NOTE.flags), (1, 25, 0));
    }

    #[test]
    fn only_a_provisional_version_reaches_provisional_calls() {
        for minor in [1, 2, u16::MAX] {
            assert!(Version::new(1, minor).has_provisional_calls(), "1.{minor}");
        }
        for refused in [(1, 0), (0, 0), (0, 2), (2, 0), (2, 2)] {
            assert!(
                !Version::new(refused.0, refused.1).has_provisional_calls(),
                "{refused:?}"
            );
        }
        assert!(!LEGACY.has_provisional_calls());
    }

    #[test]
    fn a_provisional_kernel_serves_1_0_and_its_own_version_only() {
        let kernel = Version::new(1, 3);

        for minor in [0, 3] {
            assert!(kernel.serves(Version::new(1, minor)), "1.{minor}");
        }
        for refused in [
            (1, 1),
            (1, 2),
            (1, 4),
            (1, u16::MAX),
            (0, 0),
            (0, 3),
            (2, 0),
            (2, 3),
        ] {
            assert!(
                !kernel.serves(Version::new(refused.0, refused.1)),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_frozen_kernel_serves_its_major_up_to_its_minor() {
        let kernel = Version::new(2, 3);

        for minor in 0..=3 {
            assert!(kernel.serves(Version::new(2, minor)), "2.{minor}");
        }
        for refused in [(2, 4), (1, 0), (1, 3), (3, 0), (0, 0)] {
            assert!(
                !kernel.serves(Version::new(refused.0, refused.1)),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_major_version_without_a_rule_serves_nothing() {
        for major in [0, 3, u16::MAX] {
            let version = Version::new(major, 1);
            assert!(!version.serves(version), "{version}");
        }
    }

    #[test]
    fn this_crate_serves_itself_and_archived_programs() {
        assert!(CURRENT.serves(CURRENT));
        assert!(CURRENT.serves(LEGACY));
        assert_eq!(CURRENT.to_string(), "1.25");
    }
}
