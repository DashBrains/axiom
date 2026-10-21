//! `test-block`: the VirtIO block device against the fixture data disk.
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

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use mkdatadisk::{SCRATCH_START, SECTOR_SIZE, SECTORS};
use virtio_blk::{Error, Fault, MAX_SECTORS, Malformed};

use crate::console::println;
use crate::devices;
use crate::devices::block::{self, BlockError};
use crate::memory::{self, MemoryError, mmio};
use crate::scheduler::clock;
use crate::tests::checks::Checks;

use super::{low_byte, to_usize};

fn expected(number: u64) -> [u8; SECTOR_SIZE] {
    let mut bytes = [0u8; SECTOR_SIZE];
    mkdatadisk::sector(number, &mut bytes);
    bytes
}

/// What the write test puts in the last sector.
fn scratch_pattern() -> [u8; SECTOR_SIZE] {
    core::array::from_fn(|i| low_byte(i).wrapping_mul(7) ^ 0xa5)
}

fn usage() -> (u64, usize) {
    let stats = memory::stats().expect("memory stats");
    (stats.frames_in_use, stats.heap_used)
}

pub(super) fn run() {
    let mut c = Checks::new("block");

    binding(&mut c);

    let baseline = usage();
    reads(&mut c);
    writes(&mut c);
    refusals(&mut c);
    faults(&mut c);
    c.check("no request allocated frames or heap")
        .equals(usage(), baseline);

    let info = block::info().expect("info");
    println!(
        "test block: {} checks passed, {} requests, device {}",
        c.passed(),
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
    let bound = functions
        .iter()
        .find(|f| f.address == info.address)
        .expect("bound function");

    c.check("the bound device is the virtio-blk function")
        .equals(
            (bound.vendor_id, bound.device_id),
            (block::VIRTIO_VENDOR, block::VIRTIO_BLK_MODERN),
        );
    c.check("the boot disk's AHCI controller is not bound")
        .equals(ahci.address == info.address, false);
    c.check("exactly one virtio-blk function exists").equals(
        functions
            .iter()
            .filter(|f| {
                f.vendor_id == block::VIRTIO_VENDOR && f.device_id == block::VIRTIO_BLK_MODERN
            })
            .count(),
        1,
    );
    c.check("the device is the data disk, so writable")
        .equals((info.writable, info.read_only), (true, false));
    c.check("its capacity is the fixture's")
        .equals(info.capacity, SECTORS);

    let mut other = [0u8; virtio_blk::ID_BYTES];
    other[..9].copy_from_slice(b"axiom-boo");
    c.check("any other ID is not the data disk")
        .equals(block::is_data_disk(&other), false);

    other[..11].copy_from_slice(b"axiom-data2");
    c.check("nor is a longer one")
        .equals(block::is_data_disk(&other), false);

    // The write gate, exercised by marking the device not the data disk.
    let requests = block::info().expect("info").requests;
    block::make_read_only();
    c.check("a device that is not the data disk refuses writes")
        .equals(
            block::write(SECTORS - 1, &[0u8; SECTOR_SIZE]),
            Err(BlockError::NotWritable),
        );
    c.check("and the refused write never reached it")
        .equals(block::info().expect("info").requests, requests);
    block::make_writable();

    // Device memory is never RAM (D1).
    let regions = memory::regions().expect("memory map");
    let ram = regions
        .iter()
        .find(|r| {
            r.kind == bootloader_api::info::MemoryRegionKind::Usable && r.end - r.start >= 0x2000
        })
        .expect("a usable region");
    let mmio_before = memory::stats().expect("stats").mmio_pages;

    c.check("mapping RAM as device memory is refused").equals(
        mmio::map(ram.start.next_multiple_of(0x1000), 0x1000).map(|_| ()),
        Err(MemoryError::NotDeviceMemory),
    );
    c.check("a misaligned device range is refused").equals(
        mmio::map(0xc0_0000_0010, 0x1000).map(|_| ()),
        Err(MemoryError::NotDeviceMemory),
    );
    c.check("an overflowing device range is refused").equals(
        mmio::map(u64::MAX - 0xfff, 0x2000).map(|_| ()),
        Err(MemoryError::NotDeviceMemory),
    );
    c.check("refusals mapped nothing")
        .equals(memory::stats().expect("stats").mmio_pages, mmio_before);

    let mut header = [0u8; SECTOR_SIZE];
    block::read(0, &mut header).expect("read the header");
    c.check("sector 0 holds the fixture header, not a boot sector")
        .equals(mkdatadisk::is_header(&header), true);
}

fn reads(c: &mut Checks) {
    let mut sector = [0u8; SECTOR_SIZE];
    for number in [1, 2, 1000, SCRATCH_START - 1] {
        block::read(number, &mut sector).expect("read");
        c.check(&alloc::format!("sector {number} matches the fixture"))
            .equals(sector, expected(number));
    }

    // The largest transfer: every bounce page.
    let start = 300;
    let mut many = alloc::vec![0u8; to_usize(MAX_SECTORS) * SECTOR_SIZE];
    block::read(start, &mut many).expect("multi-page read");
    let all_match = many
        .chunks(SECTOR_SIZE)
        .enumerate()
        .all(|(index, chunk)| chunk == expected(start + index as u64));
    c.check("a 64-sector read across every bounce page matches")
        .equals(all_match, true);

    // An odd length that ends mid-page.
    let mut odd = alloc::vec![0u8; 11 * SECTOR_SIZE];
    block::read(1500, &mut odd).expect("11-sector read");
    let odd_match = odd
        .chunks(SECTOR_SIZE)
        .enumerate()
        .all(|(i, chunk)| chunk == expected(1500 + i as u64));
    c.check("an 11-sector read matches").equals(odd_match, true);
}

fn writes(c: &mut Checks) {
    let target = SECTORS - 1;
    let mut sector = [0u8; SECTOR_SIZE];
    block::read(target, &mut sector).expect("read scratch");
    c.check("the scratch sector starts zeroed")
        .equals(sector, [0u8; SECTOR_SIZE]);

    let pattern = scratch_pattern();
    block::write(target, &pattern).expect("write");
    block::flush().expect("flush");
    block::read(target, &mut sector).expect("reread");
    c.check("a written, flushed sector rereads identically")
        .equals(sector, pattern);

    // Several sectors at once, then their neighbours are untouched.
    let span: alloc::vec::Vec<u8> = (0..4 * SECTOR_SIZE).map(|i| low_byte(i % 253)).collect();
    block::write(SCRATCH_START + 2, &span).expect("multi-sector write");
    let mut back = alloc::vec![0u8; 4 * SECTOR_SIZE];
    block::read(SCRATCH_START + 2, &mut back).expect("reread");
    c.check("a 4-sector write rereads identically")
        .equals(back, span);

    block::read(SCRATCH_START + 1, &mut sector).expect("neighbour");
    c.check("the sector before it is untouched")
        .equals(sector, [0u8; SECTOR_SIZE]);

    block::read(SCRATCH_START - 1, &mut sector).expect("data");
    c.check("fixture data before the scratch area is untouched")
        .equals(sector, expected(SCRATCH_START - 1));
}

fn refusals(c: &mut Checks) {
    let before = block::info().expect("info").requests;
    let mut sector = [0u8; SECTOR_SIZE];
    let driver = |error| Err(BlockError::Driver(error));

    c.check("reading at the capacity is OutOfRange")
        .equals(block::read(SECTORS, &mut sector), driver(Error::OutOfRange));
    c.check("a read running past the end is OutOfRange").equals(
        block::read(SECTORS - 1, &mut [0u8; 2 * SECTOR_SIZE]),
        driver(Error::OutOfRange),
    );
    c.check("a sector number that overflows is OutOfRange")
        .equals(
            block::read(u64::MAX, &mut sector),
            driver(Error::OutOfRange),
        );
    c.check("writing past the end is OutOfRange")
        .equals(block::write(SECTORS, &sector), driver(Error::OutOfRange));
    c.check("an empty buffer is BadLength")
        .equals(block::read(0, &mut []), driver(Error::BadLength));
    c.check("a partial sector is BadLength")
        .equals(block::read(0, &mut [0u8; 100]), driver(Error::BadLength));

    let too_long = alloc::vec![0u8; (to_usize(MAX_SECTORS) + 1) * SECTOR_SIZE];
    c.check("more than 64 sectors is BadLength")
        .equals(block::write(0, &too_long), driver(Error::BadLength));

    c.check("no refused request reached the device")
        .equals(block::info().expect("info").requests, before);
}

fn faults(c: &mut Checks) {
    let driver = |error| Err(BlockError::Driver(error));

    // The device's own errors, past the driver's checks.
    c.check("the device reports a read past its end as IoError")
        .equals(
            block::raw_read(virtio_blk::T_IN, SECTORS),
            driver(Error::IoError),
        );
    c.check("the device reports an unknown request as DeviceUnsupported")
        .equals(block::raw_read(0x7777, 0), driver(Error::DeviceUnsupported));

    let mut sector = [0u8; SECTOR_SIZE];
    block::read(5, &mut sector).expect("read after device errors");
    c.check("device errors leave the driver usable")
        .equals(sector, expected(5));

    // A lost notification: the request times out within the tick budget.
    let start = clock::ticks();
    c.check("a request the device never sees times out").equals(
        block::faulty_read(5, Fault::NoNotify),
        driver(Error::Timeout),
    );

    let waited = clock::ticks() - start;
    c.check("the timeout took the 100-tick budget, not forever")
        .equals(
            (block::TIMEOUT_TICKS..block::TIMEOUT_TICKS + 20).contains(&waited),
            true,
        );

    let later = clock::ticks();
    while clock::ticks() == later {
        core::hint::spin_loop();
    }

    c.check("the timer still runs after the timeout")
        .equals(clock::ticks() > later, true);
    c.check("a reset device refuses requests")
        .equals(block::read(5, &mut sector), driver(Error::Failed));
    c.check("info reports the failure")
        .equals(block::info().map(|i| i.failed), Some(true));

    block::reinitialize().expect("reinitialize after a timeout");
    block::read(6, &mut sector).expect("read after re-initialization");
    c.check("after re-initialization reads work again")
        .equals(sector, expected(6));

    // A completion that names a chain the driver never queued.
    c.check("a bogus completion is rejected as Malformed(UsedId)")
        .equals(
            block::faulty_read(7, Fault::BogusCompletion),
            driver(Error::Malformed(Malformed::UsedId)),
        );
    block::reinitialize().expect("reinitialize after a bogus completion");
    block::read(7, &mut sector).expect("read after recovery");
    c.check("after recovery the right sector is read")
        .equals(sector, expected(7));

    let last = SECTORS - 1;
    block::read(last, &mut sector).expect("scratch");
    c.check("the earlier write survived the resets")
        .equals(sector, scratch_pattern());
}
