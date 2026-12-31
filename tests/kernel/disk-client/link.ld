/* user-disk-client: a static ET_EXEC in the Axiom user window (ADR 0010).
 * Each output section starts on its own page, so no two PT_LOAD segments
 * share a page and every segment has a single permission set (W^X). */
ENTRY(_start)

SECTIONS
{
  . = 0x0000008010000000;

  .text : ALIGN(4096) { *(.text .text.*) }

  . = ALIGN(4096);
  .rodata : ALIGN(4096) {
    *(.rodata .rodata.*)
    /* What the runtime needs to know about thread-local variables (ADR 0059):
     * the template, its size, the size with the zeros after it, the alignment,
     * and the thread pointer of the first thread. */
    . = ALIGN(8);
    axiom_thread_local = .;
    QUAD(thread_local_start)
    QUAD(thread_local_file_end - thread_local_start)
    QUAD(thread_local_end - thread_local_start)
    QUAD(thread_local_align)
    QUAD(thread_local_pointer)
  }
  /* The ABI version note (ADR 0044). Every other note is discarded. */
  .note.axiom : ALIGN(4) { KEEP(*(.note.axiom)) }

  . = ALIGN(4096);
  .data : ALIGN(4096) { *(.data.rel.ro .data.rel.ro.*) *(.data .data.*) *(.got .got.*) }
  /* No symbol lies inside the next two sections, so a program without
   * thread-local variables has neither. */
  thread_local_align = MAX(1, MAX(ALIGNOF(.tdata), ALIGNOF(.tbss)));
  . = ALIGN(thread_local_align);
  thread_local_start = .;
  .tdata : { *(.tdata .tdata.*) }
  thread_local_file_end = .;
  .tbss : { *(.tbss .tbss.*) }
  thread_local_end = ALIGN(thread_local_file_end, MAX(1, ALIGNOF(.tbss))) + SIZEOF(.tbss);
  .bss : ALIGN(MAX(16, thread_local_align)) {
    /* The block of the first thread, which ends at its thread pointer, and the
     * 64 bytes there. */
    . += ALIGN(thread_local_end - thread_local_start, MAX(16, thread_local_align));
    thread_local_pointer = .;
    . += 64;
    *(.bss .bss.*) *(COMMON)
  }

  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note*) }
}
