//! `test-abi-version`: which programs `spawn` accepts by their ABI version
//! note (ADR 0044), from ring 3 through the syscall proxy.
//!
//! Most programs are the boot archive's `hello` with its note patched in a file.
//! `hello-1.0` is the one of a release with ABI version 1.0
//! (`tests/kernel/archived`), unchanged but for the check that gives it a note.
//!
//! - **Served:** a program for this kernel's version, one for 1.0, and one
//!   without a note, as released programs are.
//! - **Start:** the note decides how a program starts. So neither `hello` works with
//!   the note of the other.
//! - **Refused:** any other version is `AbiMismatch`, and the console names
//!   both versions. A damaged or duplicate note is `InvalidImage`. Neither
//!   leaves anything behind.
//! - **Earlier kernels:** each version since 1.1 refuses `hello` as it is, which
//!   uses SSE, and accepts `hello-1.0`.
//! - **Calls:** the proxy is a 1.0 program, so a provisional call is
//!   `InvalidArgument` for it.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::process::ExitStatus;
use abi::version::{self, Version};
use abi::{AxiomError, Handle, Rights, fs, syscall};
use alloc::vec::Vec;
use elf_check::{ElfError, Policy};

use crate::objects;
use crate::process::{self, ProgramImage, loader};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const PT_NULL: u32 = 0;
const PT_NOTE: u32 = 4;
const PT_GNU_STACK: u32 = 0x6474_e551;
/// Sizes and offsets in an ELF64 image.
const PROGRAM_HEADERS: usize = 64;
const PROGRAM_HEADER_SIZE: usize = 56;
const SEGMENT_OFFSET: usize = 8;
/// Offsets in the ABI note.
const NOTE_VERSION: usize = 20;
const NOTE_FLAGS: usize = 24;
const NOTE_SIZE: usize = 28;
/// The flags of a readable segment.
const READABLE: u32 = 4;

/// `hello` of a release with ABI version 1.0, in the boot archive.
const ARCHIVED: &str = "hello-1.0";

/// How `hello-1.0` ends without a console, and how the present runtime ends a program
/// that it cannot start.
const NO_CONSOLE: u64 = 100;
const NOT_STARTED: u64 = 101;

/// Where the programs are stored to start them, beneath the root.
const PROGRAM: &str = "patched";

/// `hello`, with the places a test patches.
struct Hello {
    image: Vec<u8>,
    /// Where the `PT_NOTE` program header starts.
    note_header: usize,
    /// Where the `PT_GNU_STACK` program header starts.
    stack_header: usize,
    /// Where the ABI note starts.
    note: usize,
}

impl Hello {
    fn new() -> Self {
        let image = loader::boot_program("hello")
            .expect("hello in the boot archive")
            .to_vec();
        let [note_header, stack_header] =
            [PT_NOTE, PT_GNU_STACK].map(|kind| program_header(&image, kind));
        let offset = note_header + SEGMENT_OFFSET;
        let note = u32::from_le_bytes(image[offset..offset + 4].try_into().expect("four bytes"));
        let note = usize::try_from(note).expect("a small file offset");

        Self {
            image,
            note_header,
            stack_header,
            note,
        }
    }

    fn patched(&self, at: usize, bytes: &[u8]) -> Vec<u8> {
        let mut image = self.image.clone();
        image[at..at + bytes.len()].copy_from_slice(bytes);
        image
    }

    fn for_version(&self, version: Version) -> Vec<u8> {
        let [major, minor] = [version.major, version.minor].map(u16::to_le_bytes);
        self.patched(
            self.note + NOTE_VERSION,
            &[major[0], major[1], minor[0], minor[1]],
        )
    }

    fn without_note(&self) -> Vec<u8> {
        self.patched(self.note_header, &PT_NULL.to_le_bytes())
    }

    /// The archived program, which has no note, with one for `version` at the end of
    /// the file.
    fn note_added_to(&self, archived: &[u8], version: Version) -> Vec<u8> {
        let mut image = archived.to_vec();
        image.resize(image.len().next_multiple_of(4), 0);
        let offset = image.len() as u64;
        image.extend_from_slice(&self.for_version(version)[self.note..][..NOTE_SIZE]);

        let mut header = Vec::new();
        header.extend_from_slice(&PT_NOTE.to_le_bytes());
        header.extend_from_slice(&READABLE.to_le_bytes());
        for field in [offset, 0, 0, NOTE_SIZE as u64, 0, 4] {
            header.extend_from_slice(&field.to_le_bytes());
        }
        let at = program_header(&image, PT_GNU_STACK);
        image[at..at + PROGRAM_HEADER_SIZE].copy_from_slice(&header);
        image
    }

    fn with_flags(&self) -> Vec<u8> {
        self.patched(self.note + NOTE_FLAGS, &[1])
    }

    /// The note, reached through two `PT_NOTE` headers.
    fn with_duplicate(&self) -> Vec<u8> {
        let header = &self.image[self.note_header..][..PROGRAM_HEADER_SIZE];
        self.patched(self.stack_header, header)
    }
}

/// Where the program header of the given kind starts.
fn program_header(image: &[u8], kind: u32) -> usize {
    (PROGRAM_HEADERS..)
        .step_by(PROGRAM_HEADER_SIZE)
        .take(16)
        .find(|&at| image[at..at + 4] == kind.to_le_bytes())
        .expect("the program header")
}

/// The proxy, and the handles it starts programs with.
struct Bench {
    proxy: Proxy,
    root: Handle,
    console: Handle,
}

impl Bench {
    /// Stores `image` in a file, starts it, and returns how it ended.
    fn run(&mut self, image: &[u8]) -> Result<ExitStatus, AxiomError> {
        let child = self.start(image)?;
        self.end(child)
    }

    /// Stores `image` in a file and starts it. The file is free again after that.
    fn start(&mut self, image: &[u8]) -> Result<Handle, AxiomError> {
        let flags = u64::from((Rights::READ | Rights::WRITE).bits()) | fs::CREATE | fs::TRUNCATE;
        let file = self.proxy.open(self.root, PROGRAM, flags).expect("create");
        for chunk in image.chunks(crate::tests::to_usize(syscall::MAX_WRITE_LEN)) {
            self.proxy.write_file(file, DATA, chunk).expect("write");
        }

        let child = self
            .proxy
            .spawn(file, &[(self.console, Rights::WRITE)], b"");
        self.proxy.close(file).expect("close");
        child
    }

    fn end(&mut self, child: Handle) -> Result<ExitStatus, AxiomError> {
        let status = self.proxy.wait(child);
        self.proxy.close(child).expect("close");
        status
    }
}

/// The minor versions since 1.1 and before this one whose kernels run `image`. To
/// the others, the program has the wrong version.
fn earlier_kernels_that_run(image: &[u8]) -> Vec<u16> {
    let Version { major, minor } = version::CURRENT;
    let runs = |minor: &u16| {
        let policy = Policy {
            kernel_abi: Version::new(major, *minor),
            ..loader::policy()
        };
        match elf_check::validate(image, &policy) {
            Ok(_) => true,
            Err(ElfError::AbiMismatch { .. }) => false,
            Err(error) => panic!("{error}"),
        }
    };
    (1..minor).filter(runs).collect()
}

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let mut c = Checks::new("abi-version");

    let (proxy, handles) = Proxy::new(&[
        (boot.root, Rights::READ | Rights::WRITE),
        (boot.console, Rights::WRITE | Rights::DUPLICATE),
    ]);
    let mut b = Bench {
        proxy,
        root: handles[0],
        console: handles[1],
    };
    let hello = Hello::new();
    let exited = Ok(ExitStatus::Exited(42));

    c.check("a program for this version runs")
        .equals(b.run(&hello.image), exited);
    c.check("its note names this version")
        .equals(hello.for_version(version::CURRENT) == hello.image, true);
    let archived = loader::boot_program(ARCHIVED).expect("the archived program");
    c.check("a program for 1.0 runs").equals(
        b.run(&hello.note_added_to(archived, version::LEGACY)),
        exited,
    );
    c.check("a program without a note runs")
        .equals(b.run(archived), exited);
    c.check("with a note for this version it finds no handle in its registers")
        .equals(
            b.run(&hello.note_added_to(archived, version::CURRENT)),
            Ok(ExitStatus::Exited(NO_CONSOLE)),
        );
    c.check("the present program does not start as one for 1.0")
        .equals(
            [hello.for_version(version::LEGACY), hello.without_note()].map(|image| b.run(&image)),
            [Ok(ExitStatus::Exited(NOT_STARTED)); 2],
        );

    let both = [&hello.image, archived].map(|image| b.start(image).expect("start"));
    c.check("one for this version and an archived 1.0 one run side by side")
        .equals(both.map(|child| b.end(child)), [exited, exited]);
    let earlier: Vec<u16> = (1..version::CURRENT.minor).collect();
    c.check("every earlier kernel since 1.1 refuses the first")
        .equals(earlier_kernels_that_run(&hello.image), Vec::new());
    c.check("and runs the archived one")
        .equals(earlier_kernels_that_run(archived), earlier);

    let of = |image: &[u8]| {
        let process = process::spawn(ProgramImage::Elf(image), &[]).expect("spawn");
        let version = process::program_version(process);
        process::close(process).expect("close");
        version
    };
    c.check("a process keeps the version of its note")
        .equals(of(&hello.image), Ok(version::CURRENT));
    c.check("a 1.0 program stays one")
        .equals(of(&hello.for_version(version::LEGACY)), Ok(version::LEGACY));
    c.check("and so is a program without a note")
        .equals(of(&hello.without_note()), Ok(version::LEGACY));

    let running = counts();
    let Version { major, minor } = version::CURRENT;
    for (name, refused) in [
        (
            "a later provisional version is AbiMismatch",
            Version::new(major, minor + 1),
        ),
        ("so is the next major version", Version::new(major + 1, 0)),
        (
            "with this minor version too",
            Version::new(major + 1, minor),
        ),
        ("and major version 0", Version::new(0, minor)),
    ] {
        c.check(name).equals(
            b.run(&hello.for_version(refused)),
            Err(AxiomError::AbiMismatch),
        );
    }
    c.check("a damaged note is InvalidImage")
        .equals(b.run(&hello.with_flags()), Err(AxiomError::InvalidImage));
    c.check("a duplicate note is InvalidImage").equals(
        b.run(&hello.with_duplicate()),
        Err(AxiomError::InvalidImage),
    );
    c.check("no refusal left anything behind")
        .equals(counts(), running);

    for (name, number) in [
        (
            "the first provisional call number is InvalidArgument",
            syscall::PROVISIONAL,
        ),
        ("so is the one after it", syscall::PROVISIONAL + 1),
        ("and the last", u64::MAX),
    ] {
        c.check(name).equals(
            b.proxy.call(number, [0; 5]),
            Err(AxiomError::InvalidArgument),
        );
    }

    b.proxy.unlink(b.root, PROGRAM).expect("unlink");
    drop(b);
    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    c.finish();
}
