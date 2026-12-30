//! Loading and saving, through a [`Storage`] so the host can test every
//! failure.
//!
//! **Loading** reads the whole file into the buffer. A missing file is a
//! new, empty buffer; a directory, or a file over the buffer's size, is
//! refused before anything is read into the buffer.
//!
//! **Saving** never writes the file in place:
//! 1. create a temporary file beside it, `.edit-<n>.tmp`, with *exclusive*
//!    create, so an existing name (in any case, on a volume that ignores
//!    case) is never reused, trying `n` from 0 to [`TEMP_ATTEMPTS`];
//! 2. write the whole buffer to it, and close it;
//! 3. rename it over the file (the original must not be open: the editor
//!    closed it after loading);
//! 4. sync, and report whether that succeeded.
//!
//! Until step 3 starts, the file is untouched. A storage failure during the
//! rename can come after it replaced the file
//! ([`SaveError::may_have_replaced`]). A failed step removes the temporary
//! file again (and says so if it cannot).

use core::fmt;

use abi::AxiomError;
use abi::fs::MAX_PATH;

use crate::Line;

/// Temporary names tried before giving up.
pub const TEMP_ATTEMPTS: u32 = 16;

/// A path, as typed or given.
pub type Path = Line<MAX_PATH>;

/// What the editor needs from the file system. `File` is an open file.
///
/// Every method reports the file system's own error; the `# Errors` notes
/// name the ones the editor tells apart.
pub trait Storage {
    /// An open file.
    type File: Copy;

    /// Opens an existing file to read; returns it, whether it is a
    /// directory, and its size.
    ///
    /// # Errors
    ///
    /// `NotFound` if there is no such file, which loading takes for a new
    /// file; any other error fails the load.
    fn open(&mut self, path: &str) -> Result<(Self::File, bool, u64), AxiomError>;

    /// Creates a file that must not exist yet, to write.
    ///
    /// # Errors
    ///
    /// `AlreadyExists` if the name is taken, which saving answers with the
    /// next temporary name; any other error fails the save.
    fn create_new(&mut self, path: &str) -> Result<Self::File, AxiomError>;

    /// Reads at most `buffer.len()` bytes; 0 at the end.
    ///
    /// # Errors
    ///
    /// The file system's error, which fails the load.
    fn read(&mut self, file: Self::File, buffer: &mut [u8]) -> Result<usize, AxiomError>;

    /// Writes a prefix of `bytes`; returns its length.
    ///
    /// # Errors
    ///
    /// The file system's error, which fails the save.
    fn write(&mut self, file: Self::File, bytes: &[u8]) -> Result<usize, AxiomError>;

    /// Closes `file`; a failure to close cannot be acted on.
    fn close(&mut self, file: Self::File);

    /// Moves `from` to `to`, replacing a file there.
    ///
    /// # Errors
    ///
    /// The file system's error, which fails the save.
    fn rename(&mut self, from: &str, to: &str) -> Result<(), AxiomError>;

    /// Removes the file `path`.
    ///
    /// # Errors
    ///
    /// The file system's error; a temporary file that cannot be removed is
    /// reported to the user.
    fn unlink(&mut self, path: &str) -> Result<(), AxiomError>;

    /// Makes every completed change durable.
    ///
    /// # Errors
    ///
    /// The file system's error, which a save reports without failing.
    fn sync(&mut self) -> Result<(), AxiomError>;
}

/// What loading found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loaded {
    /// The file's `len` bytes are in the buffer.
    Existing(usize),
    /// There is no such file yet.
    New,
}

/// Why a file was not loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// The file has this many bytes, more than the buffer holds.
    TooLarge(u64),
    IsDirectory,
    Failed(AxiomError),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(size) => write!(f, "too large ({size} bytes)"),
            Self::IsDirectory => f.write_str("is a directory"),
            Self::Failed(error) => write!(f, "{error}"),
        }
    }
}

impl core::error::Error for LoadError {}

/// A length as the file system counts sizes.
fn size_of_len(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// Reads `path` into `buffer`.
///
/// # Errors
///
/// [`LoadError::IsDirectory`] for a directory; [`LoadError::TooLarge`] for
/// a file over `buffer.len()` bytes; [`LoadError::Failed`] when the file
/// system fails. A missing file is [`Loaded::New`], not an error.
pub fn load<S: Storage>(
    storage: &mut S,
    path: &str,
    buffer: &mut [u8],
) -> Result<Loaded, LoadError> {
    let (file, is_directory, size) = match storage.open(path) {
        Ok(opened) => opened,
        Err(AxiomError::NotFound) => return Ok(Loaded::New),
        Err(error) => return Err(LoadError::Failed(error)),
    };

    let result = if is_directory {
        Err(LoadError::IsDirectory)
    } else if size > size_of_len(buffer.len()) {
        Err(LoadError::TooLarge(size))
    } else {
        read_all(storage, file, buffer)
    };
    storage.close(file);

    result.map(Loaded::Existing)
}

fn read_all<S: Storage>(
    storage: &mut S,
    file: S::File,
    buffer: &mut [u8],
) -> Result<usize, LoadError> {
    let mut len = 0;
    while let Some(space) = buffer.get_mut(len..) {
        if space.is_empty() {
            return check_ends_here(storage, file, len);
        }

        match storage.read(file, space) {
            Ok(0) => break,
            Ok(count) => len += count.min(space.len()),
            Err(error) => return Err(LoadError::Failed(error)),
        }
    }

    Ok(len)
}

/// The buffer is full: the file must end exactly here.
fn check_ends_here<S: Storage>(
    storage: &mut S,
    file: S::File,
    len: usize,
) -> Result<usize, LoadError> {
    let mut probe = [0u8; 1];

    match storage.read(file, &mut probe) {
        Ok(0) => Ok(len),
        Ok(_) => Err(LoadError::TooLarge(size_of_len(len).saturating_add(1))),
        Err(error) => Err(LoadError::Failed(error)),
    }
}

/// The step of a save that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Create,
    Write,
    Rename,
}

/// A failed save: the file is as it was, unless [`Self::may_have_replaced`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveError {
    pub step: Step,
    pub error: AxiomError,
    /// The attempt number of a temporary file that could not be removed
    /// again (its path is [`temp_path`]`(target, n)`).
    pub left_behind: Option<u32>,
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(describe(self.error))
    }
}

impl core::error::Error for SaveError {}

impl SaveError {
    const fn at(step: Step, error: AxiomError) -> Self {
        Self {
            step,
            error,
            left_behind: None,
        }
    }

    /// Whether the new contents may already be in place. The rename also
    /// syncs, so a storage failure there can follow the replacement (V14);
    /// any other refusal changes nothing.
    pub fn may_have_replaced(&self) -> bool {
        self.step == Step::Rename && matches!(self.error, AxiomError::Io | AxiomError::Corrupted)
    }
}

/// A save whose new contents are in place under the file's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    pub bytes: usize,
    /// Whether the final sync succeeded.
    pub synced: Result<(), AxiomError>,
}

/// The temporary file's path for `target` and attempt `n`: the same
/// directory, so the rename never crosses volumes. `None` if the name would
/// not fit a path.
pub fn temp_path(target: &str, n: u32) -> Option<Path> {
    let directory = match target.rfind('/') {
        Some(slash) => target.get(..=slash)?,
        None => "",
    };
    let mut path = Path::new();
    write!(path, "{directory}.edit-{n}.tmp");

    // `Line` drops what does not fit; a cut name would be wrong.
    let fits = path.len() == directory.len() + ".edit-.tmp".len() + digits(n);
    fits.then_some(path)
}

fn digits(mut n: u32) -> usize {
    let mut count = 1;
    while n >= 10 {
        n /= 10;
        count += 1;
    }

    count
}

/// A temporary file created for a save.
struct TempFile<F> {
    /// The attempt number that gave it its name.
    attempt: u32,
    path: Path,
    file: F,
}

/// Saves `bytes` as `target`, as described in the module documentation.
///
/// # Errors
///
/// A [`SaveError`] naming the [`Step`] that failed; the file is as it was
/// unless [`SaveError::may_have_replaced`], and `left_behind` says if the
/// temporary file could not be removed.
pub fn save<S: Storage>(storage: &mut S, target: &str, bytes: &[u8]) -> Result<Saved, SaveError> {
    let name = target.rsplit('/').next().unwrap_or("");
    if name.is_empty() || name == "." || name == ".." {
        return Err(SaveError::at(Step::Create, AxiomError::InvalidPath));
    }

    let temp = create_temp(storage, target)?;
    let installed = write_temp(storage, &temp, bytes).and_then(|()| {
        storage
            .rename(temp.path.as_str(), target)
            .map_err(|error| SaveError::at(Step::Rename, error))
    });
    if let Err(mut error) = installed {
        error.left_behind = match storage.unlink(temp.path.as_str()) {
            // `NotFound`: the rename took it before it failed.
            Ok(()) | Err(AxiomError::NotFound) => None,
            Err(_) => Some(temp.attempt),
        };
        return Err(error);
    }

    Ok(Saved {
        bytes: bytes.len(),
        synced: storage.sync(),
    })
}

/// Creates the first free temporary file beside `target`.
fn create_temp<S: Storage>(storage: &mut S, target: &str) -> Result<TempFile<S::File>, SaveError> {
    for attempt in 0..TEMP_ATTEMPTS {
        let path = temp_path(target, attempt)
            .ok_or(SaveError::at(Step::Create, AxiomError::InvalidPath))?;

        match storage.create_new(path.as_str()) {
            Ok(file) => {
                return Ok(TempFile {
                    attempt,
                    path,
                    file,
                });
            }
            Err(AxiomError::AlreadyExists) => {}
            Err(error) => return Err(SaveError::at(Step::Create, error)),
        }
    }

    Err(SaveError::at(Step::Create, AxiomError::AlreadyExists))
}

/// Writes `bytes` to the temporary file and closes it.
fn write_temp<S: Storage>(
    storage: &mut S,
    temp: &TempFile<S::File>,
    bytes: &[u8],
) -> Result<(), SaveError> {
    let written = write_all(storage, temp.file, bytes);
    storage.close(temp.file);

    written.map_err(|error| SaveError::at(Step::Write, error))
}

fn write_all<S: Storage>(
    storage: &mut S,
    file: S::File,
    mut bytes: &[u8],
) -> Result<(), AxiomError> {
    while !bytes.is_empty() {
        let count = storage.write(file, bytes)?;
        if count == 0 {
            return Err(AxiomError::Io);
        }

        bytes = bytes.get(count..).unwrap_or(&[]);
    }

    Ok(())
}

/// A failure, as the user reads it.
pub fn describe(error: AxiomError) -> &'static str {
    match error {
        AxiomError::NoSpace => "no space left on the disk",
        AxiomError::Io => "I/O error, disk now read-only",
        AxiomError::Unsupported => "the disk is read-only",
        AxiomError::NotFound => "no such directory",
        AxiomError::InvalidPath => "invalid file name",
        AxiomError::AccessDenied => "permission denied",
        AxiomError::Busy => "the file is in use",
        AxiomError::IsDirectory => "a directory has that name",
        AxiomError::NotDirectory => "a file is in the way",
        AxiomError::AlreadyExists => "no free temporary name",
        AxiomError::OutOfMemory => "the file system is full",
        AxiomError::Corrupted => "the disk is damaged",
        AxiomError::InvalidHandle
        | AxiomError::InvalidArgument
        | AxiomError::WrongKind
        | AxiomError::NotEmpty
        | AxiomError::InvalidImage
        | AxiomError::PeerClosed
        | AxiomError::TimedOut
        | AxiomError::Unavailable
        | AxiomError::AbiMismatch
        | AxiomError::BufferTooSmall
        | AxiomError::TransferBlocked
        | AxiomError::TooManyCalls
        | AxiomError::OutcomeUnknown
        | AxiomError::PageUnavailable => "unexpected error",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::string::{String, ToString};
    use std::vec::Vec;

    use super::*;

    /// An in-memory directory tree of files, with failure injection.
    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, Vec<u8>>,
        directories: Vec<String>,
        /// Names compare without case (as on `/disk`).
        ignore_case: bool,
        open: BTreeMap<u32, (String, usize)>,
        next: u32,
        fail_create: Option<AxiomError>,
        /// Fail writes once this many bytes are in the file.
        fail_write_after: Option<(usize, AxiomError)>,
        fail_rename: Option<AxiomError>,
        /// Rename the file, then fail, as when the rename's own sync fails.
        fail_after_rename: Option<AxiomError>,
        fail_unlink: Option<AxiomError>,
        fail_sync: Option<AxiomError>,
        syncs: usize,
    }

    impl Fake {
        fn key(&self, path: &str) -> String {
            let found = self
                .files
                .keys()
                .find(|name| self.ignore_case && name.eq_ignore_ascii_case(path));
            found.cloned().unwrap_or_else(|| path.to_string())
        }

        fn parent_exists(&self, path: &str) -> bool {
            match path.rfind('/') {
                Some(slash) => self.directories.iter().any(|d| d == &path[..slash]),
                None => true,
            }
        }
    }

    impl Storage for Fake {
        type File = u32;

        fn open(&mut self, path: &str) -> Result<(u32, bool, u64), AxiomError> {
            if self.directories.iter().any(|d| d == path) {
                self.next += 1;
                self.open.insert(self.next, (String::new(), 0));
                return Ok((self.next, true, 0));
            }
            let key = self.key(path);
            let size = self.files.get(&key).ok_or(AxiomError::NotFound)?.len();
            self.next += 1;
            self.open.insert(self.next, (key, 0));
            Ok((self.next, false, u64::try_from(size).unwrap()))
        }

        fn create_new(&mut self, path: &str) -> Result<u32, AxiomError> {
            if let Some(error) = self.fail_create {
                return Err(error);
            }
            if !self.parent_exists(path) {
                return Err(AxiomError::NotFound);
            }
            let key = self.key(path);
            if self.files.contains_key(&key) {
                return Err(AxiomError::AlreadyExists);
            }
            self.files.insert(key.clone(), Vec::new());
            self.next += 1;
            self.open.insert(self.next, (key, 0));
            Ok(self.next)
        }

        fn read(&mut self, file: u32, buffer: &mut [u8]) -> Result<usize, AxiomError> {
            let (name, offset) = self.open.get_mut(&file).ok_or(AxiomError::InvalidHandle)?;
            let data = self.files.get(name.as_str()).map_or(&[][..], Vec::as_slice);
            // Short reads, as a real file system may give.
            let count = buffer.len().min(data.len() - *offset).min(1000);
            buffer[..count].copy_from_slice(&data[*offset..*offset + count]);
            *offset += count;
            Ok(count)
        }

        fn write(&mut self, file: u32, bytes: &[u8]) -> Result<usize, AxiomError> {
            let (name, _) = self.open.get(&file).ok_or(AxiomError::InvalidHandle)?;
            let data = self
                .files
                .get_mut(name.as_str())
                .ok_or(AxiomError::NotFound)?;
            if let Some((limit, error)) = self.fail_write_after
                && data.len() + bytes.len().min(1024) > limit
            {
                return Err(error);
            }
            let count = bytes.len().min(1024);
            data.extend_from_slice(&bytes[..count]);
            Ok(count)
        }

        fn close(&mut self, file: u32) {
            self.open.remove(&file);
        }

        fn rename(&mut self, from: &str, to: &str) -> Result<(), AxiomError> {
            if let Some(error) = self.fail_rename {
                return Err(error);
            }
            if self.directories.iter().any(|d| d == to) {
                return Err(AxiomError::IsDirectory);
            }
            let data = self
                .files
                .remove(&self.key(from))
                .ok_or(AxiomError::NotFound)?;
            let key = self.key(to);
            self.files.insert(key, data);
            self.fail_after_rename.map_or(Ok(()), Err)
        }

        fn unlink(&mut self, path: &str) -> Result<(), AxiomError> {
            if let Some(error) = self.fail_unlink {
                return Err(error);
            }
            let key = self.key(path);
            self.files
                .remove(&key)
                .map(|_| ())
                .ok_or(AxiomError::NotFound)
        }

        fn sync(&mut self) -> Result<(), AxiomError> {
            self.syncs += 1;
            self.fail_sync.map_or(Ok(()), Err)
        }
    }

    fn fake() -> Fake {
        let mut fake = Fake {
            directories: vec!["dir".into()],
            ..Fake::default()
        };
        fake.files
            .insert("dir/a.txt".into(), b"old contents".to_vec());
        fake
    }

    fn names(fake: &Fake) -> Vec<&str> {
        fake.files.keys().map(String::as_str).collect()
    }

    #[test]
    fn loads_existing_new_oversized_and_directories() {
        let mut fake = fake();
        let mut buffer = [0u8; 32];
        assert_eq!(
            load(&mut fake, "dir/a.txt", &mut buffer),
            Ok(Loaded::Existing(12))
        );
        assert_eq!(&buffer[..12], b"old contents");
        assert_eq!(load(&mut fake, "dir/new.txt", &mut buffer), Ok(Loaded::New));
        assert_eq!(
            load(&mut fake, "dir", &mut buffer),
            Err(LoadError::IsDirectory)
        );
        let mut small = [0u8; 11];
        assert_eq!(
            load(&mut fake, "dir/a.txt", &mut small),
            Err(LoadError::TooLarge(12))
        );
        let mut exact = [0u8; 12];
        assert_eq!(
            load(&mut fake, "dir/a.txt", &mut exact),
            Ok(Loaded::Existing(12))
        );
        assert!(fake.open.is_empty(), "every file is closed again");
        fake.files.insert("big".into(), vec![7; 5000]);
        let mut large = [0u8; 5000];
        assert_eq!(
            load(&mut fake, "big", &mut large),
            Ok(Loaded::Existing(5000)),
            "short reads"
        );
    }

    #[test]
    fn a_file_that_grows_past_the_buffer_is_refused() {
        let mut fake = fake();
        // `open` reports the old size; the file then has more.
        struct Growing(Fake);
        impl Storage for Growing {
            type File = u32;
            fn open(&mut self, path: &str) -> Result<(u32, bool, u64), AxiomError> {
                let (file, directory, _) = self.0.open(path)?;
                Ok((file, directory, 4))
            }
            fn create_new(&mut self, path: &str) -> Result<u32, AxiomError> {
                self.0.create_new(path)
            }
            fn read(&mut self, file: u32, buffer: &mut [u8]) -> Result<usize, AxiomError> {
                self.0.read(file, buffer)
            }
            fn write(&mut self, file: u32, bytes: &[u8]) -> Result<usize, AxiomError> {
                self.0.write(file, bytes)
            }
            fn close(&mut self, file: u32) {
                self.0.close(file)
            }
            fn rename(&mut self, from: &str, to: &str) -> Result<(), AxiomError> {
                self.0.rename(from, to)
            }
            fn unlink(&mut self, path: &str) -> Result<(), AxiomError> {
                self.0.unlink(path)
            }
            fn sync(&mut self) -> Result<(), AxiomError> {
                self.0.sync()
            }
        }
        fake.files.insert("f".into(), b"0123456789".to_vec());
        let mut growing = Growing(fake);
        let mut buffer = [0u8; 4];
        assert_eq!(
            load(&mut growing, "f", &mut buffer),
            Err(LoadError::TooLarge(5))
        );
    }

    #[test]
    fn saves_through_a_temporary_file_and_a_rename() {
        let mut fake = fake();
        let contents = vec![b'x'; 3000];
        let saved = save(&mut fake, "dir/a.txt", &contents).unwrap();
        assert_eq!(
            saved,
            Saved {
                bytes: 3000,
                synced: Ok(())
            }
        );
        assert_eq!(fake.files["dir/a.txt"], contents);
        assert_eq!(names(&fake), ["dir/a.txt"], "no temporary file is left");
        assert_eq!(fake.syncs, 1);
        // A new file, and the base directory itself.
        save(&mut fake, "dir/b.txt", b"b").unwrap();
        save(&mut fake, "top.txt", b"t").unwrap();
        assert_eq!(names(&fake), ["dir/a.txt", "dir/b.txt", "top.txt"]);
        // An empty buffer saves an empty file.
        save(&mut fake, "dir/b.txt", b"").unwrap();
        assert_eq!(fake.files["dir/b.txt"], b"");
    }

    #[test]
    fn temporary_names_never_reuse_an_existing_name_in_any_case() {
        let mut fake = fake();
        fake.ignore_case = true;
        fake.files
            .insert("dir/.EDIT-0.TMP".into(), b"keep".to_vec());
        fake.files
            .insert("dir/.edit-1.tmp".into(), b"keep too".to_vec());
        save(&mut fake, "dir/a.txt", b"new").unwrap();
        assert_eq!(fake.files["dir/a.txt"], b"new");
        assert_eq!(fake.files["dir/.EDIT-0.TMP"], b"keep");
        assert_eq!(fake.files["dir/.edit-1.tmp"], b"keep too");
        assert_eq!(fake.files.len(), 3);
        for n in 0..TEMP_ATTEMPTS {
            fake.files.insert(format!("dir/.edit-{n}.tmp"), Vec::new());
        }
        let error = save(&mut fake, "dir/a.txt", b"newer").unwrap_err();
        assert_eq!(
            (error.step, error.error),
            (Step::Create, AxiomError::AlreadyExists)
        );
        assert_eq!(fake.files["dir/a.txt"], b"new");
        assert_eq!(temp_path("a/b/c", 12).unwrap().as_str(), "a/b/.edit-12.tmp");
        assert!(
            temp_path(&"d/".repeat(127), 0).is_none(),
            "too long for a path"
        );
    }

    #[test]
    fn every_failure_leaves_the_file_as_it_was() {
        for (step, setup) in [
            (
                Step::Create,
                &(|f: &mut Fake| f.fail_create = Some(AxiomError::Unsupported))
                    as &dyn Fn(&mut Fake),
            ),
            (Step::Write, &|f: &mut Fake| {
                f.fail_write_after = Some((2048, AxiomError::NoSpace))
            }),
            (Step::Write, &|f: &mut Fake| {
                f.fail_write_after = Some((0, AxiomError::Io))
            }),
            (Step::Rename, &|f: &mut Fake| {
                f.fail_rename = Some(AxiomError::Busy)
            }),
        ] {
            let mut fake = fake();
            setup(&mut fake);
            let error = save(&mut fake, "dir/a.txt", &[b'y'; 5000]).unwrap_err();
            assert_eq!(error.step, step);
            assert!(error.left_behind.is_none());
            assert_eq!(fake.files["dir/a.txt"], b"old contents");
            assert_eq!(
                names(&fake),
                ["dir/a.txt"],
                "{step:?}: the temporary file is gone"
            );
            assert_eq!(fake.syncs, 0, "nothing to sync after a failure");
        }
    }

    #[test]
    fn a_temporary_file_that_cannot_be_removed_is_reported() {
        let mut fake = fake();
        fake.fail_write_after = Some((0, AxiomError::Io));
        fake.fail_unlink = Some(AxiomError::Io);
        let error = save(&mut fake, "dir/a.txt", b"zz").unwrap_err();
        assert_eq!(error.left_behind, Some(0));
        assert_eq!(fake.files["dir/a.txt"], b"old contents");
    }

    #[test]
    fn a_storage_failure_in_the_rename_leaves_the_outcome_unknown() {
        for (error, unknown) in [
            (AxiomError::Io, true),
            (AxiomError::Corrupted, true),
            (AxiomError::Busy, false),
        ] {
            let mut fake = fake();
            if unknown {
                fake.fail_after_rename = Some(error);
            } else {
                fake.fail_rename = Some(error);
            }

            let failure = save(&mut fake, "dir/a.txt", b"new").unwrap_err();
            assert_eq!((failure.step, failure.error), (Step::Rename, error));
            assert_eq!(failure.may_have_replaced(), unknown, "{error:?}");
            assert_eq!(fake.files["dir/a.txt"] == b"new", unknown);
            assert_eq!(names(&fake), ["dir/a.txt"]);
            assert_eq!(failure.left_behind, None, "no temporary file to name");
        }
    }

    #[test]
    fn a_failed_sync_is_reported_after_the_contents_are_in_place() {
        let mut fake = fake();
        fake.fail_sync = Some(AxiomError::Io);
        let saved = save(&mut fake, "dir/a.txt", b"new").unwrap();
        assert_eq!(saved.synced, Err(AxiomError::Io));
        assert_eq!(fake.files["dir/a.txt"], b"new");
    }

    #[test]
    fn bad_targets_are_refused_before_anything_is_created() {
        let mut fake = fake();
        for target in ["", "dir/", "dir/..", "."] {
            let error = save(&mut fake, target, b"x").unwrap_err();
            assert_eq!(
                (error.step, error.error),
                (Step::Create, AxiomError::InvalidPath),
                "{target}"
            );
        }
        let error = save(&mut fake, "missing/a.txt", b"x").unwrap_err();
        assert_eq!(error.error, AxiomError::NotFound);
        let error = save(&mut fake, "dir", b"x").unwrap_err();
        assert_eq!(
            (error.step, error.error),
            (Step::Rename, AxiomError::IsDirectory)
        );
        assert_eq!(names(&fake), ["dir/a.txt"]);
    }

    #[test]
    fn the_three_storage_failures_read_differently() {
        let messages = [AxiomError::NoSpace, AxiomError::Io, AxiomError::Unsupported].map(describe);
        assert_eq!(messages[0], "no space left on the disk");
        assert_eq!(messages[1], "I/O error, disk now read-only");
        assert_eq!(messages[2], "the disk is read-only");
    }

    #[test]
    fn load_and_save_errors_describe_themselves() {
        assert_eq!(LoadError::TooLarge(9).to_string(), "too large (9 bytes)");
        assert_eq!(LoadError::IsDirectory.to_string(), "is a directory");
        assert_eq!(
            LoadError::Failed(AxiomError::NotFound).to_string(),
            AxiomError::NotFound.to_string()
        );

        let save = SaveError::at(Step::Create, AxiomError::AlreadyExists);
        assert_eq!(save.to_string(), "no free temporary name");
    }
}
