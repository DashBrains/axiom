//! `test-block`: the VirtIO block device against the fixture data disk
//! (M13).
//!
//! - **Binding:** only the virtio-blk function is bound; the boot disk's
//!   AHCI controller is not, and writes are gated on the data disk's ID.
//! - **Reads:** known sectors (single and multi-page) match the fixture.
//! - **Writes:** a scratch sector is written, flushed, reread, compared.
//! - **Refusals:** out-of-range and badly sized requests never reach the
//!   device.
//! - **Device errors and faults:** an I/O error and an unsupported request
//!   fail cleanly; a lost notification times out, and a bogus completion is
//!   rejected; both reset the device, the kernel keeps running, and the
//!   device works again after re-initialization.
//! - **Memory:** no request allocates frames or heap.

use core::fmt::Debug;

use mkdatadisk::{SCRATCH_START, SECTOR_SIZE, SECTORS};
use virtio_blk::{Error, Fault, MAX_SECTORS, Malformed};

use crate::console::println;
use crate::devices::block::{self, BlockError};
use crate::devices::{self};
use crate::memory::{self, MemoryError, mmio};
use crate::scheduler::clock;

struct Checks {
    passed: u32,
}

impl Checks {
    fn expect<T: Debug + PartialEq>(&mut self, name: &str, got: T, want: T) {
        assert_eq!(got, want, "{name}");
        self.passed += 1;
        println!("block: {name} ok");
    }
}

fn expected(number: u64) -> [u8; SECTOR_SIZE] {
    let mut bytes = [0u8; SECTOR_SIZE];
    mkdatadisk::sector(number, &mut bytes);
    bytes
}

/// What the write test puts in the last sector.
fn scratch_pattern() -> [u8; SECTOR_SIZE] {
    core::array::from_fn(|i| (i as u8).wrapping_mul(7) ^ 0xa5)
}

fn usage() -> (u64, usize) {
    let stats = memory::stats().expect("memory stats");
    (stats.frames_in_use, stats.heap_used)
}

pub fn run() {
    let mut c = Checks { passed: 0 };
    binding(&mut c);
    let baseline = usage();
    reads(&mut c);
    writes(&mut c);
    refusals(&mut c);
    faults(&mut c);
    c.expect("no request allocated frames or heap", usage(), baseline);
    let info = block::info().expect("info");
    println!(
        "test block: {} checks passed, {} requests, device {}",
        c.passed,
        info.requests,
        if info.failed { "failed" } else { "healthy" }
    );
}

fn binding(c: &mut Checks) {
    let (functions, count) = devices::functions();
    let functions: alloc::vec::Vec<_> = functions.iter().take(count).flatten().copied().collect();
    let ahci = functions
        .iter()
        .find(|f| (f.class, f.subclass) == (0x01, 0x06))
        .expect("the boot disk's AHCI controller");
    let info = block::info().expect("a bound block device");
    c.expect(
        "the bound device is the virtio-blk function",
        {
            let bound = functions
                .iter()
                .find(|f| f.address == info.address)
                .expect("bound function");
            (bound.vendor_id, bound.device_id)
        },
        (block::VIRTIO_VENDOR, block::VIRTIO_BLK_MODERN),
    );
    c.expect(
        "the boot disk's AHCI controller is not bound",
        ahci.address == info.address,
        false,
    );
    c.expect(
        "exactly one virtio-blk function exists",
        functions
            .iter()
            .filter(|f| {
                f.vendor_id == block::VIRTIO_VENDOR && f.device_id == block::VIRTIO_BLK_MODERN
            })
            .count(),
        1,
    );
    c.expect(
        "the device is the data disk, so writable",
        (info.writable, info.read_only),
        (true, false),
    );
    c.expect("its capacity is the fixture's", info.capacity, SECTORS);
    let mut other = [0u8; virtio_blk::ID_BYTES];
    other[..9].copy_from_slice(b"axiom-boo");
    c.expect(
        "any other ID is not the data disk",
        block::is_data_disk(&other),
        false,
    );
    other[..11].copy_from_slice(b"axiom-data2");
    c.expect("nor is a longer one", block::is_data_disk(&other), false);
    // The write gate, exercised by marking the device not the data disk.
    let requests = block::info().expect("info").requests;
    block::set_writable(false);
    c.expect(
        "a device that is not the data disk refuses writes",
        block::write(SECTORS - 1, &[0u8; SECTOR_SIZE]),
        Err(BlockError::NotWritable),
    );
    c.expect(
        "and the refused write never reached it",
        block::info().expect("info").requests,
        requests,
    );
    block::set_writable(true);
    // Device memory is never RAM (D1).
    let regions = memory::regions().expect("memory map");
    let ram = regions
        .iter()
        .find(|r| {
            r.kind == bootloader_api::info::MemoryRegionKind::Usable && r.end - r.start >= 0x2000
        })
        .expect("a usable region");
    let mmio_before = memory::stats().expect("stats").mmio_pages;
    c.expect(
        "mapping RAM as device memory is refused",
        mmio::map(ram.start.next_multiple_of(0x1000), 0x1000).map(|_| ()),
        Err(MemoryError::NotDeviceMemory),
    );
    c.expect(
        "a misaligned device range is refused",
        mmio::map(0xc0_0000_0010, 0x1000).map(|_| ()),
        Err(MemoryError::NotDeviceMemory),
    );
    c.expect(
        "an overflowing device range is refused",
        mmio::map(u64::MAX - 0xfff, 0x2000).map(|_| ()),
        Err(MemoryError::NotDeviceMemory),
    );
    c.expect(
        "refusals mapped nothing",
        memory::stats().expect("stats").mmio_pages,
        mmio_before,
    );
    let mut header = [0u8; SECTOR_SIZE];
    block::read(0, &mut header).expect("read the header");
    c.expect(
        "sector 0 holds the fixture header, not a boot sector",
        mkdatadisk::is_header(&header),
        true,
    );
}

fn reads(c: &mut Checks) {
    let mut sector = [0u8; SECTOR_SIZE];
    for number in [1, 2, 1000, SCRATCH_START - 1] {
        block::read(number, &mut sector).expect("read");
        c.expect(
            &alloc::format!("sector {number} matches the fixture"),
            sector,
            expected(number),
        );
    }
    // The largest transfer: every bounce page.
    let start = 300;
    let mut many = alloc::vec![0u8; MAX_SECTORS as usize * SECTOR_SIZE];
    block::read(start, &mut many).expect("multi-page read");
    let all_match = many
        .chunks(SECTOR_SIZE)
        .enumerate()
        .all(|(index, chunk)| chunk == expected(start + index as u64));
    c.expect(
        "a 64-sector read across every bounce page matches",
        all_match,
        true,
    );
    // An odd length that ends mid-page.
    let mut odd = alloc::vec![0u8; 11 * SECTOR_SIZE];
    block::read(1500, &mut odd).expect("11-sector read");
    let odd_match = odd
        .chunks(SECTOR_SIZE)
        .enumerate()
        .all(|(i, chunk)| chunk == expected(1500 + i as u64));
    c.expect("an 11-sector read matches", odd_match, true);
}

fn writes(c: &mut Checks) {
    let target = SECTORS - 1;
    let mut sector = [0u8; SECTOR_SIZE];
    block::read(target, &mut sector).expect("read scratch");
    c.expect(
        "the scratch sector starts zeroed",
        sector,
        [0u8; SECTOR_SIZE],
    );
    let pattern = scratch_pattern();
    block::write(target, &pattern).expect("write");
    block::flush().expect("flush");
    block::read(target, &mut sector).expect("reread");
    c.expect(
        "a written, flushed sector rereads identically",
        sector,
        pattern,
    );
    // Several sectors at once, then their neighbours are untouched.
    let span: alloc::vec::Vec<u8> = (0..4 * SECTOR_SIZE).map(|i| (i % 253) as u8).collect();
    block::write(SCRATCH_START + 2, &span).expect("multi-sector write");
    let mut back = alloc::vec![0u8; 4 * SECTOR_SIZE];
    block::read(SCRATCH_START + 2, &mut back).expect("reread");
    c.expect("a 4-sector write rereads identically", back, span);
    block::read(SCRATCH_START + 1, &mut sector).expect("neighbour");
    c.expect(
        "the sector before it is untouched",
        sector,
        [0u8; SECTOR_SIZE],
    );
    block::read(SCRATCH_START - 1, &mut sector).expect("data");
    c.expect(
        "fixture data before the scratch area is untouched",
        sector,
        expected(SCRATCH_START - 1),
    );
}

fn refusals(c: &mut Checks) {
    let before = block::info().expect("info").requests;
    let mut sector = [0u8; SECTOR_SIZE];
    let driver = |error| Err(BlockError::Driver(error));
    c.expect(
        "reading at the capacity is OutOfRange",
        block::read(SECTORS, &mut sector),
        driver(Error::OutOfRange),
    );
    c.expect(
        "a read running past the end is OutOfRange",
        block::read(SECTORS - 1, &mut [0u8; 2 * SECTOR_SIZE]),
        driver(Error::OutOfRange),
    );
    c.expect(
        "a sector number that overflows is OutOfRange",
        block::read(u64::MAX, &mut sector),
        driver(Error::OutOfRange),
    );
    c.expect(
        "writing past the end is OutOfRange",
        block::write(SECTORS, &sector),
        driver(Error::OutOfRange),
    );
    c.expect(
        "an empty buffer is BadLength",
        block::read(0, &mut []),
        driver(Error::BadLength),
    );
    c.expect(
        "a partial sector is BadLength",
        block::read(0, &mut [0u8; 100]),
        driver(Error::BadLength),
    );
    let too_long = alloc::vec![0u8; (MAX_SECTORS as usize + 1) * SECTOR_SIZE];
    c.expect(
        "more than 64 sectors is BadLength",
        block::write(0, &too_long),
        driver(Error::BadLength),
    );
    c.expect(
        "no refused request reached the device",
        block::info().expect("info").requests,
        before,
    );
}

fn faults(c: &mut Checks) {
    let driver = |error| Err(BlockError::Driver(error));
    // The device's own errors, past the driver's checks.
    c.expect(
        "the device reports a read past its end as IoError",
        block::raw_read(virtio_blk::T_IN, SECTORS, 1),
        driver(Error::IoError),
    );
    c.expect(
        "the device reports an unknown request as DeviceUnsupported",
        block::raw_read(0x7777, 0, 1),
        driver(Error::DeviceUnsupported),
    );
    let mut sector = [0u8; SECTOR_SIZE];
    block::read(5, &mut sector).expect("read after device errors");
    c.expect("device errors leave the driver usable", sector, expected(5));

    // A lost notification: the request times out within the tick budget.
    let start = clock::ticks();
    c.expect(
        "a request the device never sees times out",
        block::faulty_read(5, Fault::NoNotify),
        driver(Error::Timeout),
    );
    let waited = clock::ticks() - start;
    c.expect(
        "the timeout took the 100-tick budget, not forever",
        (block::TIMEOUT_TICKS..block::TIMEOUT_TICKS + 20).contains(&waited),
        true,
    );
    let later = clock::ticks();
    while clock::ticks() == later {
        core::hint::spin_loop();
    }
    c.expect(
        "the timer still runs after the timeout",
        clock::ticks() > later,
        true,
    );
    c.expect(
        "a reset device refuses requests",
        block::read(5, &mut sector),
        driver(Error::Failed),
    );
    c.expect(
        "info reports the failure",
        block::info().map(|i| i.failed),
        Some(true),
    );
    block::reinitialize().expect("reinitialize after a timeout");
    block::read(6, &mut sector).expect("read after re-initialization");
    c.expect(
        "after re-initialization reads work again",
        sector,
        expected(6),
    );

    // A completion that names a chain the driver never queued.
    c.expect(
        "a bogus completion is rejected as Malformed(UsedId)",
        block::faulty_read(7, Fault::BogusCompletion),
        driver(Error::Malformed(Malformed::UsedId)),
    );
    block::reinitialize().expect("reinitialize after a bogus completion");
    block::read(7, &mut sector).expect("read after recovery");
    c.expect(
        "after recovery the right sector is read",
        sector,
        expected(7),
    );
    let last = SECTORS - 1;
    block::read(last, &mut sector).expect("scratch");
    c.expect(
        "the earlier write survived the resets",
        sector,
        scratch_pattern(),
    );
}
