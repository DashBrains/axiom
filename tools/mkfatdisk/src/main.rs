//! Builds, lists, or checks the FAT32 data volume (M14, M15; ADR 0017,
//! ADR 0018).
//!
//! Usage:
//!   mkfatdisk <output> [path=file ...]   build the volume, adding each
//!                                        `file` at `path` (programs)
//!   mkfatdisk --nearly-full <free> <output> [path=file ...]
//!                                        the same, then `filler.bin`
//!                                        until exactly `free` clusters
//!                                        are left (disk-full tests)
//!   mkfatdisk --list <image>             list it as the host sees it
//!   mkfatdisk --check <image>            verify its structure
//!
//! The contents come from `mkdatadisk::fat`, which the kernel's tests also
//! read. Every timestamp is a fixed date and the volume ID is fixed, so the
//! same inputs always give the same bytes. `--list` reads the image with
//! `fatfs`, an implementation independent of the kernel's. `--check` runs
//! the kernel's own `fat32::Fat32::check` (cross-links, chain lengths,
//! `.`/`..`, lost clusters, FAT copies) and reports the clean flag.

use std::io::{self, Cursor, Read, Write};
use std::process::ExitCode;

use abi::AxiomError;

use fatfs::{Date, DateTime, FatType, FormatVolumeOptions, FsOptions, Time, TimeProvider};
use mkdatadisk::fat;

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

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|index| fat::pattern(seed, index)).collect()
}

/// Builds the volume, with `extra` files (path, contents) added last.
fn build(extra: &[(String, Vec<u8>)]) -> io::Result<Vec<u8>> {
    let mut cursor = Cursor::new(vec![0u8; fat::SECTORS as usize * 512]);
    fatfs::format_volume(
        &mut cursor,
        FormatVolumeOptions::new()
            .fat_type(FatType::Fat32)
            .bytes_per_cluster(fat::CLUSTER_BYTES)
            .total_sectors(fat::SECTORS)
            .volume_id(fat::VOLUME_ID)
            .volume_label(fat::LABEL),
    )?;
    {
        let fs = fatfs::FileSystem::new(&mut cursor, options())?;
        let root = fs.root_dir();
        root.create_file("hello.txt")?.write_all(fat::HELLO)?;
        root.create_file("README.TXT")?.write_all(fat::README)?;
        root.create_file("empty.txt")?;
        root.create_file("big.bin")?
            .write_all(&pattern(fat::BIG_LEN, fat::BIG_SEED))?;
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
        for (path, contents) in extra {
            // A file in a new directory (`etc/anchors`) makes it first.
            if let Some((parent, _)) = path.rsplit_once('/')
                && root.open_dir(parent).is_err()
            {
                root.create_dir(parent)?;
            }
            root.create_file(path)?.write_all(contents)?;
        }
    }
    Ok(cursor.into_inner())
}

/// The name of the file that fills a nearly-full volume.
const FILLER: &str = "filler.bin";

/// Adds `FILLER` to a built volume, leaving exactly `free` clusters. Free
/// space is counted by `fat32` over the whole FAT: `fatfs` trusts the
/// FSInfo hint, which it does not keep exact.
fn fill(image: Vec<u8>, free: u32) -> io::Result<Vec<u8>> {
    let mut cursor = Cursor::new(image);
    // Create the entry first: it may grow the root directory.
    fatfs::FileSystem::new(&mut cursor, options())?
        .root_dir()
        .create_file(FILLER)?;
    let available = free_clusters(cursor.get_ref())?;
    let clusters = available
        .checked_sub(free)
        .ok_or_else(|| io::Error::other(format!("only {available} clusters are free")))?;
    cursor.set_position(0);
    {
        let fs = fatfs::FileSystem::new(&mut cursor, options())?;
        let mut filler = fs.root_dir().open_file(FILLER)?;
        let chunk = vec![0x5a; fat::CLUSTER_BYTES as usize];
        for _ in 0..clusters {
            filler.write_all(&chunk)?;
        }
    }
    let left = free_clusters(cursor.get_ref())?;
    if left != free {
        return Err(io::Error::other(format!(
            "{left} clusters left, not {free}"
        )));
    }
    Ok(cursor.into_inner())
}

/// Free clusters, counted by `fat32`.
fn free_clusters(image: &[u8]) -> io::Result<u32> {
    let fs = fat32::Fat32::mount(Image(image.to_vec()))
        .map_err(|error| io::Error::other(format!("mount: {error:?}")))?;
    fs.free_clusters()
        .map_err(|error| io::Error::other(format!("free clusters: {error:?}")))
}

/// A disk image in memory, for `fat32`.
struct Image(Vec<u8>);

impl fat32::Disk for Image {
    fn read(&mut self, first: u64, buffer: &mut [u8]) -> Result<(), AxiomError> {
        let start = first as usize * 512;
        let bytes = self
            .0
            .get(start..start + buffer.len())
            .ok_or(AxiomError::Io)?;
        buffer.copy_from_slice(bytes);
        Ok(())
    }

    fn sectors(&self) -> u64 {
        (self.0.len() / 512) as u64
    }
}

/// The kernel's structural check, as one line; an error if it fails.
fn check(image: Vec<u8>) -> Result<String, String> {
    let fs = fat32::Fat32::mount(Image(image)).map_err(|error| format!("mount: {error:?}"))?;
    let report = fs.check().map_err(|error| format!("check: {error:?}"))?;
    if report.lost_clusters != 0 {
        return Err(format!("{} lost clusters", report.lost_clusters));
    }
    Ok(format!(
        "ok: {} files, {} directories, {} clusters used, {} free, 0 lost, {}",
        report.files,
        report.directories,
        report.used_clusters,
        report.free_clusters,
        if report.clean { "clean" } else { "unclean" }
    ))
}

/// FNV-1a, to show file contents compactly in listings.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Every entry as `path/` or `path size hash`, depth first in disk order.
fn list(image: &[u8]) -> io::Result<Vec<String>> {
    let mut cursor = Cursor::new(image.to_vec());
    let fs = fatfs::FileSystem::new(&mut cursor, options())?;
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
            } else {
                let mut contents = Vec::new();
                entry.to_file().read_to_end(&mut contents)?;
                lines.push(format!("{path} {} {:016x}", contents.len(), fnv(&contents)));
            }
        }
        pending.extend(subdirectories.into_iter().rev());
    }
    Ok(lines)
}

fn run(args: &[String]) -> Result<(), String> {
    match args {
        [flag, image] if flag == "--list" => {
            let bytes = std::fs::read(image).map_err(|error| format!("{image}: {error}"))?;
            for line in list(&bytes).map_err(|error| format!("{image}: {error}"))? {
                println!("{line}");
            }
            Ok(())
        }
        [flag, image] if flag == "--check" => {
            let bytes = std::fs::read(image).map_err(|error| format!("{image}: {error}"))?;
            println!(
                "{}",
                check(bytes).map_err(|error| format!("{image}: {error}"))?
            );
            Ok(())
        }
        [flag, free, output, extras @ ..] if flag == "--nearly-full" => {
            let free = free
                .parse()
                .map_err(|_| format!("expected a cluster count, got {free}"))?;
            let image = build(&extra_files(extras)?).map_err(|error| format!("build: {error}"))?;
            let image = fill(image, free).map_err(|error| format!("fill: {error}"))?;
            std::fs::write(output, image).map_err(|error| format!("{output}: {error}"))
        }
        [output, extras @ ..] if !output.starts_with("--") => {
            let image = build(&extra_files(extras)?).map_err(|error| format!("build: {error}"))?;
            std::fs::write(output, image).map_err(|error| format!("{output}: {error}"))
        }
        _ => Err(
            "usage: mkfatdisk [--nearly-full <free>] <output> [path=file ...] \
             | --list <image> | --check <image>"
                .into(),
        ),
    }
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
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

    fn sample() -> Vec<u8> {
        build(&[("bin/hello".into(), b"\x7fELF not really".to_vec())]).unwrap()
    }

    /// An extra file in a directory the fixture lacks (`etc/anchors`, ADR
    /// 0029) gets the directory made first.
    #[test]
    fn an_extra_file_makes_its_directory() {
        let image = build(&[("etc/anchors".into(), b"AXTA".to_vec())]).unwrap();
        let mut cursor = Cursor::new(image);
        let fs = fatfs::FileSystem::new(&mut cursor, options()).unwrap();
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
        let fragmented: Vec<u8> = (0..2 * fat::FRAGMENT_HALF).map(fat::fragmented).collect();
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

    /// The kernel's parser and `fatfs` agree on every file.
    #[test]
    fn the_kernel_parser_reads_what_fatfs_wrote() {
        let fs = fat32::Fat32::mount(Image(sample())).unwrap();
        assert_eq!(fs.geometry().volume_id, fat::VOLUME_ID);
        assert_eq!(fs.geometry().label, fat::LABEL);
        let mut names = Vec::new();
        let mut name = [0u8; 64];
        let root = fs.root();
        while let Some((_, len)) = fs
            .readdir(Position::new(root, names.len() as u64), &mut name)
            .unwrap()
        {
            names.push(String::from_utf8(name[..len].to_vec()).unwrap());
        }
        assert_eq!(names, fat::ROOT);
        let read = |path: &str| -> Vec<u8> {
            let mut node = fs.root();
            for part in path.split('/') {
                node = fs.lookup(node, part).unwrap();
            }
            let size = fs.stat(node).unwrap().size as usize;
            let mut out = vec![0u8; size];
            assert_eq!(fs.read(Position::new(node, 0), &mut out).unwrap(), size);
            out
        };
        assert_eq!(read("hello.txt"), fat::HELLO);
        assert_eq!(read("big.bin"), pattern(fat::BIG_LEN, fat::BIG_SEED));
        let fragmented: Vec<u8> = (0..2 * fat::FRAGMENT_HALF).map(fat::fragmented).collect();
        assert_eq!(read("fragmented.bin"), fragmented);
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
        assert!(fill(sample(), u32::MAX).is_err());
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
            (raw >> 4) as usize * 512 + (raw & 0xf) as usize * 32
        };
        let (hello, readme) = (entry("hello.txt"), entry("README.TXT"));
        let mut corrupt = image;
        let cluster: Vec<u8> = corrupt[hello + 26..hello + 28].to_vec();
        corrupt[readme + 26..readme + 28].copy_from_slice(&cluster);
        let error = check(corrupt).unwrap_err();
        assert!(error.contains("Corrupted"), "{error}");
    }
}
