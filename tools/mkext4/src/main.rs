use std::env;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use mkext4::{BlockSize, empty};

fn run() -> Result<(), String> {
    let mut args = env::args_os().skip(1);
    let (Some(set), Some(block_size), Some(path), None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err("usage: mkext4 empty <1024|2048|4096> <image>".into());
    };
    if set != "empty" {
        return Err("the supported image set is empty".into());
    }
    let block_size = match block_size.to_str() {
        Some("1024") => BlockSize::KiB1,
        Some("2048") => BlockSize::KiB2,
        Some("4096") => BlockSize::KiB4,
        _ => return Err("block size must be 1024, 2048, or 4096".into()),
    };
    let path = PathBuf::from(path);
    let image = empty(block_size);
    let mut file = File::create_new(&path)
        .map_err(|error| format!("could not create {} ({error})", path.display()))?;
    write_sparse(&mut file, image.bytes(), block_size)
        .map_err(|error| format!("could not write {} ({error})", path.display()))?;
    write!(io::stdout().lock(), "{}", image.manifest())
        .map_err(|error| format!("could not write manifest ({error})"))
}

fn write_sparse(file: &mut File, bytes: &[u8], block_size: BlockSize) -> io::Result<()> {
    let block_bytes = usize::from(block_size.bytes());
    for (index, block) in bytes.chunks_exact(block_bytes).enumerate() {
        if block.iter().any(|&byte| byte != 0) {
            file.seek(SeekFrom::Start((index * block_bytes) as u64))?;
            file.write_all(block)?;
        }
    }

    file.set_len(bytes.len() as u64)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mkext4: {error}");
            ExitCode::FAILURE
        }
    }
}
