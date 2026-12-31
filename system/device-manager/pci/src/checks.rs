//! The checks before a function, its registers or its ports are given out.
//! They use the surveys of all functions and what the platform reports, and
//! refuse wherever something is not known.

use core::fmt;
use core::ops::Range;

use crate::survey::Decoding;
use crate::{Bar, BarError, PAGE, Scan, Survey};

/// The first port that direct access may include.
const FIRST_PORT: u32 = 0x1000;
const PORTS_END: u32 = 0x1_0000;
const MAX_PORTS: u32 = 256;

/// Why a function cannot be given out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupRefusal {
    /// The scan was cut, so an unknown function may share the device number
    /// or a page.
    ScanCut,
    Header,
    Class,
    /// The device number has several functions, and they belong together.
    SeveralFunctions,
    /// The device is not in power state D0, or its state cannot be read.
    Power,
    NoMsix,
    NoReset,
    /// If it answered to memory, it could answer to an address that is not its own.
    Addresses,
}

impl fmt::Display for GroupRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ScanCut => "some functions are unknown",
            Self::Header => "not an endpoint",
            Self::Class => "class is reserved for the kernel",
            Self::SeveralFunctions => "device has several functions",
            Self::Power => "device is not at full power",
            Self::NoMsix => "no usable MSI-X table",
            Self::NoReset => "no reset that can be confirmed",
            Self::Addresses => "memory BARs without a range of their own",
        })
    }
}

impl core::error::Error for GroupRefusal {}

/// Whether the function can be given out. Its device number is the smallest
/// group that an IOMMU could later demand, so it has to be the only function.
///
/// `functions` are the surveys of all functions, and the one in question may be
/// among them. Returns what the function can answer to while it is in use.
///
/// # Errors
///
/// Returns the first reason against it.
pub fn check_group<'a>(
    survey: &Survey,
    scan: Scan,
    functions: impl IntoIterator<Item = &'a Survey>,
) -> Result<Decoding, GroupRefusal> {
    let function = survey.function;
    if scan.cut {
        return Err(GroupRefusal::ScanCut);
    }
    if function.header_type != 0 {
        return Err(GroupRefusal::Header);
    }
    if is_refused_class(function.class, function.subclass) {
        return Err(GroupRefusal::Class);
    }
    // Function 0 has this bit for all of them.
    if function.multi_function {
        return Err(GroupRefusal::SeveralFunctions);
    }
    if !survey.is_powered {
        return Err(GroupRefusal::Power);
    }
    if survey.msix().is_none() {
        return Err(GroupRefusal::NoMsix);
    }
    if !survey.can_reset() {
        return Err(GroupRefusal::NoReset);
    }
    check_decoding(survey, functions).ok_or(GroupRefusal::Addresses)
}

/// What the function can answer to. The command register has one bit for all memory
/// BARs of a function, with an enabled ROM, and one for all of its I/O BARs. So a bit
/// can come on only if every BAR of its kind has a known range that no other function
/// has.
///
/// `None` if that is not so for memory, which every function needs for its MSI-X
/// table. For ports, the bit stays off.
pub(crate) fn check_decoding<'a>(
    survey: &Survey,
    functions: impl IntoIterator<Item = &'a Survey>,
) -> Option<Decoding> {
    let mut decoding = Decoding::default();
    let mut has_clear_ports = true;
    for (bar, is_io) in survey.kinds() {
        match bar {
            Ok(Bar::None) => {}
            Ok(bar @ Bar::Memory { .. }) => {
                bar.memory()?;
                decoding.memory = true;
            }
            Ok(bar @ Bar::Io { .. }) => {
                has_clear_ports &= bar.ports().is_some();
                decoding.ports = true;
            }
            Err(_) if is_io => has_clear_ports = false,
            Err(_) => return None,
        }
    }

    let own = |bar: Result<Bar, BarError>| bar.unwrap_or(Bar::None);
    for other in others(survey, functions) {
        // A function with unknown ranges could be anywhere.
        let other = other?;
        for bar in survey.bars.all().map(own) {
            if share(bar.memory(), other.memory()) {
                return None;
            }
            has_clear_ports &= !share(bar.ports(), other.ports());
        }
    }

    decoding.ports &= has_clear_ports;
    Some(decoding)
}

/// Whether both ranges exist and contain the same address.
fn share<T: Ord + Copy>(a: Option<Range<T>>, b: Option<Range<T>>) -> bool {
    a.zip(b).is_some_and(|(a, b)| overlaps(&a, &b))
}

/// Memory controllers, bridges, system peripherals except SD host
/// controllers, processors, and system management buses.
fn is_refused_class(class: u8, subclass: u8) -> bool {
    matches!(
        (class, subclass),
        (0x05 | 0x06 | 0x0b, _) | (0x08, 0..=0x04 | 0x06..) | (0x0c, 0x05)
    )
}

/// Whole pages of one memory BAR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRequest {
    pub bar: u8,
    pub offset: u64,
    pub length: u64,
}

/// Memory that somebody uses already.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Occupied {
    /// RAM, memory of the firmware, or the screen. No page of it is given out.
    Memory(Range<u64>),
    /// Device memory of the firmware, or a range that it reserves without
    /// saying why. Some firmware reserves the whole window that holds the BARs
    /// of all devices, so a range around the whole BAR says nothing about it.
    /// Any other one refuses the pages that it overlaps.
    Reserved(Range<u64>),
}

impl Occupied {
    /// Whether it refuses `pages`, which belong to the BAR with the pages
    /// `whole_bar`.
    fn refuses(&self, pages: &Range<u64>, whole_bar: &Range<u64>) -> bool {
        match self {
            Self::Memory(range) => overlaps(pages, range),
            Self::Reserved(range) => {
                let is_window = range.start <= whole_bar.start && whole_bar.end <= range.end;
                overlaps(pages, range) && !is_window
            }
        }
    }
}

/// Everything that a function must not share registers or ports with.
#[derive(Clone, Copy, Debug)]
pub struct Platform<'a, F, M> {
    /// The surveys of all functions. The one in question may be among them.
    pub functions: F,
    /// The memory map of the firmware, and the screen.
    pub memory: M,
    /// Memory-mapped configuration space and the interrupt controllers.
    /// `None` if a table that names them cannot be read.
    pub controllers: Option<&'a [Range<u64>]>,
    /// The ports that the firmware names as its own, in the same way.
    pub ports: Option<&'a [Range<u32>]>,
    /// The end of the physical addresses that the CPU has.
    pub physical_end: u64,
}

/// Why pages of a BAR cannot be given out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageRefusal {
    /// No memory BAR has this number.
    NoBar,
    /// The BAR has no address, does not start on a page, was not measured, or lies
    /// above the addresses of the CPU.
    NoAddress,
    /// The firmware does not say where configuration space and the interrupt
    /// controllers are.
    UnknownPlatform,
    /// Not whole pages, or beyond the last page of the BAR.
    Range,
    /// A part of the MSI-X table or its pending bits.
    MessageTable,
    /// A part of a BAR of another function, or of any enabled ROM, or a
    /// function has ranges that are not known.
    OtherFunction,
    /// Memory that is [`Occupied`], configuration space, or an interrupt
    /// controller.
    Reserved,
}

impl fmt::Display for PageRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoBar => "no memory BAR with this number",
            Self::NoAddress => "BAR has no usable address",
            Self::UnknownPlatform => "a firmware table cannot be read",
            Self::Range => "range is not whole pages of the BAR",
            Self::MessageTable => "page holds the MSI-X table",
            Self::OtherFunction => "page can belong to another function",
            Self::Reserved => "page belongs to the platform",
        })
    }
}

impl core::error::Error for PageRefusal {}

/// The physical range of `request`, if a driver of the function can have it.
///
/// # Errors
///
/// Returns the first [`PageRefusal`] in the order of its variants that applies
/// to any page of the range.
pub fn check_pages<'a>(
    survey: &Survey,
    request: PageRequest,
    platform: Platform<
        '_,
        impl IntoIterator<Item = &'a Survey>,
        impl IntoIterator<Item = Occupied>,
    >,
) -> Result<Range<u64>, PageRefusal> {
    let (base, size) = match survey.bars.get(request.bar) {
        Ok(Bar::Memory { base, size, .. }) => (base, size),
        Ok(Bar::Io { .. } | Bar::None) | Err(BarError::BadIndex) => {
            return Err(PageRefusal::NoBar);
        }
        Err(_) => return Err(PageRefusal::NoAddress),
    };
    if base == 0 || !base.is_multiple_of(PAGE) {
        return Err(PageRefusal::NoAddress);
    }
    let whole_bar = size
        .checked_next_multiple_of(PAGE)
        .and_then(|bytes| Some(base..base.checked_add(bytes)?))
        .filter(|pages| pages.end <= platform.physical_end)
        .ok_or(PageRefusal::NoAddress)?;
    let controllers = platform.controllers.ok_or(PageRefusal::UnknownPlatform)?;

    let PageRequest { offset, length, .. } = request;
    let is_whole = length != 0 && offset.is_multiple_of(PAGE) && length.is_multiple_of(PAGE);
    let end = offset
        .checked_add(length)
        .filter(|&end| is_whole && end <= whole_bar.end - base)
        .ok_or(PageRefusal::Range)?;

    // The range is whole pages, so what it overlaps shares a page with it.
    let pages = base + offset..base + end;
    let (_, layout) = survey.msix().ok_or(PageRefusal::MessageTable)?;
    for region in [layout.table, layout.pending] {
        let region_end = region.physical.saturating_add(region.bytes as u64);
        if overlaps(&pages, &(region.physical..region_end)) {
            return Err(PageRefusal::MessageTable);
        }
    }
    let own_rom = survey.bars.rom().ok();
    let mut shared = others(survey, platform.functions).chain(core::iter::once(own_rom));
    let is_shared = shared.any(|bar| match bar {
        Some(bar) => bar.memory().is_some_and(|memory| overlaps(&pages, &memory)),
        None => true,
    });
    if is_shared {
        return Err(PageRefusal::OtherFunction);
    }
    let is_controller = controllers.iter().any(|range| overlaps(&pages, range));
    let mut memory = platform.memory.into_iter();
    if is_controller || memory.any(|occupied| occupied.refuses(&pages, &whole_bar)) {
        return Err(PageRefusal::Reserved);
    }

    Ok(pages)
}

/// Why an I/O BAR cannot be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortRefusal {
    /// No I/O BAR has this number.
    NoBar,
    /// The BAR was not measured, starts among the fixed ports, is larger than
    /// 256 ports, or ends above the last port.
    Range,
    /// The firmware does not say which ports it uses.
    UnknownPlatform,
    /// A port of another function, or of one whose ranges are not known.
    OtherFunction,
    /// A port block that the firmware names.
    Reserved,
}

impl fmt::Display for PortRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoBar => "no I/O BAR with this number",
            Self::Range => "ports of the BAR cannot be opened",
            Self::UnknownPlatform => "a firmware table cannot be read",
            Self::OtherFunction => "ports can belong to another function",
            Self::Reserved => "ports belong to the platform",
        })
    }
}

impl core::error::Error for PortRefusal {}

/// The ports of I/O BAR `index`, if a driver of the function can have them.
///
/// # Errors
///
/// Returns the first [`PortRefusal`] in the order of its variants that applies.
pub fn check_ports<'a, M>(
    survey: &Survey,
    index: u8,
    platform: Platform<'_, impl IntoIterator<Item = &'a Survey>, M>,
) -> Result<Range<u32>, PortRefusal> {
    let (base, size) = match survey.bars.get(index) {
        Ok(Bar::Io { base, size }) => (base, size),
        Ok(Bar::Memory { .. } | Bar::None) | Err(BarError::BadIndex) => {
            return Err(PortRefusal::NoBar);
        }
        Err(_) => return Err(PortRefusal::Range),
    };
    let ports = base
        .checked_add(size)
        .filter(|&end| base >= FIRST_PORT && size <= MAX_PORTS && end <= PORTS_END)
        .map(|end| base..end)
        .ok_or(PortRefusal::Range)?;
    let firmware = platform.ports.ok_or(PortRefusal::UnknownPlatform)?;

    let is_shared = others(survey, platform.functions).any(|bar| match bar {
        Some(bar) => bar.ports().is_some_and(|other| overlaps(&ports, &other)),
        None => true,
    });
    if is_shared {
        return Err(PortRefusal::OtherFunction);
    }
    if firmware.iter().any(|block| overlaps(&ports, block)) {
        return Err(PortRefusal::Reserved);
    }

    Ok(ports)
}

/// The BARs of every other function, `None` for one that is not known.
fn others<'a>(
    survey: &Survey,
    functions: impl IntoIterator<Item = &'a Survey>,
) -> impl Iterator<Item = Option<Bar>> {
    let own = survey.function.address;
    functions
        .into_iter()
        .filter(move |other| other.function.address != own)
        .flat_map(|other| other.bars.all().map(Result::ok))
}

/// Whether both ranges contain the same address. An empty range has none.
fn overlaps<T: Ord + Copy>(a: &Range<T>, b: &Range<T>) -> bool {
    a.start.max(b.start) < a.end.min(b.end)
}
