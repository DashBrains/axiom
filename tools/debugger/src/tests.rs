use core::fmt::Write as _;

use boot_text::{Cursor, Geometry, Layout, PixelFormat, TextArea, Writer};

use super::*;

const WIDTH: usize = 20 * CELL_WIDTH;
const HEIGHT: usize = 5 * CELL_HEIGHT;

fn header() -> String {
    format!("P6\n{WIDTH} {HEIGHT}\n255\n")
}

fn fixture() -> Vec<u8> {
    let header = header();
    let length = WIDTH * HEIGHT * 3;
    let mut ppm = header.as_bytes().to_vec();
    ppm.resize(header.len() + length, 0);
    let layout = Layout::new(Geometry {
        width: WIDTH,
        height: HEIGHT,
        stride: WIDTH,
        bytes_per_pixel: 3,
        byte_len: length,
        format: PixelFormat::Rgb,
    })
    .unwrap();
    let mut boot = Cursor::new(TextArea::Boot);
    Writer::new(layout, &mut boot, |offset, value| {
        ppm[header.len() + offset] = value
    })
    .write_str("Axiom: booted")
    .unwrap();
    let mut panic = Cursor::new(TextArea::Panic);
    Writer::new(layout, &mut panic, |offset, value| {
        ppm[header.len() + offset] = value
    })
    .write_str("KERNEL PANIC: demo")
    .unwrap();

    ppm
}

#[test]
fn decodes_glyphs_written_by_the_renderer() {
    let ppm = fixture();
    let grid = Ppm::read(ppm.as_slice()).unwrap().decode();

    assert_eq!(grid, "Axiom: booted\nKERNEL PANIC: demo\n\n\n\n");
}

#[test]
fn text_requires_all_three_channels() {
    for channel in 0..3 {
        let mut ppm = fixture();
        for pixel in ppm[header().len()..].as_chunks_mut::<3>().0 {
            pixel[channel] = 0;
        }

        assert_eq!(Ppm::read(ppm.as_slice()).unwrap().decode(), "\n\n\n\n\n");
    }
}

#[test]
fn rejects_bad_headers_and_pixel_lengths() {
    for header in [
        "P6\n240 80\n255",
        "P3\n240 80\n255\n",
        "P6\nwide 80\n255\n",
        "P6\n240 tall\n255\n",
        "P6\n240 80\n254\n",
        "P6\n240 80 1\n255\n",
        "P6\n4097 80\n255\n",
    ] {
        assert!(Ppm::read(header.as_bytes()).is_err(), "{header:?}");
    }

    let mut ppm = fixture();
    assert!(Ppm::read(&ppm[..ppm.len() - 1]).is_err());
    ppm.push(0);
    assert!(Ppm::read(ppm.as_slice()).is_err());
}
