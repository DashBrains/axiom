//! Concurrent thread, memory, channel, and file operations without fixed placement.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(clippy::indexing_slicing, reason = "the fixture has four workers")]

use abi::channel::FOREVER;
use abi::fs::{APPEND, CREATE, SEEK_SET};
use abi::memory::{MapRequest, Permissions};
use abi::thread::ThreadExit;
use abi::{Handle, ObjectKind, Rights, syscall};
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use handle_table::Access;

use super::checks::Checks;
use super::hooks::{registrations, resources, warm_up};
use super::mem_client::{Client, FREE, PAGE, RW, handle, read_write};
use super::proxy::{DATA, Proxy, raw, start_of};
use crate::arch::testing::programs::Program;
use crate::memory::Pages;
use crate::{console::println, ipc, objects};

const SEED: u64 = 0x49b6_7d12_3df5_ee91;
const ROUNDS: usize = 96;
const WORKERS: usize = 4;
const NAME: &str = "smp-stress.tmp";
const WORD: usize = size_of::<u64>();
const REGION: Rights = RW.union(Rights::DUPLICATE).union(Rights::TRANSFER);
const BARRIER: u64 = FREE + 4 * PAGE;

struct Worker {
    client: Client,
    directory: Handle,
    file: Handle,
    outgoing: Handle,
    incoming: Handle,
}

fn start() -> [Worker; WORKERS] {
    let root = objects::boot_handles().expect("boot handles").root;
    let mut pages = Some(Pages::new(1).expect("barrier page"));
    let barrier = objects::with_objects(|arena, kernel| {
        let id = objects::insert_memory(arena, &mut pages).expect("barrier object");
        kernel
            .insert(Access::new(ObjectKind::MemoryRegion, REGION), id)
            .expect("barrier handle")
    });
    let ends: [(Handle, Handle); WORKERS] =
        core::array::from_fn(|_| ipc::kernel_pair().expect("one ring link"));
    let workers = core::array::from_fn(|index| {
        let prior = (index + WORKERS - 1) % WORKERS;
        let (mut client, grants) = Client::new(&[
            (root, RW),
            (ends[index].0, RW),
            (ends[prior].1, RW),
            (barrier, RW),
        ]);
        let [directory, outgoing, incoming, control] = grants.as_slice() else {
            panic!("four worker grants");
        };
        assert_eq!(
            client.map(MapRequest {
                address: BARRIER,
                ..read_write(*control, PAGE)
            }),
            Ok(BARRIER)
        );
        client.proxy.close(*control).expect("the map owns the page");
        let file = client
            .proxy
            .open(*directory, NAME, u64::from(RW.bits()) | CREATE | APPEND)
            .expect("open shared file");
        Worker {
            client,
            directory: *directory,
            file,
            outgoing: *outgoing,
            incoming: *incoming,
        }
    });
    for (left, right) in ends {
        objects::close_kernel_handle(left).expect("delegate outgoing end");
        objects::close_kernel_handle(right).expect("delegate incoming end");
    }
    objects::close_kernel_handle(barrier).expect("delegate the barrier page");
    workers
}

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn round(workers: &mut [Worker; WORKERS], values: [u64; WORKERS], selectors: &mut BTreeSet<u64>) {
    // The previous round joined every thread, so the kernel owns the page here.
    workers[0]
        .client
        .proxy
        .write(BARRIER, &[0; WORD * (WORKERS + 1)]);
    let sizes = values.map(|value| (1 + value % 4) * PAGE);
    for (worker, size) in workers.iter_mut().zip(sizes) {
        worker.client.proxy.post(
            syscall::MEMORY_CREATE,
            [size, u64::from(REGION.bits()), 0, 0, 0],
        );
    }
    let regions = workers
        .each_mut()
        .map(|worker| handle(worker.client.proxy.finish().expect("create region")));
    for (index, worker) in workers.iter_mut().enumerate() {
        let (number, args) = worker.client.map_args(MapRequest {
            address: FREE,
            ..read_write(regions[index], sizes[index])
        });
        worker.client.proxy.post(number, args);
    }
    for worker in &mut *workers {
        assert_eq!(worker.client.proxy.finish(), Ok(FREE));
        worker.client.proxy.post(syscall::THREAD_CREATE, [0; 5]);
    }

    let threads = workers
        .each_mut()
        .map(|worker| handle(worker.client.proxy.finish().expect("create thread")));
    for (index, worker) in workers.iter_mut().enumerate() {
        let proxy = &mut worker.client.proxy;
        let record = BARRIER + ((index + 1) * WORD) as u64;
        let entry = start_of(Program::SmpBarrier, [record, values[index]]);
        let args = proxy.start_args(threads[index], &entry);
        proxy.post(syscall::THREAD_START, args);
    }

    for (worker, value) in workers.iter_mut().zip(values) {
        let proxy = &mut worker.client.proxy;
        assert_eq!(proxy.finish(), Ok(0));
        proxy.write(FREE, &value.to_le_bytes());
        proxy.post(syscall::WRITE, [raw(worker.file), FREE, WORD as u64, 0, 0]);
    }
    for (index, worker) in workers.iter_mut().enumerate() {
        let proxy = &mut worker.client.proxy;
        assert_eq!(proxy.finish(), Ok(WORD as u64));
        let args = proxy.send_args(
            worker.outgoing,
            (
                &values[index].to_le_bytes(),
                &[(regions[index], Rights::READ)],
            ),
        );
        proxy.post(syscall::SEND, args);
    }

    for (index, worker) in workers.iter_mut().enumerate() {
        assert_eq!(worker.client.proxy.finish(), Ok(0));
        let (number, args) = worker.client.unmap_args(FREE, sizes[index]);
        worker.client.proxy.post(number, args);
    }
    // After these closes the queued messages are the only owners of the regions.
    for (index, worker) in workers.iter_mut().enumerate() {
        assert_eq!(worker.client.proxy.finish(), Ok(0));
        worker
            .client
            .proxy
            .post(syscall::CLOSE, [raw(regions[index]), 0, 0, 0, 0]);
    }
    for worker in &mut *workers {
        assert_eq!(worker.client.proxy.finish(), Ok(0));
    }
    check_received(workers, values, sizes);
    for (index, worker) in workers.iter_mut().enumerate() {
        let proxy = &mut worker.client.proxy;
        proxy.post(
            syscall::THREAD_WAIT,
            [raw(threads[index]), FOREVER, DATA, 0, 0],
        );
    }
    for (index, worker) in workers.iter_mut().enumerate() {
        let proxy = &mut worker.client.proxy;
        assert_eq!(proxy.finish(), Ok(0));
        let mut record = [0; ThreadExit::SIZE];
        proxy.read(DATA, &mut record);
        assert_eq!(
            ThreadExit::decode(&record),
            Some(ThreadExit::Exited(values[index]))
        );
        proxy.post(syscall::CLOSE, [raw(threads[index]), 0, 0, 0, 0]);
    }
    for worker in &mut *workers {
        assert_eq!(worker.client.proxy.finish(), Ok(0));
    }

    let mut record = [0; WORD * (WORKERS + 1)];
    workers[0].client.proxy.read(BARRIER, &mut record);
    let (words, _) = record.as_chunks::<WORD>();
    assert_eq!(u64::from_le_bytes(words[0]), WORKERS as u64);
    for selector in words.iter().skip(1).copied().map(u64::from_le_bytes) {
        assert_ne!(selector, 0, "each worker publishes a TSS selector");
        selectors.insert(selector);
    }
}

fn check_received(
    workers: &mut [Worker; WORKERS],
    mut values: [u64; WORKERS],
    mut sizes: [u64; WORKERS],
) {
    values.rotate_right(1);
    sizes.rotate_right(1);
    for worker in &mut *workers {
        let args = Proxy::receive_args(worker.incoming, WORD, 1);
        worker.client.proxy.post(syscall::RECEIVE, args);
    }
    let regions: [Handle; WORKERS] = core::array::from_fn(|index| {
        let proxy = &mut workers[index].client.proxy;
        let result = proxy.finish().expect("receive ring message");
        let (bytes, handles) = proxy.received(result);
        assert_eq!(bytes, values[index].to_le_bytes());
        let [region] = handles.as_slice() else {
            panic!("one transferred region");
        };
        *region
    });
    let read = Permissions::READ.bits();
    for (index, worker) in workers.iter_mut().enumerate() {
        let (number, args) = worker.client.map_args(MapRequest {
            object: raw(regions[index]),
            length: sizes[index],
            address: FREE,
            permissions: read,
            maximum: read,
            ..MapRequest::default()
        });
        worker.client.proxy.post(number, args);
    }
    for (index, worker) in workers.iter_mut().enumerate() {
        assert_eq!(worker.client.proxy.finish(), Ok(FREE));
        let mut bytes = [0; WORD];
        worker.client.proxy.read(FREE, &mut bytes);
        assert_eq!(bytes, values[index].to_le_bytes());
        let (number, args) = worker.client.unmap_args(FREE, sizes[index]);
        worker.client.proxy.post(number, args);
    }
    for (index, worker) in workers.iter_mut().enumerate() {
        assert_eq!(worker.client.proxy.finish(), Ok(0));
        worker
            .client
            .proxy
            .post(syscall::CLOSE, [raw(regions[index]), 0, 0, 0, 0]);
    }
    for worker in workers {
        assert_eq!(worker.client.proxy.finish(), Ok(0));
    }
}

fn check_file(workers: &mut [Worker; WORKERS], mut expected: Vec<u64>) {
    let Worker {
        client,
        file,
        directory,
        ..
    } = workers.first_mut().expect("file reader");
    let proxy = &mut client.proxy;
    assert_eq!(
        proxy.stat(*file).expect("stat").size,
        (expected.len() * WORD) as u64
    );
    assert_eq!(proxy.seek(*file, 0, SEEK_SET), Ok(0));
    let mut found = Vec::new();
    while found.len() < expected.len() {
        let bytes = proxy.read_file(*file, DATA, 512).expect("read append log");
        let (words, rest) = bytes.as_chunks::<WORD>();
        assert!(!words.is_empty() && rest.is_empty(), "whole append records");
        found.extend(words.iter().copied().map(u64::from_le_bytes));
    }
    found.sort_unstable();
    expected.sort_unstable();
    assert_eq!(found, expected);
    proxy.unlink(*directory, NAME).expect("unlink shared file");
}

pub(super) fn run() {
    println!("smp-stress: seed {SEED:#018x}");
    warm_up();
    let baseline = (resources(), registrations(), ipc::payload_bytes());
    let mut checks = Checks::new("smp-stress");

    let mut workers = start();
    let mut seed = SEED;
    let mut values = Vec::new();
    let mut selectors = BTreeSet::new();
    for _ in 0..ROUNDS {
        let row = core::array::from_fn(|_| next(&mut seed));
        round(&mut workers, row, &mut selectors);
        values.extend(row);
    }
    assert!(selectors.len() > 1, "workers ran on only one CPU");
    println!("smp-stress: worker CPUs {}", selectors.len());
    checks.pass("four workers meet at each barrier and run on several CPUs");
    drop(selectors);
    checks.pass("four processes end threads and transfer mapped regions");
    check_file(&mut workers, values);
    checks.pass("concurrent appends preserve every record");

    drop(workers);
    checks.check("all resource counts return").equals(
        (resources(), registrations(), ipc::payload_bytes()),
        baseline,
    );
    checks.finish();
}
