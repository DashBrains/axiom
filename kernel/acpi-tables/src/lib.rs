//! Bounded decoding of firmware ACPI table copies.

#![no_std]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

mod interrupt;
mod platform;
mod root;
mod table;

pub use interrupt::{IoApic, IoApicRoute, Madt, Polarity, Trigger};
pub use platform::{Fadt, Mcfg, McfgAllocation, PortBlocks};
pub use root::{
    RSDP_HEADER_BYTES, RSDP_LEGACY_BYTES, RsdpHeader, RsdpLegacy, TableLocation, TableSearch, Xsdt,
};
pub use table::{Error, SDT_HEADER_BYTES, SdtHeader};

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests;
