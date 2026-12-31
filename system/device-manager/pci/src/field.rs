//! The part of configuration space that a driver can read: one field of the
//! first 256 bytes, which is all that a [`Register`](crate::Register) reaches.

use crate::{Address, ConfigSpace, read8, read16};

/// 1, 2, or 4 aligned bytes. Only [`new`](Self::new) makes one, so a field
/// never leaves its register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigField {
    offset: u8,
    width: Width,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Width {
    Byte,
    Half,
    Word,
}

impl ConfigField {
    /// `None` for a width other than 1, 2, or 4, and for an offset that is not
    /// a multiple of it or not below 256.
    pub fn new(offset: u32, width: u32) -> Option<Self> {
        let offset = u8::try_from(offset).ok()?;
        let width = match width {
            1 => Width::Byte,
            2 if offset.is_multiple_of(2) => Width::Half,
            4 if offset.is_multiple_of(4) => Width::Word,
            _ => return None,
        };
        Some(Self { offset, width })
    }

    /// Reads the field, which changes nothing in the device.
    pub fn read(self, config: &mut impl ConfigSpace, address: Address) -> u32 {
        match self.width {
            Width::Byte => read8(config, address, self.offset).into(),
            Width::Half => read16(config, address, self.offset).into(),
            Width::Word => config.read32(address.register(self.offset)),
        }
    }
}
