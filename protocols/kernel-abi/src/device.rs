//! Devices that a program can use: the rights, states, and records of the calls
//! from [`crate::syscall::DEVICE_INFO`] on (ADR 0060). All of them are
//! provisional.

use crate::Rights;
use crate::record::{Reader, Writer};

/// Rights of the serial input grant.
pub const SERIAL_RIGHTS: Rights = Rights::READ
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);
/// The interrupt index of the serial input grant.
pub const SERIAL_INTERRUPT: u32 = 0;
/// Takes the next byte of serial input, or returns zero.
pub const SERIAL_READ: u32 = 0;
/// Row-zero result flags. The low eight bits hold the byte.
pub const SERIAL_PRESENT: u32 = 1 << 8;
/// The receiver lost bytes before this one.
pub const SERIAL_OVERRUN: u32 = 1 << 9;
/// The receiver found a parity error.
pub const SERIAL_PARITY: u32 = 1 << 10;
/// The receiver found a framing error.
pub const SERIAL_FRAMING: u32 = 1 << 11;
/// The receiver detected a break.
pub const SERIAL_BREAK: u32 = 1 << 12;

/// Every right of the devices root: `READ` lists the devices and `ADMIN`
/// assigns them.
pub const ROOT_RIGHTS: Rights = Rights::READ
    .union(Rights::ADMIN)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);
/// Every right of a device, as `device_assign` gives them: `READ` for
/// information and state, `WRITE` to use it, and `ADMIN` to stop it.
pub const RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::ADMIN)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

/// [`DeviceInfo::flags`]: an IOMMU separates the device from the rest of the
/// machine. Without this flag, whoever drives the device can reach all memory.
pub const FLAG_ISOLATED: u32 = 1;
/// [`DeviceInfo::flags`]: the device sees the CPU's caches, so a driver never
/// has to flush them for it.
pub const FLAG_COHERENT: u32 = 2;

/// [`BarInfo::flags`]: a range of memory.
pub const BAR_MEMORY: u32 = 1;
/// [`BarInfo::flags`]: a range of I/O ports.
pub const BAR_IO: u32 = 2;
/// [`BarInfo::flags`]: reads of the memory have no side effects.
pub const BAR_PREFETCHABLE: u32 = 4;

/// Interrupts that one device can have. The kernel counts the entries of its interrupt
/// table that ever had one in this use, so a closed interrupt still counts.
pub const MAX_INTERRUPTS: usize = 8;

/// [`PinRequest::access`]: the device reads the memory. The memory handle needs `READ`.
pub const PIN_DEVICE_READS: u32 = 1;
/// [`PinRequest::access`]: the device writes the memory. The memory handle needs `WRITE`.
pub const PIN_DEVICE_WRITES: u32 = 2;
/// Bytes that one [`PinRequest`] can name: 512 pages.
pub const MAX_PIN_LENGTH: u64 = 512 * crate::user::PAGE_SIZE;

/// Bytes of configuration space that a driver can read.
pub const CONFIG_SIZE: u32 = 256;

/// Base address registers of one function.
pub const BAR_COUNT: usize = 6;

/// Where a device is in its life. On the root this is the state of the device
/// now. On a device handle it is that of this one assignment, so it stays
/// `Ended` when somebody else has the device later.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum DeviceState {
    /// Nobody has the device. Only the root shows this state.
    Free = 1,
    /// The kernel uses it.
    Kernel = 2,
    /// It is assigned, and the kernel resets it.
    Preparing = 3,
    /// It is reset and has no driver yet.
    Ready = 4,
    /// It has a driver, the process that has started it.
    Running = 5,
    /// It will end, once the kernel has stopped it.
    Stopping = 6,
    /// This assignment is over.
    Ended = 7,
    /// It did not confirm a reset, so it may still work for its last owner.
    /// Only a new assignment, which resets it again, can end this state.
    Stuck = 8,
}

impl DeviceState {
    pub const fn from_raw(value: u64) -> Option<Self> {
        match value {
            1 => Some(Self::Free),
            2 => Some(Self::Kernel),
            3 => Some(Self::Preparing),
            4 => Some(Self::Ready),
            5 => Some(Self::Running),
            6 => Some(Self::Stopping),
            7 => Some(Self::Ended),
            8 => Some(Self::Stuck),
            _ => None,
        }
    }
}

/// One base address register as the kernel measured it at boot.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarInfo {
    /// Bytes or ports, and 0 if there is no such register or if the kernel
    /// could not measure it.
    pub length: u64,
    pub flags: u32,
    pub reserved: u32,
}

/// One function of a device. A field that its header does not have is 0.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    /// The device number: segment `<< 16`, bus `<< 8`, device `<< 3`, and
    /// function.
    pub number: u64,
    pub vendor: u16,
    pub device: u16,
    /// Class, subclass, interface, and revision, as in the register.
    pub class: u32,
    pub subsystem_vendor: u16,
    pub subsystem: u16,
    /// Functions that are assigned together with this one, itself included.
    pub functions: u32,
    /// A [`DeviceState`].
    pub state: u32,
    pub flags: u32,
    /// Bytes that `device_pin` has pinned and that no reset has released yet. A page in
    /// two pins counts twice. A device whose use is over shows 0, and a stuck one still has
    /// them.
    pub pinned: u64,
    pub reserved: u64,
    pub bars: [BarInfo; BAR_COUNT],
}

impl DeviceInfo {
    pub const SIZE: usize = 144;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.number);
        record.half(self.vendor);
        record.half(self.device);
        record.word(self.class);
        record.half(self.subsystem_vendor);
        record.half(self.subsystem);
        record.word(self.functions);
        record.word(self.state);
        record.word(self.flags);
        record.long(self.pinned);
        record.long(self.reserved);
        for bar in self.bars {
            record.long(bar.length);
            record.word(bar.flags);
            record.word(bar.reserved);
        }

        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            number: record.long(),
            vendor: record.half(),
            device: record.half(),
            class: record.word(),
            subsystem_vendor: record.half(),
            subsystem: record.half(),
            functions: record.word(),
            state: record.word(),
            flags: record.word(),
            pinned: record.long(),
            reserved: record.long(),
            bars: core::array::from_fn(|_| BarInfo {
                length: record.long(),
                flags: record.word(),
                reserved: record.word(),
            }),
        }
    }
}

/// The memory that `device_pin` gives to a device.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinRequest {
    /// The memory object's handle, widened.
    pub memory: u64,
    /// Where the pages start in the object, a multiple of the page size.
    pub offset: u64,
    /// Whole pages, at most [`MAX_PIN_LENGTH`].
    pub length: u64,
    /// The address of one `u64` for each page. The kernel writes there what the program
    /// tells the device: the address of the first byte of the page, as the device sees
    /// it. Two pages beside each other can have addresses that are not.
    pub addresses: u64,
    /// [`PIN_DEVICE_READS`], [`PIN_DEVICE_WRITES`], or both.
    pub access: u32,
    /// 0.
    pub flags: u32,
}

impl PinRequest {
    pub const SIZE: usize = 40;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.memory);
        record.long(self.offset);
        record.long(self.length);
        record.long(self.addresses);
        record.word(self.access);
        record.word(self.flags);
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            memory: record.long(),
            offset: record.long(),
            length: record.long(),
            addresses: record.long(),
            access: record.word(),
            flags: record.word(),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::*;

    #[test]
    fn the_rights_are_fixed() {
        assert_eq!(ROOT_RIGHTS.bits(), {
            let rights = Rights::READ | Rights::ADMIN | Rights::DUPLICATE | Rights::TRANSFER;
            rights.bits()
        });
        assert_eq!(RIGHTS, ROOT_RIGHTS | Rights::WRITE);
    }

    #[test]
    fn the_published_values_are_fixed() {
        let states = [
            DeviceState::Free,
            DeviceState::Kernel,
            DeviceState::Preparing,
            DeviceState::Ready,
            DeviceState::Running,
            DeviceState::Stopping,
            DeviceState::Ended,
            DeviceState::Stuck,
        ];
        assert_eq!(states.map(|state| state as u32), [1, 2, 3, 4, 5, 6, 7, 8]);
        for state in states {
            assert_eq!(DeviceState::from_raw(state as u64), Some(state));
        }
        for unknown in [0, 9, 1 << 32 | 1] {
            assert_eq!(DeviceState::from_raw(unknown), None, "{unknown}");
        }

        assert_eq!([FLAG_ISOLATED, FLAG_COHERENT], [1, 2]);
        assert_eq!([BAR_MEMORY, BAR_IO, BAR_PREFETCHABLE], [1, 2, 4]);
        assert_eq!(CONFIG_SIZE, 256);
        assert_eq!([PIN_DEVICE_READS, PIN_DEVICE_WRITES], [1, 2]);
        assert_eq!(MAX_PIN_LENGTH, 2 << 20);
    }

    #[test]
    fn the_device_info_layout_is_fixed() {
        assert_eq!(size_of::<DeviceInfo>(), DeviceInfo::SIZE);
        assert_eq!(size_of::<BarInfo>(), 16);
        assert_eq!(
            [
                offset_of!(DeviceInfo, number),
                offset_of!(DeviceInfo, vendor),
                offset_of!(DeviceInfo, device),
                offset_of!(DeviceInfo, class),
                offset_of!(DeviceInfo, subsystem_vendor),
                offset_of!(DeviceInfo, subsystem),
                offset_of!(DeviceInfo, functions),
                offset_of!(DeviceInfo, state),
                offset_of!(DeviceInfo, flags),
                offset_of!(DeviceInfo, pinned),
                offset_of!(DeviceInfo, reserved),
                offset_of!(DeviceInfo, bars),
            ],
            [0, 8, 10, 12, 16, 18, 20, 24, 28, 32, 40, 48]
        );
        assert_eq!(
            [
                offset_of!(BarInfo, length),
                offset_of!(BarInfo, flags),
                offset_of!(BarInfo, reserved),
            ],
            [0, 8, 12]
        );

        // Every byte of the image counts up from 1.
        let image: [u8; DeviceInfo::SIZE] =
            core::array::from_fn(|index| u8::try_from(index + 1).expect("a small record"));
        let info = DeviceInfo::decode(&image);
        assert_eq!(info.number, 0x0807_0605_0403_0201);
        assert_eq!((info.vendor, info.device), (0x0a09, 0x0c0b));
        assert_eq!(info.class, 0x100f_0e0d);
        assert_eq!((info.subsystem_vendor, info.subsystem), (0x1211, 0x1413));
        assert_eq!(info.functions, 0x1817_1615);
        assert_eq!(info.state, 0x1c1b_1a19);
        assert_eq!(info.flags, 0x201f_1e1d);
        assert_eq!(info.pinned, 0x2827_2625_2423_2221);
        assert_eq!(info.reserved, 0x302f_2e2d_2c2b_2a29);
        assert_eq!(info.bars[0].length, 0x3837_3635_3433_3231);
        assert_eq!(info.bars[5].flags, 0x8c8b_8a89);
        assert_eq!(info.bars[5].reserved, 0x908f_8e8d);
        assert_eq!(info.encode(), image);
    }

    #[test]
    fn the_pin_request_layout_is_fixed() {
        assert_eq!(size_of::<PinRequest>(), PinRequest::SIZE);
        assert_eq!(
            [
                offset_of!(PinRequest, memory),
                offset_of!(PinRequest, offset),
                offset_of!(PinRequest, length),
                offset_of!(PinRequest, addresses),
                offset_of!(PinRequest, access),
                offset_of!(PinRequest, flags),
            ],
            [0, 8, 16, 24, 32, 36]
        );

        // Every byte of the image counts up from 1.
        let image: [u8; PinRequest::SIZE] =
            core::array::from_fn(|index| u8::try_from(index + 1).expect("a small record"));
        let request = PinRequest::decode(&image);
        assert_eq!(request.memory, 0x0807_0605_0403_0201);
        assert_eq!(request.offset, 0x100f_0e0d_0c0b_0a09);
        assert_eq!(request.length, 0x1817_1615_1413_1211);
        assert_eq!(request.addresses, 0x201f_1e1d_1c1b_1a19);
        assert_eq!((request.access, request.flags), (0x2423_2221, 0x2827_2625));
        assert_eq!(request.encode(), image);
    }
}
