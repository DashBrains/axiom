use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use mkext4::{BlockSize, Set, generate};

fn run() -> Result<(), String> {
    let mut args = env::args_os().skip(1);
    let (Some(set), Some(block_size), Some(path), None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err(
            "usage: mkext4 <empty|tree|names|attributes|sparse|groups> <1024|2048|4096> <image>"
                .into(),
        );
    };
    let set = set
        .to_str()
        .and_then(Set::parse)
        .ok_or("unknown ext4 image set")?;
    let block_size = match block_size.to_str() {
        Some("1024") => BlockSize::KiB1,
        Some("2048") => BlockSize::KiB2,
        Some("4096") => BlockSize::KiB4,
        _ => return Err("block size must be 1024, 2048, or 4096".into()),
    };
    let path = PathBuf::from(path);
    let image = generate(set, block_size);
    let mut file = File::create_new(&path)
        .map_err(|error| format!("could not create {} ({error})", path.display()))?;
    let result = image
        .write_sparse(&mut file)
        .map_err(|error| format!("could not write {} ({error})", path.display()))
        .and_then(|()| {
            let mut manifest = io::stdout().lock();
            manifest
                .write_all(image.manifest().as_bytes())
                .and_then(|()| manifest.flush())
                .map_err(|error| format!("could not write manifest ({error})"))
        });
    if let Err(error) = result {
        drop(file);
        if let Err(cleanup) = fs::remove_file(&path) {
            return Err(format!(
                "{error}. Could not remove the partial image ({cleanup})"
            ));
        }
        return Err(error);
    }

    Ok(())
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
