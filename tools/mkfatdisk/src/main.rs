//! Builds, or lists, the FAT32 data volume (M14; ADR 0017).
//!
//! Usage:
//!   mkfatdisk <output> [path=file ...]   build the volume, adding each
//!                                        `file` at `path` (programs)
//!   mkfatdisk --list <image>             list it as the host sees it
//!
//! The contents come from `mkdatadisk::fat`, which the kernel's tests also
//! read. Every timestamp is a fixed date and the volume ID is fixed, so the
//! same inputs always give the same bytes. `--list` reads the image with
//! `fatfs`, an implementation independent of the kernel's.

use std::io::{self, Cursor, Read, Write};
use std::process::ExitCode;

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
            root.create_file(path)?.write_all(contents)?;
        }
    }
    Ok(cursor.into_inner())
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
        [output, extras @ ..] => {
            let mut files = Vec::new();
            for spec in extras {
                let (path, file) = spec
                    .split_once('=')
                    .ok_or_else(|| format!("expected path=file, got {spec}"))?;
                let contents = std::fs::read(file).map_err(|error| format!("{file}: {error}"))?;
                files.push((path.to_owned(), contents));
            }
            let image = build(&files).map_err(|error| format!("build: {error}"))?;
            std::fs::write(output, image).map_err(|error| format!("{output}: {error}"))
        }
        [] => Err("usage: mkfatdisk <output> [path=file ...] | --list <image>".into()),
    }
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
    use abi::AxiomError;
    use vfs::FileSystem;

    use super::*;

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

    fn sample() -> Vec<u8> {
        build(&[("bin/hello".into(), b"\x7fELF not really".to_vec())]).unwrap()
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
        while let Some((_, len)) = fs.readdir(root, names.len(), &mut name).unwrap() {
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
            assert_eq!(fs.read(node, 0, &mut out).unwrap(), size);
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
}
