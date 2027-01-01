//! `test-memory`: heap allocation and reuse, heap pages spanning multiple
//! frames, frames returned by refused mappings, aligned access to device
//! memory, regions that overlap, and frame-allocator exhaustion without handing out reserved,
//! non-usable, or duplicate frames.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use abi::user;
use mapping_table::Span;

use crate::arch::paging::{MapError, UserMapping, UserPage, UserRange, UserSource};
use crate::arch::{RegionMap, testing};
use crate::boot::MemoryRegionKind;
use crate::console::println;
use crate::memory::frame::{self, FRAME_SIZE, TRACKED_END};
use crate::memory::heap::{BOOT_HEAP_BYTES, HEAP_START};
use crate::memory::{self, FirmwareCopyError, MemoryError, Pages, mmio};

use super::{low_byte, to_usize};

static DATA_PROBE: u64 = 0xA710;

pub(super) fn run(acpi_root: Option<u64>) {
    heap();
    refused_mappings();
    device_memory();
    firmware_memory(acpi_root);
    frame::test_overlapping_regions();
    frames();
}

fn heap_used() -> usize {
    memory::stats().expect("memory stats").heap_used
}

fn heap() {
    let baseline = heap_used();

    // Representative values.
    let boxed = Box::new(0x1234_5678_u64);
    let mut text = String::from("axiom");
    text.push_str(" heap");
    assert_eq!(*boxed, 0x1234_5678);
    assert_eq!(text, "axiom heap");

    // One allocation larger than a frame: it must span several frames.
    let big: Vec<u64> = (0..8192).collect();
    assert!(
        big.iter()
            .enumerate()
            .all(|(index, &value)| value == index as u64)
    );

    let start = big.as_ptr() as u64;
    let end = start + (big.len() * size_of::<u64>()) as u64;
    let mut spanned_frames = 0;
    let mut page = start & !(FRAME_SIZE - 1);
    while page < end {
        assert!(
            memory::translate(page).is_some(),
            "heap page {page:#x} is unmapped"
        );
        spanned_frames += 1;
        page += FRAME_SIZE;
    }
    assert!(
        spanned_frames >= 16,
        "64 KiB vector spans only {spanned_frames} frames"
    );

    // Many small objects, alive at once.
    let boxes: Vec<Box<[u64; 4]>> = (0..2000).map(|index| Box::new([index; 4])).collect();
    assert!(
        boxes
            .iter()
            .enumerate()
            .all(|(index, values)| values.iter().all(|&v| v == index as u64))
    );
    let values_checked = 2 + big.len() + boxes.len();

    drop((boxed, text, big, boxes));
    assert_eq!(
        heap_used(),
        baseline,
        "freeing everything must return the heap to its baseline"
    );

    // Allocate and free far more than the heap holds, so memory is reused.
    const CHURN_BLOCK: usize = 32 * 1024;
    let mut churned = 0;
    for round in 0..5 * BOOT_HEAP_BYTES / CHURN_BLOCK {
        let fill = low_byte(round);
        let block = vec![fill; CHURN_BLOCK];
        assert!(block.iter().all(|&byte| byte == fill));
        churned += block.len();
    }
    assert!(churned > 4 * BOOT_HEAP_BYTES);
    assert_eq!(heap_used(), baseline);

    // A fallible allocation larger than the heap reports an error.
    let mut too_big: Vec<u8> = Vec::new();
    assert!(too_big.try_reserve(2 * BOOT_HEAP_BYTES).is_err());

    println!(
        "test memory: heap ok, {values_checked} values checked, 64 KiB vector spans {spanned_frames} frames, churned {} KiB",
        churned / 1024
    );
}

fn frames_in_use() -> u64 {
    memory::stats().expect("memory stats").frames_in_use
}

/// A mapping that is refused gives its frame back (F2).
fn refused_mappings() {
    let baseline = frames_in_use();

    // The page at `HEAP_START` is already mapped.
    assert_eq!(
        memory::map_kernel_stack(HEAP_START - FRAME_SIZE, 1),
        Err(MemoryError::Map(MapError::AlreadyMapped))
    );
    assert_eq!(
        frames_in_use(),
        baseline,
        "a refused kernel mapping must free its frame"
    );

    let root = memory::create_address_space(crate::objects::address_space::NATIVE_LIMITS)
        .expect("address space");
    let page = |start| UserRange {
        root,
        span: Span::new(start, FRAME_SIZE).expect("one page"),
    };
    let pages = Pages::new(1).expect("one page of memory");
    let frame = pages.frames(0, FRAME_SIZE).expect("its frame");
    let map = |range| {
        memory::map_user_range(UserMapping {
            range,
            source: UserSource::Frames(frame),
            kind: UserPage::Data,
        })
    };
    let first = page(user::WINDOW_START);
    memory::prepare_user_range(first, |_, _| Ok::<_, MemoryError>(())).expect("page tables");
    map(first).expect("first mapping");

    let mapped = frames_in_use();
    assert_eq!(map(first), Err(MemoryError::Map(MapError::AlreadyMapped)));
    assert_eq!(
        frames_in_use(),
        mapped,
        "a refused user mapping must take no frame"
    );
    let outside = page(user::WINDOW_START - FRAME_SIZE);
    for refused in [
        memory::prepare_user_range(outside, |_, _| Ok::<_, MemoryError>(())),
        map(outside),
    ] {
        assert_eq!(refused, Err(MemoryError::Map(MapError::InvalidAddress)));
    }
    assert_eq!(
        frames_in_use(),
        mapped,
        "a user mapping outside the window must take no frame"
    );

    memory::destroy_address_space(root).expect("destroy the address space");
    assert_eq!(
        frames_in_use(),
        baseline + 1,
        "teardown leaves the page to its owner"
    );
    drop(pages);
    assert_eq!(frames_in_use(), baseline, "teardown frees everything");

    println!("test memory: refused mappings ok, frames in use back at {baseline}");
}

/// Device memory is accessed only at naturally aligned absolute addresses,
/// wherever a region starts inside its range.
fn device_memory() {
    let range = mmio::map(testing::DEVICE_TEST_ADDRESS, FRAME_SIZE).expect("map the test device");
    let registers = range.region(0, 16).expect("region at the base");
    let id = registers.read32(0);
    assert_ne!(id, u32::MAX, "the test device answers an aligned read");
    assert_eq!(
        range.region(4, 12).expect("aligned offset").read32(0),
        registers.read32(4),
        "a region at an aligned offset reads the same register"
    );

    let odd = range.region(1, 15).expect("region at an odd offset");
    assert_eq!(odd.read32(0), u32::MAX, "misaligned 32-bit read is refused");
    assert_eq!(odd.read16(0), u16::MAX, "misaligned 16-bit read is refused");
    assert_eq!(odd.read8(0), registers.read8(1), "bytes are always aligned");

    let halfword = range.region(2, 14).expect("region at offset 2");
    assert_eq!(halfword.read32(0), u32::MAX, "32-bit read at offset 2");
    assert_eq!(
        halfword.read16(0),
        registers.read16(2),
        "16-bit read at offset 2"
    );

    assert!(range.region(FRAME_SIZE - 3, 8).is_none(), "past the range");
    assert!(range.region(u64::MAX, 1).is_none(), "offset overflow");

    println!("test memory: device memory ok, misaligned absolute reads refused");
}

fn firmware_memory(acpi_root: Option<u64>) {
    let root = acpi_root.expect("QEMU supplies the ACPI root pointer");
    let prefix = memory::copy_firmware(root, 20).expect("copy the RSDP legacy prefix");
    assert_eq!(prefix.get(..8), Some(b"RSD PTR ".as_slice()));
    assert_eq!(prefix.iter().copied().fold(0_u8, u8::wrapping_add), 0);

    let regions = memory::regions().expect("memory map");
    for kind in [
        MemoryRegionKind::DeviceMemory,
        MemoryRegionKind::OtherReserved,
        MemoryRegionKind::Usable,
        MemoryRegionKind::KernelReserved,
    ] {
        let region = regions
            .iter()
            .find(|region| region.kind == kind && region.start != 0 && region.end > region.start)
            .expect("QEMU reports this memory kind");
        assert_eq!(
            memory::copy_firmware(region.start, 1),
            Err(FirmwareCopyError::InvalidRange)
        );
    }
    assert_eq!(
        memory::copy_firmware(0, 1),
        Err(FirmwareCopyError::InvalidRange)
    );
    assert_eq!(
        memory::copy_firmware(root, 0),
        Err(FirmwareCopyError::InvalidRange)
    );
    assert_eq!(
        memory::copy_firmware(u64::MAX, 2),
        Err(FirmwareCopyError::InvalidRange)
    );
    memory::test_firmware_coverage();

    let framebuffer = memory::framebuffer()
        .expect("QEMU supplies a framebuffer")
        .start;
    assert_eq!(
        memory::copy_firmware(framebuffer, 1),
        Err(FirmwareCopyError::InvalidRange)
    );
    for address in [root, framebuffer] {
        let page = address & !(FRAME_SIZE - 1);
        assert!(matches!(
            mmio::map(page, FRAME_SIZE),
            Err(MemoryError::NotDeviceMemory)
        ));
        let previous_page = page.checked_sub(FRAME_SIZE).expect("preceding page");
        assert!(matches!(
            mmio::map(previous_page, FRAME_SIZE + 1),
            Err(MemoryError::NotDeviceMemory)
        ));
    }
}

fn frames() {
    let regions = memory::regions().expect("memory map");
    let at_boot = memory::stats().expect("memory stats");

    // Frames already owned (the heap) and frames that are never allocatable
    // (kernel code, kernel data, the kernel stack, boot info).
    let mut seen = vec![0u64; to_usize((TRACKED_END / FRAME_SIZE).div_ceil(64))];
    for page in 0..BOOT_HEAP_BYTES as u64 / FRAME_SIZE {
        let phys = memory::translate(HEAP_START + page * FRAME_SIZE).expect("heap page mapped");
        assert!(
            mark(&mut seen, phys),
            "heap frame {phys:#x} is mapped twice"
        );
    }

    let stack_probe = 0u8;
    let reserved = [
        ("kernel code", frames as fn() as usize as u64),
        ("kernel data", &raw const DATA_PROBE as u64),
        ("kernel stack", &raw const stack_probe as u64),
        ("boot info", regions.backing_address()),
    ]
    .map(|(name, virt)| {
        let phys = memory::translate(virt).expect("reserved probe mapped") & !(FRAME_SIZE - 1);
        assert!(
            !in_usable_region(regions, phys),
            "{name} frame {phys:#x} is inside a usable region"
        );
        phys
    });

    let mut handed_out = 0u64;
    loop {
        match memory::allocate_frame() {
            Ok(frame) => {
                let start = frame.start_address();
                assert!(
                    start != 0 && start % FRAME_SIZE == 0,
                    "bad frame {start:#x}"
                );
                assert!(
                    start + FRAME_SIZE <= TRACKED_END,
                    "frame {start:#x} is above what the allocator uses"
                );
                assert!(
                    in_usable_region(regions, start),
                    "frame {start:#x} is not usable"
                );
                assert!(
                    !overlaps_reserved(regions, start),
                    "frame {start:#x} overlaps a reserved region"
                );
                assert!(
                    !reserved.contains(&start),
                    "reserved frame {start:#x} handed out"
                );
                assert!(mark(&mut seen, start), "frame {start:#x} handed out twice");
                handed_out += 1;
            }
            Err(MemoryError::OutOfFrames) => break,
            Err(error) => panic!("frame allocation failed: {error:?}"),
        }
    }
    assert_eq!(memory::allocate_frame(), Err(MemoryError::OutOfFrames));

    let after = memory::stats().expect("memory stats");
    assert_eq!(
        after.allocated_frames,
        at_boot.allocated_frames + handed_out
    );
    assert!(after.frames_in_use <= after.usable_frames);
    println!(
        "test memory: frames ok, {handed_out} handed out after {} at boot ({} usable), none reserved or repeated, then OutOfFrames",
        at_boot.allocated_frames, after.usable_frames
    );
}

/// Records `frame` in the bitmap; returns false if it was already recorded.
fn mark(seen: &mut [u64], frame: u64) -> bool {
    let index = to_usize(frame / FRAME_SIZE);
    let word = seen
        .get_mut(index / 64)
        .expect("frame below the end of what the allocator uses");
    let bit = 1 << (index % 64);
    let fresh = *word & bit == 0;
    *word |= bit;
    fresh
}

fn in_usable_region(regions: RegionMap, start: u64) -> bool {
    regions.iter().any(|region| {
        region.kind == MemoryRegionKind::Usable
            && region.start <= start
            && start + FRAME_SIZE <= region.end
    })
}

fn overlaps_reserved(regions: RegionMap, start: u64) -> bool {
    regions.iter().any(|region| {
        region.kind != MemoryRegionKind::Usable
            && region.start < start + FRAME_SIZE
            && start < region.end
    })
}
