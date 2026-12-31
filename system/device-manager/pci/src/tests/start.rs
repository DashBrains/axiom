//! How a function is turned on for a driver, how one entry of its MSI-X table gets a
//! message, and what is left when it refuses something.

use super::*;
use crate::checks::check_decoding;

const AT: Address = Address {
    bus: 1,
    device: 0,
    function: 0,
};
const ENTRIES: usize = 3;
const MSIX_CONTROL: u8 = 0x42;
const ENABLED: u16 = 1 << 15;
const FUNCTION_MASKED: u16 = 1 << 14;
/// Bits of an entry's last register that are not the mask.
const OTHER_BITS: u32 = 0x00a0_0000;

/// A function whose registers, or whose table, do not keep some bits.
#[derive(Default)]
struct Device {
    config: FakeConfig,
    /// Bits of the command register and of the MSI-X control word that stay clear.
    refused: [u16; 2],
    /// The function mask stays set.
    keeps_function_mask: bool,
    /// What was active at each write of the control word and the command register: bus
    /// mastering, and messages that are not masked for the whole function.
    active: Vec<(bool, bool)>,
}

impl Device {
    fn new() -> (Self, Survey) {
        let mut config = FakeConfig::default();
        let endpoint = config.add(AT, ident(0x1234, 1, 0x02_00_00));
        endpoint.regs[1] = STATUS_CAPABILITIES | u32::from(COMMAND_INTX_DISABLE);
        endpoint.regs[4] = 0x8000_0000;
        endpoint.bar_sizes[0] = 0x1000;
        endpoint.regs[0x34 / 4] = 0x40;
        endpoint.regs[0x40 / 4] = u32::from(u16::try_from(ENTRIES).unwrap() - 1) << 16 | 0x11;
        endpoint.regs[0x48 / 4] = 0x800;
        let function = probe(&mut config, AT).unwrap();
        let survey = Survey::take(&mut config, function);
        let device = Self {
            config,
            ..Self::default()
        };
        (device, survey)
    }

    fn state(&mut self) -> (u16, u16) {
        let control = read16(&mut self.config, AT, MSIX_CONTROL);
        (
            command(&mut self.config, AT),
            control & (ENABLED | FUNCTION_MASKED),
        )
    }

    fn note(&mut self) {
        let (command, control) = self.state();
        self.active
            .push((command & COMMAND_BUS_MASTER != 0, control == ENABLED));
    }
}

impl ConfigRead for Device {
    fn read32(&mut self, register: Register) -> u32 {
        self.config.read32(register)
    }
}

impl ConfigSpace for Device {
    fn write32(&mut self, register: Register, value: u32) {
        assert_eq!(register.offset, COMMAND);
        let [refused, _] = self.refused;
        self.config.write32(register, value & !u32::from(refused));
        self.note();
    }

    fn write16(&mut self, register: Register, value: u16) {
        assert_eq!(register.offset, MSIX_CONTROL);
        let [_, refused] = self.refused;
        let kept = u16::from(self.keeps_function_mask) * FUNCTION_MASKED;
        self.config.write16(register, value & !refused | kept);
        self.note();
    }
}

struct Table {
    words: [u32; ENTRIES * 4],
    /// Writes to this word are lost.
    lost: Option<usize>,
    reads: usize,
    /// The words of all writes, also of those that are lost.
    written: Vec<usize>,
}

impl Table {
    /// As a reset leaves it.
    fn new() -> Self {
        let words = core::array::from_fn(|word| if word % 4 == 3 { OTHER_BITS | 1 } else { 0 });
        Self {
            words,
            lost: None,
            reads: 0,
            written: Vec::new(),
        }
    }

    fn masks(&self) -> [u32; ENTRIES] {
        core::array::from_fn(|entry| self.words[entry * 4 + 3])
    }
}

impl MsixTable for Table {
    fn read32(&mut self, offset: usize) -> u32 {
        self.reads += 1;
        self.words[offset / 4]
    }

    fn write32(&mut self, offset: usize, value: u32) {
        self.written.push(offset / 4);
        if self.lost != Some(offset / 4) {
            self.words[offset / 4] = value;
        }
    }
}

/// Turns the function on as `device_start` does.
fn start(survey: Survey, device: &mut Device, table: &mut Table) -> bool {
    let decoding = check_decoding(&survey, &[survey]).unwrap();
    survey.start_decoding(device, decoding) && survey.start_sending(device, table)
}

const ON: (u16, u16) = (
    COMMAND_INTX_DISABLE | COMMAND_MEMORY | COMMAND_BUS_MASTER,
    ENABLED,
);
const OFF: (u16, u16) = (COMMAND_INTX_DISABLE, FUNCTION_MASKED);

#[test]
fn a_function_starts_with_its_messages_on_and_every_entry_masked() {
    let (mut device, survey) = Device::new();
    let mut table = Table::new();
    assert!(start(survey, &mut device, &mut table));
    assert_eq!(device.state(), ON);
    assert_eq!(table.words, Table::new().words);
    assert_eq!(table.reads, ENTRIES, "one read is enough for each entry");
    // No use of memory before the messages are set up.
    let last = device.active.pop();
    assert_eq!(last, Some((true, true)));
    assert!(device.active.iter().all(|&(is_master, _)| !is_master));

    survey.stop_sending(&mut device);
    assert_eq!(
        device.state(),
        (COMMAND_INTX_DISABLE | COMMAND_MEMORY, FUNCTION_MASKED)
    );
}

#[test]
fn an_entry_that_is_not_masked_gets_its_mask_before_messages_are_on() {
    let (mut device, survey) = Device::new();
    let mut table = Table::new();
    table.words[7] = OTHER_BITS;
    assert!(start(survey, &mut device, &mut table));
    assert_eq!(table.masks(), [OTHER_BITS | 1; ENTRIES]);

    survey.stop_sending(&mut device);
    table.words[11] = OTHER_BITS;
    table.lost = Some(11);
    device.active.clear();
    set_command(&mut device, AT, COMMAND_INTX_DISABLE);
    assert!(!start(survey, &mut device, &mut table));
    assert_eq!(device.state(), OFF);
    assert!(device.active.iter().all(|&active| active == (false, false)));
}

#[test]
fn a_function_that_refuses_a_part_of_the_start_is_off() {
    for refused in [[COMMAND_MEMORY, 0], [COMMAND_BUS_MASTER, 0], [0, ENABLED]] {
        let (mut device, survey) = Device::new();
        device.refused = refused;
        assert!(
            !start(survey, &mut device, &mut Table::new()),
            "{refused:x?}"
        );
        let (command, control) = device.state();
        assert_eq!(command, COMMAND_INTX_DISABLE, "{refused:x?}");
        assert_eq!(control & ENABLED, 0, "{refused:x?}");
    }

    let (mut device, survey) = Device::new();
    device.keeps_function_mask = true;
    assert!(!start(survey, &mut device, &mut Table::new()));
    assert_eq!(device.state(), OFF);
}

const MESSAGE: [u32; 3] = [0xfee0_1000, 0x1, 0x31];

fn program(table: &mut Table, index: usize) -> Result<EntryControl, MessageError> {
    let (_, survey) = Device::new();
    let (msix, _) = survey.msix().unwrap();
    let message = Message {
        address: 0x1_fee0_1000,
        data: 0x31,
    };
    msix.program(table, (index, message))
}

#[test]
fn an_entry_gets_its_message_and_stays_masked() {
    let mut table = Table::new();
    table.words[7] = OTHER_BITS;
    assert_eq!(
        program(&mut table, 1),
        Ok(EntryControl {
            offset: 28,
            masked: OTHER_BITS | 1,
            unmasked: OTHER_BITS,
        })
    );
    let mut wanted = Table::new().words;
    wanted[4..7].copy_from_slice(&MESSAGE);
    assert_eq!(table.words, wanted);

    let before = table.words;
    for index in [ENTRIES, usize::MAX] {
        let result = program(&mut table, index);
        assert_eq!(result, Err(MessageError::InvalidEntry));
    }
    assert_eq!(table.words, before);
}

#[test]
fn a_refused_message_leaves_the_old_one() {
    for lost in 0..4 {
        let mut table = Table::new();
        table.words[3] = OTHER_BITS;
        table.words[..3].copy_from_slice(&[4, 5, 6]);
        table.lost = Some(lost);
        let result = program(&mut table, 0);
        assert_eq!(result, Err(MessageError::TableReadback), "word {lost}");
        assert_eq!(table.words[..3], [4, 5, 6], "word {lost}");
    }
}

#[test]
fn an_entry_that_does_not_keep_its_mask_gets_no_message() {
    let mut table = Table::new();
    table.words[7] = OTHER_BITS;
    table.lost = Some(7);
    let before = table.words;

    let result = program(&mut table, 1);
    assert_eq!(result, Err(MessageError::TableReadback));
    assert_eq!(table.words, before);
    // The function could have used a word that was written and put back.
    assert_eq!(table.written, [7], "only the mask was written");
}
