//! Files with random extents, shortened, written, and grown at any byte, and cut
//! at every write.

use alloc::vec::Vec;

use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::super::write::WriteStep;
use super::audit::audit;
use super::bytes::Rng;
use super::cuts::Plan;
use super::disk::Image;
use super::files::{Attributes, Piece, Plant, one, plant, shrink_orphan_file, wide_volume};
use super::life::Life;
use super::orphans::{Pace, Script};
use super::recovery::{Checker, Depth};
use super::std::eprintln;
use super::walk::Layout;
use crate::InodeId;

const NAMES: [&str; 3] = ["a", "b", "c"];

/// Volumes for each form of orphans and each size of a block.
const ROUNDS: u64 = 8;

#[derive(Debug, Default)]
struct Counts {
    files: usize,
    /// Those that lie over the border of two groups.
    borders: usize,
    shortenings: usize,
    /// Those that end inside an extent, and inside one over a border.
    inside: usize,
    inside_borders: usize,
    disks: usize,
}

/// Up to twelve extents of 1 to 70 blocks. Every other one lies over a border.
fn random_pieces(random: &mut Rng) -> Vec<Piece> {
    let mut logical = 0;
    (0..=random.below(12))
        .map(|_| {
            logical += random.below(3) * random.below(9);
            let mut piece = one(logical).long(1 + random.below(70));
            logical += piece.length;
            if piece.length > 1 && random.below(2) == 0 {
                piece = piece.over_border(1 + random.below(piece.length - 1));
            }
            if random.below(3) == 0 {
                piece = piece.unwritten();
            }
            piece
        })
        .collect()
}

/// The root has room for four entries, and a node above the leaves for more.
fn random_depth(random: &mut Rng, leaves: usize) -> u16 {
    let least = match leaves {
        1 => 0,
        2..=4 => 1,
        _ => 2,
    };
    let depth = random.below(6).max(least);

    u16::try_from(depth).unwrap()
}

/// A wide volume without files of the tests. One block has the descriptors of 16
/// groups at least.
fn empty_volume(name: &str) -> Image {
    let mut empty = wide_volume(name, 16);
    shrink_orphan_file(&mut empty, 2);

    empty.flatten()
}

/// Gives the volume a file for each name.
fn random_files(empty: &Image, random: &mut Rng) -> (Image, [Vec<Piece>; 3]) {
    let files = NAMES.map(|_| random_pieces(random));
    let leaves: Vec<Vec<&[Piece]>> = files
        .iter()
        .map(|pieces| pieces.chunks(1 + random.below(4)).collect())
        .collect();
    let plants: Vec<_> = NAMES
        .iter()
        .zip(&leaves)
        .map(|(&name, leaves)| Plant {
            name,
            mode: 0o100_644,
            depth: random_depth(random, leaves.len()),
            leaves,
            attributes: Attributes::None,
        })
        .collect();
    let mut image = empty.clone();
    plant(&mut image, &plants);

    (image, files)
}

fn every_cut_is_legal(name: &str, stream: u64) {
    let empty = empty_volume(name);
    let layout = Layout::read(&empty);
    let mut counts = Counts::default();
    for round in 0..ROUNDS {
        let mut random = Rng::new(stream + round);
        let (image, files) = random_files(&empty, &mut random);

        let mut script = Script::on(image.flatten(), (Pace::Mixed, stream + round));
        for (name, pieces) in NAMES.iter().zip(&files) {
            let number = script.life.planted(name).number.0;
            let blocks = layout.blocks_of(&image, number);
            let mut at = 0;
            let borders: Vec<_> = pieces
                .iter()
                .map(|piece| {
                    let start = blocks[at] - layout.first;
                    at += piece.length;
                    start / layout.per_group != (start + piece.length - 1) / layout.per_group
                })
                .collect();
            counts.files += 1;
            counts.borders += borders.iter().filter(|&&border| border).count();
            for blocks in shorten_and_remove(&mut script, name) {
                counts.shortenings += 1;
                for (piece, &border) in pieces.iter().zip(&borders) {
                    if (piece.logical + 1..piece.logical + piece.length).contains(&blocks) {
                        counts.inside += 1;
                        counts.inside_borders += usize::from(border);
                    }
                }
            }
        }
        script.life.unmount().unwrap();

        let trace = script.life.trace();
        audit(&trace).unwrap();
        let checked = Checker::new(&trace, Depth::Flat)
            .all(Plan::full(10, stream + round))
            .unwrap_or_else(|error| panic!("round {round} on {name}: {error}"));
        counts.disks += checked.disks;
    }
    eprintln!("random extents on {name}: {counts:?}");
    assert!(counts.inside > 0 && counts.inside_borders > 0);
}

/// Shortens a file up to four times, and removes some at the end. Returns the
/// blocks that it kept each time.
fn shorten_and_remove(script: &mut Script, name: &str) -> Vec<usize> {
    let id = script.life.planted(name);
    let mut kept = Vec::new();
    let mut waits = false;
    for _ in 0..=script.life.random.below(4) {
        let size = script.life.tree().nodes[&id.number.0].size;
        if size == 0 {
            break;
        }
        let size = script.life.random.below(usize::try_from(size).unwrap());
        script.shorten_to(id, size);
        kept.push(size.div_ceil(script.life.layout().block));
        waits = true;
        while waits && script.life.random.below(8) != 0 {
            waits = script.life.go_on(id).unwrap() == Progress::More;
            script.pause();
        }
        // A mount finishes what still waits.
        if script.life.random.below(6) == 0 {
            script.remount();
            waits = false;
        }
    }
    if script.life.random.below(3) == 0 {
        script.unlink(name, Usage::InUse);
        script.release(id);
    } else if waits {
        while script.life.go_on(id).unwrap() == Progress::More {
            script.pause();
        }
        script.pause();
    }

    kept
}

#[derive(Debug, Default)]
struct WriteCounts {
    writes: usize,
    /// Calls that ended in a hole or in an unwritten extent, that changed bytes
    /// in place, and that made a file longer.
    holes: usize,
    unwritten: usize,
    in_place: usize,
    longer: usize,
    /// Runs over the border of two groups.
    borders: usize,
    grown: usize,
    shortened: usize,
    disks: usize,
}

/// Up to this many calls for each volume.
const CALLS: usize = 45;

/// Any calls on three files, also while one still waits for its shortening.
fn every_cut_of_writes_is_legal(name: &str, stream: u64) {
    let empty = empty_volume(name);
    let mut counts = WriteCounts::default();
    for round in 0..ROUNDS {
        let mut random = Rng::new(stream + round);
        let (image, _) = random_files(&empty, &mut random);
        let mut script = Script::on(image.flatten(), (Pace::Mixed, stream + round));
        script.life.allow_writes();
        for _ in 0..CALLS {
            let name = NAMES[script.life.random.below(NAMES.len())];
            random_call(&mut script, name, &mut counts);
        }
        script.life.unmount().unwrap();

        let trace = script.life.trace();
        audit(&trace).unwrap_or_else(|error| panic!("round {round} on {name}: {error}"));
        let checked = Checker::new(&trace, Depth::Flat)
            .all(Plan::full(10, stream + round))
            .unwrap_or_else(|error| panic!("round {round} on {name}: {error}"));
        counts.disks += checked.disks;
    }
    eprintln!("random writes on {name}: {counts:?}");
    for count in [
        counts.holes,
        counts.unwritten,
        counts.in_place,
        counts.longer,
        counts.borders,
        counts.grown,
        counts.shortened,
    ] {
        assert!(count > 0);
    }
}

fn random_call(script: &mut Script, name: &str, counts: &mut WriteCounts) {
    let life = &mut script.life;
    let block = life.layout().block;
    let id = life.planted(name);
    let size = usize::try_from(life.tree().nodes[&id.number.0].size).unwrap();
    match life.random.below(16) {
        0..9 => {
            let most = [40, block, 9 * block, 70 * block][life.random.below(4)];
            let mut offset = match life.random.below(3) {
                0 => size.saturating_sub(life.random.below(2 * block)),
                _ => life.random.below(size + 3 * block),
            };
            let mut length = 1 + life.random.below(most);
            // Ends of blocks are too rare at random.
            if life.random.below(3) == 0 {
                offset = offset / block * block;
            }
            if life.random.below(3) == 0 {
                length = (offset + length).next_multiple_of(block) - offset;
            }
            random_write(life, (id, offset, length), counts);
        }
        9 | 10 => {
            let more = 1 + life.random.below(4 * block);
            life.grow(id, (size + more) as u64).unwrap();
            life.read_around(id, (size as u64, more)).unwrap();
            counts.grown += 1;
        }
        11..14 if size > 0 => {
            // Most times only a little shorter, so that the files stay long.
            let least = [size.saturating_sub(6 * block), 0][usize::from(life.random.below(4) == 0)];
            let size = least + life.random.below(size - least);
            life.shorten_to(id, size as u64).unwrap();
            counts.shortened += 1;
        }
        14 => {
            life.go_on(id).unwrap();
        }
        15 if life.random.below(3) == 0 => script.remount(),
        _ => life.sync(SyncScope::Data).unwrap(),
    }
    // Several calls share a transaction.
    if script.life.random.below(3) == 0 {
        script.pause();
    }
}

/// One call, or a step of the shortening that it must finish first.
fn random_write(
    life: &mut Life,
    (id, offset, length): (InodeId, usize, usize),
    counts: &mut WriteCounts,
) {
    let block = life.layout().block;
    let before = life.tree().nodes[&id.number.0].clone();
    let step = life.write(id, (offset as u64, length)).unwrap();
    let WriteStep::Written(count) = step else {
        return;
    };
    counts.writes += 1;
    let at = before
        .content
        .binary_search_by_key(&(offset / block), |&(logical, _)| logical);
    match at.map(|at| before.content[at].1) {
        Err(_) => counts.holes += 1,
        Ok(None) => counts.unwritten += 1,
        Ok(Some(_)) => counts.in_place += 1,
    }
    counts.longer += usize::from((offset + count) as u64 > before.size);
    let first = life.place_of(id, offset / block);
    let last = life.place_of(id, (offset + count - 1) / block);
    counts.borders += usize::from(
        first.0 != last.0 && last.1 - first.1 == (offset + count - 1) / block - offset / block,
    );
    life.read_around(id, (offset as u64, count)).unwrap();
}

#[test]
fn random_writes_survive_every_cut_on_list_1k() {
    every_cut_of_writes_is_legal("list-1k", 5000);
}

#[test]
fn random_writes_survive_every_cut_on_file_1k() {
    every_cut_of_writes_is_legal("file-1k", 6000);
}

#[test]
fn random_writes_survive_every_cut_on_list_4k() {
    every_cut_of_writes_is_legal("list-4k", 7000);
}

#[test]
fn random_writes_survive_every_cut_on_file_4k() {
    every_cut_of_writes_is_legal("file-4k", 8000);
}

#[test]
fn random_extents_survive_every_cut_on_list_1k() {
    every_cut_is_legal("list-1k", 1000);
}

#[test]
fn random_extents_survive_every_cut_on_file_1k() {
    every_cut_is_legal("file-1k", 2000);
}

#[test]
fn random_extents_survive_every_cut_on_list_4k() {
    every_cut_is_legal("list-4k", 3000);
}

#[test]
fn random_extents_survive_every_cut_on_file_4k() {
    every_cut_is_legal("file-4k", 4000);
}
