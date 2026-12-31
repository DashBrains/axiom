//! Where a VirtIO device has its registers. Its vendor capabilities say so, and all that
//! they say is a claim of the device.

use crate::{Address, Capability, ConfigRead, MAX_CAPABILITIES, capabilities};

/// The vendor-specific capability, which holds a VirtIO structure.
const CAP_VENDOR: u8 = 0x09;
/// Bytes of the longest structure, the one that has the notify multiplier.
const LENGTH: usize = 20;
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
        let mut list = [Capability { id: 0, offset: 0 }; MAX_CAPABILITIES];
        let count = capabilities(config, address, &mut list);
        let mut common = None;
        let mut notify = None;
        let mut device = None;

        for capability in list.iter().take(count) {
            if capability.id != CAP_VENDOR || usize::from(capability.offset) + LENGTH > CONFIG_SIZE
            {
                continue;
            }
            let dwords = [0u8, 4, 8, 12, 16]
                .map(|delta| config.read32(address.register(capability.offset + delta)));

            match parse(dwords) {
                Some((TYPE_COMMON, structure)) => common = common.or(Some(structure)),
                Some((TYPE_NOTIFY, structure)) => {
                    let [.., multiplier] = dwords;
                    notify = notify.or(Some((structure, multiplier)));
                }
                Some((TYPE_DEVICE, structure)) => device = device.or(Some(structure)),
                Some(_) | None => {}
            }
        }

        let (notify, notify_multiplier) = notify?;
        Some(Self {
            common: common?,
            notify,
            notify_multiplier,
            device: device?,
        })
    }
}

/// The type of a structure, and where it is. `None` for a capability that is too short for
/// its type, and for a BAR that no function has.
fn parse(dwords: [u32; 5]) -> Option<(u8, VirtioStructure)> {
    let [first, second, offset, length, _] = dwords;
    let [_, _, capability_length, kind] = first.to_le_bytes();
    let [bar, ..] = second.to_le_bytes();
    let minimum = if kind == TYPE_NOTIFY { 20 } else { 16 };
    if capability_length < minimum || bar > 5 {
        return None;
    }

    Some((
        kind,
        VirtioStructure {
            bar,
            offset,
            length,
        },
    ))
}
