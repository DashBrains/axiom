//! `test-device-reset`: the device registry and the function-level reset.
//!
//! The machine has two more disks, each behind its own root port, and no
//! driver of the kernel owns them. The first one is modern. The second one
//! has an I/O BAR as well.
//!
//! - **Owners:** the kernel has its disk and the screen, and nobody can claim
//!   or reset them a second time. A reset owns its function until it ends.
//! - **Checks:** the registry knows the ranges of the firmware tables and
//!   answers for the ranges of real devices.
//! - **Reset:** it is confirmed, puts the settings back, and clears the
//!   device. The disk then works as before and has its content.
//! - **Failure:** a hidden confirmation is a failure and not a time limit.
//!   A later reset still succeeds.
//! - **Mappings:** the MSI-X table is mapped once, in one page with its
//!   pending bits.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::Ordering;

use object_arena::ObjectId;
use pci::{PageRefusal, PageRequest, Progress, ResetError};

use super::checks::Checks;
use super::low_byte;
use crate::arch;
use crate::devices;
use crate::devices::block::{self, SpareDisk, VIRTIO_BLK_MODERN, VIRTIO_VENDOR};
use crate::devices::message_interrupts::{self as messages, Mode};
use crate::devices::registry::{self, AssignError, OwnerError, Refusal};
use crate::devices::reset::hooks::HIDE_CONFIRMATION;
use crate::memory;
use crate::scheduler::clock;

/// Device ID of a virtio-blk device that old drivers can use too.
const VIRTIO_BLK_TRANSITIONAL: u16 = 0x1001;
const SECTOR: u64 = 5;
const ROUNDS: u8 = 6;

const COMMAND: u8 = 0x04;
const LINE_AND_LATENCY: u8 = 0x0c;
const BARS: [u8; 6] = [0x10, 0x14, 0x18, 0x1c, 0x20, 0x24];
const FIRST_CAPABILITY: u8 = 0x34;
const CAP_EXPRESS: u8 = 0x10;

/// Why a reset cannot start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartError {
    /// The function does not exist, or it has an owner.
    Owner(OwnerError),
    /// The function has no reset that the kernel can confirm.
    Unsupported,
}

/// The reset of an assigned function, driven by this case and not by the
/// kernel thread. No device object belongs to it. The function is free again
/// as soon as the reset has ended or is dropped.
struct DeviceReset {
    address: pci::Address,
    end: Option<Progress>,
}

impl DeviceReset {
    fn new(address: pci::Address) -> Result<Self, StartError> {
        let nobody = ObjectId::from_raw(0);
        registry::assign(address, || Ok(nobody)).map_err(|error| match error {
            AssignError::Refused(Refusal::Owner(error)) => StartError::Owner(error),
            AssignError::Refused(Refusal::Check(_)) => StartError::Unsupported,
            AssignError::NoObject(error) => panic!("the case makes no object: {error:?}"),
        })?;
        Ok(Self { address, end: None })
    }

    fn step(&mut self) -> Result<Progress, OwnerError> {
        if let Some(end) = self.end {
            return Ok(end);
        }

        let progress = registry::step_reset(self.address).ok_or(OwnerError::NotClaimed)?;
        if matches!(progress, Progress::Confirmed | Progress::Failed(_)) {
            self.end = Some(progress);
            registry::forget_assignment(self.address);
        }
        Ok(progress)
    }
}

impl Drop for DeviceReset {
    fn drop(&mut self) {
        if self.end.is_none() {
            registry::forget_assignment(self.address);
        }
    }
}

fn find(description: &str, matches: impl Fn(&pci::Function) -> bool) -> pci::Function {
    devices::functions().find(matches).expect(description)
}

fn read(address: pci::Address, offset: u8) -> u32 {
    registry::read_config(address, offset).expect("a known function")
}

/// The registers that a reset clears and the kernel puts back.
#[derive(Debug, PartialEq, Eq)]
struct Registers {
    command: u32,
    line_and_latency: u32,
    bars: [u32; BARS.len()],
    device_control: u32,
}

impl Registers {
    fn read(address: pci::Address) -> Self {
        Self {
            command: read(address, COMMAND) & 0xffff,
            line_and_latency: read(address, LINE_AND_LATENCY) & 0xffff,
            bars: BARS.map(|offset| read(address, offset)),
            device_control: read(address, express_capability(address) + 8) & 0xffff,
        }
    }

    /// What a confirmed reset leaves, if `self` is what the boot found.
    fn after_reset(self) -> Self {
        let decoding = pci::COMMAND_IO | pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER;
        let quiet = u32::from(pci::COMMAND_INTX_DISABLE);
        // Relaxed Ordering and No Snoop.
        let relaxed = 1 << 4 | 1 << 11;
        Self {
            command: self.command & !u32::from(decoding) | quiet,
            device_control: self.device_control & !relaxed,
            ..self
        }
    }
}

fn express_capability(address: pci::Address) -> u8 {
    let [mut offset, ..] = read(address, FIRST_CAPABILITY).to_le_bytes();
    for _ in 0..pci::MAX_CAPABILITIES {
        let [id, next, ..] = read(address, offset).to_le_bytes();
        if id == CAP_EXPRESS {
            return offset;
        }
        offset = next;
    }
    panic!("the disk has no PCI Express capability");
}

/// Steps until the reset ends. Returns the end and the ticks that it took.
fn finish(reset: &mut DeviceReset) -> (Progress, u64) {
    let start = clock::ticks();
    for _ in 0..1000 {
        match reset.step().expect("the reset owns the disk") {
            Progress::Working => {}
            Progress::Waiting => {
                arch::disable_interrupts();
                arch::enable_interrupts_and_wait();
            }
            end @ (Progress::Confirmed | Progress::Failed(_)) => {
                return (end, clock::ticks() - start);
            }
        }
    }
    panic!("the reset does not end");
}

fn reset(address: pci::Address) -> Progress {
    let mut reset = DeviceReset::new(address).expect("a reset can start");
    finish(&mut reset).0
}

fn pattern(round: u8) -> [u8; virtio_blk::SECTOR_SIZE] {
    core::array::from_fn(|index| low_byte(index).wrapping_mul(7) ^ round)
}

fn contents(disk: &mut SpareDisk) -> Option<[u8; virtio_blk::SECTOR_SIZE]> {
    let mut buffer = [0; virtio_blk::SECTOR_SIZE];
    disk.read(SECTOR, &mut buffer).ok()?;
    Some(buffer)
}

fn mapped_pages() -> (u64, u64) {
    let stats = memory::stats().expect("memory stats");
    (stats.mmio_pages, stats.dma_pages)
}

pub(super) fn run() {
    let mut c = Checks::new("device-reset");
    let modern = find("the modern disk behind a port", |function| {
        function.address.bus != 0
            && (function.vendor_id, function.device_id) == (VIRTIO_VENDOR, VIRTIO_BLK_MODERN)
    })
    .address;
    let transitional = find("the disk with an I/O BAR", |function| {
        (function.vendor_id, function.device_id) == (VIRTIO_VENDOR, VIRTIO_BLK_TRANSITIONAL)
    })
    .address;

    firmware(&mut c);
    owners(&mut c);
    ranges(&mut c, modern, transitional);

    let settings = Registers::read(modern).after_reset();
    let mut disk = SpareDisk::bind(modern).expect("bind the modern disk");
    disk.write(SECTOR, &pattern(0)).expect("write a sector");
    registry::release(modern).expect("release the modern disk");

    rounds(&mut c, &mut disk, &settings);
    failure(&mut c, &mut disk, &settings);
    owned_meanwhile(&mut c, modern);
    message_table(&mut c, &mut disk);

    let settings = Registers::read(transitional).after_reset();
    c.check("the disk with ports is reset too")
        .equals(reset(transitional), Progress::Confirmed);
    c.check("its settings are back, the I/O BAR among them")
        .equals(Registers::read(transitional), settings);

    let mut sector = [0; virtio_blk::SECTOR_SIZE];
    c.check("the kernel's own disk worked all the time")
        .equals(block::read(0, &mut sector), Ok(()));
    c.finish();
}

/// QEMU's q35 machine has its ranges at fixed addresses.
fn firmware(c: &mut Checks) {
    let ranges = arch::firmware_ranges();
    let controllers = ranges.controllers.as_deref().expect("a readable MCFG");
    let ports = ranges.ports.as_deref().expect("a readable FADT");

    let has_page = |start: u64| {
        controllers
            .iter()
            .any(|range| range.start <= start && start + 0x1000 <= range.end)
    };
    c.check("configuration space and both interrupt controllers are known")
        .equals(
            [0xe000_0000, 0xefff_f000, 0xfec0_0000, 0xfee0_0000].map(has_page),
            [true; 4],
        );
    c.check("nothing else counts as one")
        .equals(controllers.len(), 3);
    let has_port = |port: u32| ports.iter().any(|range| range.contains(&port));
    c.check("the ports for power, the timer, and commands are known")
        .equals([0x600, 0x608, 0xb2].map(has_port), [true; 3]);
}

fn owners(c: &mut Checks) {
    let own = block::info().expect("the kernel has a disk").address;
    c.check("the kernel's disk cannot be claimed again")
        .equals(registry::claim(own), Err(OwnerError::Busy));
    c.check("nor be reset").equals(
        DeviceReset::new(own).err(),
        Some(StartError::Owner(OwnerError::Busy)),
    );
    c.check("nor be given out").equals(
        registry::check_group(own),
        Err(Refusal::Owner(OwnerError::Busy)),
    );

    let screen = find("a display", |function| function.class == 0x03).address;
    c.check("the function behind the screen is the kernel's")
        .equals(registry::claim(screen), Err(OwnerError::Busy));

    let ahci = find("the AHCI controller", |function| {
        (function.class, function.subclass) == (0x01, 0x06)
    })
    .address;
    c.check("a function without a function-level reset has none")
        .equals(DeviceReset::new(ahci).err(), Some(StartError::Unsupported));
    let nowhere = pci::Address {
        bus: 0xff,
        device: 0x1f,
        function: 7,
    };
    c.check("an address without a function is unknown")
        .equals(registry::claim(nowhere), Err(OwnerError::Unknown));
}

fn ranges(c: &mut Checks, modern: pci::Address, transitional: pci::Address) {
    let port = find("a root port", |function| {
        (function.class, function.subclass) == (0x06, 0x04)
    })
    .address;
    c.check("both disks can be given out").equals(
        [modern, transitional].map(registry::check_group),
        [Ok(()), Ok(())],
    );
    c.check("a root port cannot").equals(
        registry::check_group(port),
        Err(Refusal::Check(pci::GroupRefusal::Header)),
    );

    let page = |bar, offset| {
        let request = PageRequest {
            bar,
            offset,
            length: 0x1000,
        };
        registry::check_pages(modern, request)
    };
    let base = u64::from(read(modern, 0x20) & !0xf) | u64::from(read(modern, 0x24)) << 32;
    c.check("the first page of the registers can be given out")
        .equals(page(4, 0), Ok(base..base + 0x1000));
    c.check("the page behind the last one cannot")
        .equals(page(4, 0x4000), Err(Refusal::Check(PageRefusal::Range)));
    c.check("the page of the MSI-X table cannot")
        .equals(page(1, 0), Err(Refusal::Check(PageRefusal::MessageTable)));

    let first_port = read(transitional, 0x10) & !0x3;
    c.check("the 128 ports of the other disk can be given out")
        .equals(
            registry::check_ports(transitional, 0),
            Ok(first_port..first_port + 128),
        );
}

fn rounds(c: &mut Checks, disk: &mut SpareDisk, settings: &Registers) {
    let address = disk.address();
    let pages = mapped_pages();

    for round in 0..ROUNDS {
        let mut reset = DeviceReset::new(address).expect("a reset can start");
        let (end, ticks) = finish(&mut reset);
        assert_eq!(end, Progress::Confirmed, "round {round}");
        assert!(ticks >= 12, "round {round}: only {ticks} ticks of silence");
        assert_eq!(&Registers::read(address), settings, "round {round}");

        registry::claim(address).expect("claim the disk after its reset");
        disk.enable().expect("turn decoding on");
        if round == 0 {
            c.check("the disk has forgotten its queue")
                .equals(contents(disk), None);
        }
        disk.reinitialize().expect("set the disk up again");
        assert_eq!(contents(disk), Some(pattern(round)), "round {round}");
        disk.write(SECTOR, &pattern(round + 1)).expect("write");
        registry::release(address).expect("release the disk");
    }

    c.pass("each reset is confirmed after at least 12 ticks");
    c.pass("the settings are back after each reset");
    c.pass("the disk works and has its content after each reset");
    c.check("the rounds mapped nothing again")
        .equals(mapped_pages(), pages);
}

fn failure(c: &mut Checks, disk: &mut SpareDisk, settings: &Registers) {
    let address = disk.address();
    let request = PageRequest {
        bar: 4,
        offset: 0,
        length: 0x1000,
    };
    let page = registry::check_pages(address, request);
    let mut reset = DeviceReset::new(address).expect("a reset can start");
    HIDE_CONFIRMATION.store(true, Ordering::Relaxed);
    let failed = Progress::Failed(ResetError::NotCleared);

    c.check("a reset without its confirmation has failed")
        .equals(finish(&mut reset).0, failed);
    HIDE_CONFIRMATION.store(false, Ordering::Relaxed);
    c.check("more steps change nothing")
        .equals([reset.step(), reset.step()], [Ok(failed), Ok(failed)]);
    c.check("the device has lost its addresses").equals(
        BARS.map(|offset| read(address, offset) & !0xf),
        [0; BARS.len()],
    );
    c.check("the checks still know them")
        .equals(registry::check_pages(address, request), page);

    c.check("a second reset is confirmed")
        .equals(self::reset(address), Progress::Confirmed);
    c.check("the settings are back then")
        .equals(&Registers::read(address), settings);
    registry::claim(address).expect("claim the disk after its reset");
    disk.enable().expect("turn decoding on");
    disk.reinitialize().expect("set the disk up again");
    c.check("the disk works again")
        .equals(contents(disk), Some(pattern(ROUNDS)));
    registry::release(address).expect("release the disk");
}

fn owned_meanwhile(c: &mut Checks, address: pci::Address) {
    let mut reset = DeviceReset::new(address).expect("a reset can start");
    assert_eq!(reset.step(), Ok(Progress::Working));
    c.check("nobody can claim a function during its reset")
        .equals(registry::claim(address), Err(OwnerError::Busy));
    c.check("it cannot be given out").equals(
        registry::check_group(address),
        Err(Refusal::Owner(OwnerError::Busy)),
    );
    c.check("a second reset cannot start").equals(
        DeviceReset::new(address).err(),
        Some(StartError::Owner(OwnerError::Busy)),
    );
    c.check("the reset goes on and is confirmed")
        .equals(finish(&mut reset).0, Progress::Confirmed);
    c.check("then the function is free")
        .equals(registry::claim(address), Ok(()));
    registry::release(address).expect("release the disk");

    let mut dropped = DeviceReset::new(address).expect("a reset can start");
    for _ in 0..2 {
        assert_eq!(dropped.step(), Ok(Progress::Working));
    }
    drop(dropped);
    c.check("a reset that is dropped frees it too")
        .equals(self::reset(address), Progress::Confirmed);
}

fn message_table(c: &mut Checks, disk: &mut SpareDisk) {
    let address = disk.address();
    c.check("messages need an owner").equals(
        messages::enable(address, Mode::Msix).err(),
        Some(messages::SetupError::Owner(OwnerError::NotClaimed)),
    );

    registry::claim(address).expect("claim the disk");
    disk.enable().expect("turn decoding on");
    let (before, _) = mapped_pages();
    let first = messages::enable(address, Mode::Msix).expect("turn MSI-X on");
    first.disable().expect("turn MSI-X off");
    let (mapped, _) = mapped_pages();
    c.check("the first use maps the page of the MSI-X table and its pending bits")
        .equals(mapped - before, 1);
    for _ in 0..2 {
        let again = messages::enable(address, Mode::Msix).expect("turn MSI-X on again");
        again.disable().expect("turn MSI-X off");
    }
    c.check("later ones take that mapping")
        .equals(mapped_pages().0, mapped);
    registry::release(address).expect("release the disk");
}
