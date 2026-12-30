use std::fs;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    #[expect(
        clippy::unwrap_used,
        reason = "a test cannot run without its private directory"
    )]
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "axiom-mkext4-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("could not remove {} ({error})", self.0.display());
        }
    }
}

#[test]
fn emits_sparse_image_and_manifest_and_refuses_to_overwrite() {
    let scratch = Scratch::new();
    let file = scratch.0.join("volume.img");
    let mut command = Command::new(env!("CARGO_BIN_EXE_mkext4"));
    command.args(["empty", "1024"]).arg(&file);

    let first = command.output().unwrap();
    let image = mkext4::empty(mkext4::BlockSize::KiB1);
    assert!(first.status.success());
    assert_eq!(first.stdout, image.manifest().as_bytes());
    assert_eq!(fs::read(&file).unwrap(), image.bytes());

    let duplicate = command.output().unwrap();
    assert!(!duplicate.status.success());
    assert!(duplicate.stdout.is_empty());
    assert_eq!(fs::read(&file).unwrap(), image.bytes());

    let invalid = Command::new(env!("CARGO_BIN_EXE_mkext4"))
        .args(["empty", "8192"])
        .arg(scratch.0.join("invalid.img"))
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(!scratch.0.join("invalid.img").exists());
}

#[test]
fn removes_its_image_when_the_manifest_cannot_be_written() {
    let scratch = Scratch::new();
    let file = scratch.0.join("volume.img");
    // Dropping the peer is not enough. A child of a parallel test can inherit it.
    let (output_side, _reader) = UnixStream::pair().unwrap();
    output_side.shutdown(Shutdown::Write).unwrap();
    let output_fd = OwnedFd::from(output_side);
    let output = Command::new(env!("CARGO_BIN_EXE_mkext4"))
        .args(["empty", "1024"])
        .arg(&file)
        .stdout(Stdio::from(output_fd))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!file.exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("could not write manifest"));
}
