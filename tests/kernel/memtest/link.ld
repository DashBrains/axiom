/* user-memtest: a static ET_EXEC in the Axiom user window (ADR 0010).
 * Each output section starts on its own page, so no two PT_LOAD segments
 * share a page and every segment has a single permission set (W^X). */
ENTRY(_start)

SECTIONS
{
  . = 0x0000008010000000;

  .text : ALIGN(4096) { *(.text .text.*) }

  . = ALIGN(4096);
  .rodata : ALIGN(4096) { *(.rodata .rodata.*) }
  /* The ABI version note (ADR 0044). Every other note is discarded. */
  .note.axiom : ALIGN(4) { KEEP(*(.note.axiom)) }

  . = ALIGN(4096);
  .data : ALIGN(4096) { *(.data.rel.ro .data.rel.ro.*) *(.data .data.*) *(.got .got.*) }
  .bss : { *(.bss .bss.*) *(COMMON) }

  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note*) }
}
