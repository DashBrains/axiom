// SPDX-License-Identifier: MPL-2.0

//! Linux process roles for the mixed workload.

use super::memory::{MADVISE, MAP_FLAGS, MINCORE, MMAP, MUNMAP, POPULATE_WRITE, READ_WRITE, memfd};
use super::probe::memory::PAGE;
use super::probe::mixed::{
    self, ALIAS, BLOCKS, CONTROL, Client, Control, Counts, Report, TARGET, TOTAL_RPCS,
};
use super::*;

const DUP: usize = 32;

fn unmap(address: usize) {
    assert_eq!(linux(MUNMAP, [address, PAGE, 0, 0, 0, 0]), 0, "munmap");
}

fn absent(address: usize) {
    let mut resident = 0u8;
    assert_eq!(
        linux(MINCORE, [address, PAGE, mut_ptr(&mut resident), 0, 0, 0]),
        -12,
        "leaked mapping at {address:#x}"
    );
}

fn map(fd: usize, address: usize) {
    assert_eq!(
        linux(MMAP, [address, PAGE, READ_WRITE, MAP_FLAGS, fd, 0]),
        address.cast_signed()
    );
    assert_eq!(linux(MADVISE, [address, PAGE, POPULATE_WRITE, 0, 0, 0]), 0);
}

fn duplicate(fd: usize) -> usize {
    usize::try_from(linux(DUP, [fd, 0, 0, 0, 0, 0])).expect("duplicate retained descriptor")
}

fn lowest_free(fd: usize) -> usize {
    let free = duplicate(fd);
    close(free);
    free
}

pub(super) fn run(output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>, pairs: usize) {
    let flags = MAP_FLAGS | 0x20 | 0x8000; // MAP_ANONYMOUS | MAP_POPULATE
    assert_eq!(
        linux(MMAP, [CONTROL, PAGE, READ_WRITE, flags, usize::MAX, 0]),
        CONTROL.cast_signed()
    );
    output
        .case_start(mixed::name(pairs))
        .expect("mixed case marker");
    drain();
    let mut children = [0; 3];
    for (cpu, child) in (1u32..).zip(children.iter_mut().take(pairs - 1)) {
        *child = linux(FORK, [0; 6]);
        if *child == 0 {
            pin(cpu as usize);
            let mut samples = [0; BLOCKS];
            let (counts, _) = client(cpu, pairs, &mut samples);
            // SAFETY: the inherited control mapping remains live until settlement is published.
            unsafe { Control::mapped() }.settled(cpu, counts);
            unmap(CONTROL);
            absent(CONTROL);
            exit(0);
        }
        assert!(*child > 0, "fork mixed client");
        pin_task(child.cast_unsigned(), cpu as usize);
    }

    let mut samples = [0; BLOCKS];
    let (counts, overlap) = client(0, pairs, &mut samples);
    for child in children.into_iter().take(pairs - 1) {
        reap(child);
    }
    assert_eq!(
        linux(WAIT4, [usize::MAX, 0, 1, 0, 0, 0]),
        -10,
        "unreaped child"
    );
    // SAFETY: the leader still owns its control mapping.
    let control = unsafe { Control::mapped() };
    control.settled(0, counts);
    control
        .report(
            output,
            Report {
                name: mixed::name(pairs),
                pairs,
                samples: &samples,
                overlap,
                nudges: None,
            },
        )
        .expect("mixed case results");
    unmap(CONTROL);
    absent(CONTROL);
}

fn client(cpu: u32, pairs: usize, samples: &mut [u64; BLOCKS]) -> (Counts, u64) {
    let clock = Clock::on_cpu(cpu);
    let (client, server) = socket_pair();
    let child = linux(FORK, [0; 6]);
    if child == 0 {
        close(client);
        unmap(CONTROL);
        serve(server, &clock, TOTAL_RPCS);
        let mut byte = 0u8;
        assert_eq!(
            linux(RECVFROM, [server, mut_ptr(&mut byte), 1, MSG_TRUNC, 0, 0]),
            0,
            "mixed peer"
        );
        close(server);
        exit(0);
    }
    assert!(child > 0, "fork mixed server");
    close(server);

    let fd = memfd(PAGE);
    map(fd, ALIAS);
    map(fd, TARGET);
    unmap(TARGET);
    let free = lowest_free(fd);
    let mut reply = black_box([0u8; BYTES]);
    // SAFETY: the control page remains mapped throughout the client work.
    let (counts, overlap) = unsafe { Control::mapped() }.run(
        Client {
            clock: &clock,
            pairs,
            samples,
        },
        (
            |sequence| {
                let request = payload(sequence);
                let sent = linux(SENDTO, [client, ptr(&request), BYTES, MSG_NOSIGNAL, 0, 0]);
                let received = linux(
                    RECVFROM,
                    [client, mut_ptr(&mut reply), BYTES, MSG_TRUNC, 0, 0],
                );
                check_echo((sent, received), (&reply, &request));
            },
            || {
                let copy = duplicate(fd);
                assert_eq!(linux(CLOSE, [copy, 0, 0, 0, 0, 0]), 0, "close duplicate");
                map(fd, TARGET);
                unmap(TARGET);
            },
        ),
    );

    assert_eq!(lowest_free(fd), free, "leaked mixed workload descriptor");
    absent(TARGET);
    unmap(ALIAS);
    absent(ALIAS);
    close(fd);
    close(client);
    reap(child);
    (counts, overlap)
}

pub(super) fn yield_cpu() {
    <words::Linux as probe::words::Words>::yield_cpu();
}

pub(super) fn check_clients() {
    let mut status = 0i32;
    let child = linux(WAIT4, [usize::MAX, mut_ptr(&mut status), 1, 0, 0, 0]);
    assert!(child >= 0, "wait4 during mixed workload returned {child}");
    assert_eq!(
        child, 0,
        "mixed child exited during a wait: PID {child}, status {status:#x}"
    );
}
