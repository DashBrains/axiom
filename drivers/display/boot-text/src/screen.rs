use core::fmt;
use core::ops::Range;

use crate::font::{CELL_HEIGHT, CELL_WIDTH, glyph};

const PANIC_ROWS: usize = 4;
const MAX_WIDTH: usize = 4096;
const MAX_HEIGHT: usize = 2160;

#[derive(Clone, Copy)]
pub enum PixelFormat {
    Rgb,
    Bgr,
    Gray,
}

/// Framebuffer metadata before validation. The stride is in pixels.
pub struct Geometry {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub bytes_per_pixel: usize,
    pub byte_len: usize,
    pub format: PixelFormat,
}

/// Dimensions of the complete text cells in a supported mode.
#[derive(Clone, Copy)]
pub struct Grid {
    columns: usize,
    rows: usize,
}

impl Grid {
    /// The emergency area needs space for its heading and at least one boot row.
    pub fn new(width: usize, height: usize) -> Option<Self> {
        let columns = width / CELL_WIDTH;
        let rows = height / CELL_HEIGHT;
        if columns < 20 || rows <= PANIC_ROWS || width > MAX_WIDTH || height > MAX_HEIGHT {
            return None;
        }

        Some(Self { columns, rows })
    }

    pub fn columns(self) -> usize {
        self.columns
    }

    pub fn rows(self) -> usize {
        self.rows
    }

    pub fn panic_row(self) -> usize {
        self.rows - PANIC_ROWS
    }

    fn area_rows(self, area: TextArea) -> Range<usize> {
        match area {
            TextArea::Boot => 0..self.panic_row(),
            TextArea::Panic => self.panic_row()..self.rows,
        }
    }
}

/// Validated geometry. Byte offsets emitted by this layout lie within the
/// length supplied to [Layout::new].
#[derive(Clone, Copy)]
pub struct Layout {
    grid: Grid,
    width: usize,
    height: usize,
    row_bytes: usize,
    pixel_bytes: usize,
    channels: usize,
}

impl Layout {
    pub fn new(geometry: Geometry) -> Option<Self> {
        let grid = Grid::new(geometry.width, geometry.height)?;
        let channels = match (geometry.format, geometry.bytes_per_pixel) {
            (PixelFormat::Rgb | PixelFormat::Bgr, 3 | 4) => 3,
            (PixelFormat::Gray, 1) => 1,
            (PixelFormat::Rgb | PixelFormat::Bgr | PixelFormat::Gray, _) => return None,
        };
        if geometry.width > geometry.stride || geometry.byte_len > isize::MAX as usize {
            return None;
        }

        let row_bytes = geometry.stride.checked_mul(geometry.bytes_per_pixel)?;
        let last_row = (geometry.height - 1).checked_mul(row_bytes)?;
        let end = last_row.checked_add(geometry.width * geometry.bytes_per_pixel)?;
        if end > geometry.byte_len {
            return None;
        }

        Some(Self {
            grid,
            width: geometry.width,
            height: geometry.height,
            row_bytes,
            pixel_bytes: geometry.bytes_per_pixel,
            channels,
        })
    }

    /// Clears the whole visible display, including incomplete text cells.
    pub fn clear_screen(self, write_byte: impl FnMut(usize, u8)) {
        self.clear_rows(0..self.height, write_byte);
    }

    /// Clears only the complete rows reserved for the given text area.
    pub fn clear(self, area: TextArea, write_byte: impl FnMut(usize, u8)) {
        let rows = self.grid.area_rows(area);
        self.clear_rows(rows.start * CELL_HEIGHT..rows.end * CELL_HEIGHT, write_byte);
    }

    fn clear_rows(self, rows: Range<usize>, mut write_byte: impl FnMut(usize, u8)) {
        for y in rows {
            for x in 0..self.width {
                for offset in self.pixel_offsets(x, y) {
                    write_byte(offset, 0);
                }
            }
        }
    }

    fn pixel_offsets(self, x: usize, y: usize) -> Range<usize> {
        let start = y * self.row_bytes + x * self.pixel_bytes;
        // White and black use equal component values in RGB and BGR.
        start..start + self.channels
    }
}

#[derive(Clone, Copy)]
pub enum TextArea {
    Boot,
    Panic,
}

/// Position within one area, saved across formatted writes.
pub struct Cursor {
    area: TextArea,
    row: usize,
    column: usize,
    remaining: usize,
}

impl Cursor {
    pub fn new(area: TextArea) -> Self {
        // Also bounds work on text which occupies no cells, such as controls.
        let remaining = match area {
            TextArea::Boot => MAX_WIDTH / CELL_WIDTH * (MAX_HEIGHT / CELL_HEIGHT) * 2,
            TextArea::Panic => MAX_WIDTH / CELL_WIDTH * PANIC_ROWS * 2,
        };
        Self {
            area,
            row: 0,
            column: 0,
            remaining,
        }
    }

    fn newline(&mut self) {
        self.row += 1;
        self.column = 0;
    }
}

/// Writes format arguments through a byte sink. A full area returns
/// [fmt::Error] so the formatter can stop, including across separate writes.
pub struct Writer<'a, F> {
    layout: Layout,
    cursor: &'a mut Cursor,
    write_byte: F,
}

impl<'a, F: FnMut(usize, u8)> Writer<'a, F> {
    pub fn new(layout: Layout, cursor: &'a mut Cursor, write_byte: F) -> Self {
        Self {
            layout,
            cursor,
            write_byte,
        }
    }

    fn draw(&mut self, row: usize, byte: u8) {
        let shape = glyph(byte);
        let left = self.cursor.column * CELL_WIDTH;
        let top = row * CELL_HEIGHT;

        for y in 0..CELL_HEIGHT {
            for x in 0..CELL_WIDTH {
                let value = if shape.pixel(x, y) { u8::MAX } else { 0 };
                for offset in self.layout.pixel_offsets(left + x, top + y) {
                    (self.write_byte)(offset, value);
                }
            }
        }
        self.cursor.column += 1;
    }
}

impl<F: FnMut(usize, u8)> fmt::Write for Writer<'_, F> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let rows = self.layout.grid.area_rows(self.cursor.area);

        for character in text.chars() {
            if self.cursor.row >= rows.len() || self.cursor.remaining == 0 {
                return Err(fmt::Error);
            }
            self.cursor.remaining -= 1;

            let byte = match character {
                '\n' => {
                    self.cursor.newline();
                    continue;
                }
                '\t' => b' ',
                ' '..='~' => character as u8,
                character if character.is_ascii_control() => continue,
                _ => b'?',
            };
            if self.cursor.column == self.layout.grid.columns {
                self.cursor.newline();
                if self.cursor.row >= rows.len() {
                    return Err(fmt::Error);
                }
            }

            self.draw(rows.start + self.cursor.row, byte);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
