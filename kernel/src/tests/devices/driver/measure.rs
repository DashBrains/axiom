//! Reads through the driver outside the kernel and through the one of the kernel, from the
//! same disk. The case prints the times and checks none of them, because they are those of
//! the host.
//!
//! The case also times a refused request, a shared-memory copy, and reading a file.
//! The client jobs include counters from dispatch through receipt of the timing report.

use alloc::string::String;
use alloc::vec::Vec;

use super::{Disk, Exit, Manager, PATIENT, Pair, Root, ends, slot_of};
use crate::arch::{self, testing::time_stamp};
use crate::console::println;
use crate::devices::registry;
use crate::scheduler::{self, clock};
use crate::tests::checks::Checks;
use crate::tests::hooks::user_calls;

/// Requests of each kind. A debug build is only a check that the measurement works.
const COUNT: u64 = if cfg!(debug_assertions) { 50 } else { 1000 };
/// Sectors of a request: 512 bytes, and 32 KiB.
const SECTORS: [usize; 2] = [1, 64];

pub(super) fn run(c: &mut Checks, disk: &mut Disk) {
    let clock = Clock::new();
    println!("udev-driver: {COUNT} requests of each kind, times in us: least, median, most");
    for sectors in SECTORS {
        let times = kernel_reads(disk, sectors);
        let bytes = sectors * virtio_blk::SECTOR_SIZE;
        println!(
            "udev-driver: read {bytes} in the kernel: {}",
            clock.show(times)
        );
    }

    let root = Root::new();
    let mut manager = Manager::new(&root);
    let pair = manager.pair(disk.place, PATIENT);
    let mut were_good = true;
    let jobs = [
        (String::from("a read of 512 bytes"), "time 1"),
        (String::from("a read of 32768 bytes"), "time 64"),
        (String::from("a request that is refused"), "time-refused"),
        (String::from("a copy of 32768 bytes"), "time-copy"),
        (
            String::from("512 bytes of a file of /disk"),
            "time-file 512",
        ),
        (
            String::from("32768 bytes of a file of /disk"),
            "time-file 32768",
        ),
    ];
    for (name, job) in jobs {
        let before = Counts::now((disk, &manager, &pair));
        let reply = manager.ask(&pair, &alloc::format!("{job} {COUNT}"));
        let after = Counts::now((disk, &manager, &pair));
        let times = parse(&reply);
        were_good &= times.is_some();
        println!(
            "udev-driver: {name} by the client: {}; {}",
            clock.show(times.unwrap_or_default()),
            after.since(&before),
        );
    }
    c.check("the client reads through the driver again and again")
        .equals(
            (were_good, manager.finish(pair)),
            (true, ends(Exit::Served)),
        );
}

/// The least, the median, and the most time, in steps of the time stamp counter.
fn parse(reply: &str) -> Option<[u64; 3]> {
    let times: Option<Vec<u64>> = reply.split(' ').map(|word| word.parse().ok()).collect();
    times?.try_into().ok()
}

/// Totals from before sending a job through receipt of the client's timing report.
struct Counts {
    /// Calls and switches of the client, and of the driver.
    programs: [[u64; 2]; 2],
    interrupts: u64,
}

impl Counts {
    fn now((disk, manager, pair): (&Disk, &Manager, &Pair)) -> Self {
        let (source, _) = registry::interrupt_entry(disk.place.address, 0).expect("its source");
        let programs = [pair.client, pair.driver].map(|program| {
            let slot = slot_of(manager.behind(program));
            [user_calls(slot), scheduler::switch_ins(slot)]
        });
        Self {
            programs,
            interrupts: source.deliveries(),
        }
    }

    fn since(&self, before: &Self) -> String {
        let mut programs = self.programs;
        for (program, before) in programs
            .iter_mut()
            .flatten()
            .zip(before.programs.as_flattened())
        {
            *program -= before;
        }
        let [
            [client_calls, client_switches],
            [driver_calls, driver_switches],
        ] = programs;
        alloc::format!(
            "job totals: calls {client_calls} + {driver_calls}, switches {client_switches} + \
             {driver_switches}, interrupts {}",
            self.interrupts - before.interrupts,
        )
    }
}

fn kernel_reads(disk: &mut Disk, sectors: usize) -> [u64; 3] {
    let Disk { place, spare, .. } = disk;
    registry::claim(place.address).expect("claim the disk");
    spare.enable().expect("turn decoding on");
    spare.reinitialize().expect("set the disk up again");
    let mut buffer = alloc::vec![0; sectors * virtio_blk::SECTOR_SIZE];
    let mut times: Vec<u64> = (0..COUNT)
        .map(|_| {
            let start = time_stamp();
            spare.read(0, &mut buffer).expect("read");
            time_stamp() - start
        })
        .collect();
    registry::release(place.address).expect("release the disk");

    times.sort_unstable();
    let at = |index: usize| times.get(index).copied().unwrap_or(0);
    [at(0), at(times.len() / 2), at(times.len() - 1)]
}

/// How fast the time stamp counter runs.
struct Clock {
    steps_per_second: u64,
}

impl Clock {
    fn new() -> Self {
        /// Ticks that it is compared with.
        const TICKS: u64 = 50;
        let at_or_after = |target| {
            loop {
                let tick = clock::ticks();
                if tick >= target {
                    break (tick, time_stamp());
                }
                core::hint::spin_loop();
            }
        };
        let (first, start) = at_or_after(clock::ticks() + 1);
        let (last, end) = at_or_after(first + TICKS);
        Self {
            steps_per_second: (end - start) * u64::from(arch::TICK_HZ) / (last - first),
        }
    }

    /// The times in microseconds, with one digit behind the point.
    fn show(&self, times: [u64; 3]) -> String {
        let [least, median, most] = times.map(|steps| {
            let tenths = u128::from(steps) * 10_000_000 / u128::from(self.steps_per_second.max(1));
            alloc::format!("{}.{}", tenths / 10, tenths % 10)
        });
        alloc::format!("{least}, {median}, {most}")
    }
}
