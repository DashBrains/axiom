//! The fixed GPT and FAT layout for the ARM64 boot medium.

use fatfs::{FatType, FileSystem, FormatVolumeOptions, FsOptions};
use gpt::disk::LogicalBlockSize;
use gpt::mbr::ProtectiveMBR;
use gpt::partition::Partition;
use gpt::{GptConfig, partition_types};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Cursor, Seek, SeekFrom, Write};
use std::path::Path;

const BLOCK_BYTES: u64 = 512;
const ESP_START: u64 = 2048;
const ESP_BLOCKS: u32 = 36 * 1024 * 1024 / 512;
const DISK_BLOCKS: u32 = 38 * 1024 * 1024 / 512;
const DISK_ID: &str = "d3c3857d-5b68-4ac5-88c1-4b04fb4d9f5d";
const ESP_ID: &str = "f7d9b020-abcf-40b2-bccc-6298176aaba9";

pub(crate) fn write(output: &Path, loader: &Path, kernel: &Path) -> io::Result<()> {
    let volume = build_volume(loader, kernel)?;
    let mut disk = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(output)?;
    disk.set_len(u64::from(DISK_BLOCKS) * BLOCK_BYTES)?;

    ProtectiveMBR::with_lb_size(DISK_BLOCKS - 1).overwrite_lba0(&mut disk)?;
    let mut gpt = GptConfig::new()
        .initialized(false)
        .writable(true)
        .logical_block_size(LogicalBlockSize::Lb512)
        .create_from_device(
            Box::new(disk),
            Some(DISK_ID.parse().map_err(io::Error::other)?),
        )?;
    let partition = Partition {
        part_type_guid: partition_types::EFI,
        part_guid: ESP_ID.parse().map_err(io::Error::other)?,
        first_lba: ESP_START,
        last_lba: ESP_START + u64::from(ESP_BLOCKS) - 1,
        flags: 0,
        name: "EFI System Partition".into(),
    };

    gpt.update_partitions(BTreeMap::from([(1, partition)]))?;
    let mut disk = gpt.write()?;
    disk.seek(SeekFrom::Start(ESP_START * BLOCK_BYTES))?;
    disk.write_all(&volume)?;
    disk.flush()
}

fn build_volume(loader: &Path, kernel: &Path) -> io::Result<Vec<u8>> {
    let bytes = usize::try_from(u64::from(ESP_BLOCKS) * BLOCK_BYTES).map_err(io::Error::other)?;
    let mut volume = Cursor::new(vec![0; bytes]);
    let options = FormatVolumeOptions::new()
        .fat_type(FatType::Fat32)
        .bytes_per_cluster(512)
        .total_sectors(ESP_BLOCKS)
        .volume_label(*b"AXIOM EFI  ")
        .volume_id(0x4158_494f);
    fatfs::format_volume(&mut volume, options)?;

    // With chrono disabled, fatfs uses the same DOS epoch for every file.
    let filesystem = FileSystem::new(&mut volume, FsOptions::new())?;
    {
        let root = filesystem.root_dir();
        let boot = root.create_dir("EFI")?.create_dir("BOOT")?;
        let axiom = root.create_dir("axiom")?;
        io::copy(
            &mut File::open(loader)?,
            &mut boot.create_file("BOOTAA64.EFI")?,
        )?;
        io::copy(&mut File::open(kernel)?, &mut axiom.create_file("kernel")?)?;
    }
    filesystem.unmount()?;

    Ok(volume.into_inner())
}
