use core::fmt::Write as _;

use super::*;
use crate::font::ASCII;

const WIDTH: usize = 20 * CELL_WIDTH;
const HEIGHT: usize = 5 * CELL_HEIGHT;
const STRIDE: usize = WIDTH + 7;
const SENTINEL: u8 = 0x5a;

fn geometry(format: PixelFormat, bytes_per_pixel: usize) -> Geometry {
    Geometry {
        width: WIDTH,
        height: HEIGHT,
        stride: STRIDE,
        bytes_per_pixel,
        byte_len: ((HEIGHT - 1) * STRIDE + WIDTH) * bytes_per_pixel,
        format,
    }
}

fn gray() -> Geometry {
    geometry(PixelFormat::Gray, 1)
}

#[test]
fn checks_geometry_before_drawing() {
    assert!(Layout::new(gray()).is_some());
    for bad in [
        Geometry { width: 0, ..gray() },
        Geometry {
            height: 0,
            ..gray()
        },
        Geometry {
            stride: WIDTH - 1,
            ..gray()
        },
        Geometry {
            byte_len: gray().byte_len - 1,
            ..gray()
        },
        Geometry {
            width: usize::MAX,
            ..gray()
        },
        Geometry {
            height: usize::MAX,
            ..gray()
        },
        Geometry {
            stride: usize::MAX,
            ..gray()
        },
        Geometry {
            stride: usize::MAX / 2,
            ..gray()
        },
        Geometry {
            byte_len: usize::MAX,
            ..gray()
        },
        Geometry {
            width: WIDTH - 1,
            ..gray()
        },
        Geometry {
            height: HEIGHT - 1,
            ..gray()
        },
    ] {
        assert!(Layout::new(bad).is_none());
    }
}

#[test]
fn handles_formats_and_preserves_padding_and_unused_channels() {
    for (format, pixel_bytes, channels) in [
        (PixelFormat::Gray, 1, 1),
        (PixelFormat::Rgb, 3, 3),
        (PixelFormat::Bgr, 3, 3),
        (PixelFormat::Rgb, 4, 3),
        (PixelFormat::Bgr, 4, 3),
    ] {
        let geometry = geometry(format, pixel_bytes);
        let length = geometry.byte_len;
        let layout = Layout::new(geometry).unwrap();
        let mut bytes = std::vec![SENTINEL; length + 1];
        layout.clear(TextArea::Boot, |offset, value| bytes[offset] = value);
        Writer::new(layout, &mut Cursor::new(TextArea::Boot), |offset, value| {
            bytes[offset] = value;
        })
        .write_str("A")
        .unwrap();

        for y in 0..CELL_HEIGHT {
            for x in 0..STRIDE {
                for channel in 0..pixel_bytes {
                    let expected = if x >= WIDTH || channel >= channels {
                        SENTINEL
                    } else if x < CELL_WIDTH && glyph(b'A').pixel(x, y) {
                        u8::MAX
                    } else {
                        0
                    };
                    assert_eq!(bytes[(y * STRIDE + x) * pixel_bytes + channel], expected);
                }
            }
        }
        assert_eq!(bytes[CELL_HEIGHT * STRIDE * pixel_bytes], SENTINEL);
        assert_eq!(bytes[length], SENTINEL);
    }

    for format in [PixelFormat::Gray, PixelFormat::Rgb, PixelFormat::Bgr] {
        assert!(Layout::new(geometry(format, 0)).is_none());
        assert!(Layout::new(geometry(format, 2)).is_none());
        assert!(Layout::new(geometry(format, 5)).is_none());
    }
    assert!(Layout::new(geometry(PixelFormat::Rgb, 1)).is_none());
    assert!(Layout::new(geometry(PixelFormat::Gray, 3)).is_none());
}

#[test]
fn each_area_stops_at_its_edge() {
    let geometry = gray();
    let mut bytes = std::vec![SENTINEL; geometry.byte_len + 1];
    let layout = Layout::new(geometry).unwrap();
    let mut write = |offset, value| bytes[offset] = value;

    let mut boot = Cursor::new(TextArea::Boot);
    let mut writer = Writer::new(layout, &mut boot, &mut write);
    assert!(writer.write_str("ABCDEFGHIJKLMNOPQRST!").is_err());

    let mut panic = Cursor::new(TextArea::Panic);
    let mut writer = Writer::new(layout, &mut panic, &mut write);
    assert!(writer.write_str(&"P".repeat(81)).is_err());
    assert_eq!(bytes[0], if glyph(b'A').pixel(0, 0) { 255 } else { 0 });
    assert_eq!(bytes[CELL_HEIGHT * STRIDE], u8::MAX); // first pixel of P
    assert_eq!(bytes[(HEIGHT - 1) * STRIDE + WIDTH - 1], 0);
    assert_eq!(bytes.last(), Some(&SENTINEL));
}

#[test]
fn handles_controls_and_newline_after_the_last_column() {
    let geometry = Geometry {
        height: HEIGHT + CELL_HEIGHT,
        byte_len: gray().byte_len + CELL_HEIGHT * STRIDE,
        ..gray()
    };
    let mut bytes = std::vec![SENTINEL; geometry.byte_len];
    let layout = Layout::new(geometry).unwrap();
    let mut cursor = Cursor::new(TextArea::Boot);
    let mut writer = Writer::new(layout, &mut cursor, |offset, value| bytes[offset] = value);
    writer.write_str("A\t\r\u{1b}\u{7f}é\0").unwrap();
    writer.write_str("BCDEFGHIJKLMNOPQR\nZ").unwrap();

    for (row, column, byte) in [
        (0, 0, b'A'),
        (0, 1, b' '),
        (0, 2, b'?'),
        (0, 19, b'R'),
        (1, 0, b'Z'),
    ] {
        for y in 0..CELL_HEIGHT {
            for x in 0..CELL_WIDTH {
                let offset = (row * CELL_HEIGHT + y) * STRIDE + column * CELL_WIDTH + x;
                assert_eq!(bytes[offset] != 0, glyph(byte).pixel(x, y));
            }
        }
    }
}

#[test]
fn controls_cannot_keep_the_writer_busy_indefinitely() {
    let layout = Layout::new(gray()).unwrap();
    let mut cursor = Cursor::new(TextArea::Panic);
    let controls = "\r".repeat(cursor.remaining + 1);
    let mut writer = Writer::new(layout, &mut cursor, |_, _| panic!("control drew a pixel"));
    assert!(writer.write_str(&controls).is_err());
    assert!(writer.write_str("!").is_err());
}

#[test]
fn every_ascii_shape_is_distinct() {
    let pattern = |byte| {
        let shape = glyph(byte);
        core::array::from_fn::<_, { CELL_HEIGHT * CELL_WIDTH }, _>(|index| {
            shape.pixel(index % CELL_WIDTH, index / CELL_WIDTH)
        })
    };
    for byte in ASCII {
        for earlier in b' '..byte {
            assert_ne!(pattern(byte), pattern(earlier), "{byte} and {earlier}");
        }
    }
}

#[test]
fn initial_clear_covers_incomplete_cells() {
    let width = WIDTH + 1;
    let height = HEIGHT + 1;
    let length = height * STRIDE;
    let layout = Layout::new(Geometry {
        width,
        height,
        byte_len: length,
        ..gray()
    })
    .unwrap();
    let mut bytes = std::vec![SENTINEL; length + 1];

    layout.clear_screen(|offset, value| bytes[offset] = value);

    for row in bytes[..length].as_chunks::<STRIDE>().0 {
        assert!(row[..width].iter().all(|&byte| byte == 0));
        assert!(row[width..].iter().all(|&byte| byte == SENTINEL));
    }
    assert_eq!(bytes[length], SENTINEL);
}
