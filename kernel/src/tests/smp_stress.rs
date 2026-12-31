//! Concurrent thread, memory, channel, and file operations without fixed placement.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(clippy::indexing_slicing, reason = "the fixture has four workers")]

use abi::channel::FOREVER;
use abi::fs::{APPEND, CREATE, SEEK_SET};
use abi::memory::{MapRequest, Permissions};
use abi::thread::ThreadExit;
use abi::{Handle, Rights, syscall};
use alloc::vec::Vec;

use super::checks::Checks;
use super::hooks::{registrations, resources, warm_up};
use super::mem_client::{Client, FREE, PAGE, RW, handle, read_write};
use super::proxy::{DATA, raw, start_of};
use crate::arch::testing::programs::Program;
use crate::{console::println, ipc, objects};

const SEED: u64 = 0x49b6_7d12_3df5_ee91;
const ROUNDS: usize = 96;
const WORKERS: usize = 4;
const NAME: &str = "smp-stress.tmp";
const WORD: usize = size_of::<u64>();
const REGION: Rights = RW.union(Rights::DUPLICATE).union(Rights::TRANSFER);

struct Worker {
    client: Client,
    directory: Handle,
    file: Handle,
    outgoing: Handle,
    incoming: Handle,
}

fn start() -> [Worker; WORKERS] {
    let root = objects::boot_handles().expect("boot handles").root;
    let ends: [(Handle, Handle); WORKERS] =
        core::array::from_fn(|_| ipc::kernel_pair().expect("one ring link"));
    let workers = core::array::from_fn(|index| {
        let prior = (index + WORKERS - 1) % WORKERS;
        let (mut client, grants) =
            Client::new(&[(root, RW), (ends[index].0, RW), (ends[prior].1, RW)]);
        let [directory, outgoing, incoming] = grants.as_slice() else {
            panic!("three worker grants");
        };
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
    workers
}

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn round(workers: &mut [Worker; WORKERS], values: [u64; WORKERS]) {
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
        let entry = start_of(Program::Probe, [syscall::THREAD_EXIT, values[index]]);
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
            .close(regions[index])
            .expect("close sender handle");
    }
    for (index, worker) in workers.iter_mut().enumerate() {
        let prior = (index + WORKERS - 1) % WORKERS;
        check_received(worker, values[prior], sizes[prior]);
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
        proxy.close(threads[index]).expect("close thread handle");
    }
}

fn check_received(worker: &mut Worker, value: u64, length: u64) {
    let client = &mut worker.client;
    let (bytes, handles) = client
        .proxy
        .receive(worker.incoming, WORD, 1)
        .expect("receive ring message");
    assert_eq!(bytes, value.to_le_bytes());
    let [region] = handles.as_slice() else {
        panic!("one transferred region");
    };
    let read = Permissions::READ.bits();
    let address = client
        .map(MapRequest {
            object: raw(*region),
            length,
            address: FREE,
            permissions: read,
            maximum: read,
            ..MapRequest::default()
        })
        .expect("map transferred region");
    let mut bytes = [0; WORD];
    client.proxy.read(address, &mut bytes);
    assert_eq!(bytes, value.to_le_bytes());
    client
        .unmap(address, length)
        .expect("unmap received region");
    client.proxy.close(*region).expect("close received handle");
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
    for _ in 0..ROUNDS {
        let row = core::array::from_fn(|_| next(&mut seed));
        round(&mut workers, row);
        values.extend(row);
    }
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
