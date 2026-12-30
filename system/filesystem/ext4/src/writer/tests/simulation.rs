//! A long mix of calls, cut at every write and flush.

use alloc::string::String;

use super::std::eprintln;

use super::super::volume::SyncScope;
use super::audit::audit;
use super::cuts::Plan;
use super::files::volume;
use super::life::{Life, NOTHING};
use super::recovery::{Checker, Counts, Depth};

/// One life after another, with about 200 calls.
pub(super) fn mix(name: &str, stream: u64, calls: usize) -> Life {
    let mut life = Life::new(volume(name), stream);
    life.open().unwrap();
    for call in 0..calls {
        let file = life.any_file();
        match life.random.below(20) {
            0..10 => {
                let fields = life.any_fields(file);
                life.change(file, fields).unwrap();
            }
            10 => life.change(file, NOTHING).unwrap(),
            11..14 => life.sync(SyncScope::All).unwrap(),
            14 => life.sync(SyncScope::Data).unwrap(),
            15 | 16 => life.read(file).unwrap(),
            17 | 18 => {
                life.sync(SyncScope::All).unwrap();
                life.volume.as_mut().unwrap().checkpoint().unwrap();
            }
            _ if call % 2 == 0 => {
                life.unmount().unwrap();
                life.open().unwrap();
            }
            _ => {}
        }
    }
    life.unmount().unwrap();

    life
}

/// A shorter mix, for the planted mistakes.
pub(super) fn short_mix(name: &str, stream: u64) -> Result<(), String> {
    let trace = mix(name, stream, 40).trace();

    Checker::new(&trace, Depth::Deep)
        .all(Plan::full(100, stream))
        .map(drop)
}

fn every_cut_is_legal(name: &str, stream: u64) -> Counts {
    let trace = mix(name, stream, 200).trace();
    audit(&trace).unwrap();
    let counts = Checker::new(&trace, Depth::Deep)
        .all(Plan::full(400, stream))
        .unwrap();
    eprintln!(
        "{name}: {} states of the model, {counts:?}",
        trace.states.len()
    );

    counts
}

#[test]
fn every_cut_of_a_mix_is_legal_on_list_1k() {
    every_cut_is_legal("list-1k", 1);
}

#[test]
fn every_cut_of_a_mix_is_legal_on_file_1k() {
    every_cut_is_legal("file-1k", 2);
}

#[test]
fn every_cut_of_a_mix_is_legal_on_list_4k() {
    every_cut_is_legal("list-4k", 3);
}

#[test]
fn every_cut_of_a_mix_is_legal_on_file_4k() {
    every_cut_is_legal("file-4k", 4);
}
