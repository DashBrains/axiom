//! Builds, lists, or checks the FAT32 data volume.
//!
//! Usage:
//!   mkfatdisk <output> [path=file ...]   build the volume, adding each
//!                                        `file` at `path` (programs)
//!   mkfatdisk --nearly-full <free> <output> [path=file ...]
//!                                        the same, then `filler.bin`
//!                                        until exactly `free` clusters
//!                                        are left (disk-full tests)
//!   mkfatdisk --list <image>             list it as the host sees it
//!   mkfatdisk --read <image> <path>      write a file of it to the standard output
//!   mkfatdisk --check <image>            verify its structure
//!
//! The contents come from `mkdatadisk::fat`, which the kernel's tests also
//! read. Every timestamp is a fixed date and the volume ID is fixed, so the
//! same inputs always give the same bytes. `--list` and `--read` use
//! `fatfs`, an implementation independent of the kernel's. `--check` runs
//! the kernel's own `fat32::Fat32::check` (cross-links, chain lengths,
//! `.`/`..`, lost clusters, FAT copies) and reports the clean flag.

use std::fmt;
use std::io::{self, Cursor, Read, Write};
use std::ops::Range;
use std::process::ExitCode;

use abi::AxiomError;
use fat32::{CheckError, MountError};
use fatfs::{Date, DateTime, FatType, FormatVolumeOptions, FsOptions, Time, TimeProvider};
use mkdatadisk::fat;

/// Bytes per sector: `fat32` reads the image in the units `mkdatadisk`
/// counts the volume in.
const SECTOR_SIZE: usize = fat32::SECTOR_SIZE;
const _: () = assert!(SECTOR_SIZE == mkdatadisk::SECTOR_SIZE);

/// The name of the file that fills a nearly-full volume.
const FILLER: &str = "filler.bin";

/// Why building, filling, or checking a volume failed. The messages are the
/// tool's output, so they are part of its interface.
#[derive(Debug)]
enum DiskError {
    Io(io::Error),
    Mount(MountError),
    FreeClusters(AxiomError),
    Check(CheckError),
    LostClusters(u32),
    NotEnoughFree { available: u32 },
    FreeMismatch { left: u32, wanted: u32 },
}

impl fmt::Display for DiskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Mount(error) => write!(f, "mount: {error:?}"),
            Self::FreeClusters(error) => write!(f, "free clusters: {error:?}"),
            Self::Check(error) => write!(f, "check: {error:?}"),
            Self::LostClusters(lost) => write!(f, "{lost} lost clusters"),
            Self::NotEnoughFree { available } => write!(f, "only {available} clusters are free"),
            Self::FreeMismatch { left, wanted } => {
                write!(f, "{left} clusters left, not {wanted}")
            }
        }
    }
}

impl std::error::Error for DiskError {}

impl From<io::Error> for DiskError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// 2026-01-01 00:00:00, for every timestamp.
#[derive(Debug)]
struct FixedTime;

impl TimeProvider for FixedTime {
    fn get_current_date(&self) -> Date {
        Date {
            year: 2026,
            month: 1,
            day: 1,
        }
    }

    fn get_current_date_time(&self) -> DateTime {
        DateTime {
            date: self.get_current_date(),
            time: Time {
                hour: 0,
                min: 0,
                sec: 0,
                millis: 0,
            },
        }
    }
}

static FIXED_TIME: FixedTime = FixedTime;

fn options() -> FsOptions {
    FsOptions::new().time_provider(&FIXED_TIME)
}

/// A volume held in memory, as `fatfs` writes it.
type Volume = Cursor<Vec<u8>>;

/// A directory of a [`Volume`].
type VolumeDir<'a, 'v> = fatfs::Dir<'a, &'v mut Volume>;

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|index| fat::pattern(seed, index)).collect()
}

/// Builds the volume, with `extra` files (path, contents) added last.
fn build(extra: &[(String, Vec<u8>)]) -> Result<Vec<u8>, DiskError> {
    let mut volume = Cursor::new(blank_volume());

    format_volume(&mut volume)?;
    populate(&mut volume, extra)?;

    Ok(volume.into_inner())
}

/// Mounts the formatted volume and creates the fixture, then the extra
/// files. Dropping the file system on return writes its metadata back.
fn populate(volume: &mut Volume, extra: &[(String, Vec<u8>)]) -> Result<(), DiskError> {
    let fs = fatfs::FileSystem::new(volume, options())?;
    let root = fs.root_dir();

    add_fixture(&root)?;
    for (path, contents) in extra {
        add_extra(&root, path, contents)?;
    }

    Ok(())
}

/// The volume's bytes before formatting: one zeroed sector at a time, so no
/// byte count needs narrowing to `usize`.
fn blank_volume() -> Vec<u8> {
    let sector = [0u8; SECTOR_SIZE];
    let mut bytes = Vec::new();

    for _ in 0..fat::SECTORS {
        bytes.extend_from_slice(&sector);
    }

    bytes
}

fn format_volume(volume: &mut Volume) -> io::Result<()> {
    let options = FormatVolumeOptions::new()
        .fat_type(FatType::Fat32)
        .bytes_per_cluster(fat::CLUSTER_BYTES)
        .total_sectors(fat::SECTORS)
        .volume_id(fat::VOLUME_ID)
        .volume_label(fat::LABEL);

    fatfs::format_volume(volume, options)
}

/// Creates the fixture's files and directories in the order that fixes
/// their position on disk.
fn add_fixture(root: &VolumeDir<'_, '_>) -> io::Result<()> {
    root.create_file("hello.txt")?.write_all(fat::HELLO)?;
    root.create_file("README.TXT")?.write_all(fat::README)?;
    root.create_file("empty.txt")?;
    root.create_file("big.bin")?
        .write_all(&pattern(fat::BIG_LEN, fat::BIG_SEED))?;

    // Written in two halves around `between.bin`, so its cluster chain is
    // not contiguous.
    let mut fragmented = root.create_file("fragmented.bin")?;
    fragmented.write_all(&pattern(fat::FRAGMENT_HALF, fat::FRAGMENT_SEEDS.0))?;
    root.create_file("between.bin")?
        .write_all(&pattern(fat::BETWEEN_LEN, fat::BETWEEN_SEED))?;
    fragmented.write_all(&pattern(fat::FRAGMENT_HALF, fat::FRAGMENT_SEEDS.1))?;
    drop(fragmented);

    root.create_file(fat::LONG_NAME)?.write_all(fat::LONG)?;
    root.create_dir("notes")?
        .create_file("todo.txt")?
        .write_all(fat::TODO)?;
    root.create_dir("docs")?
        .create_dir("deep")?
        .create_file("path.txt")?
        .write_all(fat::DEEP)?;
    root.create_dir("bin")?;

    Ok(())
}

/// Adds a file at `path`; a file in a new directory (`etc/anchors`) makes
/// the directory first.
fn add_extra(root: &VolumeDir<'_, '_>, path: &str, contents: &[u8]) -> io::Result<()> {
    if let Some((parent, _)) = path.rsplit_once('/')
        && root.open_dir(parent).is_err()
    {
        root.create_dir(parent)?;
    }

    root.create_file(path)?.write_all(contents)
}

/// Adds `FILLER` to a built volume, leaving exactly `free` clusters. Free
/// space is counted by `fat32` over the whole FAT: `fatfs` trusts the
/// FSInfo hint, which it does not keep exact.
fn fill(image: Vec<u8>, free: u32) -> Result<Vec<u8>, DiskError> {
    let mut volume = Cursor::new(image);

    // Create the entry first: it may grow the root directory.
    fatfs::FileSystem::new(&mut volume, options())?
        .root_dir()
        .create_file(FILLER)?;

    let available = free_clusters(volume.get_ref())?;
    let clusters = available
        .checked_sub(free)
        .ok_or(DiskError::NotEnoughFree { available })?;

    volume.set_position(0);
    write_filler(&mut volume, clusters)?;

    let left = free_clusters(volume.get_ref())?;
    if left != free {
        return Err(DiskError::FreeMismatch { left, wanted: free });
    }

    Ok(volume.into_inner())
}

/// Grows `FILLER` by `clusters` clusters.
fn write_filler(volume: &mut Volume, clusters: u32) -> io::Result<()> {
    let fs = fatfs::FileSystem::new(volume, options())?;
    let mut filler = fs.root_dir().open_file(FILLER)?;
    let chunk = vec![0x5a; fat::CLUSTER_BYTES as usize];

    for _ in 0..clusters {
        filler.write_all(&chunk)?;
    }

    Ok(())
}

/// Free clusters, counted by `fat32`.
fn free_clusters(image: &[u8]) -> Result<u32, DiskError> {
    let fs = fat32::Fat32::mount(Image(image.to_vec())).map_err(DiskError::Mount)?;

    fs.free_clusters().map_err(DiskError::FreeClusters)
}

/// A disk image in memory, for `fat32`.
struct Image(Vec<u8>);

impl Image {
    /// The bytes of `len` bytes' worth of sectors from sector `first`, or
    /// `None` if they do not fit in the image.
    fn byte_range(first: u64, len: usize) -> Option<Range<usize>> {
        let start = usize::try_from(first).ok()?.checked_mul(SECTOR_SIZE)?;
        let end = start.checked_add(len)?;

        Some(start..end)
    }
}

impl fat32::Disk for Image {
    fn read(&mut self, first: u64, buffer: &mut [u8]) -> Result<(), AxiomError> {
        let range = Self::byte_range(first, buffer.len()).ok_or(AxiomError::Io)?;
        let bytes = self.0.get(range).ok_or(AxiomError::Io)?;

        buffer.copy_from_slice(bytes);

        Ok(())
    }

    fn sectors(&self) -> u64 {
        u64::try_from(self.0.len() / SECTOR_SIZE).unwrap_or(u64::MAX)
    }
}

/// The kernel's structural check, as one line; an error if it fails.
fn check(image: Vec<u8>) -> Result<String, DiskError> {
    let fs = fat32::Fat32::mount(Image(image)).map_err(DiskError::Mount)?;
    let report = fs.check().map_err(DiskError::Check)?;
    if report.lost_clusters != 0 {
        return Err(DiskError::LostClusters(report.lost_clusters));
    }

    let state = if report.clean { "clean" } else { "unclean" };

    Ok(format!(
        "ok: {} files, {} directories, {} clusters used, {} free, 0 lost, {state}",
        report.files, report.directories, report.used_clusters, report.free_clusters,
    ))
}

/// FNV-1a, to show file contents compactly in listings.
fn fnv(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;

    for &byte in bytes {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }

    hash
}

/// Every entry as `path/` or `path size hash`, depth first in disk order.
fn list(image: &[u8]) -> io::Result<Vec<String>> {
    let mut volume = Cursor::new(image.to_vec());
    let fs = fatfs::FileSystem::new(&mut volume, options())?;
    let mut lines = Vec::new();
    let mut pending = vec![(String::new(), fs.root_dir())];

    while let Some((prefix, dir)) = pending.pop() {
        let mut subdirectories = Vec::new();

        for entry in dir.iter() {
            let entry = entry?;
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }

            let path = format!("{prefix}/{name}");
            if entry.is_dir() {
                lines.push(format!("{path}/"));
                subdirectories.push((path, entry.to_dir()));
                continue;
            }

            let mut contents = Vec::new();
            entry.to_file().read_to_end(&mut contents)?;
            lines.push(format!("{path} {} {:016x}", contents.len(), fnv(&contents)));
        }

        pending.extend(subdirectories.into_iter().rev());
    }

    Ok(lines)
}

/// The contents of the file at `path`.
fn read(image: Vec<u8>, path: &str) -> io::Result<Vec<u8>> {
    let mut volume = Cursor::new(image);
    let fs = fatfs::FileSystem::new(&mut volume, options())?;
    let mut contents = Vec::new();

    fs.root_dir().open_file(path)?.read_to_end(&mut contents)?;

    Ok(contents)
}

/// What the command line asks for.
enum Command<'a> {
    Build {
        output: &'a str,
        extras: &'a [String],
    },
    BuildNearlyFull {
        free: u32,
        output: &'a str,
        extras: &'a [String],
    },
    List {
        image: &'a str,
    },
    Read {
        image: &'a str,
        path: &'a str,
    },
    Check {
        image: &'a str,
    },
}

impl<'a> Command<'a> {
    fn parse(args: &'a [String]) -> Result<Self, String> {
        match args {
            [flag, image] if flag == "--list" => Ok(Self::List { image }),
            [flag, image, path] if flag == "--read" => Ok(Self::Read { image, path }),
            [flag, image] if flag == "--check" => Ok(Self::Check { image }),
            [flag, free, output, extras @ ..] if flag == "--nearly-full" => {
                let free = free
                    .parse()
                    .map_err(|_| format!("expected a cluster count, got {free}"))?;

                Ok(Self::BuildNearlyFull {
                    free,
                    output,
                    extras,
                })
            }
            [output, extras @ ..] if !output.starts_with("--") => {
                Ok(Self::Build { output, extras })
            }
            _ => Err(
                "usage: mkfatdisk [--nearly-full <free>] <output> [path=file ...] \
                      | --list <image> | --read <image> <path> | --check <image>"
                    .into(),
            ),
        }
    }

    fn run(&self) -> Result<(), String> {
        match *self {
            Self::Build { output, extras } => {
                let image = build_image(extras)?;

                write_file(output, &image)
            }
            Self::BuildNearlyFull {
                free,
                output,
                extras,
            } => {
                let image = build_image(extras)?;
                let image = fill(image, free).map_err(|error| format!("fill: {error}"))?;

                write_file(output, &image)
            }
            Self::List { image } => {
                let bytes = read_file(image)?;
                let lines = list(&bytes).map_err(|error| format!("{image}: {error}"))?;

                for line in lines {
                    println!("{line}");
                }

                Ok(())
            }
            Self::Read { image, path } => {
                let bytes = read_file(image)?;
                let contents =
                    read(bytes, path).map_err(|error| format!("{image}: {path}: {error}"))?;

                io::stdout()
                    .write_all(&contents)
                    .map_err(|error| format!("standard output: {error}"))
            }
            Self::Check { image } => {
                let bytes = read_file(image)?;
                let line = check(bytes).map_err(|error| format!("{image}: {error}"))?;

                println!("{line}");

                Ok(())
            }
        }
    }
}

/// The fixture volume with the `path=file` arguments added.
fn build_image(specs: &[String]) -> Result<Vec<u8>, String> {
    let extras = extra_files(specs)?;

    build(&extras).map_err(|error| format!("build: {error}"))
}

/// Reads each `path=file` argument.
fn extra_files(specs: &[String]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut files = Vec::new();

    for spec in specs {
        let (path, file) = spec
            .split_once('=')
            .ok_or_else(|| format!("expected path=file, got {spec}"))?;
        let contents = std::fs::read(file).map_err(|error| format!("{file}: {error}"))?;

        files.push((path.to_owned(), contents));
    }

    Ok(files)
}

fn read_file(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|error| format!("{path}: {error}"))
}

fn write_file(path: &str, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|error| format!("{path}: {error}"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match Command::parse(&args).and_then(|command| command.run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("mkfatdisk: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use vfs::{FileSystem, Position};

    use super::*;

    /// Bytes in a 32-byte directory entry.
    const ENTRY_SIZE: usize = 32;

    fn sample() -> Vec<u8> {
        build(&[("bin/hello".into(), b"\x7fELF not really".to_vec())]).unwrap()
    }

    fn fragmented_contents() -> Vec<u8> {
        (0..2 * fat::FRAGMENT_HALF).map(fat::fragmented).collect()
    }

    /// An extra file in a directory the fixture lacks (`etc/anchors`) gets
    /// the directory made first.
    #[test]
    fn an_extra_file_makes_its_directory() {
        let image = build(&[("etc/anchors".into(), b"AXTA".to_vec())]).unwrap();
        let mut volume = Cursor::new(image);
        let fs = fatfs::FileSystem::new(&mut volume, options()).unwrap();
        let mut bytes = vec![];

        fs.root_dir()
            .open_file("etc/anchors")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();

        assert_eq!(bytes, b"AXTA");
    }

    #[test]
    fn builds_are_byte_identical() {
        assert_eq!(sample(), sample());
    }

    #[test]
    fn the_host_listing_shows_the_fixture() {
        let lines = list(&sample()).unwrap();
        let expect = |line: String| assert!(lines.contains(&line), "{line} in {lines:?}");
        let fragmented = fragmented_contents();

        expect(format!(
            "/hello.txt {} {:016x}",
            fat::HELLO.len(),
            fnv(fat::HELLO)
        ));
        expect(format!(
            "/big.bin {} {:016x}",
            fat::BIG_LEN,
            fnv(&pattern(fat::BIG_LEN, fat::BIG_SEED))
        ));
        expect(format!(
            "/fragmented.bin {} {:016x}",
            fragmented.len(),
            fnv(&fragmented)
        ));
        expect(format!("/{} 5 {:016x}", fat::LONG_NAME, fnv(fat::LONG)));
        expect("/notes/".into());
        expect(format!(
            "/notes/todo.txt {} {:016x}",
            fat::TODO.len(),
            fnv(fat::TODO)
        ));
        expect(format!(
            "/docs/deep/path.txt {} {:016x}",
            fat::DEEP.len(),
            fnv(fat::DEEP)
        ));
        expect("/empty.txt 0 cbf29ce484222325".into());
    }

    #[test]
    fn the_host_reads_one_file() {
        let found = |path| read(sample(), path);

        assert_eq!(found("docs/deep/path.txt").unwrap(), fat::DEEP);
        assert_eq!(
            found("fragmented.bin").unwrap(),
            fragmented_contents(),
            "a file in several parts"
        );
        assert!(found("docs").is_err(), "a directory");
        assert!(found("missing").is_err());
    }

    /// The kernel's parser and `fatfs` agree on every file.
    #[test]
    fn the_kernel_parser_reads_what_fatfs_wrote() {
        let fs = fat32::Fat32::mount(Image(sample())).unwrap();
        assert_eq!(fs.geometry().volume_id, fat::VOLUME_ID);
        assert_eq!(fs.geometry().label, fat::LABEL);

        let mut names = Vec::new();
        let mut name = [0u8; 64];
        let root = fs.root();
        loop {
            let position = Position::new(root, u64::try_from(names.len()).unwrap());
            let Some((_, len)) = fs.readdir(position, &mut name).unwrap() else {
                break;
            };
            names.push(String::from_utf8(name[..len].to_vec()).unwrap());
        }
        assert_eq!(names, fat::ROOT);

        let read = |path: &str| -> Vec<u8> {
            let mut node = fs.root();
            for part in path.split('/') {
                node = fs.lookup(node, part).unwrap();
            }

            let size = usize::try_from(fs.stat(node).unwrap().size).unwrap();
            let mut out = vec![0u8; size];
            assert_eq!(fs.read(Position::new(node, 0), &mut out).unwrap(), size);

            out
        };
        assert_eq!(read("hello.txt"), fat::HELLO);
        assert_eq!(read("big.bin"), pattern(fat::BIG_LEN, fat::BIG_SEED));
        assert_eq!(read("fragmented.bin"), fragmented_contents());
        assert_eq!(read(fat::LONG_ALIAS), fat::LONG);
        assert_eq!(read("notes/todo.txt"), fat::TODO);
        assert_eq!(read("docs/deep/path.txt"), fat::DEEP);
        assert_eq!(read("bin/hello"), b"\x7fELF not really");
    }

    #[test]
    fn a_nearly_full_volume_has_exactly_the_free_clusters_asked_for() {
        let image = fill(sample(), 8).unwrap();
        let fs = fat32::Fat32::mount(Image(image.clone())).unwrap();

        assert_eq!(fs.free_clusters().unwrap(), 8);
        assert!(check(image).unwrap().contains(", 8 free, 0 lost, clean"));
    }

    #[test]
    fn filling_past_the_free_clusters_fails() {
        let error = fill(sample(), u32::MAX).unwrap_err();

        assert!(matches!(error, DiskError::NotEnoughFree { .. }), "{error}");
    }

    #[test]
    fn the_check_passes_on_a_fresh_volume_and_fails_on_a_cross_link() {
        let image = sample();
        let line = check(image.clone()).unwrap();
        assert!(
            line.starts_with("ok: ") && line.ends_with(", clean"),
            "{line}"
        );

        // Point README.TXT's entry at hello.txt's first cluster.
        let fs = fat32::Fat32::mount(Image(image.clone())).unwrap();
        let entry = |name: &str| {
            let raw = fs.lookup(fs.root(), name).unwrap().to_raw();
            let sector = usize::try_from(raw >> 4).unwrap();
            let slot = usize::try_from(raw & 0xf).unwrap();

            sector * SECTOR_SIZE + slot * ENTRY_SIZE
        };
        let (hello, readme) = (entry("hello.txt"), entry("README.TXT"));
        let mut corrupt = image;
        let cluster: Vec<u8> = corrupt[hello + 26..hello + 28].to_vec();
        corrupt[readme + 26..readme + 28].copy_from_slice(&cluster);

        let error = check(corrupt).unwrap_err();
        assert!(error.to_string().contains("Corrupted"), "{error}");
    }
}
