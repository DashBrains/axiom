//! The choice of the functions that the kernel keeps for the boot screen.

use super::*;

const PICTURE: Range<u64> = 0x8000_0000..0x8030_0000;

/// A display at this address, a second display without one, and a network
/// card. Returns the device numbers of those that can show the picture.
fn owners(display: u32, picture: Range<u64>) -> Vec<u8> {
    let mut config = FakeConfig::default();
    let first = config.add(addr(0, 1, 0), ident(0x1234, 1, 0x03_00_00));
    first.regs[4] = display;
    first.bar_sizes[0] = 0x100_0000;
    config.add(addr(0, 2, 0), ident(0x1234, 2, 0x03_80_00));
    let network = config.add(addr(0, 3, 0), ident(0x1234, 3, 0x02_00_00));
    network.regs[4] = 0x9000_0000;
    network.bar_sizes[0] = 0x1000;

    let mut functions = [Function::default(); 4];
    let scan = enumerate(&mut config, &mut functions);
    let surveys = functions[..scan.found]
        .iter()
        .map(|&function| Survey::take(&mut config, function))
        .collect::<Vec<_>>();
    let screen = Screen::find(picture, &surveys);
    surveys
        .iter()
        .filter(|survey| screen.can_be_shown_by(survey))
        .map(|survey| survey.function.address.device)
        .collect()
}

#[test]
fn the_function_whose_bar_holds_the_picture_shows_it() {
    assert_eq!(owners(0x8000_0000, PICTURE), [1]);
    // Its class does not matter then.
    assert_eq!(owners(0x8000_0000, 0x9000_0000..0x9000_1000), [3]);
}

#[test]
fn every_display_can_show_a_picture_that_no_bar_holds() {
    assert_eq!(owners(0, PICTURE), [1, 2]);
    assert_eq!(owners(0x7f00_0000, PICTURE), [1, 2]);
    // The BAR holds only a part.
    assert_eq!(owners(0x8000_0000, 0x80ff_f000..0x8100_1000), [1, 2]);
}
