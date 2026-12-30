//! The framebuffer mapping installed by the x86-64 bootloader.

use boot_text::{Geometry, Layout, PixelFormat};
use bootloader_api::info::{FrameBuffer as LoaderFramebuffer, PixelFormat as LoaderFormat};

use super::boot::BOOT_MAPPING_START;
use super::paging::KERNEL_MANAGED_START;
use crate::memory::to_usize;

pub(crate) struct Framebuffer {
    base: usize,
    pub(crate) layout: Layout,
}

impl Framebuffer {
    pub(super) fn from_loader(buffer: LoaderFramebuffer) -> Option<Self> {
        let info = buffer.info();
        let format = match info.pixel_format {
            LoaderFormat::Rgb => PixelFormat::Rgb,
            LoaderFormat::Bgr => PixelFormat::Bgr,
            LoaderFormat::U8 => PixelFormat::Gray,
            LoaderFormat::Unknown { .. } => return None,
            _ => return None,
        };
        let layout = Layout::new(Geometry {
            width: info.width,
            height: info.height,
            stride: info.stride,
            bytes_per_pixel: info.bytes_per_pixel,
            byte_len: info.byte_len,
            format,
        })?;

        // The loader vouches for the framebuffer's address and mapped length.
        // Expose the slice pointer's provenance without keeping a live borrow.
        let base = buffer.into_buffer().as_mut_ptr().expose_provenance();
        let end = base.checked_add(info.byte_len)?;
        if base < to_usize(BOOT_MAPPING_START) || end > to_usize(KERNEL_MANAGED_START) {
            return None;
        }

        Some(Self { base, layout })
    }

    /// # Safety
    ///
    /// The offset must come from this framebuffer's validated layout. The
    /// caller must serialize writes to the region being drawn.
    pub(crate) unsafe fn write_byte(&self, offset: usize, value: u8) {
        let pixel = core::ptr::with_exposed_provenance_mut(self.base + offset);

        // SAFETY: the bootloader's writable device mapping lives for the
        // life of the kernel. The caller confines the write to its validated,
        // exclusively drawn area. No Rust reference to the device is live.
        unsafe { core::ptr::write_volatile(pixel, value) };
    }
}
