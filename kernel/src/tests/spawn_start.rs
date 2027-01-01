//! What a program finds at its start, for the case `spawn` (ADR 0063).
//!
//! - **Reports:** `start-report`, built for this version, and the archived `start-1.0`
//!   store their registers before any other code of theirs runs, and write them into a
//!   file. The case compares them with the two forms of a start, whose bytes it puts
//!   together itself. Without a grant there is no file, so the case reads the start from
//!   the stack before the program runs.
//! - **Damage:** the runtime ends a program with status 101 if its start record breaks a
//!   rule, or if no record can be at the address.
//! - **Refusals:** a start that fails for want of a frame, an object, a stack, or a
//!   handle slot leaves nothing, whichever step fails.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::fs::{CREATE, TRUNCATE};
use abi::process::{ExitStatus, MAX_ARGS, STACK_REGION, STACK_TOP};
use abi::{AxiomError, Handle, ObjectKind, Rights, user};
use alloc::format;
use alloc::vec::Vec;

use crate::arch::paging::UserAddress;
use crate::memory::Pages;
use crate::process::usermode::{TakenStacks, UserContext};
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::hooks::{self, Fillers};
use crate::tests::proxy::{DATA, Proxy};
use crate::{memory, objects};

const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
const FILE: &str = "report";
/// `rax` to `r15`, `rsp`, the flags, and `rsp` once more, read through `fs`.
const WORDS: usize = 18;
/// Places among them.
const RCX: usize = 2;
const RDX: usize = 3;
const RSI: usize = 4;
const RDI: usize = 5;
const R8: usize = 7;
const R9: usize = 8;
const RSP: usize = 15;
const FLAGS: usize = 16;
const THROUGH_FS: usize = 17;
/// Interrupts on, and the bit that is always set.
const INITIAL_FLAGS: u64 = 0x202;
/// Exit status of a program whose start the runtime refuses.
const REFUSED: UserReturn = UserReturn::Exited(101);

/// The proxy as the parent, and what it grants beside the file of the report.
pub(super) struct Parent<'a> {
    pub proxy: &'a mut Proxy,
    /// Every program is found below it, and the report is written there.
    pub root: Handle,
    pub grants: [(Handle, ObjectKind); 3],
}

impl Parent<'_> {
    /// Starts `/bin/<program>` with the file and `others` grants after it. Returns its
    /// report, and what the kernel says about its handles.
    fn report(&mut self, (program, others): (&str, usize), args: &[u8]) -> (Vec<u8>, Children) {
        let flags = u64::from((READ | WRITE | Rights::DUPLICATE).bits());
        let file = self
            .proxy
            .open(self.root, FILE, flags | CREATE | TRUNCATE)
            .expect("create the report");
        let mut grants = alloc::vec![(file, WRITE)];
        grants.extend(
            self.grants[..others]
                .iter()
                .map(|&(handle, _)| (handle, READ)),
        );
        let image = self
            .proxy
            .open(self.root, &format!("bin/{program}"), READ.bits().into())
            .expect("open the program");

        let child = self.proxy.spawn(image, &grants, args).expect("start it");
        let children = self.proxy.child_grants(child).expect("its handles");
        assert_eq!(
            self.proxy.wait(child),
            Ok(ExitStatus::Exited(42)),
            "{program}"
        );
        self.proxy.seek(file, 0, abi::fs::SEEK_SET).expect("seek");
        let report = self.proxy.read_file(file, DATA, 1024).expect("read");

        for handle in [child, image, file] {
            self.proxy.close(handle).expect("close");
        }
        self.proxy.unlink(self.root, FILE).expect("unlink");
        (report, children)
    }

    /// Kind and rights of the file and of `others` grants after it.
    fn expected(&self, others: usize) -> Children {
        let mut kinds = alloc::vec![(ObjectKind::File, WRITE)];
        kinds.extend(self.grants[..others].iter().map(|&(_, kind)| (kind, READ)));
        let count = kinds.len();
        (kinds, count)
    }
}

type Children = (Vec<(ObjectKind, Rights)>, usize);

/// Takes numbers from the front of a report.
struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let (field, rest) = self.0.split_first_chunk().expect("a longer report");
        self.0 = rest;
        *field
    }

    fn word(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }

    fn long(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }
}

pub(super) fn run(c: &mut Checks, parent: &mut Parent<'_>) {
    let before = counts();
    let mut long = [b'x'; MAX_ARGS];
    long[100] = 0;
    long[MAX_ARGS - 1] = 0;
    let starts: [(&str, usize, &[u8]); 4] = [
        ("one grant and no argument", 0, b""),
        ("two grants and an argument of one byte", 1, b"x"),
        (
            "three grants and an argument with a zero byte that is no text",
            2,
            b"/a\0b\xffc",
        ),
        ("four grants and the longest argument", 3, &long),
    ];

    for (name, others, args) in starts {
        current(c, parent, (name, others, args));
        version_one(c, parent, (name, others, args));
    }
    c.check("the reports leave every count at its baseline")
        .equals(counts(), before.clone());

    without_grants(c);
    damaged_records(c);
    unknown_numbers(c);
    wrong_addresses(c);
    c.check("refused records leave nothing")
        .equals(counts(), before.clone());

    refused_starts(c, parent);
    c.check("refused starts leave nothing")
        .equals(counts(), before);
}

/// The address of `length` bytes at the top of a stack.
fn top(length: usize) -> u64 {
    STACK_TOP - (length as u64).next_multiple_of(16)
}

/// The bytes of a start record as ADR 0063 describes them.
fn record_of(handles: &[u32], args: &[u8]) -> Vec<u8> {
    let word = |length| u32::try_from(length).expect("a short start");
    let count = word(handles.len());
    let items = u32::from(count > 0) + u32::from(!args.is_empty());
    let handles_at = 16 + items * 16;
    let args_at = handles_at + count * 16;
    let framed = word(args.len()) + 5;
    let length = args_at + if args.is_empty() { 0 } else { framed };

    let mut words = alloc::vec![1, length, items, 0];
    if count > 0 {
        words.extend([1, count, handles_at, count * 16]);
    }
    if !args.is_empty() {
        words.extend([2, 1, args_at, framed]);
    }
    for (&handle, place) in handles.iter().zip(0..) {
        words.extend([handle, 0, 16, place]);
    }
    if !args.is_empty() {
        words.push(word(args.len()));
    }
    let mut bytes: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    if !args.is_empty() {
        bytes.extend_from_slice(args);
        bytes.push(0);
    }
    bytes
}

/// `start` with zeros up to the top of the stack.
fn padded(mut start: Vec<u8>) -> Vec<u8> {
    start.resize(start.len().next_multiple_of(16), 0);
    start
}

/// A program for this version finds a start record, and nothing in other registers.
fn current(c: &mut Checks, parent: &mut Parent<'_>, start: (&str, usize, &[u8])) {
    let (name, others, args) = start;
    let (report, children) = parent.report(("start-report", others), args);
    let mut fields = Fields(&report);
    let registers: [u64; WORDS] = core::array::from_fn(|_| fields.long());
    let vector: [u32; 3] = core::array::from_fn(|_| fields.word());
    let places: [[u32; 3]; 4] = core::array::from_fn(|_| [(); 3].map(|()| fields.word()));
    let is_text = fields.word() == 1;
    let length = fields.word() as usize;
    let (seen_args, record) = fields.0.split_at(length);

    let (kinds, count) = parent.expected(others);
    let handles: Vec<u32> = places[..count].iter().map(|&[handle, ..]| handle).collect();
    let expected = record_of(&handles, args);
    let address = top(expected.len());
    let mut wanted = [0; WORDS];
    wanted[RSI] = address;
    wanted[RSP] = address;
    wanted[FLAGS] = INITIAL_FLAGS;
    wanted[THROUGH_FS] = address;
    c.check(&format!(
        "{name}: only rsi and rsp are set, with a multiple of 16"
    ))
    .equals(registers, wanted);
    c.check(&format!(
        "{name}: the vector registers have their initial state"
    ))
    .equals(vector, [0x37f, 0x1f80, 0]);
    c.check(&format!("{name}: the record has these handles and bytes"))
        .equals(record, &expected);

    let mut wanted = [[0; 3]; 4];
    for ((wanted, &(kind, rights)), &handle) in wanted.iter_mut().zip(&kinds).zip(&handles) {
        *wanted = [handle, kind as u32, u32::from(rights.bits())];
    }
    c.check(&format!(
        "{name}: the runtime gives each grant by its place"
    ))
    .equals((places, handles.contains(&0)), (wanted, false));
    c.check(&format!("{name}: and the bytes of the argument"))
        .equals(
            (seen_args, is_text),
            (args, core::str::from_utf8(args).is_ok()),
        );
    c.check(&format!("{name}: its table has no other handle"))
        .equals(children, (kinds, count));
}

/// A program of a release with version 1.0 finds its registers as that release set them.
fn version_one(c: &mut Checks, parent: &mut Parent<'_>, start: (&str, usize, &[u8])) {
    let (name, others, args) = start;
    let (report, children) = parent.report(("start-1.0", others), args);
    let mut fields = Fields(&report);
    let registers: [u64; WORDS] = core::array::from_fn(|_| fields.long());
    let handles: [u64; 4] = core::array::from_fn(|_| fields.long());

    let (kinds, count) = parent.expected(others);
    let mut wanted = [0; WORDS];
    for (register, handle) in [RDI, RSI, RDX, RCX].into_iter().zip(handles) {
        wanted[register] = handle;
    }
    wanted[R8] = top(args.len());
    wanted[R9] = args.len() as u64;
    wanted[RSP] = top(args.len());
    wanted[FLAGS] = INITIAL_FLAGS;
    wanted[THROUGH_FS] = top(args.len());
    c.check(&format!("{name}: a 1.0 program has them in its registers"))
        .equals(registers, wanted);
    let given: Vec<bool> = handles.iter().map(|&handle| handle != 0).collect();
    c.check(&format!(
        "{name}: and an empty register for each other place"
    ))
    .equals(given, (0..4).map(|place| place < count).collect());
    c.check(&format!(
        "{name}: and the bytes of the argument, and no more handles"
    ))
    .equals((fields.0, children), (args, (kinds, count)));
}

/// A program that is not started yet.
struct Prepared {
    context: UserContext,
    /// Its start, and every byte from there to the top of the stack.
    record: Vec<u8>,
    address: u64,
}

impl Prepared {
    const ARGS: &[u8] = b"argument";

    /// `hello` for this version, with one grant and an argument.
    fn new() -> Self {
        let console = objects::boot_handles().expect("boot handles").console;
        let length = record_of(&[0], Self::ARGS).len();
        Self::create(("hello", length), &[(console, WRITE)], Self::ARGS)
    }

    /// `program`, whose start has `length` bytes.
    fn create((program, length): (&str, usize), grants: &[(Handle, Rights)], args: &[u8]) -> Self {
        let image = loader::boot_program(program).expect("a program of this image");
        let process = process::spawn_with_args(ProgramImage::Elf(image), grants, args)
            .expect("create the program");
        let context = UserContext::from_process(process);

        let address = top(length);
        let mut record = alloc::vec![0; length.next_multiple_of(16)];
        let root = context.root().expect("its address space");
        let from = UserAddress {
            root,
            virt: address,
        };
        memory::read_user(from, &mut record).expect("its start record");
        Self {
            context,
            record,
            address,
        }
    }

    fn write(&self, virt: u64, bytes: &[u8]) {
        let root = self.context.root().expect("its address space");
        memory::write_user(UserAddress { root, virt }, bytes).expect("a page of its stack");
    }

    /// Starts the program with `address` as that of the start record.
    fn start_at(&self, address: u64) {
        let image = loader::boot_program("hello").expect("hello");
        let plan = elf_check::validate(image, &loader::policy()).expect("a valid program");
        process::configure(self.context.handle(), plan.entry, [0, address, 0, 0])
            .expect("configure");
    }

    fn end(self) -> UserReturn {
        self.context.wait().expect("wait")
    }
}

/// A start without grants, whose only item is the argument, or which has none. The status of
/// `start-report` is then the address of the record, if its registers are right.
fn without_grants(c: &mut Checks) {
    /// Exit status of `start-1.0` without a first grant.
    const NO_FILE: UserReturn = UserReturn::Exited(2);

    for (name, args) in [("no grant", &b"x"[..]), ("no grant and no argument", b"")] {
        let expected = record_of(&[], args);
        let program = Prepared::create(("start-report", expected.len()), &[], args);
        let address = program.address;
        c.check(&format!("{name}: the record, and then zeros"))
            .equals(&program.record, &padded(expected));
        c.check(&format!("{name}: only rsi and rsp are set"))
            .equals(program.end(), UserReturn::Exited(address));

        let program = Prepared::create(("start-1.0", args.len()), &[], args);
        c.check(&format!(
            "{name}: a 1.0 program has the bytes, and then zeros"
        ))
        .equals(&program.record, &padded(args.to_vec()));
        c.check(&format!("{name}: and it runs"))
            .equals(program.end(), NO_FILE);
    }
}

fn damaged_records(c: &mut Checks) {
    let whole = Prepared::new();
    let handle = u32::from_le_bytes(whole.record[48..52].try_into().expect("four bytes"));
    c.check("the kernel writes the same record for a program that it starts")
        .equals(&whole.record, &padded(record_of(&[handle], Prepared::ARGS)));
    whole.write(whole.address, &whole.record);
    c.check("a program with this record runs")
        .equals(whole.end(), UserReturn::Exited(42));

    // The header, the handles item, the arguments item, the handle, and the argument.
    let damage: [(&str, usize, u32); 15] = [
        ("another format", 0, 2),
        ("format 0", 0, 0),
        ("a length without its last byte", 4, 76),
        ("a length with one byte more", 4, 78),
        ("a length above 64 KiB", 4, 64 * 1024 + 1),
        ("33 items", 8, 33),
        ("a reserved number", 12, 1),
        ("a kind that occurs twice", 32, 1),
        ("two handles in the space of one", 20, 2),
        ("an offset that is no multiple of 8", 24, 52),
        ("an item inside the list of items", 24, 40),
        ("handle 0", 48, 0),
        ("a grant with the place 4", 60, 4),
        ("an argument that is longer than its item", 64, 9),
        // The last three letters and what should be the zero byte.
        (
            "an argument without its zero byte",
            73,
            u32::from_le_bytes(*b"enta"),
        ),
    ];
    for (name, at, value) in damage {
        let program = Prepared::new();
        program.write(program.address + at as u64, &value.to_le_bytes());
        c.check(&format!("{name} ends the program with 101"))
            .equals(program.end(), REFUSED);
    }
}

/// `hello` ends with this status without a console in the first place.
const NO_CONSOLE: UserReturn = UserReturn::Exited(100);

/// A kind and a role that the runtime does not know are no mistakes. A grant is found by
/// its place, and not by its order.
fn unknown_numbers(c: &mut Checks) {
    for (name, at, value) in [
        ("an unknown kind", 16, 99_u32),
        ("an unknown role", 56, 0x1000),
        ("a grant with another place", 60, 1),
    ] {
        let program = Prepared::new();
        program.write(program.address + at, &value.to_le_bytes());
        c.check(&format!("{name} leaves the program without its console"))
            .equals(program.end(), NO_CONSOLE);
    }
}

fn wrong_addresses(c: &mut Checks) {
    let (guard, _) = STACK_REGION;
    let bottom = guard + user::PAGE_SIZE;
    for (name, address) in [
        ("no address", 0),
        ("an address below the programs", user::WINDOW_START - 16),
        ("a header that crosses their end", user::WINDOW_END - 8),
        (
            "an address of the kernel",
            crate::arch::testing::KERNEL_TEST_ADDRESS,
        ),
        ("the last multiple of 8", u64::MAX - 7),
        ("a whole record that is not aligned", bottom + 4),
    ] {
        let program = Prepared::new();
        program.write(bottom + 4, &program.record);
        program.start_at(address);
        c.check(&format!("{name} ends the program with 101"))
            .equals(program.end(), REFUSED);
    }

    // The page below the end of what a program can use.
    let last = user::WINDOW_END - user::PAGE_SIZE;
    let program = Prepared::new();
    program
        .context
        .map(last, Pages::new(1).expect("a page"))
        .expect("map it");
    let header = [1_u32, 64, 1, 0].map(u32::to_le_bytes);
    program.write(user::WINDOW_END - 16, header.as_flattened());
    program.start_at(user::WINDOW_END - 16);
    c.check("a header whose length crosses their end ends the program with 101")
        .equals(program.end(), REFUSED);

    let program = Prepared::new();
    program
        .context
        .map(last, Pages::new(1).expect("a page"))
        .expect("map it");
    let address = user::WINDOW_END - program.record.len() as u64;
    program.write(address, &program.record);
    program.start_at(address);
    c.check("a record just before their end is read there")
        .equals(program.end(), UserReturn::Exited(42));

    let program = Prepared::new();
    program.write(bottom + 8, &program.record);
    program.start_at(bottom + 8);
    c.check("a record in another place is read there")
        .equals(program.end(), UserReturn::Exited(42));
}

/// Starts `hello` with less and less missing, until it works. Each failure is
/// `OutOfMemory` and changes no count and no heap.
fn refused_starts(c: &mut Checks, parent: &mut Parent<'_>) {
    let image = loader::boot_program("hello").expect("hello");
    let plan = elf_check::validate(image, &loader::policy()).expect("a valid program");
    let root = parent.root;
    let console = parent.grants[0].0;
    let p = &mut *parent.proxy;
    let without_file = counts();
    let file = p
        .open(
            root,
            "bin/hello",
            READ.union(Rights::DUPLICATE).bits().into(),
        )
        .expect("open hello");
    let start = |p: &mut Proxy| {
        let before = hooks::resources();
        match p.spawn(file, &[(console, READ), (file, READ)], b"argument") {
            Ok(child) => {
                p.wait(child).expect("wait");
                p.close(child).expect("close");
                true
            }
            Err(error) => {
                assert_eq!(error, AxiomError::OutOfMemory, "one reason for each");
                assert_eq!(hooks::resources(), before, "a refused start leaves nothing");
                false
            }
        }
    };

    let mut without = 0;
    loop {
        let fillers = Fillers::leaving(without);
        let has_started = start(p);
        drop(fillers);
        if has_started {
            break;
        }
        without += 1;
    }
    // The address space, one for each segment, the stack, the thread, and the process.
    c.check("each object that a start needs can be the one that is missing")
        .equals(without, plan.segments().count() + 4);

    // Memory objects leave a reserve of frames alone, so the kernel gives back that
    // many at once.
    let mut taken = memory::take_every_frame();
    let (mut refused, mut group) = (0, 1);
    while !start(p) {
        refused += 1;
        if refused == 8 {
            group = 1000;
        } else if refused == 9 {
            group = 1;
        }
        memory::give_back(taken.split_off(taken.len() - group));
    }
    memory::give_back(taken);
    c.check("so can a frame, at more than 16 places")
        .equals(refused > 16, true);

    let stacks = TakenStacks::all_but(0);
    c.check("and the kernel stack").equals(start(p), false);
    drop(stacks);

    process::refuse_handle_growth(p.process(), true);
    let mut copies = Vec::new();
    let full = loop {
        match p.duplicate(root, READ) {
            Ok(copy) => copies.push(copy),
            Err(error) => break error,
        }
    };
    assert_eq!(full, AxiomError::OutOfMemory, "the table is full");
    c.check("and the place for the handle of the parent")
        .equals(start(p), false);
    for copy in copies {
        p.close(copy).expect("close");
    }
    process::refuse_handle_growth(p.process(), false);
    c.check("then hello starts again").equals(start(p), true);

    // A grant that a refused start kept would keep the file.
    p.close(file).expect("close");
    c.check("the file is gone with the only handle to it")
        .equals(counts(), without_file);
}
