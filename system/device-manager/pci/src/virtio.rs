//! Where a VirtIO device has its registers. Its vendor capabilities say so, and all that
//! they say is a claim of the device.

use crate::{Address, ConfigRead, MAX_CAPABILITIES, walk_capabilities};

/// The vendor-specific capability, which holds a VirtIO structure.
const CAP_VENDOR: u8 = 0x09;
const CONFIG_SIZE: usize = 256;

/// The structures that a driver uses.
const TYPE_COMMON: u8 = 1;
const TYPE_NOTIFY: u8 = 2;
const TYPE_DEVICE: u8 = 4;

/// Where one structure is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtioStructure {
    /// 0–5.
    pub bar: u8,
    pub offset: u32,
    pub length: u32,
}

impl VirtioStructure {
    /// Its offset and length, if it lies inside a BAR of `bar_size` bytes and has at least
    /// `minimum` bytes.
    pub fn region_in(&self, bar_size: u64, minimum: usize) -> Option<(u64, usize)> {
        let end = u64::from(self.offset).checked_add(u64::from(self.length))?;
        let length = usize::try_from(self.length).ok()?;
        if end > bar_size || length < minimum {
            return None;
        }

        Some((u64::from(self.offset), length))
    }
}

/// The structures that a driver of a modern device needs. The one for interrupts by pin is
/// not among them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtioStructures {
    pub common: VirtioStructure,
    pub notify: VirtioStructure,
    /// Bytes between the notify registers of two offsets.
    pub notify_multiplier: u32,
    pub device: VirtioStructure,
}

impl VirtioStructures {
    /// The first structure of each type in the capability list. `None` if the function lacks
    /// one of them. A malformed capability counts as absent.
    pub fn find(config: &mut impl ConfigRead, address: Address) -> Option<Self> {
        let mut common = None;
        let mut notify = None;
        let mut device = None;

        walk_capabilities(config, (address, MAX_CAPABILITIES), |config, at, header| {
            let [id, _, length, kind] = header.to_le_bytes();
            if id != CAP_VENDOR {
                return;
            }

            let minimum = match kind {
                TYPE_COMMON | TYPE_DEVICE => 16,
                TYPE_NOTIFY => 20,
                _ => return,
            };
            if length < minimum || usize::from(at) + usize::from(length) > CONFIG_SIZE {
                return;
            }

            let mut read = |delta| config.read32(address.register(at + delta));
            let [bar, ..] = read(4).to_le_bytes();
            if bar > 5 {
                return;
            }
            let structure = VirtioStructure {
                bar,
                offset: read(8),
                length: read(12),
            };

            match kind {
                TYPE_COMMON => common = common.or(Some(structure)),
                TYPE_NOTIFY => notify = notify.or_else(|| Some((structure, read(16)))),
                TYPE_DEVICE => device = device.or(Some(structure)),
                _ => {}
            }
        });

        let (notify, notify_multiplier) = notify?;
        Some(Self {
            common: common?,
            notify,
            notify_multiplier,
            device: device?,
        })
    }
}
