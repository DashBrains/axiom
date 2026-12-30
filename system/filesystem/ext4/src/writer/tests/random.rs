//! Files with random extents, shortened to random sizes and cut at every write.

use alloc::vec::Vec;

use super::super::orphans::Usage;
use super::super::volume::Progress;
use super::audit::audit;
use super::bytes::Rng;
use super::cuts::Plan;
use super::files::{Attributes, Piece, Plant, one, plant, shrink_orphan_file, wide_volume};
use super::orphans::{Pace, Script};
use super::recovery::{Checker, Depth};
use super::std::eprintln;
use super::walk::Layout;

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

fn every_cut_is_legal(name: &str, stream: u64) {
    // One block has the descriptors of 16 groups at least.
    let mut empty = wide_volume(name, 16);
    shrink_orphan_file(&mut empty, 2);
    let empty = empty.flatten();
    let layout = Layout::read(&empty);
    let mut counts = Counts::default();
    for round in 0..ROUNDS {
        let mut random = Rng::new(stream + round);
        let files = NAMES.map(|_| random_pieces(&mut random));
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
                depth: random_depth(&mut random, leaves.len()),
                leaves,
                attributes: Attributes::None,
            })
            .collect();
        let mut image = empty.clone();
        plant(&mut image, &plants);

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
