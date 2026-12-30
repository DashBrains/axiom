//! What a caller asks about a directory before it changes one. An answer can
//! take several calls, and holds only while the directory stays as it is.

use alloc::collections::TryReserveError;
use alloc::vec::Vec;

use crate::cache::Budget;
use crate::directory::{DirectoryQuery, Positions, Room, record_bytes, valid_name};
use crate::inode::Names;
use crate::mistake::{Mistake, planted};
use crate::volume::{InodeQuery, ROOT};
use crate::{Corruption, DirStep, Error, Inode, InodeNumber, Kind};

use super::device::BlockWrite;
use super::names::check_named;
use super::{Handle, WritableVolume, WriteError};

/// Scans that can be under way or answered at the same time.
const PLACES: usize = 64;
/// Visits that reading one inode takes at most.
const INODE_VISITS: u8 = 4;
/// The visits of one call, without those for the inode that it finds.
const SCAN_VISITS: u16 = 60;
/// Visits for `..` in a directory with the deepest tree. An index doubles them.
const PARENT_VISITS: u8 = 12;

/// Names one scan of one mount.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanId {
    mount: u64,
    number: u64,
}

/// What a change must know about a directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Question<'a> {
    /// Whether a directory has a name. `.` and `..` are no names here.
    Find { directory: Handle, name: &'a [u8] },
    /// Whether a directory has only `.` and `..`.
    Empty { directory: Handle },
    /// Whether `target` is the directory `moved` or lies below it.
    Ancestry { moved: Handle, target: Handle },
}

/// The answer to a [`Question`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answer {
    /// The caller must continue the scan.
    More,
    /// The name leads to this file.
    Found {
        file: Handle,
        kind: Kind,
    },
    /// Nothing has the name.
    Missing,
    /// Nothing has the name, but the directory takes a new one only after
    /// [`WritableVolume::drop_index`].
    MissingInIndex,
    Empty,
    NotEmpty,
    /// The target is the moved directory, or lies below it.
    Below,
    /// The target lies elsewhere.
    Apart,
}

#[derive(Clone, Copy)]
pub(super) struct Name {
    length: u8,
    bytes: [u8; 255],
}

impl Name {
    /// `None` for a name that no change accepts.
    fn new(name: &[u8]) -> Option<Self> {
        if !valid_name(name) || matches!(name, b"." | b"..") {
            return None;
        }
        let mut bytes = [0; 255];
        bytes.get_mut(..name.len())?.copy_from_slice(name);

        Some(Self {
            length: u8::try_from(name.len()).ok()?,
            bytes,
        })
    }

    pub(super) fn bytes(&self) -> &[u8] {
        self.bytes
            .get(..usize::from(self.length))
            .unwrap_or_default()
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "a place keeps a name in itself, and allocates nothing"
)]
#[derive(Clone, Copy)]
enum Kept {
    Find { directory: Handle, name: Name },
    Empty { directory: Handle },
    Ancestry { moved: Handle, target: Handle },
}

impl Kept {
    /// The directory whose entries decide the answer.
    fn directory(&self) -> Option<InodeNumber> {
        match self {
            Self::Find { directory, .. } | Self::Empty { directory } => Some(directory.id.number),
            Self::Ancestry { .. } => None,
        }
    }

    fn names(&self, number: InodeNumber) -> bool {
        match self {
            Self::Find { directory, .. } | Self::Empty { directory } => {
                directory.id.number == number
            }
            Self::Ancestry { moved, target } => {
                moved.id.number == number || target.id.number == number
            }
        }
    }
}

/// How far a scan is.
#[derive(Clone, Copy)]
struct Progress {
    /// The next byte of the directory.
    offset: u64,
    /// The block with the entry, or the first one with room for it.
    block: Option<u64>,
    /// The entry `..` of the directory.
    parent: Option<InodeNumber>,
    /// The next directory on the way up.
    at: InodeNumber,
    /// Directories on the way up so far.
    steps: u64,
    /// A directory that the way has already passed. A way that never ends
    /// comes back to it.
    mark: InodeNumber,
    answer: Option<Answer>,
}

struct Place {
    number: u64,
    /// When a call last named the scan.
    used: u64,
    question: Kept,
    progress: Progress,
}

/// The scans of a mount.
pub(super) struct Scans {
    places: Vec<Place>,
    /// Counts scans and their uses, so no number comes twice.
    clock: u64,
}

/// A name in a directory, as a complete scan found it.
pub(super) struct Named {
    pub(super) directory: Handle,
    pub(super) name: Name,
    pub(super) answer: Answer,
    /// The block with the entry, or the first one with room for it.
    pub(super) block: Option<u64>,
}

impl Scans {
    pub(super) fn allocate() -> Result<Self, TryReserveError> {
        let mut places = Vec::new();
        places.try_reserve_exact(PLACES)?;

        Ok(Self { places, clock: 0 })
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.places.len()
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;

        self.clock
    }

    /// Takes a free place, or the one that was idle longest.
    fn start(&mut self, question: Kept, progress: Progress) -> u64 {
        let number = self.tick();
        if self.places.len() == PLACES
            && let Some(idle) = (0..self.places.len())
                .min_by_key(|&index| self.places.get(index).map(|place| place.used))
        {
            self.places.swap_remove(idle);
        }
        self.places.push(Place {
            number,
            used: number,
            question,
            progress,
        });

        number
    }

    fn get(&mut self, scan: ScanId) -> Result<&mut Place, WriteError> {
        let now = self.tick();
        let place = self
            .places
            .iter_mut()
            .find(|place| place.number == scan.number)
            .ok_or(WriteError::Stale)?;
        place.used = now;

        Ok(place)
    }

    pub(super) fn end(&mut self, scan: ScanId) {
        self.places.retain(|place| place.number != scan.number);
    }

    /// Ends the scans whose answer depends on the entries of this directory.
    pub(super) fn directory_changed(&mut self, directory: Handle) {
        if !planted(Mistake::KeepScans) {
            let number = Some(directory.id.number);
            self.places
                .retain(|place| place.question.directory() != number);
        }
    }

    /// Ends every scan that names this directory.
    pub(super) fn directory_removed(&mut self, directory: Handle) {
        self.places
            .retain(|place| !place.question.names(directory.id.number));
    }

    /// Ends every scan that depends on the way from a directory to the root.
    pub(super) fn parent_changed(&mut self) {
        if !planted(Mistake::KeepAncestry) {
            self.places
                .retain(|place| place.question.directory().is_some());
        }
    }
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Starts to look for an answer, which [`Self::continue_scan`] returns. A
    /// change takes the scan in the place of a name, so that both speak of the
    /// same entry.
    ///
    /// The scan ends when a change that used it succeeds, when its directory
    /// changes or is removed, with [`Self::end_scan`], or when a new scan needs
    /// its place because the 63 others were used after it. One for
    /// [`Question::Ancestry`] also ends when any directory gets another parent.
    /// Changes of files, of metadata, and of other directories end no scan. The
    /// caller must end each scan that no change has used.
    ///
    /// # Errors
    ///
    /// `InvalidName`, also for `.` and `..`, `NotDirectory`, `NotFound` for the
    /// way to a directory without a name, and every error of [`Self::inode`]. No
    /// other scan ends then.
    pub fn scan(&mut self, question: Question<'_>) -> Result<ScanId, WriteError> {
        let kept = match question {
            Question::Find { directory, name } => {
                let name = Name::new(name).ok_or(WriteError::InvalidName)?;
                self.directory(directory, &mut Budget::new())?;
                Kept::Find { directory, name }
            }
            Question::Empty { directory } => {
                self.directory(directory, &mut Budget::new())?;
                Kept::Empty { directory }
            }
            Question::Ancestry { moved, target } => {
                for directory in [moved, target] {
                    check_named(&self.directory(directory, &mut Budget::new())?)?;
                }
                Kept::Ancestry { moved, target }
            }
        };
        let at = match question {
            Question::Find { directory, .. } | Question::Empty { directory } => directory,
            Question::Ancestry { target, .. } => target,
        };
        let progress = Progress {
            offset: 0,
            block: None,
            parent: None,
            at: at.id.number,
            steps: 0,
            mark: at.id.number,
            answer: None,
        };

        Ok(ScanId {
            mount: self.reader.mount,
            number: self.scans.start(kept, progress),
        })
    }

    /// Goes on with a scan. The caller repeats the call while the answer is
    /// `More`. Later calls give the same answer again.
    ///
    /// # Errors
    ///
    /// `WrongVolume` for a scan of another mount, and `Stale` for one that has
    /// ended. After a failed read, the call can be repeated. Damaged metadata
    /// does not freeze the volume here.
    pub fn continue_scan(&mut self, scan: ScanId) -> Result<Answer, WriteError> {
        self.check_scan(scan)?;
        let place = self.scans.get(scan)?;
        let question = place.question;
        let mut progress = place.progress;
        if let Some(answer) = progress.answer {
            return Ok(answer);
        }

        let answer = match question {
            Kept::Find { directory, name } => self.find_name((directory, &name), &mut progress)?,
            Kept::Empty { directory } => self.find_any(directory, &mut progress)?,
            Kept::Ancestry { moved, .. } => self.go_up(moved, &mut progress)?,
        };
        progress.answer = Some(answer).filter(|&answer| answer != Answer::More);
        self.scans.get(scan)?.progress = progress;

        Ok(answer)
    }

    /// Frees the place of a scan. One that has already ended is no error.
    ///
    /// # Errors
    ///
    /// `WrongVolume` for a scan of another mount.
    pub fn end_scan(&mut self, scan: ScanId) -> Result<(), WriteError> {
        self.check_scan(scan)?;
        self.scans.end(scan);

        Ok(())
    }

    pub(super) fn check_scan(&self, scan: ScanId) -> Result<(), WriteError> {
        if scan.mount != self.reader.mount {
            return Err(WriteError::WrongVolume);
        }

        Ok(())
    }

    /// The name, directory, and answer of a complete scan for a name.
    pub(super) fn named(&mut self, scan: ScanId) -> Result<Named, WriteError> {
        self.check_scan(scan)?;
        let place = self.scans.get(scan)?;
        let Kept::Find { directory, name } = place.question else {
            return Err(WriteError::WrongScan);
        };

        Ok(Named {
            directory,
            name,
            answer: place.progress.answer.ok_or(WriteError::WrongScan)?,
            block: place.progress.block,
        })
    }

    /// Checks that a complete scan found nothing in `directory`. Returns the
    /// parent that its entry `..` names.
    pub(super) fn found_empty(
        &mut self,
        scan: Option<ScanId>,
        directory: Handle,
    ) -> Result<InodeNumber, WriteError> {
        let scan = scan.ok_or(WriteError::WrongScan)?;
        self.check_scan(scan)?;
        let place = self.scans.get(scan)?;
        if !matches!(place.question, Kept::Empty { directory: kept } if kept == directory) {
            return Err(WriteError::WrongScan);
        }
        match place.progress.answer {
            Some(Answer::Empty) => {}
            Some(Answer::NotEmpty) => return Err(WriteError::NotEmpty),
            _ => return Err(WriteError::WrongScan),
        }

        place.progress.parent.ok_or(WriteError::WrongScan)
    }

    /// Checks that a complete scan found `target` outside `moved`.
    pub(super) fn found_apart(
        &mut self,
        scan: Option<ScanId>,
        (moved, target): (Handle, Handle),
    ) -> Result<(), WriteError> {
        let scan = scan.ok_or(WriteError::WrongScan)?;
        self.check_scan(scan)?;
        let place = self.scans.get(scan)?;
        let same = matches!(
            place.question,
            Kept::Ancestry { moved: a, target: b } if (a, b) == (moved, target)
        );
        if !same {
            return Err(WriteError::WrongScan);
        }

        match place.progress.answer {
            Some(Answer::Apart) => Ok(()),
            Some(Answer::Below) if !planted(Mistake::IgnoreAncestry) => {
                Err(WriteError::BelowItself)
            }
            Some(Answer::Below) => Ok(()),
            _ => Err(WriteError::WrongScan),
        }
    }

    pub(super) fn directory(
        &mut self,
        file: Handle,
        budget: &mut Budget,
    ) -> Result<Inode, WriteError> {
        let inode = self.inode_with(file, budget)?;
        if inode.metadata.kind != Kind::Directory {
            return Err(WriteError::NotDirectory);
        }

        Ok(inode)
    }

    fn find_name(
        &mut self,
        (directory, name): (Handle, &Name),
        progress: &mut Progress,
    ) -> Result<Answer, WriteError> {
        let mut budget = Budget::with(SCAN_VISITS);
        let inode = self.directory(directory, &mut budget)?;
        let mut room = Room {
            needed: record_bytes(name.bytes()),
            block: progress.block,
        };
        let step = self
            .reader
            .scan_directory(
                &inode,
                DirectoryQuery {
                    from: inode.dir_position(progress.offset),
                    name: Some(name.bytes()),
                    positions: Positions::Exact,
                    room: Some(&mut room),
                    budget: &mut budget,
                },
            )
            .map_err(WriteError::from_read)?;
        progress.block = room.block;
        let (entry, next) = match step {
            DirStep::More(position) => {
                progress.offset = position.offset();
                return Ok(Answer::More);
            }
            DirStep::End if inode.is_indexed() => return Ok(Answer::MissingInIndex),
            DirStep::End => return Ok(Answer::Missing),
            DirStep::Entry { entry, next } => (entry, next),
        };

        let block_size = u64::from(self.reader.sb.geometry.block_size);
        // The next position lies behind the entry, at most at the block's end.
        progress.block = next.offset().checked_sub(1).map(|last| last / block_size);
        let damage = WriteError::Corrupted(Corruption::Inode(entry.inode.0));
        let file = self
            .reader
            .inode(entry.inode)
            .map_err(|error| found_by_name(error, damage))?;
        if file.metadata.kind != entry.kind {
            return Err(damage);
        }

        Ok(Answer::Found {
            file: self.handle_of(&file),
            kind: file.metadata.kind,
        })
    }

    fn find_any(
        &mut self,
        directory: Handle,
        progress: &mut Progress,
    ) -> Result<Answer, WriteError> {
        let mut budget = Budget::with(SCAN_VISITS);
        let inode = self.directory(directory, &mut budget)?;
        loop {
            let step = self
                .reader
                .scan_directory(
                    &inode,
                    DirectoryQuery {
                        from: inode.dir_position(progress.offset),
                        name: None,
                        positions: Positions::Exact,
                        room: None,
                        budget: &mut budget,
                    },
                )
                .map_err(WriteError::from_read)?;
            let next = match step {
                DirStep::More(position) => {
                    progress.offset = position.offset();
                    return Ok(Answer::More);
                }
                DirStep::End => return Ok(Answer::Empty),
                DirStep::Entry { entry, next } => {
                    match entry.name() {
                        b"." => {}
                        b".." => progress.parent = Some(entry.inode),
                        _ => return Ok(Answer::NotEmpty),
                    }
                    next
                }
            };
            progress.offset = next.offset();
        }
    }

    /// Follows the entries `..` from the target to the root.
    fn go_up(&mut self, moved: Handle, progress: &mut Progress) -> Result<Answer, WriteError> {
        let mut budget = Budget::with(SCAN_VISITS);
        loop {
            let at = progress.at;
            if at == moved.id.number {
                return Ok(Answer::Below);
            }
            if at == ROOT {
                return Ok(Answer::Apart);
            }
            let damage = WriteError::Corrupted(Corruption::Inode(at.0));
            if !budget.fits(INODE_VISITS + PARENT_VISITS) {
                return Ok(Answer::More);
            }

            let inode = self
                .reader
                .query_inode(
                    InodeQuery {
                        number: at,
                        names: Names::Required,
                    },
                    &mut budget,
                )
                .map_err(|error| found_by_name(error, damage))?;
            if inode.metadata.kind != Kind::Directory {
                return Err(damage);
            }
            let step = self
                .reader
                .scan_directory(
                    &inode,
                    DirectoryQuery {
                        from: inode.dir_position(0),
                        name: Some(b".."),
                        positions: Positions::Exact,
                        room: None,
                        budget: &mut budget,
                    },
                )
                .map_err(WriteError::from_read)?;
            let DirStep::Entry { entry, .. } = step else {
                return Err(damage);
            };
            if entry.inode == progress.mark {
                return Err(damage);
            }
            progress.at = entry.inode;
            progress.steps += 1;
            if progress.steps.is_power_of_two() {
                progress.mark = progress.at;
            }
        }
    }
}

/// An error for an inode that an entry names. A free one is damage.
fn found_by_name(error: Error, damage: WriteError) -> WriteError {
    if error == Error::NotFound {
        damage
    } else {
        WriteError::from_read(error)
    }
}
