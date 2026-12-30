# ADR 0057: Framebuffer emergency output

- Status: accepted
- Date: 2026-12-29

## Decision

The kernel owns boot text until a ring-3 display owner takes the framebuffer.
After that handoff, the kernel draws only a panic. The handoff is future work.
The console owns the framebuffer and boot cursor. Shell and user output go
through serial.

The x86-64 adapter uses the pinned bootloader's supervisor-only, writable,
non-executable mapping. It trusts the loader for the framebuffer's base
address and mapped length. It checks that the range lies inside the loader's
dynamic window and that the layout fits the supplied length. The range check
does not establish which loader mapping backs the address. The mapping
inherits the bootloader's default PAT selection with
PWT and PCD clear. The effective memory type also depends on firmware MTRRs.
The kernel creates no new alias and changes no cache attributes. Missing
framebuffers and unsupported layouts leave the serial path available.
ARM64 keeps its existing serial output.

The archive loader can report rejected entries while it holds the filesystem
lock. The boot writer holds the cursor and serial locks separately and
neither output sink acquires the filesystem lock.

The x86-64 UART skips an absent device. Ordinary writes wait for a present
transmitter and can still stall if it never becomes ready. Emergency writes
poll at most 65,536 times per byte and stop after 1,024 transmitted bytes
or the first failed byte. After a poll timeout, later emergency writes poll
once per byte until they observe a ready transmitter. This bounds the
emergency transmitter from [ADR 0047](0047-kernel-architecture-interface.md).
The panic handler tries emergency serial before drawing on the screen.

The kernel clears the visible display once before publishing it. Boot text
fills the screen from the top, stops at the end of its rows and never
scrolls. The last four rows belong to panic output. The panic handler
uses a fresh cursor and immutable framebuffer metadata, so it can overwrite
those rows while a boot writer holds its lock. The renderer bounds all
writes and character processing. It uses white on black, wraps long lines,
starts a new line on LF, treats tab as a space, ignores other ASCII controls,
and substitutes a question mark for non-ASCII characters.

## Alternatives

A shared cursor would make a panic rely on the state of an interrupted writer.
A scrolling buffer would also have to move displayed pixels. A reserved area
gives the panic a fixed address and keeps the earlier boot text visible.

[noto-sans-mono-bitmap 0.3.2](https://docs.rs/noto-sans-mono-bitmap/0.3.2/noto_sans_mono_bitmap/)
provides an allocation-free raster font. Its crate code is MIT and its font
data is SIL OFL, which the workspace license policy does not allow. Axiom
draws its own ASCII glyphs and uses the same shapes to decode QEMU dumps.

## Consequences

Boot diagnostics beyond the visible boot area remain available through
serial. The reserved rows keep earlier boot text visible during a panic.
A fault while drawing the panic comes after the serial attempt. A panic
before the framebuffer is published can report over serial.

## Verification

Host tests cover layout rejection, padded strides, screen bounds, formats,
text controls, PPM decoding, and UART polling with injected status reads. The QEMU monitor captures a panic raised inside a boot
write and a boot that reaches shell startup without a UART. A host decoder
compares text in their glyph grids.
