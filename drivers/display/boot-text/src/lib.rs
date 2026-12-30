//! Allocation-free text layout shared by the kernel and the dump decoder.

#![no_std]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

#[cfg(test)]
extern crate std;

mod font;
mod screen;

pub use font::{ASCII, CELL_HEIGHT, CELL_WIDTH, Glyph, glyph};
pub use screen::{Cursor, Geometry, Grid, Layout, PixelFormat, TextArea, Writer};
