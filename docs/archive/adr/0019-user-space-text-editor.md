# ADR 0019: A user-space text editor, `edit`

- Status: accepted (M16)
- Date: 2026-10-02

## Context

M15 made `/disk` writable and persistent (ADR 0018). M16 closes the 0.3
horizon with an editor: a user program that changes files that survive
reboot.

The constraints come from earlier milestones:
- **No heap.** A program has no heap and a 16 KiB stack, and all its
  segments, BSS included, must fit in 48 pages (R5).
- **Raw console input.** Console `read` returns raw bytes with no echo,
  from a 255-byte ring that drops overflow (ADR 0012). `sh` hands the
  console to its child and blocks in `wait`.
- **No terminal size.** There is no way to ask the serial terminal for its
  size.
- **FAT32 saves (ADR 0018):**
  - a rename onto a file replaces it with one sector write;
  - an open file cannot be renamed over (`Busy`);
  - names ignore case;
  - durability needs a `sync`, and close cannot report a sync failure.

## Decision

### Structure

- **`system/utilities/edit`** (package `user-edit`) is the program. It
  connects the editor to the console and to the base directory `sh`
  grants.
- **`system/utilities/edit/core`** (package `edit-core`) holds the logic,
  `no_std` and host-tested:
  - `text`: the bounded buffer;
  - `keys`: decoding console bytes into keys;
  - `screen`: ANSI drawing;
  - `editor`: the state machine;
  - `file`: loading and saving through a `Storage` trait.

  This follows `system/shell/core` and `system/shell/sh`. The library sits
  inside the program's directory, because it serves no other program.
- **The buffer** is a static 64 KiB region (`edit_core::MAX_BYTES`) in
  `.bss`. It is claimed once through a new `user_runtime::Region`: a safe,
  one-shot wrapper around a static `UnsafeCell`, the runtime's
  stand-in for a heap allocation. The whole program is 37 KB on disk and
  about 25 pages in memory, inside the 48-page limit.
- *Rejected: a user memory syscall.* It would be a new ABI (rule 9) for a
  64 KiB need.

### Input

- **The decoder** keeps its state between bytes, so an escape sequence
  split across reads still decodes.
  - `ESC [` and `ESC O` sequences become arrows, Home/End, Delete, and
    PageUp/PageDown. Unknown, malformed, or over-long ones (more than 8
    parameter bytes) are consumed and dropped.
  - `ESC` followed by anything else is Escape (cancel), then that byte.
  - CR, LF, and CR LF are each one Enter.
- **Characters:** printable ASCII and tab insert themselves. Other
  control bytes, and every byte above 0x7E, are ignored: the editor edits
  ASCII text.
- **Keys:** Ctrl-S save, Ctrl-W save as, Ctrl-Q quit, and Ctrl-C (or
  Escape) cancel. Ctrl-A is avoided because it is QEMU's console escape.
- **Paste beyond the ring is lost by the kernel**, before the editor sees
  it, and the editor cannot tell. Bytes typed ahead of `edit` on the `sh`
  command line stay with `sh`. Bytes read but not yet handled when the
  editor quits are dropped.

### Screen

- **A fixed 80x24 VT100 terminal:** 23 rows of text and a reverse-video
  status line, drawn on the alternate screen. The previous screen comes
  back on exit (on terminals that keep one).
- **Cells:** one byte is one cell. A tab shows as a space and other
  non-printable bytes as `?`; bytes are kept as they are.
- **Scrolling:** the view scrolls vertically and horizontally to keep the
  cursor visible.
- **Drawing:** each frame is drawn whole, once per console read. A frame
  is also drawn right after any key that leaves a message (a save's
  result, a warning), so keys typed ahead never skip one.

### Editing

- One file per run (`edit [path]`). Without a path, the first save asks
  for one.
- **Inserting into a full buffer** is refused and reported (`buffer
  full`). Nothing changes.
- **Quitting with unsaved changes:** the first Ctrl-Q only warns. A second
  Ctrl-Q discards the changes and quits. Any other key cancels the warning
  and is handled as usual, so no typed key is lost.
- **Save as** edits a path on the status line, starting from the current
  one. The file's name changes only when the save succeeds.

### Files

- **Loading** reads the whole file, then closes it, so a save can rename
  over it. A directory, or a file over 64 KiB (checked by size, and again
  if it grows while being read), is refused and the editor exits with
  status 1. A missing file starts an empty buffer and is created by the
  first save; if its directory is missing too, that save says so (`no such
  directory`).
- **Saving:**
  1. create `.edit-<n>.tmp` in the target's directory, with *exclusive*
     create (`n` from 0 to 15), so an existing name, in any case, is never
     reused;
  2. write the buffer to it, and close it;
  3. rename it over the target;
  4. `sync`, and report whether that failed.

  Until step 3 succeeds the target is untouched, and a failed step removes
  the temporary file (the message names it if that fails too).
- **The crash window:** on `/disk`, the rename rewrites the target's entry
  and then deletes the temporary name. A crash between the two leaves both
  names on one chain. The volume is then unclean, so it mounts read-only
  until repaired (ADR 0018); the content under the target's name is the
  new one. On the RAM file system, the rename is atomic, and a crash loses
  everything anyway.
- **Space:** a save needs room for the new copy while the old one still
  exists. On a nearly full disk, a save can fail even though the new
  contents would fit in place.
- **Messages:** each failure has its own, and the buffer and its dirty
  flag are kept, so nothing is lost and the user can save elsewhere:
  - `no space left on the disk` (`NoSpace`);
  - `I/O error, disk now read-only` (`Io`; the volume is degraded until
    reboot);
  - `the disk is read-only` (`Unsupported`);
  - `invalid file name`, `no such directory`, `the file is in use`, and
    others.

### Tests

- **Host:** `edit-core`'s tests cover the buffer, the decoder (every
  split, malformed and over-long sequences, 200,000 random bytes), the
  frame, the editor (movement, limits, quit warnings, prompts, the view),
  and loading and saving against a fake storage that injects a failure at
  every step and ignores case.
- **`edit` (QEMU):** the kernel runs `/bin/edit` as `sh` would and injects
  its keys into the console ring, one chunk at a time while the ring is
  empty, so nothing is dropped and every session must consume exactly its
  keys. It covers editing on both volumes, quitting, temporary names, the
  size limits, and the three storage failures on the nearly-full disk:
  - a full disk;
  - device writes failing, injected through the block layer's test hook;
  - the remounted, read-only volume.
- **`editor` (QEMU, two interactive boots):** `edit` through `sh` with raw
  keys. The harness gains raw-key steps that wait for the editor's output
  rather than a prompt. The saved edit is still there after the reboot,
  and the host check passes.

## Consequences

- **0.3's outcome holds:** the user shell and tools can edit files that
  survive reboot.
- **Limits:** ASCII only, a fixed terminal size, 64 KiB per file, one
  buffer, no undo, no search. Every frame is a full redraw (about 2 KB
  over the serial line).
- **Saves are as crash-safe as FAT32 allows**, and no safer. A native file
  system would need its own ADR.
