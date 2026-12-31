//! Write tests: every change is read back by this crate and by `fatfs`,
//! and the structural `check` runs after each one.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::rc::Rc;

use fatfs::FsOptions;

use super::*;
use crate::write::CheckError;

/// A writable disk over a shared image, with failure injection.
struct RwDisk {
    image: Rc<RefCell<Vec<u8>>>,
    writable: bool,
    /// Fail every write once this many have succeeded.
    fail_writes_after: Option<u64>,
    fail_flush: bool,
    writes: Rc<Cell<u64>>,
    flushes: Rc<Cell<u64>>,
    /// Fail every read once this many writes have succeeded.
    fail_reads_from: Rc<Cell<Option<u64>>>,
    /// With `fail_reads_from`, fail only the reads below this sector.
    fail_reads_below: Rc<Cell<u64>>,
}

impl Disk for RwDisk {
    fn read(&mut self, first: u64, buffer: &mut [u8]) -> Result<(), AxiomError> {
        if self
            .fail_reads_from
            .get()
            .is_some_and(|from| self.writes.get() >= from && first < self.fail_reads_below.get())
        {
            return Err(AxiomError::Io);
        }
        let image = self.image.borrow();
        let start = byte_offset(first);
        assert!(start + buffer.len() <= image.len(), "read past the end");
        assert!(buffer.len() / SECTOR_SIZE <= MAX_READ_SECTORS);
        buffer.copy_from_slice(&image[start..start + buffer.len()]);
        Ok(())
    }

    fn sectors(&self) -> u64 {
        (self.image.borrow().len() / SECTOR_SIZE) as u64
    }

    fn write(&mut self, first: u64, buffer: &[u8]) -> Result<(), AxiomError> {
        assert!(self.writable, "a write reached a read-only disk");
        assert!(buffer.len().is_multiple_of(SECTOR_SIZE) && !buffer.is_empty());
        assert!(
            buffer.len() / SECTOR_SIZE <= MAX_READ_SECTORS,
            "request too long"
        );
        let start = byte_offset(first);
        let mut image = self.image.borrow_mut();
        assert!(start + buffer.len() <= image.len(), "write past the end");
        if self
            .fail_writes_after
            .is_some_and(|limit| self.writes.get() >= limit)
        {
            return Err(AxiomError::Io);
        }
        self.writes.set(self.writes.get() + 1);
        image[start..start + buffer.len()].copy_from_slice(buffer);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), AxiomError> {
        self.flushes.set(self.flushes.get() + 1);
        if self.fail_flush {
            Err(AxiomError::Io)
        } else {
            Ok(())
        }
    }

    fn writable(&self) -> bool {
        self.writable
    }
}

struct Rig {
    image: Rc<RefCell<Vec<u8>>>,
    writes: Rc<Cell<u64>>,
    flushes: Rc<Cell<u64>>,
    fail_reads_from: Rc<Cell<Option<u64>>>,
    fail_reads_below: Rc<Cell<u64>>,
}

impl Rig {
    fn new(image: Vec<u8>) -> Self {
        Self {
            image: Rc::new(RefCell::new(image)),
            writes: Rc::new(Cell::new(0)),
            flushes: Rc::new(Cell::new(0)),
            fail_reads_from: Rc::new(Cell::new(None)),
            fail_reads_below: Rc::new(Cell::new(u64::MAX)),
        }
    }

    fn disk(&self) -> RwDisk {
        RwDisk {
            image: Rc::clone(&self.image),
            writable: true,
            fail_writes_after: None,
            fail_flush: false,
            writes: Rc::clone(&self.writes),
            flushes: Rc::clone(&self.flushes),
            fail_reads_from: Rc::clone(&self.fail_reads_from),
            fail_reads_below: Rc::clone(&self.fail_reads_below),
        }
    }

    fn read_only_disk(&self) -> RwDisk {
        RwDisk {
            writable: false,
            ..self.disk()
        }
    }

    fn mount(&self) -> Fat32<RwDisk> {
        Fat32::mount(self.disk()).unwrap()
    }

    /// The image as `fatfs` (an independent implementation) sees it.
    fn fatfs_read(&self, path: &str) -> Option<Vec<u8>> {
        let mut cursor = Cursor::new(self.image.borrow().clone());
        let fs = fatfs::FileSystem::new(&mut cursor, FsOptions::new()).ok()?;
        let mut file = fs.root_dir().open_file(path).ok()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    fn fatfs_names(&self, path: &str) -> Vec<String> {
        let mut cursor = Cursor::new(self.image.borrow().clone());
        let fs = fatfs::FileSystem::new(&mut cursor, FsOptions::new()).unwrap();
        let dir = if path.is_empty() {
            fs.root_dir()
        } else {
            fs.root_dir().open_dir(path).unwrap()
        };
        dir.iter()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "." && name != "..")
            .collect()
    }
}

fn node(fs: &Fat32<RwDisk>, path: &str) -> Result<NodeId, AxiomError> {
    let mut node = fs.root();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        node = fs.lookup(node, part)?;
    }
    Ok(node)
}

fn contents(fs: &Fat32<RwDisk>, path: &str) -> Result<Vec<u8>, AxiomError> {
    let file = node(fs, path)?;
    let size = usize::try_from(fs.stat(file)?.size).unwrap();
    let mut out = vec![0u8; size];
    assert_eq!(fs.read(Position::new(file, 0), &mut out)?, size);
    Ok(out)
}

fn names(fs: &Fat32<RwDisk>, path: &str) -> Vec<String> {
    let dir = node(fs, path).unwrap();
    let mut out = Vec::new();
    let mut name = [0u8; 64];
    while let Some((_, len)) = fs
        .readdir(Position::new(dir, out.len() as u64), &mut name)
        .unwrap()
    {
        out.push(String::from_utf8(name[..len].to_vec()).unwrap());
    }
    out
}

/// Creates (or truncates) `path` and writes `data` in 1,000-byte pieces.
fn put(fs: &mut Fat32<RwDisk>, path: &str, data: &[u8]) -> Result<(), AxiomError> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let dir = node(fs, parent)?;
    let file = match fs.lookup(dir, name) {
        Ok(file) => {
            fs.truncate(file, 0)?;
            file
        }
        Err(AxiomError::NotFound) => fs.create(dir, name)?,
        Err(error) => return Err(error),
    };
    for (index, chunk) in data.chunks(1000).enumerate() {
        fs.write(Position::new(file, index as u64 * 1000), chunk)?;
    }
    Ok(())
}

fn healthy(fs: &Fat32<RwDisk>) -> Report {
    let report = fs.check().unwrap();
    assert_eq!(report.lost_clusters, 0, "{report:?}");
    assert_eq!(
        u64::from(fs.free_clusters().unwrap()),
        u64::from(report.free_clusters),
        "the kept free count is exact"
    );
    report
}

#[test]
fn modes_follow_the_disk_and_the_clean_flag() {
    let rig = Rig::new(image());
    assert_eq!(
        Fat32::mount(rig.read_only_disk()).unwrap().mode(),
        Mode::ReadOnlyDevice
    );
    let mut read_only = Fat32::mount(rig.read_only_disk()).unwrap();
    let root = read_only.root();
    assert_eq!(read_only.create(root, "x"), Err(AxiomError::Unsupported));
    let fs = rig.mount();
    assert_eq!(fs.mode(), Mode::ReadWrite);
    assert!(fs.check().unwrap().clean, "fatfs leaves the volume clean");
    // Clear the clean flag in FAT entry 1: the next mount is read-only.
    {
        let mut image = rig.image.borrow_mut();
        let at = fs.geometry().reserved as usize * SECTOR_SIZE + 4;
        let value = u32::from_le_bytes(image[at..at + 4].try_into().unwrap()) & !CLEAN_SHUTDOWN;
        image[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut unclean = rig.mount();
    assert_eq!(unclean.mode(), Mode::ReadOnlyUnclean);
    let root = unclean.root();
    assert_eq!(unclean.mkdir(root, "x"), Err(AxiomError::Unsupported));
    // Refused before any lookup: a non-empty directory is not NotEmpty.
    assert_eq!(unclean.rmdir(root, "notes"), Err(AxiomError::Unsupported));
    assert_eq!(
        unclean.unlink(root, "missing"),
        Err(AxiomError::Unsupported)
    );
    assert_eq!(
        contents(&unclean, "hello.txt").unwrap(),
        b"hello from the data disk\n"
    );
    assert_eq!(
        rig.writes.get(),
        0,
        "nothing was written to a refused volume"
    );
}

#[test]
fn overwrite_extend_and_sync_round_trip_through_fatfs() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let hello = node(&fs, "hello.txt").unwrap();
    // 1. Overwrite in place.
    fs.write(Position::new(hello, 0), b"HELLO").unwrap();
    assert_eq!(
        contents(&fs, "hello.txt").unwrap(),
        b"HELLO from the data disk\n"
    );
    assert_eq!(fs.stat(hello).unwrap().size, 25);
    assert!(
        !fs.check().unwrap().clean,
        "unsynced changes mark the volume unclean"
    );
    // 2. Extend across many clusters.
    let tail = pattern(5000, 9);
    fs.write(Position::new(hello, 25), &tail).unwrap();
    let mut expected = b"HELLO from the data disk\n".to_vec();
    expected.extend(&tail);
    assert_eq!(contents(&fs, "hello.txt").unwrap(), expected);
    healthy(&fs);
    fs.sync().unwrap();
    let report = healthy(&fs);
    assert!(report.clean, "sync marks the volume clean");
    assert_eq!(
        rig.fatfs_read("hello.txt").unwrap(),
        expected,
        "fatfs reads the same bytes"
    );
    // A second sync with nothing new only flushes.
    let writes = rig.writes.get();
    fs.sync().unwrap();
    assert_eq!(rig.writes.get(), writes);
    // A fresh mount sees it, writable again.
    let again = rig.mount();
    assert_eq!(again.mode(), Mode::ReadWrite);
    assert_eq!(contents(&again, "hello.txt").unwrap(), expected);
}

#[test]
fn gaps_read_as_zero_even_over_old_bytes() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let big = node(&fs, "big.bin").unwrap();
    // Shrink to 100 bytes: the rest of that cluster still holds old data.
    fs.truncate(big, 100).unwrap();
    healthy(&fs);
    fs.write(Position::new(big, 3000), b"end").unwrap();
    let bytes = contents(&fs, "big.bin").unwrap();
    assert_eq!(bytes.len(), 3003);
    assert_eq!(bytes[..100], pattern(100_000, 1)[..100]);
    assert!(
        bytes[100..3000].iter().all(|&b| b == 0),
        "the gap is zeroed"
    );
    assert_eq!(&bytes[3000..], b"end");
    // Growing by truncation zeroes too.
    fs.truncate(big, 10).unwrap();
    fs.truncate(big, 600).unwrap();
    assert!(
        contents(&fs, "big.bin").unwrap()[10..]
            .iter()
            .all(|&b| b == 0)
    );
    healthy(&fs);
    fs.sync().unwrap();
    assert_eq!(
        rig.fatfs_read("big.bin").unwrap(),
        contents(&fs, "big.bin").unwrap()
    );
    // Truncating to nothing frees the whole chain.
    let free = fs.free_clusters().unwrap();
    fs.truncate(big, 0).unwrap();
    assert_eq!(fs.free_clusters().unwrap(), free + 2);
    assert_eq!(contents(&fs, "big.bin").unwrap(), b"");
    healthy(&fs);
    fs.write(Position::new(big, 0), b"again").unwrap();
    assert_eq!(contents(&fs, "big.bin").unwrap(), b"again");
    healthy(&fs);
}

#[test]
fn created_names_keep_their_case_and_get_unique_aliases() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let notes = node(&fs, "notes").unwrap();
    // 3. Create files: lowercase, upper-case 8.3, and a long name.
    put(&mut fs, "notes/hello.txt", b"hello\n").unwrap();
    put(&mut fs, "notes/UPPER.TXT", b"upper\n").unwrap();
    put(&mut fs, "notes/A Long Name With Spaces.md", b"long\n").unwrap();
    for index in 1..=12u8 {
        put(
            &mut fs,
            &format!("notes/longfilename-{index}.txt"),
            &[index],
        )
        .unwrap();
    }
    assert_eq!(
        fs.create(notes, "HELLO.TXT"),
        Err(AxiomError::AlreadyExists),
        "names ignore case"
    );
    assert_eq!(fs.create(notes, "a:b"), Err(AxiomError::InvalidPath));
    assert_eq!(fs.create(notes, "trailing."), Err(AxiomError::InvalidPath));
    let listed = names(&fs, "notes");
    assert!(
        listed.contains(&"hello.txt".into()) && listed.contains(&"UPPER.TXT".into()),
        "{listed:?}"
    );
    assert!(listed.contains(&"A Long Name With Spaces.md".into()));
    fs.sync().unwrap();
    healthy(&fs);
    // fatfs sees exactly the same names and contents.
    let host = rig.fatfs_names("notes");
    for name in [
        "todo.txt",
        "hello.txt",
        "UPPER.TXT",
        "A Long Name With Spaces.md",
        "longfilename-12.txt",
    ] {
        assert!(host.contains(&name.to_string()), "{name} in {host:?}");
    }
    assert_eq!(rig.fatfs_read("notes/hello.txt").unwrap(), b"hello\n");
    assert_eq!(rig.fatfs_read("notes/longfilename-10.txt").unwrap(), [10]);
    // Every alias is unique.
    let mut cursor = Cursor::new(rig.image.borrow().clone());
    let host_fs = fatfs::FileSystem::new(&mut cursor, FsOptions::new()).unwrap();
    let mut shorts: Vec<String> = host_fs
        .root_dir()
        .open_dir("notes")
        .unwrap()
        .iter()
        .map(|e| e.unwrap().short_file_name())
        .collect();
    let total = shorts.len();
    shorts.sort();
    shorts.dedup();
    assert_eq!(shorts.len(), total, "aliases are unique");
}

#[test]
fn directories_grow_and_unlink_frees_space() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let free = fs.free_clusters().unwrap();
    let root = fs.root();
    // 5. A directory, filled past one cluster (16 slots).
    fs.mkdir(root, "many").err(); // exists already in the fixture
    fs.mkdir(root, "grown").unwrap();
    for index in 0..30u8 {
        put(
            &mut fs,
            &format!("grown/file number {index:02}.txt"),
            &pattern(700, index),
        )
        .unwrap();
    }
    assert_eq!(names(&fs, "grown").len(), 30);
    healthy(&fs);
    // 4. Unlink everything: every cluster but the directory's comes back.
    let grown = node(&fs, "grown").unwrap();
    for index in 0..30 {
        fs.unlink(grown, &format!("file number {index:02}.txt"))
            .unwrap();
    }
    assert!(names(&fs, "grown").is_empty());
    assert_eq!(fs.unlink(grown, "missing"), Err(AxiomError::NotFound));
    // Deleting freed every slot of every name, long-name entries too.
    let at = entry_offset_rw(&fs, "grown");
    let first = {
        let image = rig.image.borrow();
        first_cluster(&image, at)
    };
    let sector = byte_offset(fs.geometry().cluster_sector(first));
    for slot in rig.image.borrow()[sector..sector + SECTOR_SIZE].chunks(32) {
        assert!(
            matches!(slot[0], 0 | 0xe5 | b'.'),
            "a live slot is left: {slot:?}"
        );
    }
    fs.rmdir(root, "grown").unwrap();
    assert_eq!(fs.free_clusters().unwrap(), free, "every cluster came back");
    healthy(&fs);
    fs.sync().unwrap();
    assert!(!rig.fatfs_names("").contains(&"grown".into()));
}

#[test]
fn nested_directories_and_removal_rules() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let root = fs.root();
    fs.mkdir(root, "a").unwrap();
    let a = node(&fs, "a").unwrap();
    fs.mkdir(a, "b").unwrap();
    put(&mut fs, "a/b/leaf.txt", b"leaf").unwrap();
    healthy(&fs); // checks `.` and `..` of both
    assert_eq!(fs.rmdir(root, "a"), Err(AxiomError::NotEmpty));
    assert_eq!(fs.rmdir(a, "b"), Err(AxiomError::NotEmpty));
    assert_eq!(fs.unlink(root, "a"), Err(AxiomError::IsDirectory));
    assert_eq!(fs.rmdir(root, "hello.txt"), Err(AxiomError::NotDirectory));
    assert_eq!(fs.mkdir(root, "A"), Err(AxiomError::AlreadyExists));
    // Open nodes cannot be removed or renamed.
    let leaf = node(&fs, "a/b/leaf.txt").unwrap();
    let b = node(&fs, "a/b").unwrap();
    fs.open(leaf).unwrap();
    assert_eq!(fs.unlink(b, "leaf.txt"), Err(AxiomError::Busy));
    assert_eq!(
        fs.rename(EntryName::new(b, "leaf.txt"), EntryName::new(b, "other")),
        Err(AxiomError::Busy)
    );
    fs.close(leaf);
    fs.unlink(b, "leaf.txt").unwrap();
    fs.open(b).unwrap();
    assert_eq!(fs.rmdir(a, "b"), Err(AxiomError::Busy));
    fs.close(b);
    fs.rmdir(a, "b").unwrap();
    fs.rmdir(root, "a").unwrap();
    healthy(&fs);
}

#[test]
fn renames_move_replace_and_refuse_cycles() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let root = fs.root();
    let free = fs.free_clusters().unwrap();
    put(&mut fs, "draft.txt", b"new contents").unwrap();
    put(&mut fs, "target.txt", &pattern(3000, 5)).unwrap();
    // Replace: the target gets the new contents; its old clusters are freed.
    fs.rename(
        EntryName::new(root, "draft.txt"),
        EntryName::new(root, "target.txt"),
    )
    .unwrap();
    assert_eq!(contents(&fs, "target.txt").unwrap(), b"new contents");
    assert_eq!(node(&fs, "draft.txt"), Err(AxiomError::NotFound));
    healthy(&fs);
    assert_eq!(fs.free_clusters().unwrap(), free - 1);
    // Move across directories, and change only the case.
    let notes = node(&fs, "notes").unwrap();
    fs.rename(
        EntryName::new(root, "target.txt"),
        EntryName::new(notes, "moved.txt"),
    )
    .unwrap();
    fs.rename(
        EntryName::new(notes, "moved.txt"),
        EntryName::new(notes, "MOVED.txt"),
    )
    .unwrap();
    assert!(names(&fs, "notes").contains(&"MOVED.txt".into()));
    assert_eq!(contents(&fs, "notes/moved.txt").unwrap(), b"new contents");
    fs.rename(
        EntryName::new(notes, "MOVED.txt"),
        EntryName::new(notes, "MOVED.txt"),
    )
    .unwrap(); // no-op
    // Directories move, updating `..`, but never beneath themselves.
    fs.mkdir(root, "outer").unwrap();
    let outer = node(&fs, "outer").unwrap();
    fs.mkdir(outer, "inner").unwrap();
    let inner = node(&fs, "outer/inner").unwrap();
    assert_eq!(
        fs.rename(EntryName::new(root, "outer"), EntryName::new(inner, "loop")),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(
        fs.rename(EntryName::new(root, "outer"), EntryName::new(outer, "self")),
        Err(AxiomError::InvalidArgument)
    );
    fs.rename(
        EntryName::new(outer, "inner"),
        EntryName::new(notes, "inner"),
    )
    .unwrap();
    healthy(&fs); // `..` of the moved directory now points at notes
    // `fatfs` writes long-name entries before `.` and `..`: still found.
    fs.rename(EntryName::new(root, "docs"), EntryName::new(notes, "docs"))
        .unwrap();
    healthy(&fs);
    let docs = names(&fs, "notes/docs");
    assert!(!docs.is_empty(), "{docs:?}");
    // Type conflicts.
    assert_eq!(
        fs.rename(
            EntryName::new(root, "hello.txt"),
            EntryName::new(root, "notes")
        ),
        Err(AxiomError::IsDirectory)
    );
    assert_eq!(
        fs.rename(
            EntryName::new(root, "outer"),
            EntryName::new(root, "hello.txt")
        ),
        Err(AxiomError::AlreadyExists)
    );
    assert_eq!(
        fs.rename(EntryName::new(root, "missing"), EntryName::new(root, "x")),
        Err(AxiomError::NotFound)
    );
    fs.sync().unwrap();
    assert_eq!(rig.fatfs_read("notes/MOVED.txt").unwrap(), b"new contents");
    assert!(rig.fatfs_names("notes").contains(&"inner".into()));
    assert_eq!(rig.fatfs_names("notes/docs"), docs);
}

/// The fixture with a filler file leaving `free` clusters.
fn nearly_full(free: u32) -> Vec<u8> {
    let rig = Rig::new(image());
    let fs = rig.mount();
    let available = fs.free_clusters().unwrap();
    drop(fs);
    let mut cursor = Cursor::new(rig.image.borrow().clone());
    {
        let host = fatfs::FileSystem::new(&mut cursor, FsOptions::new()).unwrap();
        let mut filler = host.root_dir().create_file("filler.bin").unwrap();
        let bytes = vec![0x5au8; usize::try_from(available - free).unwrap() * 512];
        filler.write_all(&bytes).unwrap();
    }
    cursor.into_inner()
}

#[test]
fn growth_runs_out_of_space_after_staging_and_cancels() {
    let rig = Rig::new(nearly_full(2));
    let mut fs = rig.mount();
    let file = node(&fs, "hello.txt").unwrap();
    let before = contents(&fs, "hello.txt").unwrap();
    fs.open(file).unwrap();

    let Resize::Growing(mut growth) = fs.begin_resize(file, 2048).unwrap() else {
        panic!("expected growth")
    };
    for _ in 0..300 {
        assert!(matches!(fs.grow_step(&mut growth), Ok(GrowthStep::More)));
        if fs.dirty() {
            break;
        }
    }
    assert!(fs.dirty(), "one cluster was staged");
    fs.sync().unwrap();
    let crashed = rig.mount();
    assert_eq!(crashed.mode(), Mode::ReadOnlyUnclean);
    assert_eq!(crashed.check().unwrap().lost_clusters, 1);
    assert_eq!(contents(&crashed, "hello.txt").unwrap(), before);

    loop {
        match fs.grow_step(&mut growth) {
            Ok(GrowthStep::More) => {}
            Err(AxiomError::NoSpace) => break,
            _ => panic!("the growth could not fit"),
        }
    }
    while fs.cancel_growth(&mut growth).unwrap() == GrowthStep::More {}
    assert_eq!(contents(&fs, "hello.txt").unwrap(), before);
    assert_eq!(fs.free_clusters().unwrap(), 2);
    assert!(healthy(&fs).clean);
}

#[test]
fn deferred_sync_marks_clean_after_either_last_growth_outcome() {
    for finish_last in [false, true] {
        let rig = Rig::new(image());
        let mut fs = rig.mount();
        put(&mut fs, "first.bin", b"old").unwrap();
        put(&mut fs, "last.bin", b"old").unwrap();
        let files = ["first.bin", "last.bin"].map(|name| node(&fs, name).unwrap());
        for file in files {
            fs.open(file).unwrap();
        }

        let Resize::Growing(mut first) = fs.begin_resize(files[0], 1024).unwrap() else {
            panic!("expected growth")
        };
        let Resize::Growing(mut last) = fs.begin_resize(files[1], 1024).unwrap() else {
            panic!("expected growth")
        };
        for growth in [&mut first, &mut last] {
            assert!(fs.grow_step(growth).unwrap() == GrowthStep::More);
            assert!(fs.grow_step(growth).unwrap() == GrowthStep::More);
        }
        fs.sync().unwrap();
        assert!(!fs.check().unwrap().clean);

        while fs.grow_step(&mut first).unwrap() == GrowthStep::More {}
        assert!(!fs.check().unwrap().clean, "one detached chain remains");
        if finish_last {
            while fs.grow_step(&mut last).unwrap() == GrowthStep::More {}
        } else {
            while fs.cancel_growth(&mut last).unwrap() == GrowthStep::More {}
        }
        assert!(healthy(&fs).clean);
        assert_eq!(rig.mount().mode(), Mode::ReadWrite);
    }
}

#[test]
fn a_later_unsynced_write_invalidates_a_deferred_clean_flag() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let file = node(&fs, "hello.txt").unwrap();
    fs.open(file).unwrap();
    let Resize::Growing(mut growth) = fs.begin_resize(file, 1024).unwrap() else {
        panic!("expected growth")
    };
    assert!(fs.grow_step(&mut growth).unwrap() == GrowthStep::More);
    assert!(fs.grow_step(&mut growth).unwrap() == GrowthStep::More);
    fs.sync().unwrap();
    fs.write(Position::new(file, 0), b"new").unwrap();

    while fs.cancel_growth(&mut growth).unwrap() == GrowthStep::More {}
    assert!(!healthy(&fs).clean);
    fs.sync().unwrap();
    assert!(healthy(&fs).clean);
}

#[test]
fn staged_growth_clears_bytes_left_in_the_old_tail() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    put(&mut fs, "tail.bin", &[0x5a; 490]).unwrap();
    let file = node(&fs, "tail.bin").unwrap();
    fs.open(file).unwrap();
    fs.truncate(file, 3).unwrap();
    fs.sync().unwrap();
    let Resize::Growing(mut growth) = fs.begin_resize(file, 900).unwrap() else {
        panic!("expected growth")
    };

    while fs.grow_step(&mut growth).unwrap() == GrowthStep::More {}
    let mut expected = vec![0; 900];
    expected[..3].fill(0x5a);
    assert_eq!(contents(&fs, "tail.bin").unwrap(), expected);
    assert!(healthy(&fs).clean);
}

#[test]
fn staged_growth_restarts_after_another_description_changes_its_file() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let file = node(&fs, "hello.txt").unwrap();
    fs.open(file).unwrap();
    let Resize::Growing(mut growth) = fs.begin_resize(file, 8192).unwrap() else {
        panic!("expected growth")
    };
    assert!(matches!(fs.grow_step(&mut growth), Ok(GrowthStep::More)));
    assert!(matches!(fs.grow_step(&mut growth), Ok(GrowthStep::More)));

    fs.truncate(file, 0).unwrap();
    fs.write(Position::new(file, 0), b"new").unwrap();
    assert!(matches!(fs.grow_step(&mut growth), Ok(GrowthStep::Restart)));
    while fs.cancel_growth(&mut growth).unwrap() == GrowthStep::More {}
    assert_eq!(contents(&fs, "hello.txt").unwrap(), b"new");

    let Resize::Growing(mut growth) = fs.begin_resize(file, 8192).unwrap() else {
        panic!("expected growth")
    };
    while fs.grow_step(&mut growth).unwrap() == GrowthStep::More {}
    fs.sync().unwrap();
    let mut expected = vec![0; 8192];
    expected[..3].copy_from_slice(b"new");
    assert_eq!(contents(&fs, "hello.txt").unwrap(), expected);
    assert!(healthy(&fs).clean);
}

#[test]
fn a_full_disk_refuses_without_changing_anything() {
    let rig = Rig::new(nearly_full(8));
    let mut fs = rig.mount();
    assert_eq!(fs.free_clusters().unwrap(), 8);
    put(&mut fs, "small.bin", &pattern(2000, 3)).unwrap(); // 4 clusters
    let small = node(&fs, "small.bin").unwrap();
    // 5 more clusters needed, 4 free: refused, and nothing changed.
    assert_eq!(
        fs.write(Position::new(small, 2000), &pattern(2400, 4)),
        Err(AxiomError::NoSpace)
    );
    assert_eq!(contents(&fs, "small.bin").unwrap(), pattern(2000, 3));
    assert_eq!(fs.free_clusters().unwrap(), 4);
    assert_eq!(fs.truncate(small, 10_000), Err(AxiomError::NoSpace));
    healthy(&fs);
    // Exactly what is left still fits.
    fs.write(Position::new(small, 2000), &pattern(2048, 6))
        .unwrap();
    assert_eq!(fs.free_clusters().unwrap(), 0);
    let root = fs.root();
    assert_eq!(fs.mkdir(root, "nospace"), Err(AxiomError::NoSpace));
    healthy(&fs);
    // Deleting gives the space back.
    fs.unlink(root, "small.bin").unwrap();
    assert_eq!(fs.free_clusters().unwrap(), 8);
    fs.sync().unwrap();
    assert!(healthy(&fs).clean);
}

#[test]
fn a_failed_write_degrades_and_the_next_mount_is_read_only() {
    let rig = Rig::new(image());
    let mut disk = rig.disk();
    // Allow the clean-flag update, then fail.
    disk.fail_writes_after = Some(3);
    let mut fs = Fat32::mount(disk).unwrap();
    let hello = node(&fs, "hello.txt").unwrap();
    assert_eq!(
        fs.write(Position::new(hello, 0), &pattern(4000, 1)),
        Err(AxiomError::Io)
    );
    assert!(fs.degraded());
    let root = fs.root();
    assert_eq!(
        fs.create(root, "after.txt"),
        Err(AxiomError::Io),
        "writes stay refused"
    );
    assert_eq!(
        fs.sync(),
        Err(AxiomError::Io),
        "never marked clean after a failure"
    );
    // Reads still work, and a fresh mount is read-only (unclean).
    assert!(contents(&fs, "notes/todo.txt").is_ok());
    let again = Fat32::mount(rig.disk()).unwrap();
    assert_eq!(again.mode(), Mode::ReadOnlyUnclean);
    assert!(contents(&again, "notes/todo.txt").is_ok());
}

#[test]
fn a_failed_flush_degrades() {
    let rig = Rig::new(image());
    let mut disk = rig.disk();
    disk.fail_flush = true;
    let mut fs = Fat32::mount(disk).unwrap();
    let hello = node(&fs, "hello.txt").unwrap();
    // `begin` flushes the unclean mark first: that flush fails.
    assert_eq!(fs.write(Position::new(hello, 0), b"x"), Err(AxiomError::Io));
    assert!(fs.degraded());
    assert_eq!(fs.sync(), Err(AxiomError::Io));
}

#[test]
fn corrupt_chains_are_refused_not_repaired() {
    let rig = Rig::new(image());
    let fs = rig.mount();
    let entry = entry_offset_rw(&fs, "big.bin");
    let first = first_cluster(&rig.image.borrow(), entry);
    let fat = fs.geometry().reserved as usize * SECTOR_SIZE + (first as usize + 9) * 4;
    drop(fs);
    rig.image.borrow_mut()[fat..fat + 4].copy_from_slice(&0u32.to_le_bytes());
    let mut fs = rig.mount();
    let free = fs.free_clusters().unwrap();
    let root = fs.root();
    let big = node(&fs, "big.bin").unwrap();
    assert_eq!(
        fs.write(Position::new(big, 0), b"x"),
        Err(AxiomError::Corrupted)
    );
    assert_eq!(fs.truncate(big, 1), Err(AxiomError::Corrupted));
    assert_eq!(fs.unlink(root, "big.bin"), Err(AxiomError::Corrupted));
    assert_eq!(fs.free_clusters().unwrap(), free, "nothing was freed");
    assert!(matches!(fs.check(), Err(CheckError::Corrupted(_))));
}

fn entry_offset_rw(fs: &Fat32<RwDisk>, path: &str) -> usize {
    let raw = node(fs, path).unwrap().to_raw();
    (raw >> 4) as usize * SECTOR_SIZE + (raw & 0xf) as usize * 32
}

#[test]
fn random_operations_match_a_model() {
    // A deterministic random sequence of creates, writes, truncates, and
    // unlinks, compared with an in-memory model after every step.
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let root = fs.root();
    fs.mkdir(root, "fuzz").unwrap();
    let dir = node(&fs, "fuzz").unwrap();
    let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut seed = 0x9e37_79b9u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for step in 0..300u32 {
        let name = format!("f{}.dat", next() % 12);
        match next() % 4 {
            0 if !model.contains_key(&name) => {
                fs.create(dir, &name).unwrap();
                model.insert(name, Vec::new());
            }
            1 if model.contains_key(&name) => {
                let file = fs.lookup(dir, &name).unwrap();
                let offset = (next() % 3000) as usize;
                let data = pattern((next() % 1500) as usize + 1, step.to_le_bytes()[0]);
                fs.write(Position::new(file, offset as u64), &data).unwrap();
                let bytes = model.get_mut(&name).unwrap();
                if bytes.len() < offset + data.len() {
                    bytes.resize(offset + data.len(), 0);
                }
                bytes[offset..offset + data.len()].copy_from_slice(&data);
            }
            2 if model.contains_key(&name) => {
                let file = fs.lookup(dir, &name).unwrap();
                let size = (next() % 4000) as usize;
                fs.truncate(file, size as u64).unwrap();
                model.get_mut(&name).unwrap().resize(size, 0);
            }
            3 if model.contains_key(&name) => {
                fs.unlink(dir, &name).unwrap();
                model.remove(&name);
            }
            _ => continue,
        }
        for (name, bytes) in &model {
            assert_eq!(
                &contents(&fs, &format!("fuzz/{name}")).unwrap(),
                bytes,
                "step {step}: {name}"
            );
        }
        if step % 25 == 0 {
            healthy(&fs);
        }
    }
    healthy(&fs);
    fs.sync().unwrap();
    for (name, bytes) in &model {
        assert_eq!(
            &rig.fatfs_read(&format!("fuzz/{name}")).unwrap(),
            bytes,
            "fatfs: {name}"
        );
    }
}

#[test]
fn a_read_failure_degrades_only_after_the_operation_changed_something() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let hello = node(&fs, "hello.txt").unwrap();
    fs.write(Position::new(hello, 0), b"H").unwrap(); // the volume is marked unclean now
    // Before any change: reading big.bin's chain fails, nothing is written.
    let big = node(&fs, "big.bin").unwrap();
    rig.fail_reads_from.set(Some(rig.writes.get()));
    assert_eq!(
        fs.write(Position::new(big, 90_000), b"x"),
        Err(AxiomError::Io)
    );
    assert!(
        !fs.degraded(),
        "a failure before any change leaves it usable"
    );
    rig.fail_reads_from.set(None);
    fs.write(Position::new(big, 90_000), b"x").unwrap();
    // After a change: extending by 300 clusters reads FAT sectors beyond
    // the first one it wrote.
    let writes = rig.writes.get();
    rig.fail_reads_from.set(Some(writes + 1));
    assert_eq!(
        fs.write(Position::new(hello, 200_000), b"x"),
        Err(AxiomError::Io)
    );
    assert!(rig.writes.get() > writes, "it changed something first");
    assert!(fs.degraded(), "a half-done operation degrades the volume");
    rig.fail_reads_from.set(None);
    assert_eq!(fs.write(Position::new(hello, 0), b"h"), Err(AxiomError::Io));
    assert_eq!(fs.sync(), Err(AxiomError::Io));
    assert_eq!(rig.mount().mode(), Mode::ReadOnlyUnclean);
}

#[test]
fn a_read_failure_in_sync_degrades() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let hello = node(&fs, "hello.txt").unwrap();
    fs.write(Position::new(hello, 0), b"H").unwrap();
    // The check reads the whole FAT, so its first sector leaves the cache.
    healthy(&fs);

    rig.fail_reads_from.set(Some(0));
    assert_eq!(fs.sync(), Err(AxiomError::Io));
    rig.fail_reads_from.set(None);
    assert!(fs.degraded());
    assert_eq!(fs.sync(), Err(AxiomError::Io), "never marked clean");
    assert_eq!(rig.mount().mode(), Mode::ReadOnlyUnclean);
}

#[test]
fn a_directory_that_cannot_give_its_cluster_back_degrades() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let root = fs.root();
    // A directory with more sectors than the cache, and no slot left.
    fs.mkdir(root, "wide").unwrap();
    let wide = node(&fs, "wide").unwrap();
    for index in 0..14 + 16 * CACHE_SECTORS {
        fs.create(wide, &format!("F{index:03}.TXT")).unwrap();
    }
    fs.create(root, "fill.bin").unwrap();
    let fill = node(&fs, "fill.bin").unwrap();
    let left = u64::from(fs.free_clusters().unwrap()) - 1;
    fs.truncate(fill, left * fs.geometry.cluster_bytes())
        .unwrap();
    assert_eq!(fs.free_clusters().unwrap(), 1);

    // `mkdir` writes both FAT copies once, and then reads the FAT only to give the
    // cluster back.
    rig.fail_reads_from.set(Some(rig.writes.get() + 2));
    rig.fail_reads_below.set(u64::from(fs.geometry.data_start));
    assert_eq!(fs.mkdir(wide, "nospace"), Err(AxiomError::NoSpace));
    assert!(fs.degraded(), "a cluster is lost");
}

#[test]
fn rename_grows_destination_directory_and_cleans_source_lfn() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let root = fs.root();

    // A fresh directory starts with one cluster (16 slots: `.`, `..`, and 14 free).
    fs.mkdir(root, "full-dir").unwrap();
    let full_dir = node(&fs, "full-dir").unwrap();
    for index in 0..14u8 {
        let name = format!("F{index:02}.TXT");
        fs.create(full_dir, &name).unwrap();
    }

    // Put a long-named file in a separate directory so its LFN slots can be verified removed.
    fs.mkdir(root, "src-dir").unwrap();
    let src_dir = node(&fs, "src-dir").unwrap();
    put(
        &mut fs,
        "src-dir/a long source file name.txt",
        b"moved data",
    )
    .unwrap();

    let free_before = fs.free_clusters().unwrap();
    fs.rename(
        EntryName::new(src_dir, "a long source file name.txt"),
        EntryName::new(full_dir, "a long destination file name.txt"),
    )
    .unwrap();

    assert_eq!(
        fs.free_clusters().unwrap(),
        free_before - 1,
        "renaming into a full directory allocates one new directory cluster"
    );
    assert_eq!(
        contents(&fs, "full-dir/a long destination file name.txt").unwrap(),
        b"moved data"
    );
    assert_eq!(
        node(&fs, "src-dir/a long source file name.txt"),
        Err(AxiomError::NotFound)
    );

    // Every slot of the source entry (short and long-name) was marked deleted.
    let at = entry_offset_rw(&fs, "src-dir");
    let first = {
        let image = rig.image.borrow();
        first_cluster(&image, at)
    };
    let sector = byte_offset(fs.geometry().cluster_sector(first));
    for slot in rig.image.borrow()[sector..sector + SECTOR_SIZE].chunks(32) {
        assert!(
            matches!(slot[0], 0 | 0xe5 | b'.'),
            "a live slot is left after rename: {slot:?}"
        );
    }

    healthy(&fs);
    fs.sync().unwrap();
    assert_eq!(
        rig.fatfs_read("full-dir/a long destination file name.txt")
            .unwrap(),
        b"moved data"
    );
    assert!(rig.fatfs_names("src-dir").is_empty());

    // When no free cluster remains, renaming into a full directory fails with NoSpace
    // and leaves the source intact.
    let tight = Rig::new(nearly_full(1));
    let mut fs = tight.mount();
    let root = fs.root();
    fs.mkdir(root, "tight").unwrap(); // takes the only free cluster
    assert_eq!(fs.free_clusters().unwrap(), 0);
    let tight_dir = node(&fs, "tight").unwrap();
    for index in 0..14u8 {
        fs.create(tight_dir, &format!("T{index:02}.TXT")).unwrap();
    }
    assert_eq!(
        fs.rename(
            EntryName::new(root, "hello.txt"),
            EntryName::new(tight_dir, "a long target name.txt"),
        ),
        Err(AxiomError::NoSpace)
    );
    assert_eq!(
        contents(&fs, "hello.txt").unwrap(),
        b"hello from the data disk\n"
    );
    healthy(&fs);
}

#[test]
fn new_entries_are_checked_before_anything_is_written() {
    let rig = Rig::new(image());
    let mut fs = rig.mount();
    let root = fs.root();

    let longest = "n".repeat(64);
    let created = fs.create(root, &longest).unwrap();
    assert_eq!(fs.lookup(root, &longest), Ok(created));

    let writes = rig.writes.get();
    let hello = EntryName::new(root, "hello.txt");
    assert_eq!(fs.mkdir(root, "a:b"), Err(AxiomError::InvalidPath));
    assert_eq!(
        fs.rename(hello, EntryName::new(root, "a:b")),
        Err(AxiomError::InvalidPath)
    );
    assert_eq!(fs.rename(hello, hello), Ok(()));
    assert_eq!(rig.writes.get(), writes, "a refused or empty change writes");

    // The one free slot between two live ones is too small for a long name.
    fs.mkdir(root, "gaps").unwrap();
    let gaps = node(&fs, "gaps").unwrap();
    for name in ["A", "B", "C"] {
        fs.create(gaps, name).unwrap();
    }
    fs.unlink(gaps, "B").unwrap();
    fs.create(gaps, "a long name.txt").unwrap();
    assert_eq!(names(&fs, "gaps"), ["A", "C", "a long name.txt"]);

    healthy(&fs);
}

#[test]
fn mkdir_does_not_add_to_a_directory_that_it_cut_off() {
    let rig = Rig::new(nearly_full(2));
    let mut fs = rig.mount();
    fs.mkdir(fs.root(), "above").unwrap();
    let above = node(&fs, "above").unwrap();
    fs.mkdir(above, "below").unwrap();
    fs.sync().unwrap();

    // The FAT is damaged: the only free cluster is the one of `above`.
    let entry = entry_offset_rw(&fs, "above");
    let cluster = first_cluster(&rig.image.borrow(), entry);
    let at = byte_offset(fs.geometry().fat_start.into()) + cluster as usize * 4;
    set_u32(&mut rig.image.borrow_mut(), at, 0);

    let mut fs = rig.mount();
    let below = node(&fs, "above/below").unwrap();
    assert_eq!(fs.mkdir(below, "new"), Err(AxiomError::Corrupted));
    assert!(fs.degraded(), "the damage is never marked clean");
}
