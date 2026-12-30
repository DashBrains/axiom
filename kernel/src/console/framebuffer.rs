//! Boot and panic text share one display. Panic output uses its own area and
//! cursor, and publishes no mutable state that a boot writer could borrow.

use core::fmt::{self, Write};
use core::panic::PanicInfo;

use boot_text::{Cursor, TextArea, Writer};
use spin::Once;

use crate::arch::Framebuffer;
use crate::synchronization::{Lock, LockName};

struct Display {
    framebuffer: Framebuffer,
    boot: Lock<Cursor>,
}

static DISPLAY: Once<Display> = Once::new();

pub(crate) fn init(framebuffer: Framebuffer) {
    DISPLAY.call_once(|| {
        framebuffer.layout.clear_screen(|offset, value| {
            // SAFETY: the offset comes from the validated layout. The
            // display is unpublished, so this is its only writer.
            unsafe { framebuffer.write_byte(offset, value) };
        });
        Display {
            framebuffer,
            boot: Lock::new(LockName::Screen, Cursor::new(TextArea::Boot)),
        }
    });
}

impl Display {
    fn write(&self, cursor: &mut Cursor, args: fmt::Arguments<'_>) {
        let mut writer = Writer::new(self.framebuffer.layout, cursor, |offset, value| {
            // SAFETY: offsets come from this framebuffer's own layout.
            // The boot cursor is locked. Panic writes disjoint rows once,
            // with interrupts off and the interrupted writer suspended.
            unsafe { self.framebuffer.write_byte(offset, value) };
        });

        #[expect(
            clippy::let_underscore_must_use,
            reason = "a full display truncates its text"
        )]
        let _ = writer.write_fmt(args);
    }
}

pub(super) fn boot_log(args: fmt::Arguments<'_>) {
    if let Some(display) = DISPLAY.get() {
        display.write(&mut display.boot.lock(), args);
    }
}

/// A fresh cursor and a lock-free publication read let this interrupt a boot
/// write. Show the message before its location so the text survives truncation.
pub(crate) fn draw_panic(info: &PanicInfo<'_>) {
    let Some(display) = DISPLAY.get() else {
        return;
    };

    display
        .framebuffer
        .layout
        .clear(TextArea::Panic, |offset, value| {
            // SAFETY: the offset comes from the validated panic rows. IRQs
            // are masked, and the boot writer uses disjoint rows.
            unsafe { display.framebuffer.write_byte(offset, value) };
        });
    let mut cursor = Cursor::new(TextArea::Panic);
    display.write(
        &mut cursor,
        format_args!("KERNEL PANIC: {}\n", info.message()),
    );
    if let Some(location) = info.location() {
        display.write(&mut cursor, format_args!("At {location}\n"));
    }
}
