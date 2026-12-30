use crate::Timestamp;
use crate::journal::{Plan, Planner, Planning, State};
use crate::mistake::{Mistake, planted};

use super::device::{BlockWrite, Io, Persistence};
use super::log::{LogId, NewLog, Start};
use super::metadata::check_time;
use super::{OpenError, WritableVolume};

/// A mount for writing, in steps of bounded work. It recovers what an earlier
/// mount of Axiom left behind. Stopping between two steps is as safe as a
/// power cut.
pub(crate) struct Opening<D> {
    now: Timestamp,
    random: [u8; 12],
    stage: Stage<D>,
}

enum Stage<D> {
    Start(Io<D>),
    Plan(Io<D>, Planner),
    Check(Io<D>, Plan),
    /// The images after this block are not home yet.
    Replay(Checked<D>, Option<u64>),
    Ready(Checked<D>),
}

/// A volume that passed every check. Until the replay ends, it sees the images
/// of the log in memory.
struct Checked<D> {
    volume: WritableVolume<D>,
    state: State,
    /// The number in the header.
    sequence: u32,
    /// The number after the last transaction of the log.
    next_sequence: u32,
}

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
            now,
            random,
            stage: Stage::Start(Io::new(device)),
        })
    }

    /// Does the next piece of work.
    ///
    /// # Errors
    ///
    /// A refused volume is unchanged. After a device failure, opening the
    /// volume again repeats the recovery.
    pub(crate) fn step(self) -> Result<OpenStep<D>, OpenError> {
        let Self { now, random, stage } = self;
        let stage = match stage {
            Stage::Start(mut io) => {
                // What the checks read must be what a power cut leaves.
                io.flush()?;
                let planner = Planner::new(&mut io)?;
                Stage::Plan(io, planner)
            }
            Stage::Plan(mut io, planner) => match planner.step(&mut io)? {
                Planning::More(planner) => Stage::Plan(io, planner),
                Planning::Done(plan) => Stage::Check(io, plan),
            },
            Stage::Check(mut io, plan) => {
                if plan.orphans {
                    return Err(OpenError::Orphans);
                }
                io.set_block_size(plan.sb.geometry.block_size);
                #[cfg(test)]
                if planted(Mistake::RenewBeforeReplay) {
                    renew_before_replay(&mut io, &plan, random)?;
                }
                let checked = Checked {
                    state: plan.state,
                    sequence: plan.sequence,
                    next_sequence: plan.next_sequence,
                    volume: WritableVolume::assemble(io, plan)?,
                };
                Stage::Replay(checked, None)
            }
            Stage::Replay(mut checked, after) => match checked.volume.replay(after)? {
                Some(last) => Stage::Replay(checked, Some(last)),
                None => Stage::Ready(checked),
            },
            Stage::Ready(checked) => {
                return finish(checked, Mount { now, random }).map(OpenStep::Ready);
            }
        };

        Ok(OpenStep::More(Self { now, random, stage }))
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
    checked: Checked<D>,
    mount: Mount,
) -> Result<WritableVolume<D>, OpenError> {
    let Checked {
        mut volume,
        state,
        sequence,
        next_sequence,
    } = checked;
    let Mount { now, random } = mount;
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
                sequence: next_sequence.wrapping_add(1),
            },
            now,
        )?,
    }

    Ok(volume)
}
