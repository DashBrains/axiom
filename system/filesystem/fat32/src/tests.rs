//! Host tests: images are built by `fatfs` (an independent implementation),
//! then read by this crate, then corrupted byte by byte. The test disk
//! panics on any read outside the image, so every test also checks that no
//! input leads to out-of-bounds I/O.

use std::cell::Cell;
use std::io::{Cursor, Write};
use std::rc::Rc;

use fatfs::{FatType, FormatVolumeOptions, FsOptions};

use super::*;

/// 34 MiB: just over the FAT32 minimum with 512-byte clusters.
const SECTORS: u32 = 69_632;

struct MemDisk {
    image: Vec<u8>,
    /// Fail every read once this many have succeeded.
    fail_after: Option<u64>,
    reads: Rc<Cell<u64>>,
}

impl Disk for MemDisk {
    fn read(&mut self, first: u64, buffer: &mut [u8]) -> Result<(), AxiomError> {
        assert!(buffer.len().is_multiple_of(SECTOR_SIZE) && !buffer.is_empty());
        assert!(
            buffer.len() / SECTOR_SIZE <= MAX_READ_SECTORS,
            "request too long"
        );
        let start = byte_offset(first);
        let end = start + buffer.len();
        assert!(
            end <= self.image.len(),
            "read past the end of the disk: {first}"
        );
        if self
            .fail_after
            .is_some_and(|limit| self.reads.get() >= limit)
        {
            return Err(AxiomError::Io);
        }
        self.reads.set(self.reads.get() + 1);
        buffer.copy_from_slice(&self.image[start..end]);
        Ok(())
    }

    fn sectors(&self) -> u64 {
        (self.image.len() / SECTOR_SIZE) as u64
    }
}

/// The byte offset of `sector` in an image.
fn byte_offset(sector: u64) -> usize {
    usize::try_from(sector).unwrap() * SECTOR_SIZE
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| i.to_le_bytes()[0].wrapping_mul(31).wrapping_add(seed) ^ (i >> 9).to_le_bytes()[0])
        .collect()
}

const LONG_NAME: &str = "a-name-that-is-longer-than-sixty-four-bytes-and-so-cannot-be-shown.txt";

/// The standard test volume.
fn image() -> Vec<u8> {
    let mut cursor = Cursor::new(vec![0u8; SECTORS as usize * SECTOR_SIZE]);
    fatfs::format_volume(
        &mut cursor,
        FormatVolumeOptions::new()
            .fat_type(FatType::Fat32)
            .bytes_per_cluster(512)
            .total_sectors(SECTORS)
            .volume_id(0x1234_5678)
            .volume_label(*b"AXIOMDATA  "),
    )
    .unwrap();
    {
        let fs = fatfs::FileSystem::new(&mut cursor, FsOptions::new()).unwrap();
        let root = fs.root_dir();
        root.create_file("hello.txt")
            .unwrap()
            .write_all(b"hello from the data disk\n")
            .unwrap();
        root.create_file("README.TXT")
            .unwrap()
            .write_all(b"upper")
            .unwrap();
        root.create_file("empty.txt").unwrap();
        root.create_file("big.bin")
            .unwrap()
            .write_all(&pattern(100_000, 1))
            .unwrap();
        // Interleave two files so the first one's chain is fragmented.
        let mut a = root.create_file("fragmented.bin").unwrap();
        a.write_all(&pattern(3000, 2)).unwrap();
        root.create_file("between.bin")
            .unwrap()
            .write_all(&pattern(2000, 3))
            .unwrap();
        a.write_all(&pattern(3000, 4)).unwrap();
        drop(a);
        root.create_file(LONG_NAME)
            .unwrap()
            .write_all(b"long")
            .unwrap();
        let notes = root.create_dir("notes").unwrap();
        notes
            .create_file("todo.txt")
            .unwrap()
            .write_all(b"read the FAT\n")
            .unwrap();
        let deep = root.create_dir("docs").unwrap().create_dir("deep").unwrap();
        deep.create_file("path.txt")
            .unwrap()
            .write_all(b"deep")
            .unwrap();
        let many = root.create_dir("many").unwrap();
        for index in 0..40u8 {
            many.create_file(&format!("file-{index:02}.txt"))
                .unwrap()
                .write_all(&[index])
                .unwrap();
        }
    }
    cursor.into_inner()
}

fn disk(image: Vec<u8>) -> MemDisk {
    MemDisk {
        image,
        fail_after: None,
        reads: Rc::new(Cell::new(0)),
    }
}

fn mount(image: Vec<u8>) -> Fat32<MemDisk> {
    Fat32::mount(disk(image)).unwrap()
}

fn walk(fs: &Fat32<MemDisk>, path: &str) -> Result<NodeId, AxiomError> {
    let mut node = fs.root();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        node = fs.lookup(node, part)?;
    }
    Ok(node)
}

fn read_all(fs: &mut Fat32<MemDisk>, path: &str) -> Result<Vec<u8>, AxiomError> {
    let node = walk(fs, path)?;
    fs.open(node)?;
    let size = usize::try_from(fs.stat(node)?.size).unwrap();
    let mut out = vec![0u8; size];
    let result = fs.read(Position::new(node, 0), &mut out);
    fs.close(node);
    assert_eq!(result?, size);
    Ok(out)
}

fn list(fs: &Fat32<MemDisk>, path: &str) -> Result<Vec<(String, NodeKind)>, AxiomError> {
    let dir = walk(fs, path)?;
    let mut out = Vec::new();
    let mut name = [0u8; MAX_NAME];
    for index in 0.. {
        match fs.readdir(Position::new(dir, index), &mut name)? {
            Some((kind, len)) => out.push((String::from_utf8(name[..len].to_vec()).unwrap(), kind)),
            None => break,
        }
    }
    Ok(out)
}

/// Byte offset of a node's directory entry in the image.
fn entry_offset(fs: &Fat32<MemDisk>, path: &str) -> usize {
    let raw = walk(fs, path).unwrap().to_raw();
    (raw >> 4) as usize * SECTOR_SIZE + (raw & 0xf) as usize * 32
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn first_cluster(image: &[u8], entry: usize) -> u32 {
    (u32::from(u16_at(image, entry + 20)) << 16) | u32::from(u16_at(image, entry + 26))
}

fn fat_offset(fs: &Fat32<MemDisk>, cluster: u32) -> usize {
    fs.geometry().fat_start as usize * SECTOR_SIZE + cluster as usize * 4
}

fn set_u32(image: &mut [u8], at: usize, value: u32) {
    image[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

#[test]
fn mounts_and_reports_geometry() {
    let fs = mount(image());
    let g = *fs.geometry();
    assert_eq!(g.sectors_per_cluster, 1);
    assert_eq!(g.total_sectors, SECTORS);
    assert!(g.clusters >= MIN_CLUSTERS, "{} clusters", g.clusters);
    assert_eq!(g.volume_id, 0x1234_5678);
    assert_eq!(&g.label, b"AXIOMDATA  ");
}

#[test]
fn directories_list_in_disk_order_with_long_names_and_case() {
    let fs = mount(image());
    let root = list(&fs, "/").unwrap();
    let names: Vec<&str> = root.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names[..6],
        [
            "hello.txt",
            "README.TXT",
            "empty.txt",
            "big.bin",
            "fragmented.bin",
            "between.bin"
        ]
    );
    assert!(root.contains(&("notes".into(), NodeKind::Directory)));
    assert!(root.contains(&("docs".into(), NodeKind::Directory)));
    // The over-long name is shown by its 8.3 alias, which still opens it.
    let alias = names
        .iter()
        .find(|n| n.starts_with("A-NAME~"))
        .expect("short alias")
        .to_string();
    assert!(!names.contains(&LONG_NAME));
    let mut fs = fs;
    assert_eq!(read_all(&mut fs, &alias).unwrap(), b"long");
    assert_eq!(walk(&fs, LONG_NAME), Err(AxiomError::NotFound));
    // A directory spanning several clusters (40 files with long names).
    let many = list(&fs, "many").unwrap();
    assert_eq!(many.len(), 40);
    assert_eq!(many[39].0, "file-39.txt");
    assert!(walk(&fs, "many").unwrap() != fs.root());
    assert_eq!(
        fs.stat(walk(&fs, "many").unwrap()).unwrap(),
        Stat {
            kind: NodeKind::Directory,
            size: 40
        }
    );
}

#[test]
fn lookup_ignores_ascii_case() {
    let mut fs = mount(image());
    assert_eq!(
        read_all(&mut fs, "HELLO.TXT").unwrap(),
        b"hello from the data disk\n"
    );
    assert_eq!(read_all(&mut fs, "readme.txt").unwrap(), b"upper");
    assert_eq!(
        read_all(&mut fs, "Notes/TODO.txt").unwrap(),
        b"read the FAT\n"
    );
    assert_eq!(read_all(&mut fs, "docs/deep/path.txt").unwrap(), b"deep");
    assert_eq!(walk(&fs, "nope"), Err(AxiomError::NotFound));
    assert_eq!(walk(&fs, "hello.txt/x"), Err(AxiomError::NotDirectory));
}

#[test]
fn reads_spanning_clusters_and_fragments_are_exact() {
    let mut fs = mount(image());
    assert_eq!(read_all(&mut fs, "big.bin").unwrap(), pattern(100_000, 1));
    let mut expected = pattern(3000, 2);
    expected.extend(pattern(3000, 4));
    assert_eq!(read_all(&mut fs, "fragmented.bin").unwrap(), expected);
    assert_eq!(read_all(&mut fs, "empty.txt").unwrap(), b"");
    // Arbitrary windows, including ones straddling cluster boundaries.
    let big = walk(&fs, "big.bin").unwrap();
    fs.open(big).unwrap();
    let all = pattern(100_000, 1);
    for (offset, len) in [
        (0, 1),
        (511, 2),
        (510, 1030),
        (4096, 4096),
        (99_990, 100),
        (100_000, 10),
        (u64::MAX - 5, 4),
    ] {
        let mut buffer = vec![0u8; len];
        let count = fs.read(Position::new(big, offset), &mut buffer).unwrap();
        let start = usize::try_from(offset).unwrap().min(all.len());
        let end = (start + len).min(all.len());
        assert_eq!(&buffer[..count], &all[start..end], "{offset}+{len}");
    }
    // Backwards reads restart the cursor and stay exact.
    let mut buffer = [0u8; 8];
    fs.read(Position::new(big, 50_000), &mut buffer).unwrap();
    fs.read(Position::new(big, 100), &mut buffer).unwrap();
    assert_eq!(buffer, all[100..108]);
    fs.close(big);
}

#[test]
fn nt_case_flags_lowercase_short_names() {
    // fatfs writes a long name for every file, which takes precedence; drop
    // it (mark it deleted) so the 8.3 name and its case flags apply.
    let mut image = image();
    let fs = mount(image.clone());
    let entry = entry_offset(&fs, "README.TXT");
    assert_eq!(
        image[entry - 32 + 11],
        0x0f,
        "a long-name entry precedes it"
    );
    image[entry - 32] = 0xe5;
    let fs = mount(image.clone());
    assert!(
        list(&fs, "/")
            .unwrap()
            .iter()
            .any(|(n, _)| n == "README.TXT")
    );
    image[entry + 12] = 0x18; // lowercase base and extension
    let fs = mount(image.clone());
    assert!(
        list(&fs, "/")
            .unwrap()
            .iter()
            .any(|(n, _)| n == "readme.txt")
    );
    image[entry + 12] = 0x08; // base only
    let fs = mount(image);
    assert!(
        list(&fs, "/")
            .unwrap()
            .iter()
            .any(|(n, _)| n == "readme.TXT")
    );
}

#[test]
fn stat_and_mutations() {
    let mut fs = mount(image());
    let hello = walk(&fs, "hello.txt").unwrap();
    assert_eq!(
        fs.stat(hello).unwrap(),
        Stat {
            kind: NodeKind::File,
            size: 25
        }
    );
    assert_eq!(fs.stat(fs.root()).unwrap().kind, NodeKind::Directory);
    assert_eq!(
        fs.read(Position::new(fs.root(), 0), &mut [0; 4]),
        Err(AxiomError::IsDirectory)
    );
    assert_eq!(
        fs.read(Position::new(walk(&fs, "notes").unwrap(), 0), &mut [0; 4]),
        Err(AxiomError::IsDirectory)
    );
    assert_eq!(
        fs.readdir(Position::new(hello, 0), &mut [0; 64]),
        Err(AxiomError::NotDirectory)
    );
    let root = fs.root();
    assert_eq!(fs.create(root, "new"), Err(AxiomError::Unsupported));
    assert_eq!(fs.mkdir(root, "new"), Err(AxiomError::Unsupported));
    assert_eq!(
        fs.write(Position::new(hello, 0), b"x"),
        Err(AxiomError::Unsupported)
    );
    assert_eq!(fs.truncate(hello, 0), Err(AxiomError::Unsupported));
    assert_eq!(fs.unlink(root, "hello.txt"), Err(AxiomError::Unsupported));
    assert_eq!(
        fs.rename(EntryName::new(root, "hello.txt"), EntryName::new(root, "x")),
        Err(AxiomError::Unsupported)
    );
    // Pins count up and down; ids outside the data area are not nodes.
    fs.open(hello).unwrap();
    fs.open(root).unwrap();
    assert_eq!(fs.usage().pins, 2);
    fs.close(hello);
    fs.close(root);
    assert_eq!(fs.usage().pins, 0);
    assert_eq!(fs.stat(NodeId::from_raw(5 << 4)), Err(AxiomError::NotFound));
    assert_eq!(
        fs.stat(NodeId::from_raw(u64::MAX >> 8)),
        Err(AxiomError::NotFound)
    );
}

#[test]
fn the_metadata_cache_bounds_repeat_reads() {
    let fs = mount(image());
    let reads = fs.inner.borrow().disk.reads.clone();
    let before = reads.get();
    walk(&fs, "notes/todo.txt").unwrap();
    let first = reads.get() - before;
    walk(&fs, "notes/todo.txt").unwrap();
    assert_eq!(
        reads.get() - before,
        first,
        "the second walk hits the cache"
    );
}

#[test]
fn boot_sector_corruption_is_refused() {
    let good = image();
    type Corrupt = fn(&mut [u8]);
    let cases: [(&str, Corrupt, MountError); 12] = [
        ("signature", |b| b[510] = 0, MountError::NotBootSector),
        ("jump", |b| b[0] = 0, MountError::NotBootSector),
        (
            "4096-byte sectors",
            |b| b[11..13].copy_from_slice(&4096u16.to_le_bytes()),
            MountError::SectorSize,
        ),
        (
            "3 sectors per cluster",
            |b| b[13] = 3,
            MountError::ClusterSize,
        ),
        (
            "128 sectors per cluster",
            |b| b[13] = 128,
            MountError::ClusterSize,
        ),
        (
            "no reserved sectors",
            |b| b[14..16].fill(0),
            MountError::Layout,
        ),
        ("three FATs", |b| b[16] = 3, MountError::Layout),
        ("FAT16 root entries", |b| b[17] = 16, MountError::NotFat32),
        (
            "too few clusters",
            |b| set_u32(b, 32, 60_000),
            MountError::NotFat32,
        ),
        (
            "FAT too small",
            |b| set_u32(b, 36, 100),
            MountError::FatTooSmall,
        ),
        (
            "root cluster 0",
            |b| set_u32(b, 44, 0),
            MountError::RootCluster,
        ),
        (
            "root cluster past the end",
            |b| set_u32(b, 44, 0x0fff_0000),
            MountError::RootCluster,
        ),
    ];
    for (name, corrupt, expected) in cases {
        let mut image = good.clone();
        corrupt(&mut image[..SECTOR_SIZE]);
        assert_eq!(Fat32::mount(disk(image)).err(), Some(expected), "{name}");
    }
    // A disk shorter than the volume claims.
    let mut truncated = good.clone();
    truncated.truncate(truncated.len() - SECTOR_SIZE);
    assert_eq!(
        Fat32::mount(disk(truncated)).err(),
        Some(MountError::Truncated)
    );
    // A huge FAT size overflows the layout arithmetic.
    let mut huge = good.clone();
    set_u32(&mut huge, 36, u32::MAX);
    assert_eq!(Fat32::mount(disk(huge)).err(), Some(MountError::Layout));
    // Not a FAT volume at all, and an unreadable disk.
    assert_eq!(
        Fat32::mount(disk(vec![0u8; SECTOR_SIZE * 4])).err(),
        Some(MountError::NotBootSector)
    );
    let mut failing = disk(good);
    failing.fail_after = Some(0);
    assert_eq!(Fat32::mount(failing).err(), Some(MountError::Io));
    assert_eq!(AxiomError::from(MountError::Io), AxiomError::Io);
    assert_eq!(
        AxiomError::from(MountError::NotFat32),
        AxiomError::Corrupted
    );
}

#[test]
fn corrupt_chains_are_rejected() {
    let good = image();
    let fs = mount(good.clone());
    let entry = entry_offset(&fs, "big.bin");
    let first = first_cluster(&good, entry);
    let cases: [(&str, u32); 4] = [
        ("a loop back to the start", first),
        ("a free cluster", 0),
        ("a bad-cluster mark", 0x0fff_fff7),
        ("a cluster past the end", 0x0ff0_0000),
    ];
    for (name, value) in cases {
        let mut image = good.clone();
        // The 10th cluster of a 196-cluster file (contiguous from `first`).
        set_u32(&mut image, fat_offset(&fs, first + 9), value);
        let mut fs = mount(image);
        assert_eq!(
            read_all(&mut fs, "big.bin"),
            Err(AxiomError::Corrupted),
            "{name}"
        );
        // Other files are unaffected.
        assert_eq!(
            read_all(&mut fs, "hello.txt").unwrap(),
            b"hello from the data disk\n",
            "{name}"
        );
    }
    // The end of a chain marked free (or bad) instead of end-of-chain: a
    // one-cluster file's only FAT entry.
    let hello = first_cluster(&good, entry_offset(&fs, "hello.txt"));
    for (name, value) in [("free", 0u32), ("bad", 0x0fff_fff7), ("reserved", 1)] {
        let mut image = good.clone();
        set_u32(&mut image, fat_offset(&fs, hello), value);
        let mut fs = mount(image);
        assert_eq!(
            read_all(&mut fs, "hello.txt"),
            Err(AxiomError::Corrupted),
            "a {name} last entry"
        );
    }
    // Truncated: the chain ends early.
    let mut image = good.clone();
    set_u32(&mut image, fat_offset(&fs, first + 9), 0x0fff_ffff);
    let mut truncated = mount(image);
    assert_eq!(
        read_all(&mut truncated, "big.bin"),
        Err(AxiomError::Corrupted)
    );
    let big = walk(&truncated, "big.bin").unwrap();
    assert_eq!(
        truncated.read(Position::new(big, 0), &mut [0u8; 16]),
        Err(AxiomError::Corrupted),
        "even the first bytes"
    );
    // Too long: the chain continues past the size.
    let mut image = good.clone();
    set_u32(&mut image, entry + 28, 4000);
    let mut long = mount(image);
    assert_eq!(read_all(&mut long, "big.bin"), Err(AxiomError::Corrupted));
}

#[test]
fn oversized_and_inconsistent_metadata_is_rejected() {
    let good = image();
    let fs = mount(good.clone());
    // A size beyond the volume.
    let mut image = good.clone();
    let entry = entry_offset(&fs, "hello.txt");
    set_u32(&mut image, entry + 28, u32::MAX);
    let mut huge = mount(image);
    let hello = walk(&huge, "hello.txt").unwrap();
    assert_eq!(huge.stat(hello), Err(AxiomError::Corrupted));
    assert_eq!(huge.open(hello), Err(AxiomError::Corrupted));
    // A non-empty file whose first cluster is 0.
    let mut image = good.clone();
    image[entry + 20..entry + 22].fill(0);
    image[entry + 26..entry + 28].fill(0);
    let mut zero = mount(image);
    assert_eq!(read_all(&mut zero, "hello.txt"), Err(AxiomError::Corrupted));
    // A subdirectory pointing outside the data area.
    let mut image = good.clone();
    let notes = entry_offset(&fs, "notes");
    image[notes + 20..notes + 22].copy_from_slice(&0x0fffu16.to_le_bytes());
    let bad_dir = mount(image);
    assert_eq!(walk(&bad_dir, "notes/todo.txt"), Err(AxiomError::Corrupted));
    assert_eq!(list(&bad_dir, "notes"), Err(AxiomError::Corrupted));
    // A directory whose chain loops never ends: bounded, then Corrupted.
    let mut image = good.clone();
    let many = first_cluster(&good, entry_offset(&fs, "many"));
    let fs_many = mount(good.clone());
    let mut last = many;
    while let Ok(Next::Cluster(next)) = fs_many.fat_entry(last) {
        last = next;
    }
    set_u32(&mut image, fat_offset(&fs, last), many);
    // Remove the end-of-directory marker, so the scan never stops early.
    let looping = mount(image.clone());
    let end_sector = byte_offset(looping.geometry().cluster_sector(last));
    for slot in image[end_sector..end_sector + SECTOR_SIZE].chunks_mut(32) {
        if slot[0] == 0 {
            slot[0] = 0xe5;
        }
    }
    let looping = mount(image);
    assert_eq!(list(&looping, "many"), Err(AxiomError::Corrupted));
    assert_eq!(walk(&looping, "many/missing"), Err(AxiomError::Corrupted));
}

#[test]
fn broken_long_names_fall_back_to_short_names() {
    let mut image = image();
    let fs = mount(image.clone());
    let entry = entry_offset(&fs, "hello.txt");
    // The LFN entry just before the short entry: break its checksum.
    image[entry - 32 + 13] ^= 0xff;
    let fs = mount(image);
    let names: Vec<String> = list(&fs, "/")
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert!(names.contains(&"HELLO.TXT".to_string()), "{names:?}");
    assert!(!names.contains(&"hello.txt".to_string()));
}

#[test]
fn device_errors_are_io() {
    let image = image();
    let mut disk = disk(image);
    disk.fail_after = Some(1); // the boot sector only
    let fs = Fat32::mount(disk).unwrap();
    assert_eq!(fs.lookup(fs.root(), "hello.txt"), Err(AxiomError::Io));
    assert_eq!(list(&fs, "/"), Err(AxiomError::Io));
}

#[test]
fn single_byte_corruption_never_panics_or_reads_out_of_bounds() {
    // Flip bytes across the boot sector, the FAT, and the root directory,
    // then do everything: errors are fine, panics and stray reads are not.
    let good = image();
    let fs = mount(good.clone());
    let g = *fs.geometry();
    let root_dir = byte_offset(g.cluster_sector(g.root_cluster));
    let fat = g.fat_start as usize * SECTOR_SIZE;
    let mut seed = 0x2545_f491u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for round in 0..600 {
        let mut image = good.clone();
        let region = match round % 3 {
            0 => 0..SECTOR_SIZE,
            1 => fat..fat + 4 * SECTOR_SIZE,
            _ => root_dir..root_dir + SECTOR_SIZE,
        };
        for _ in 0..1 + next() % 4 {
            let at = region.start + next() as usize % region.len();
            image[at] ^= 1 << (next() % 8);
        }
        let Ok(mut fs) = Fat32::mount(disk(image)) else {
            continue;
        };
        if let Ok(entries) = list(&fs, "/") {
            for (name, kind) in entries {
                if kind == NodeKind::File {
                    read_all(&mut fs, &name).ok();
                } else {
                    list(&fs, &name).ok();
                }
            }
        }
    }
}

#[test]
fn mount_and_check_errors_describe_themselves() {
    let mount = [
        MountError::Io,
        MountError::NotBootSector,
        MountError::SectorSize,
        MountError::ClusterSize,
        MountError::Layout,
        MountError::NotFat32,
        MountError::Truncated,
        MountError::FatTooSmall,
        MountError::RootCluster,
        MountError::Unsupported,
        MountError::OutOfMemory,
    ]
    .map(|error| error.to_string());
    let check = [
        CheckError::Io,
        CheckError::OutOfMemory,
        CheckError::Corrupted("a loop"),
    ]
    .map(|error| error.to_string());

    for (index, message) in mount.iter().enumerate() {
        assert!(!message.is_empty());
        assert!(!mount[..index].contains(message), "{message} repeats");
    }
    assert_eq!(MountError::NotFat32.to_string(), "not a FAT32 volume");
    assert_eq!(
        check,
        ["a read failed", "out of memory", "corrupted: a loop"]
    );
}

mod writes;
