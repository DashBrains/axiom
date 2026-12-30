//! What a volume that is mounted for writing takes from the heap. It takes all of
//! it at the mount, so no later call can fail for lack of memory. ADR 0058 has the
//! numbers.

#![expect(unsafe_code, reason = "an allocator that counts")]
#![expect(
    clippy::too_many_arguments,
    reason = "`global_allocator` makes a function with four"
)]

#[path = "support/sparse.rs"]
mod sparse;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use ext4::{
    Answer, BlockRead, BlockWrite, Create, DeviceError, DirStep, Handle, Kind, Link, Lookup,
    NewNode, OpenStep, Opening, Persistence, Progress, Question, ReadFrom, Remove, Rename, Reserve,
    ScanId, SetMetadata, SetSize, SyncScope, Timestamp, Unmounted, Usage, WritableVolume, WriteAt,
    WriteStep,
};
use sparse::fixture;

struct Counting;

// Of this thread alone. The test harness has another one, which allocates too.
thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static MOST: Cell<isize> = const { Cell::new(0) };
    static CALLS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: `System` does the work, and gets each layout and pointer unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.set(CALLS.get() + 1);
        LIVE.set(LIVE.get() + layout.size().cast_signed());
        MOST.set(MOST.get().max(LIVE.get()));
        // SAFETY: the caller keeps the rules of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.set(LIVE.get() - layout.size().cast_signed());
        // SAFETY: the pointer came from `System` with this layout.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The test keeps a second handle, for a mount after a crash.
#[derive(Clone)]
struct Disk(Rc<RefCell<Vec<u8>>>);

#[cfg(test)]
impl BlockRead for Disk {
    fn size(&self) -> u64 {
        self.0.borrow().len() as u64
    }

    fn read(&mut self, offset: u64, output: &mut [u8]) -> Result<(), DeviceError> {
        let start = usize::try_from(offset).unwrap();
        output.copy_from_slice(&self.0.borrow()[start..start + output.len()]);

        Ok(())
    }
}

#[cfg(test)]
impl BlockWrite for Disk {
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DeviceError> {
        let start = usize::try_from(offset).unwrap();
        self.0.borrow_mut()[start..start + data.len()].copy_from_slice(data);

        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }

    fn writes_lost(&self) -> bool {
        false
    }

    fn persistence(&self) -> Persistence {
        Persistence::Flush
    }
}

const MIB: usize = 1024 * 1024;
const NOW: Timestamp = Timestamp {
    seconds: 1_800_000_000,
    nanoseconds: 0,
};

/// A target that needs a block of its own.
const LONG: [u8; 200] = [b't'; 200];

/// The heap that a mount took, and the most that it had while it opened.
struct Memory {
    held: usize,
    most: usize,
}

#[cfg(test)]
fn measure(disk: &Disk) -> (WritableVolume<Disk>, Memory) {
    let disk = disk.clone();
    let before = LIVE.get();
    MOST.set(before);
    let volume = mount(disk);

    let memory = Memory {
        held: (LIVE.get() - before).cast_unsigned(),
        most: (MOST.get() - before).cast_unsigned(),
    };
    (volume, memory)
}

#[cfg(test)]
fn mount(disk: Disk) -> WritableVolume<Disk> {
    let mut opening = Opening::new(disk, NOW, [9; 12]).unwrap();
    loop {
        match opening.step().unwrap() {
            OpenStep::More(next) => opening = next,
            OpenStep::Ready(volume) => return volume,
        }
    }
}

/// Asks until the volume has the answer.
#[cfg(test)]
fn scan(volume: &mut WritableVolume<Disk>, question: Question<'_>) -> (ScanId, Answer) {
    let scan = volume.scan(question).unwrap();
    loop {
        let answer = volume.continue_scan(scan).unwrap();
        if answer != Answer::More {
            return (scan, answer);
        }
    }
}

/// Finds a name. The caller must use the scan or end it.
#[cfg(test)]
fn find(
    volume: &mut WritableVolume<Disk>,
    (directory, name): (Handle, &str),
) -> (ScanId, Option<Handle>) {
    let name = name.as_bytes();
    match scan(volume, Question::Find { directory, name }) {
        (scan, Answer::Found { file, .. }) => (scan, Some(file)),
        (scan, Answer::Missing | Answer::MissingInIndex) => (scan, None),
        (_, answer) => panic!("{answer:?}"),
    }
}

#[cfg(test)]
fn open(volume: &mut WritableVolume<Disk>, name: &str) -> Option<Handle> {
    let root = volume.root();
    let (scan, file) = find(volume, (root, name));
    volume.end_scan(scan).unwrap();

    file
}

#[cfg(test)]
fn create(volume: &mut WritableVolume<Disk>, place: (Handle, &str), node: NewNode<'_>) -> Handle {
    let (scan, _) = find(volume, place);

    volume
        .create(Create {
            scan,
            node,
            mode: 0o755,
            uid: 0,
            gid: 0,
            reserve: Reserve::Keep,
            now: NOW,
        })
        .unwrap()
}

#[cfg(test)]
fn link(volume: &mut WritableVolume<Disk>, file: Handle, place: (Handle, &str)) {
    let (scan, _) = find(volume, place);
    volume
        .link(Link {
            scan,
            file,
            reserve: Reserve::Keep,
            now: NOW,
        })
        .unwrap();
}

/// Removes a name, and the file with its last name.
#[cfg(test)]
fn remove(volume: &mut WritableVolume<Disk>, place: (Handle, &str)) {
    let (from, file) = find(volume, place);
    let empty = empty(volume, file.unwrap());
    let gone = volume
        .remove(Remove {
            scan: from,
            empty,
            usage: Usage::Unused,
            now: NOW,
        })
        .unwrap();
    release(volume, gone);
}

/// The scan that a directory without names needs.
#[cfg(test)]
fn empty(volume: &mut WritableVolume<Disk>, directory: Handle) -> Option<ScanId> {
    if volume.inode(directory).unwrap().metadata().kind != Kind::Directory {
        return None;
    }
    let (scan, answer) = scan(volume, Question::Empty { directory });
    assert_eq!(answer, Answer::Empty);

    Some(scan)
}

#[cfg(test)]
fn release(volume: &mut WritableVolume<Disk>, gone: Option<Handle>) {
    if let Some(gone) = gone {
        while volume.release(gone, NOW).unwrap() == Progress::More {}
    }
}

/// Fills a file, cuts it in the middle of a block, and makes it longer.
#[cfg(test)]
fn write(volume: &mut WritableVolume<Disk>, file: Handle, data: &[u8]) {
    let mut offset = 0;
    while offset < data.len() {
        let step = volume.write(WriteAt {
            file,
            offset: offset as u64,
            data: &data[offset..],
            reserve: Reserve::Keep,
            now: NOW,
        });
        let Ok(WriteStep::Written(count)) = step else {
            panic!("{step:?}");
        };
        offset += count;
        volume.sync(SyncScope::All, NOW).unwrap();
    }

    for size in [data.len() / 2 + 1, data.len() * 2] {
        let change = SetSize {
            file,
            size: size as u64,
            now: NOW,
        };
        while volume.set_size(change).unwrap() == Progress::More {}
    }
}

/// Moves a directory into another one, over an empty one there.
#[cfg(test)]
fn replace(volume: &mut WritableVolume<Disk>) {
    let root = volume.root();
    let parent = create(volume, (root, "new-parent"), NewNode::Directory);
    let moved = create(volume, (root, "new-moved"), NewNode::Directory);
    let old = create(volume, (parent, "inner"), NewNode::Directory);

    let (from, _) = find(volume, (root, "new-moved"));
    let (to, _) = find(volume, (parent, "inner"));
    let question = Question::Ancestry {
        moved,
        target: parent,
    };
    let (ancestry, answer) = scan(volume, question);
    assert_eq!(answer, Answer::Apart);
    let empty = empty(volume, old);
    let gone = volume
        .rename(Rename {
            from,
            to,
            empty,
            ancestry: Some(ancestry),
            usage: Usage::Unused,
            reserve: Reserve::Keep,
            now: NOW,
        })
        .unwrap();
    assert_eq!(gone, Some(old));
    release(volume, gone);

    remove(volume, (parent, "inner"));
    remove(volume, (root, "new-parent"));
}

/// Calls each function that only reads.
#[cfg(test)]
fn look(volume: &mut WritableVolume<Disk>) {
    let mut bytes = [0; 4096];
    let root = volume.root();
    let start = volume.inode(root).unwrap().dir_position(0);
    let mut from = start;
    while let DirStep::Entry { next, .. } | DirStep::More(next) =
        volume.read_dir(root, from).unwrap()
    {
        from = next;
    }
    let found = volume.lookup((root, b"new-file"), start).unwrap();
    assert!(!matches!(found, Lookup::NotFound));

    let file = open(volume, "new-file").unwrap();
    assert_eq!(volume.handle(file.id().number), Ok(file));
    let attributes = volume.inode(file).unwrap().attributes();
    volume.attribute((file, attributes), &mut bytes).unwrap();
    let place = ReadFrom { file, offset: 1 };
    assert_eq!(volume.read(place, &mut bytes), Ok(bytes.len()));
    let long = open(volume, "new-long").unwrap();
    assert_eq!(volume.read_link(long, &mut bytes), Ok(LONG.len()));
    let _counts = (volume.stats(), volume.waiting());
}

/// Calls every function of a mounted volume but [`WritableVolume::unmount`]. The
/// volume has the same names after it.
#[cfg(test)]
fn work(volume: &mut WritableVolume<Disk>, data: &[u8]) {
    let root = volume.root();
    let file = create(volume, (root, "new-file"), NewNode::File);
    write(volume, file, data);
    volume
        .set_metadata(SetMetadata {
            file,
            mode: Some(0o600),
            uid: Some(1),
            gid: Some(1),
            accessed: Some(NOW),
            modified: None,
            now: NOW,
        })
        .unwrap();
    link(volume, file, (root, "new-link"));
    create(volume, (root, "new-long"), NewNode::Symlink(&LONG));
    create(volume, (root, "new-short"), NewNode::Symlink(b"target"));
    look(volume);

    replace(volume);
    for name in ["new-file", "new-link", "new-long", "new-short"] {
        remove(volume, (root, name));
    }
    volume.sync(SyncScope::All, NOW).unwrap();
}

#[cfg(test)]
fn check(name: &str, limit: usize) {
    let sparse = fixture(name);
    let (size, _, _) = sparse.counts();
    let mut bytes = vec![0; usize::try_from(size).unwrap()];
    sparse.read_at(0, &mut bytes).unwrap();
    let disk = Disk(Rc::new(RefCell::new(bytes)));
    let data = vec![7; MIB];

    let (mut volume, clean) = measure(&disk);
    let root = volume.root();
    // Each of these has a block of its own, so the log gets many images.
    for index in 0..150 {
        let name = format!("d{index}");
        create(&mut volume, (root, &name), NewNode::Directory);
    }
    volume.sync(SyncScope::All, NOW).unwrap();
    let copy = Disk(Rc::new(RefCell::new(disk.0.borrow().clone())));
    let (_volume, recovered) = measure(&copy);

    let calls = CALLS.get();
    if let Some(indexed) = open(&mut volume, "index") {
        volume.drop_index(indexed, NOW).unwrap();
    }
    for _ in 0..20 {
        work(&mut volume, &data);
    }
    assert!(matches!(volume.unmount(NOW), Ok(Unmounted::Clean(_))));
    let later = CALLS.get() - calls;

    println!(
        "{name}: {} KiB, and {} KiB during a recovery",
        clean.held / 1024,
        recovered.most / 1024
    );
    assert_eq!(later, 0, "allocations after the mount");
    assert!(clean.held <= limit && clean.most <= limit);
    assert!(recovered.held <= limit);
    assert!((clean.most + 100 * 1024..=limit + MIB).contains(&recovered.most));
}

#[test]
fn a_volume_takes_its_memory_at_the_mount() {
    check("noble-4k", 1400 * 1024);
    check("index-1k", 500 * 1024);
}
