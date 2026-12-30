//! Changes damaged volumes. A change that succeeds there may
//!
//! - change the inodes, directories, and trees that the call names, and the
//!   bitmaps, counts, and orphan entries that go with them;
//! - write to a block that a damaged tree or a damaged bitmap gives to its file,
//!   also if another file has it too;
//! - take an inode or a block that a damaged bitmap calls free.
//!
//! It may not change any other block or inode, write to fixed metadata without a
//! copy in the log, or break what it promises: the caller finds the new name,
//! size, and bytes. Another mount finds the same, but for files that the mount
//! itself changes. A name can be lost if damage calls a block of names free, or a
//! place of a bitmap. A change that fails leaves nothing behind, and one that
//! finds damage stops every later one.

#[cfg(test)]
#[path = "write_fuzz/ground.rs"]
mod ground;
#[cfg(test)]
#[path = "write_fuzz/guard.rs"]
mod guard;
#[cfg(test)]
#[path = "write_fuzz/harm.rs"]
mod harm;
#[cfg(test)]
#[path = "write_fuzz/log.rs"]
mod log;
#[path = "support/rng.rs"]
mod rng;
#[cfg(test)]
#[path = "write_fuzz/run.rs"]
mod run;
#[cfg(test)]
#[path = "write_fuzz/service.rs"]
mod service;
#[path = "support/sparse.rs"]
mod sparse;
