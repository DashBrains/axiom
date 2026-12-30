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
    Answer, BlockRead, BlockWrite, Create, DeviceError, Handle, NewNode, OpenStep, Opening,
    Persistence, Progress, Question, Remove, Reserve, SyncScope, Timestamp, Usage, WritableVolume,
    WriteAt, WriteStep,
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

#[cfg(test)]
fn create(volume: &mut WritableVolume<Disk>, name: &str, node: NewNode<'_>) -> Handle {
    let question = Question::Find {
        directory: volume.root(),
        name: name.as_bytes(),
    };
    let scan = volume.scan(question).unwrap();
    assert_eq!(volume.continue_scan(scan), Ok(Answer::Missing));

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

/// Creates, writes, and removes a file, with scans and commits.
#[cfg(test)]
fn work(volume: &mut WritableVolume<Disk>, data: &[u8]) {
    let file = create(volume, "new", NewNode::File);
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

    let question = Question::Find {
        directory: volume.root(),
        name: b"new",
    };
    let scan = volume.scan(question).unwrap();
    assert!(matches!(
        volume.continue_scan(scan),
        Ok(Answer::Found { .. })
    ));
    let gone = volume
        .remove(Remove {
            scan,
            empty: None,
            usage: Usage::Unused,
            now: NOW,
        })
        .unwrap()
        .unwrap();
    while volume.release(gone, NOW).unwrap() == Progress::More {}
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
    // Each of these has a block of its own, so the log gets many images.
    for index in 0..150 {
        create(&mut volume, &format!("d{index}"), NewNode::Directory);
    }
    volume.sync(SyncScope::All, NOW).unwrap();
    let copy = Disk(Rc::new(RefCell::new(disk.0.borrow().clone())));
    let (_volume, recovered) = measure(&copy);

    let calls = CALLS.get();
    for _ in 0..20 {
        work(&mut volume, &data);
    }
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
