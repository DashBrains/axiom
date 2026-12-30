use alloc::vec::Vec;

use crate::Timestamp;
use crate::journal::{Image, Plan, Planner, Planning, State};
use crate::mistake::{Mistake, planted};

use super::device::{BlockWrite, Io, Persistence};
use super::log::{LogId, NewLog, Start};
use super::metadata::check_time;
use super::{OpenError, WritableVolume};

/// Images that one step writes home.
const IMAGES_PER_STEP: usize = 64;

/// A mount for writing, in steps of bounded work. It recovers what an earlier
/// mount of Axiom left behind. Stopping between two steps is as safe as a
/// power cut.
pub(crate) struct Opening<D> {
    io: Io<D>,
    now: Timestamp,
    random: [u8; 12],
    stage: Stage,
}

enum Stage {
    Start,
    Plan(Planner),
    /// The images from this index on are not home yet.
    Replay(Plan, usize),
    Ready(Plan),
}

#[expect(
    clippy::large_enum_variant,
    reason = "one value for each step of a mount"
)]
pub(crate) enum OpenStep<D> {
    More(Opening<D>),
    Ready(WritableVolume<D>),
}

impl<D: BlockWrite> Opening<D> {
    /// Takes the time for the commit blocks of the mount, and 12 bytes that no
    /// earlier mount of any volume had.
    ///
    /// # Errors
    ///
    /// The device cannot keep the promises of a writable volume, or the time
    /// does not fit. Nothing was read or written.
    pub(crate) fn new(device: D, now: Timestamp, random: [u8; 12]) -> Result<Self, OpenError> {
        match device.persistence() {
            Persistence::Flush | Persistence::WriteThrough => {}
            Persistence::Unknown => return Err(OpenError::NoFlush),
            Persistence::ReadOnly => return Err(OpenError::ReadOnlyDevice),
        }
        check_time(now).map_err(|_| OpenError::InvalidTime)?;

        Ok(Self {
            io: Io::new(device),
            now,
            random,
            stage: Stage::Start,
        })
    }

    /// Does the next piece of work.
    ///
    /// # Errors
    ///
    /// A refused volume is unchanged. After a device failure, opening the
    /// volume again repeats the recovery.
    pub(crate) fn step(self) -> Result<OpenStep<D>, OpenError> {
        let Self {
            mut io,
            now,
            random,
            stage,
        } = self;
        let stage = match stage {
            Stage::Start => {
                // What the checks read must be what a power cut leaves.
                io.flush()?;
                Stage::Plan(Planner::new(&mut io)?)
            }
            Stage::Plan(planner) => match planner.step(&mut io)? {
                Planning::More(planner) => Stage::Plan(planner),
                Planning::Done(plan) => {
                    if plan.orphans {
                        return Err(OpenError::Orphans);
                    }
                    io.set_block_size(plan.sb.geometry.block_size);
                    #[cfg(test)]
                    if planted(Mistake::RenewBeforeReplay) {
                        renew_before_replay(&mut io, &plan, random)?;
                    }
                    Stage::Replay(plan, 0)
                }
            },
            Stage::Replay(mut plan, first) => {
                let end = first + IMAGES_PER_STEP;
                for image in plan.images.iter().skip(first).take(IMAGES_PER_STEP) {
                    io.write_block(image.block, &image.bytes)?;
                }
                if end < plan.images.len() {
                    Stage::Replay(plan, end)
                } else {
                    io.flush()?;
                    plan.images = Vec::<Image>::new();
                    Stage::Ready(plan)
                }
            }
            Stage::Ready(plan) => {
                return finish(io, plan, Mount { now, random }).map(OpenStep::Ready);
            }
        };

        Ok(OpenStep::More(Self {
            io,
            now,
            random,
            stage,
        }))
    }
}

/// Plants [`Mistake::RenewBeforeReplay`].
#[cfg(test)]
fn renew_before_replay<D: BlockWrite>(
    io: &mut Io<D>,
    plan: &Plan,
    random: [u8; 12],
) -> Result<(), OpenError> {
    use crate::journal::encode;

    let mut uuid = encode::uuid(&plan.header).unwrap_or_default();
    if plan.state != State::Ours || uuid[15] < 0x80 {
        return Ok(());
    }
    uuid.fill(0);
    uuid[..12].copy_from_slice(&random);
    let mut header = plan.header.clone();
    encode::Header {
        uuid,
        start: Start::First as u32,
        sequence: plan.sequence,
    }
    .write(&mut header, &plan.identity);
    io.write_block(plan.locations.physical(0).unwrap_or_default(), &header)?;
    io.flush()?;

    Ok(())
}

struct Mount {
    now: Timestamp,
    random: [u8; 12],
}

/// Everything after the replay. The images are home and durable.
fn finish<D: BlockWrite>(
    io: Io<D>,
    plan: Plan,
    mount: Mount,
) -> Result<WritableVolume<D>, OpenError> {
    let Mount { now, random } = mount;
    let state = plan.state;
    let sequence = plan.sequence;
    let next_sequence = plan.next_sequence.wrapping_add(1);
    let mut volume = WritableVolume::assemble(io, plan)?;
    let next = volume.log.id().next_at_mount(random);

    match state {
        State::Clean { owned } => volume.start(
            NewLog {
                id: if owned { next } else { LogId::random(random) },
                start: Start::Nothing,
                sequence,
            },
            now,
        )?,
        State::RepairThenMount if !planted(Mistake::StartAfterRepair) => volume.start(
            NewLog {
                id: next,
                start: Start::Nothing,
                sequence,
            },
            now,
        )?,
        // The number after the last transaction stays unused, so that a commit
        // block with it can only come from an earlier life of the log.
        State::Ours | State::RepairThenMount => volume.resume(
            NewLog {
                id: next,
                start: Start::First,
                sequence: next_sequence,
            },
            now,
        )?,
    }

    Ok(volume)
}
