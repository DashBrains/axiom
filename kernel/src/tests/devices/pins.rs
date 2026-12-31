//! Pins of a driver, and who gets their frames afterward.
//!
//! A pinned frame that comes back too early is no error by itself. So a case takes every
//! frame that is free up to those it watches, as a new owner would, and looks whether one of
//! them is there ([`NewOwner`]).

use abi::device::{PIN_DEVICE_READS, PIN_DEVICE_WRITES, PinRequest};
use abi::{AxiomError, Handle, Rights, syscall};
use alloc::vec::Vec;

use super::{Place, handle};
use crate::devices::registry;
use crate::memory::Pages;
use crate::tests::proxy::{DATA, PATH_A, Proxy, raw};
use crate::tests::to_usize;

pub(super) const PAGE: u64 = abi::user::PAGE_SIZE;
/// Where a request goes, and where the kernel writes the addresses.
pub(super) const REQUEST: u64 = PATH_A;
pub(super) const ADDRESSES: u64 = DATA;

/// A new object of whole pages that the program can read and write.
pub(super) fn create(p: &mut Proxy, pages: u64) -> Handle {
    let rights = Rights::READ | Rights::WRITE;
    let args = [pages * PAGE, rights.bits().into(), 0, 0, 0];
    p.call(syscall::MEMORY_CREATE, args)
        .map(handle)
        .expect("memory_create")
}

/// A request for `pages` pages of `memory`, from page `first` on, for both directions.
pub(super) fn request(memory: Handle, (first, pages): (u64, u64)) -> PinRequest {
    PinRequest {
        memory: raw(memory),
        offset: first * PAGE,
        length: pages * PAGE,
        addresses: ADDRESSES,
        access: PIN_DEVICE_READS | PIN_DEVICE_WRITES,
        flags: 0,
    }
}

/// The arguments of a `device_pin` with `request`, which is now in memory.
pub(super) fn pin_args(p: &mut Proxy, device: Handle, request: &PinRequest) -> [u64; 5] {
    p.write(REQUEST, &request.encode());
    [raw(device), REQUEST, 0, 0, 0]
}

/// Pins some pages, and returns the addresses that the kernel has written.
pub(super) fn pin(
    p: &mut Proxy,
    device: Handle,
    (memory, first, pages): (Handle, u64, u64),
) -> Result<Vec<u64>, AxiomError> {
    let args = pin_args(p, device, &request(memory, (first, pages)));
    p.call(syscall::DEVICE_PIN, args)?;
    Ok(addresses(p, pages))
}

/// The addresses of the last pin.
pub(super) fn addresses(p: &Proxy, pages: u64) -> Vec<u64> {
    let mut bytes = alloc::vec![0; to_usize(pages) * size_of::<u64>()];
    p.read(ADDRESSES, &mut bytes);
    let (words, _) = bytes.as_chunks();
    words.iter().map(|&word| u64::from_le_bytes(word)).collect()
}

/// Pages that the list of the root shows as pinned for this function.
pub(super) fn pinned_pages(place: Place) -> u64 {
    let info = registry::describe(place.index).expect("a known function");
    info.pinned / PAGE
}

/// Every frame that was free, up to the highest of those that a case watches.
pub(super) struct NewOwner {
    pages: Vec<Pages>,
    taken: usize,
}

impl NewOwner {
    /// The allocator gives out the lowest freed frame first, and one that was never used
    /// only after all of them.
    pub(super) fn of(frames: &[u64]) -> Self {
        let last = *frames.iter().max().expect("a frame to watch");
        let mut pages = Vec::new();
        let mut taken = 0;
        loop {
            let page = Pages::new(1).expect("a free frame");
            let start = page.frames(0, PAGE).and_then(<[_]>::first);
            let start = start.expect("one frame").start_address();
            taken += usize::from(frames.contains(&start));
            pages.push(page);
            if start >= last {
                return Self { pages, taken };
            }
        }
    }

    /// How many of the watched frames are among them.
    pub(super) const fn taken(&self) -> usize {
        self.taken
    }

    #[cfg(any(feature = "test-udev-blk", feature = "test-udev-set"))]
    pub(super) fn fill(&mut self, byte: u8) {
        let content = alloc::vec![byte; to_usize(PAGE)];
        for page in &mut self.pages {
            page.write(0, &content).expect("a whole page");
        }
    }

    #[cfg(any(feature = "test-udev-blk", feature = "test-udev-set"))]
    pub(super) fn is_filled_with(&self, byte: u8) -> bool {
        self.pages.iter().all(|page| page.is_filled_with(byte))
    }
}
