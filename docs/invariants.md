# Kernel invariants

Rules that kernel code must preserve. Each names the code that enforces it
and the test that checks it, where one exists. Review this file before
changing memory, paging, allocation, or interrupt code.

See [ARCHITECTURE.md](ARCHITECTURE.md) for the current system,
[DEVELOPMENT.md](DEVELOPMENT.md) for development rules and checks,
[DESIGN.md](DESIGN.md) for long-term direction, [adr/](adr/) for current
decisions, and [archive/adr/](archive/adr/) for archived ADRs 0001 to 0031
cited below.

## Physical frame ownership

- **F1 — Only usable frames are handed out.** `memory::FrameAllocator`
  returns only whole 4 KiB frames that lie inside a `Usable` region of the
  bootloader memory map. It never returns physical frame 0, and it skips any
  frame that overlaps a non-usable region, even if the firmware map has
  overlapping entries. It uses no memory from 8 GiB on. One function,
  `next_run`, finds these frames. The count of usable frames, the walk that
  hands them out, and the check of a freed frame all use it, so a promise (G2)
  never counts a frame that does not exist. Enforced in `memory/frame.rs`;
  checked by the `memory` test case, which exhausts the allocator and also runs
  one over a made-up map with overlaps.
- **F2 — Each frame has at most one owner at a time.** A frame is handed
  out fresh (the cursor walks the map monotonically) or from the free map,
  lowest address first. It returns to the free map only through
  `FrameAllocator::free`, called by its owner once no mapping refers to it and
  no TLB entry can. A memory object owns every frame that a program can use
  (G1), and an address space owns only its page tables. The registers of a device are
  no frames, and no frame allocator knows them (D12). A device can still write a frame after its
  last mapping has gone. So a pin keeps the owner of the frame, until the device has been reset (D14).
  The reaper leaves every mapping reference in the detached table until its root and page tables are free.
  Checked by the
  `memory` case (no duplicates while exhausting the allocator), the `process`
  case (frames in use return to baseline after every cycle), and the
  `mem-objects` case (a frame is free only after its last mapping is gone).
- **F3 — Reserved memory is never allocatable.** The kernel image, kernel
  stack, boot info, bootloader page tables, framebuffer, and all firmware
  regions are non-usable in the memory map, so F1 excludes them. The `memory`
  test translates probes in kernel code, kernel data, the kernel stack, and
  boot info, and requires each frame to lie outside every usable region.
- **F4 — Ownership is a token.** A `memory::Frame` is created only by the
  allocator, or rebuilt by `Frame::reclaim` (unsafe) in page-table teardown
  for a page table that nothing refers to any more. It is neither `Copy` nor
  `Clone`, and at most one token exists per frame. A memory object keeps the
  tokens of its frames while they are mapped. `free` takes a token back.
  Dropping it leaks the frame, which is safe.
- **F5 — One allocator per memory map.** `FrameAllocator::new` is `unsafe`
  and is called only from `memory::init`, under the `MEMORY` lock, when no
  allocator exists.

- **F6 — Frees are checked.** `free` refuses frame 0, a frame outside every
  usable region or overlapping a reserved one, a frame that is already free,
  and a frame freed before the free map exists. A refused frame is leaked,
  never reused, and counted. The free map holds one bit for each frame below
  the end of usable memory, so it has room for every free. It takes 256 KiB at
  most. The map and the list of usable ranges that a free is checked against lie
  in the kernel heap and are made once in `memory::init`. Their storage
  stays reserved for this work. A heap extent whose preparation fails returns
  its staged frames before any is mapped.
## Mapping lifetimes

- **P1 — Physical memory is mapped at a fixed offset.** `BOOTLOADER_CONFIG`
  in the x86-64 boot adapter asks the bootloader to map all physical memory at a dynamic
  offset in the upper half (ADR 0009). That mapping is permanent,
  supervisor-only, and never changed by the kernel. It aliases all RAM, and
  a normal build uses it (inside `arch::paging`) only to reach page-table
  frames, to initialize a freshly allocated frame before it is mapped (U3),
  and to copy between user pages and kernel buffers (U7). A page that a program can use is
  reached only with atomic accesses, and no Rust reference to its bytes exists. The kernel
  never reads or writes user memory through a user address. Initial setup may also
  copy firmware tables through `memory::copy_firmware` once the heap is
  ready. A copy requires continuous coverage by firmware RAM and refuses
  overflow and overlap with other memory kinds or the framebuffer. The same mapping
  can cover device memory. The kernel never uses it for that, and it gives no program
  an address in it (D12). It is cached, and a CPU can read ahead through it. So it
  relies on the firmware's memory type registers to make device ranges uncached, as
  [ADR 0055](adr/0055-x86-64-interrupts-and-acpi.md) says.
  Test images also use it to reach the syscall proxy's mailbox.
- **P2 — Bootloader mappings are never modified.** The kernel image, stack
  (including its guard page), boot info, framebuffer, GDT, and physical-memory
  mappings stay exactly as the bootloader created them.
- **P3 — Kernel mappings are add-only, and no mapping is ever replaced.**
  `map_data_page` and `map_user_range` fail with `MapError::AlreadyMapped`
  instead of overwriting, so no live page changes its backing frame. Kernel
  mappings are kernel-only, writable, and no-execute. Permanent kernel regions
  (heap extents, idle stacks, MMIO, DMA) are never removed; user-thread kernel
  stack leaves are unmapped in batches after the thread's leaving claim drops,
  followed by `confirm_all` across all online CPUs before frames return to the
  allocator (parent tables stay installed per P6).
  User mappings live only in address spaces. They are removed by an unmap (G4)
  or with their address space (U9), and those of registers also by a withdrawal (D12).
  A protect changes only what ring 3 may do
  with a page, never its frame. It removes the entries of pages that lose every
  permission, and writes them again when the pages get one. Outside a marked
  range the page tables agree with the record. In one, each page has either its
  old or its new state, and the change knows which (G4). If a change finds an
  entry in neither state, the kernel panics. A page fault compares both too, outside a
  marked range. An entry that allows more than its record is a panic, and so is a mapping
  with some permission and no entry (`objects::page_fault`). Checked by the `smp-unmap` case. A user page can be
  absent. Its entry keeps the frame and the permissions, a software bit marks
  it, and the hardware sees no page. A protect that takes every permission removes
  the entry and the mark, so a pager will need its own record of absent pages. An unmap and the teardown handle absent
  pages like present ones. No production path makes a page absent yet. The
  `user-copy` and `mem-objects` tests do.
  The temporary startup tables are a separate root. Their only low mapping is
  the read-only executable startup page, whose writable physical alias cannot execute.
  The five frames are cleared and freed once every selected secondary has reported.
  A CPU whose startup was given up keeps these frames reserved until restart.
- **P4 — Installed heap mappings are permanent.** The heap begins at
  `0xffff_ff00_0000_0000` and starts with 4 MiB. Boot prepares the shared
  parent tables out to the cap. `MEMORY` stages 64 frames before publishing
  any leaf of a new 256 KiB extent. Every installed extent stays mapped and
  frees make its blocks reusable. [ADR 0069](adr/0069-kernel-heap-backing.md)
  gives the cap and reserve. Entry 510 also holds the ring-0 stack region: seven
  permanent 4-page secondary idle stacks with guard pages, followed by 1,024
  virtual user-thread stack slots (`KERNEL_STACK_SLOTS = 1,024`).
  User-thread stacks are mapped on demand (4 pages plus guard). Up to 15
  free stacks stay mapped. The 16th starts a batch that gives 8 back with one
  `confirm_all`. Low memory gives all of them back, with no lock held.
  `usermode::init` maps the idle stacks, prepares the 32 leaf tables covering
  the 1,024 user stack slots, and maps one spare stack before the kernel half
  freezes.
  Since M13, entry
  510 also holds the MMIO window (2 GiB in, 64 MiB; D1) and the DMA window
  (3 GiB in, 1 MiB; D2). Both only grow, and are never unmapped.
- **P5 — One page-table owner.** `KernelPageTable::active` is `unsafe` and is
  called only from `memory::init` when no other `KernelPageTable` exists. All
  later page-table changes go through the instance stored in `MEMORY`.
  - The page walker of a CPU reads the tables without that lock, and it sets the accessed and
    the dirty bit. So `arch::x86_64::paging::entries` changes each entry in one atomic
    operation, which fails if the walker was faster and then starts again. No bit is lost,
    and no `&mut` covers a table that a root can reach. The `smp-unmap` case checks this for a
    change of an entry (`Slot::change`). No check holds it for `fill` and `take`, so only a reader sees a
    plain load and store there.
  - An entry of the kernel's own tables that is in use never changes. A new page below one that is
    no table, or not one that the kernel writes, is refused. Checked by the `smp-unmap` case.

- **P6 — Every address space shares one kernel half.**
  - `create_address_space` copies the kernel's level-4 entries 256–511 into
    each new table. Those point at the same lower-level tables, so kernel
    mappings added under existing entries appear everywhere.
  - Once the first address space exists, `map_data_page` refuses to create a
    new kernel-half level-4 entry (`KernelMappingsFrozen`).
  - Each lower-half table is private to its address space. This includes
    entry 0, where the bootloader's own root has identity mappings.
  - Checked by the `process` case (`kernel_mappings_match`).
- **P7 — Only known roots are activated.** The scheduler loads CR3 only with
  the kernel's own table (for the kernel thread) or the live address space
  of a scheduled thread's process. A process leaves the scheduler before its
  address space is destroyed (S5).
  - A root that is not a page-table frame panics before CR3 is written (the
    `bad-root` case).
  - A CPU publishes a root as "loading" before it loads it, and as the one that it has
    afterward (`cpu_state::Confirmations`). A secondary CPU loads the kernel root in
    its stackless entry and publishes it before it reports ready. `paging::switch_root`
    is the only place that changes roots after CPU bring-up. It skips one the CPU already uses.
    Confirmation may reload that same root to discard its translations.
  - A root is active while any CPU has it or loads it. The kernel looks at both of every CPU
    before it frees the first page table of an address space. An active root there is a panic
    that names it, because S5 rules it out. The kernel's own root is refused with an error.
    Checked by the `smp-unmap` case between each two steps of a load. The test of the
    crate covers the step between the last two stores.
  - The root registry starts with 32 heap-allocated slots and grows by doubling
    up to a temporary cap of 128 slots. Larger storage is allocated outside
    `MEMORY` and published in one step under `MEMORY`, copying each live root
    to its original slot index so it keeps its stable place and CPU claims.
    System calls, switches, page faults, and mapping operations look up a
    registered root directly by its stable place without scanning the registry.
  - The root leaves the list of live address spaces in the hold that looks. Later holds free
    at most 32 page tables each. Each hold examines at most 2,048 parent
    slots, including empty ones. The root goes last. The `smp-unmap` case
    checks the dense walk between holds, and `mem-negative` checks that all
    tables in a sparse wide space come back.
    The reaper detaches the root from the address space object before this. A later
    change through that object cannot reach a root that has been reused.
    No test checks that the root check and removal from the list occur in the same hold.
## Allocator initialization and failure

- **A1 — Boot order.** The x86-64 boot adapter supplies the immutable memory
  map view, physical-memory offset, archive bytes, and the optional physical
  ACPI root address and framebuffer mapping before heap setup.
  `boot::kernel_main` initializes the display
  before `console::init` and `arch::init`
  (interrupts off, then GDT, a TSS for each possible CPU, and IDT), then `memory::init`, `filesystem::init`
  (the empty RAM file system), `objects::init` (which pins the root for its
  boot handle), `usermode::init` (the ring-0 stack pool), and
  `scheduler::init` (the boot context becomes the kernel thread). It then
  records the boot ramdisk and installs its programs in `/bin`
  (`process::loader`, R2), prints the banner and memory summary, and calls
  `arch::start_interrupts`, which reads ACPI, takes over the controllers,
  calibrates the timer, and enables interrupts. Last come `devices::init`
  (the device registry, D9, the block and network devices, D4, the clock, and the
  entropy source), which needs ticks to bound its requests, then
  `objects::register_net_device` if there is a network device, and then `filesystem::mount_disk` (the
  FAT32 volume at `/disk`, V7). Nothing allocates before
  `memory::init` returns. `arch::init` also checks and enables x87 and SSE
  for programs (I7).
  - A CPU finds its own data by the index in its task register. Until the boot CPU has
    loaded that register, a flag says so and the index is 0, because the firmware can
    leave any selector there. The console takes its lock in that time, and a panic can
    come then.
  - The boot CPU sets `CR0.WP` and the memory types of the PAT itself and does not take
    over what the loader left. From then on a write of the kernel to a read-only page
    faults. The PAT has its value after a reset, which the page tables rely on. A CPU
    without a PAT stops the boot. It turns machine checks on (`CR4.MCE`) if the CPU has
    them (I6). It also sets the registers that decide how a program can enter the kernel
    (I8).
  - Checked by the `cpu-data` case. Its hook first clears `CR0.WP` and `CR4.MCE`, changes the
    PAT, turns global pages on, and loads a task register that belongs to another CPU.
- **A2 — Initialization runs once.** A second `memory::init` returns
  `MemoryError::AlreadyInitialized`. If initialization fails, `kernel_main`
  panics with the `MemoryError` (fatal path below).
- **A3 — Allocation before initialization fails safely.** The heap starts as
  an empty `linked_list_allocator::Heap`, so any early allocation returns
  null and follows the failure rules in A4.
- **A4 — Allocation failure is an error or a documented fatal path, never
  undefined behavior.** The global allocator returns null when it cannot
  satisfy a layout. Fallible APIs (`Vec::try_reserve`, and the `Result`s from
  `memory::allocate_frame` and `map_data_page`) report an error. Infallible
  allocation (`Box::new`, `vec!`) reaches the default alloc error handler,
  which panics with `memory allocation of N bytes failed`. The panic handler
  then halts, or exits QEMU with status 35 in test images. Checked by the
  `memory` (`try_reserve`) and `heap-oom` test cases.
  The requesting allocation owner provides more heap capacity after a
  fallible allocation refuses and before the operation takes effect. The
  allocator never grows its own backing. Process exit, device reset and
  memory release use backing they already own.
- **A5 — No allocation in interrupt, exception, or panic paths.** Kernel
  panics format straight to serial (`console::force_write_fmt`) and draw to the
  reserved screen rows on x86-64 (C6), without locks. A returning x86-64 kernel
  breakpoint takes only the receiver lock for each line-status read. Kernel
  code executes that explicit trap outside rank-9 source holds. IRQ handlers follow
  I1 and I3. An exception from ring 3 interrupts no kernel code. It runs in thread context and takes locks as a system
  call does (U8). So does the end of a process whose return the CPU has refused.
  Both record and print the fault with interrupts enabled, and mask them before
  stopping or returning. The fault diagnostic goes to the console ring.
- **A6 — Lock order.** A CPU takes locks in increasing rank order.
  Under `OBJECTS` it may take distinct process, space, pair or set locks
  of the same class in any order. It may also release those instances in
  any order. It releases all but one instance of each class before it
  releases `OBJECTS` ([ADR 0062](adr/0062-several-cpus.md#lock-order)).

  | Rank | Lock |
  | --- | --- |
  | 1 | `RUNNING` of the boot services, because `services::reap` polls the service under it |
  | 2 | `OBJECTS`, the kernel lock: the object arena, the kernel handle table, and the root job ledger |
  | 2.1 | Process. The control holds the table, admission mark, member IDs, console input claim, and call cleanup with reply reservations in separate, charged backing. |
  | 2.2 | Address space. Stable backing holds the root and its charge, range table, end mark, and page and word waiters. |
  | 2.3 | Native channel pair. Both ends share one lock for queue effects, waiter lists, watcher presence, call routes, and rights counts. |
  | 2.4 | Reserved for the wait set. |
  | 3 | `PCI`: the device registry and configuration space |
  | 4 | `NET`: the network driver |
  | 5 | `MEMORY` |
  | 6 | The kernel heap |
  | 7 | The scheduler, the kernel stack slots, the reaper lists, and the locks of test kernels |
  | 8 | The consumer of the input, the console, and the screen |
  | 8.5 | The diagnostic ring producer |
  | 9 | An interrupt source: the COM1 receiver or the owner, acknowledgment, and mask of one MSI-X vector |

  - Every lock is a `synchronization::Lock`. `Lock::new` takes a `LockName`, and a name
    without a rank does not compile. `clippy.toml` refuses the lock types of `spin` in the
    rest of the kernel, and CI denies the warning. If the kernel turns on another lock type
    of `spin`, add it there.
  - The debug checker records each instance's holder and counts the held
    locks of each class on that CPU. An inverted acquisition or an attempt
    to take an instance twice panics and names both locks. The panic path
    takes no lock (A5). The `smp-lock` case holds 1,024 instances and checks
    release out of order, recursion, and rank violations.
  - A global system-call round (U7) holds `OBJECTS` and takes the space lock for
    user-memory checks and copies. A local native send or receive takes Process,
    Space, then one Pair and drops all three before any global replay.
    A global round may also take `MEMORY`, the input lock,
    or `NET` for an individual step. It prints nothing (C7). A mapping change
    holds `OBJECTS` and its space lock for the range, and takes `MEMORY` to
    change the page tables (G4). It drops the space lock before a pause, remote
    confirmation, or a release that can drop the last reference. Native channel
    publication wakes by generational place under Pair. Scheduler waits and the choice of the next
    thread take no object lock (X3, S6). The object hold can update the scheduler's
    copy of a driver's port ranges. The switch takes no object lock.
    Teardown detaches a space's root and ranges under both locks. Reclamation
    frees the detached tables and returns each group's charge after freeing
    the frames (O3). The list of references to release is a local value and has
    no lock (X2).
  - Nothing is taken under the locks of rank 7, although the console has a higher rank: a
    program on another CPU would wait for the serial port with them. The global allocator
    takes only the heap lock. The checker does not know these two rules.
    Heap provisioning starts under `MEMORY` and only takes the heap lock to
    publish mapped backing. Range changes can provision directly through
    their existing `MEMORY` hold and preserve their page-table budget.
  - The ticket-lock wait answers pending access confirmations without taking a lock, even
    with interrupts off.
  - The lock of an interrupt source is held with interrupts off, for a few steps that take no
    other lock. It is the only lock that a handler takes from ring 0 (I3).
  - `spin::Once` has no rank, and a CPU that waits for one checks nothing. Each is
    initialized during boot by the only CPU that runs, and only read later.
  - Calls that change a device assignment, the close of its last handle, the end of its
    driver, and the end of a reset hold `OBJECTS` and `PCI` (D9). A step of a reset holds only `PCI`.
    Reboot quiets devices without taking a lock (I5). `PCI` is held over
    `MEMORY` to map BARs, to set up messages, and to check a page range. It is held over the lock of
    an interrupt source when an interrupt is made or closed, when a use ends, and when the vectors
    come back. While holding `OBJECTS`, interrupt waits, wait sets, and register mappings read the
    published device state. When an interrupt wait or wait set needs the source, it takes the
    source lock. Every transition into or out of Running holds `OBJECTS`.
  - The file system and block driver share the disk turn (V5). A thread waits for
    a turn with no lock held. `NET` is taken alone or after `OBJECTS` (D6).

- **A7 — ARM64 canary entry.** The loader exits UEFI boot services and enters
  the ARM64 kernel at EL1 with all interrupts masked. The firmware's
  interim 4 KiB identity mapping keeps the relocated kernel, the handoff
  page in `x0`, and QEMU's PL011 registers accessible. The kernel clears BSS,
  sets its own stack and vector base, and checks the version-zero header
  before printing the boot banner. The canary has no allocator. Its
  exception and panic paths use lock-free serial writes with bounded
  polling. The ARM64 `boot`, `breakpoint`, and `panic` tests exercise this
  entry (ADR 0054).

## Interrupt context

- **I1. Runtime IRQ handlers touch atomics, the local APIC, and the UART.**
  - The code of an entry, before and after its handler, uses only the stack, and in the
    end the mark and report request of the thread (S4). `arch/x86_64/entry.rs` has
    the common return path for every vector.
  - The timer handler (vector 240) counts a local tick, answers pending access and
    kernel-entry confirmations, and sends EOI. Only the boot CPU
    advances the system clock and wakes the executor. If the timer interrupted ring 3, it then charges the tick and can
    switch threads (S1). Test images check that its in-service bit is clear
    before the scheduler can switch.
  - The boot CPU takes the COM1 interrupt (vector 48). The handler moves at most
    32 bytes into the console input ring while the kernel owns the receiver.
    With a driver, it counts the edge and raises the wait-set bit. Either path
    sets the wake flag, wakes one idle CPU, and sends EOI (C1).
  - A message vector that a device has had counts the delivery, sets the bit of its source for wait
    sets (W3), wakes the executor and one idle CPU, and sends EOI. For the source of a program it also masks the entry at the
    second delivery without an acknowledgment. That is one write to the MSI-X table through
    the kernel's mapping. The handler reads nothing from a device and touches no
    configuration space.
  - The local APIC error handler (vector 241) records the error bits and
    sends EOI. The nudge handler (vector 242) sends EOI and answers pending access
    and kernel-entry confirmations. Spurious vector 255 returns without EOI.
  - These handlers allocate nothing and run no task code. The timer's switch
    runs in thread context after it acknowledges an interrupt from ring 3
    (I3, S2). COM1 and a message vector each take only their source lock (I3).
- **I2. Boot enables normal IRQ delivery after completing takeover.**
  - `arch::init` disables interrupts and loads the takeover IDT.
  - With no lock held, `arch::start_interrupts` masks the PICs and I/O APIC
    inputs, puts the local APIC in a known state, and drains in-service
    vectors. It temporarily enables interrupts to deliver pending vectors
    through gates that count and acknowledge them. Both sets must be empty
    before it loads the final IDT.
  - It measures the timer rate and routes COM1. It starts each selected secondary CPU with
    INIT and up to two startup interrupts. A secondary claims its row before using a
    stack, loads its TSS before the final IDT, and enables interrupts after comparing its
    settings and reporting ready. The boot CPU starts its periodic timer and enables
    interrupts. A successful start allows message vector bindings.
- **I3 — No lock is shared with an interrupt handler that can interrupt its
  holder.** Kernel code masks interrupts while it holds an interrupt source lock. A handler that wakes an idle CPU changes a mask with one
  atomic operation (I4). The scheduler lock is taken by the timer only from
  ring 3, and by kernel code otherwise. It does so after it has acknowledged the
  interrupt, when the handler is over and its CPU is in thread context. Port
  confirmation takes no lock. A pending bitmap renewal on return to ring 3
  reads the claimed slot's range copy before the last mark check. In a debug build every
  interrupt handler that returns, and that of a breakpoint of the kernel, tells the
  checker (A6) from its start until then. An invalid acquire panics with the
  lock's name and the name of any lock held on that CPU. Checked by the `smp-lock` case, which enters each of them but
  those for the start of the APIC, because they are gone by then. A fault of a program runs
  in thread context (U8) and does not tell the checker.
  - **A rank-9 interrupt source lock can be taken in a handler.** COM1 takes its
    receiver lock. A message vector takes its MSI-X source lock. Every holder masks
    local interrupts before acquiring the lock and restores them after releasing it.
    Source holds take no other lock. Each hold does bounded work. The checker
    rejects ranks 1 to 8 in a handler and rejects a rank-9 acquire or release
    with interrupts on. Checked by the `smp-lock` case.
- **I4 — The idle path cannot lose a wake.** A bit mask names the idle CPUs
  (`kernel/cpu-state/`). Secondary CPUs take user threads from the shared scheduler and use their private
  idle contexts when none can run.
  - An idle CPU has interrupts off. It looks for work, sets its bit, makes a full fence,
    looks again, and halts with `sti; hlt`. `sti` takes effect only once `hlt` has begun,
    so an interrupt that is already pending still ends the halt. After the halt it looks
    before it sets its bit again.
  - Whoever has work for a CPU stores it, makes a full fence, and then takes the bit of an
    idle CPU in one atomic operation. It nudges that CPU only if this operation cleared the
    bit. A wake of several threads takes as many CPUs. An interrupt handler takes one.
  - A CPU clears its bit when it leaves these steps. If a waker took the bit first, the CPU
    wakes one more, because there can be more work than it takes.
  - Work for the kernel thread leaves the bit of the boot CPU set, because only that CPU can
    do it. Such work is a stopped thread, an ended process, a closed wait set, a device
    that has to be reset or whose vectors have to come back, a disk turn handed to
    the kernel thread, and a kernel wake.
  - The handler of a message raises the count of its source and sets its bit first, and then follows
    this order. A CPU that looks for user threads checks either as the condition of a wait (S6).
  - The kernel thread is the idle context of the boot CPU, and all its waits follow these
    steps. It looks for the end of its own wait first, then for user threads, and then for
    work of the reaper. The disk wait also looks for a grant to the reaper,
    which can be ahead of the shell. The wake flag belongs to the idle step of the executor alone, which
    reads and clears it in one operation. Every tick and every device interrupt of the boot
    CPU sets the flag, so another wait that looked at it would never halt.
  - The condition of such a wait does not take the kernel lock. Interrupts are off, the boot
    CPU counts the time, and its APIC keeps only one tick meanwhile. A look can wait for one
    hold of every other CPU, and two looks can follow each other directly.
  - The `smp-ipc` case makes a thread ready, marks one, sends a byte, ends a process, and
    wakes the kernel thread at each point between two looks, with the timer stopped. The host tests of
    `cpu-state` run the steps for up to three CPUs in every order.
  - The `timer` test checks that tasks keep making progress (the CPU wakes), and that there
    are at most `2 × ticks + 2` rounds (the CPU sleeps).
  - A device whose reset waits for a tick is no work, so an idle CPU halts until
    that tick. The `udev-reset` case counts the turns of an idle kernel beside
    such a device.
- **I5 — Terminal paths run with interrupts disabled.** The panic handler
  and `arch::reboot` disable interrupts first, and `halt_forever` is
  `cli; hlt`, so timer interrupts cannot wake or disturb a stopping kernel.
  One CPU claims the stop. It abandons pending starts and sends NMIs to the other CPUs
  that are up. A panic waits up to about 100 ms and checks the flags again before reporting
  missing acknowledgments. A panic on the reboot owner can claim the report once.
  Reboot syncs with the disk turn held and keeps it through reset. It waits for up to
  100 shots of 100 ms and checks the flags after each shot and at the end. It retries
  failed sends only between shots. An ICR write counts as sent once the local APIC
  clears its delivery-pending bit. It reports each missing acknowledgment once after
  about a second. A stalled timer has a bound on consecutive identical reads.
  If a stop NMI could never be sent to a peer still waiting to halt, reboot halts before
  accessing PCI configuration space. Otherwise it uses the published quieting decisions,
  disables bus mastering in the selected devices, reads each command back and retries
  when needed, then resets (D11). This part of reboot takes no lock.
- **I6. Unexpected vectors fail loudly.**
  - Both IDTs provide the exception gates. An unexpected NMI panics by name. During a
    stop, an NMI on a peer acknowledges and halts that CPU. The owner can continue
    if an NMI reaches it.
  - The handlers of a double fault and of an NMI each have a stack of 20 KiB, on each
    CPU. A debug trap and a machine check share a third one. So all four report also when
    the kernel stack is used up, and an NMI during a double fault does not overwrite its
    stack. A debug trap from ring 3 moves its frame to the stack of the thread before its
    handler starts. One from ring 0 and a machine check are fatal, so the two never need
    the stack at once.
  - An NMI, a double fault, and a machine check report by name also when they interrupt a
    program. Their frame stays on the emergency stack. Their way out leads only to the
    kernel, and a return to a program is a panic there (E10 of
    [ADR 0050](adr/0050-exceptions-and-foreign-execution.md)). Checked, with the stacks, by
    the `double-fault`, `cpu-data`, and `exceptions` cases.
  - `arch::init` turns machine checks on if the CPU has them, and does not rely on the
    firmware. The kernel recovers from none, so the gate only names one that comes. With
    machine checks off, the CPU would shut down without a report.
  - The final IDT handles COM1, timer, APIC error, spurious, and message
    vectors. Vector 242 is a nudge that acknowledges its delivery without scheduling. An external vector that no device ever had panics by number. All other
    I/O APIC pins and both PICs are masked. A vector of a kernel driver stays reserved
    until reboot so a delivery already in flight can still be counted after
    the source is disabled.
  - A vector of an assigned device comes back after its reset and the fence, if the boot CPU
    has it neither pending nor in service (D13). A message that still comes on such a vector is
    counted. If the vector has a new owner by then, that driver looks at its device once more
    than it had to. The vector that has been free longest is taken first.
  - Ring 3 can use two gates: the final syscall gate at vector 0x80, and that of the
    breakpoint at vector 3. An attempt to use another one with `int n` raises a contained
    #GP (U8). A breakpoint of a program is a debug fault. `wait` shows 13 for it, as when
    its gate refused ring 3. One of the kernel is reported, and the kernel goes on.
- **I7. Each program has its own x87 and SSE state, and the kernel uses
  none.** ([ADR 0059](adr/0059-threads-thread-local-storage-and-vector-state.md))
  - The kernel target (`x86_64-unknown-none`) is soft-float and has no red
    zone, unlike that of the programs. So a call, a handler, or a panic changes no vector register, and an
    entry that returns to the same thread saves none. The kernel has no
    address relative to `fs` or `gs`. `tools/check-vector-use.sh` reads the
    disassembly of the release kernel for this. It also wants `FXSAVE64` at
    the start of the save, and the two instructions of the load at the start
    of the load.
  - The programs of the image are built for `x86_64-axiom-user`
    (`runtime/targets/`), which has SSE2, stack probes, and a red zone of 128
    bytes. The red zone is safe because every entry from ring 3 switches to the
    kernel stack of the thread (U4), and the kernel writes nothing below a user
    stack pointer. `tools/check-programs.sh` refuses AVX in them.
  - `arch::init` stops the boot, before it changes `CR4`, on a CPU without
    FPU, FXSR, SSE, or SSE2, and names what is missing. It clears `CR0.EM` and
    `CR0.TS` and sets `CR0.MP` and `CR0.NE`. It sets `CR4.OSFXSR` and
    `CR4.OSXMMEXCPT`, and clears `CR4.OSXSAVE` and `CR4.FSGSBASE`. It clears
    `EFER.FFXSR` only if it reads as 1, because Intel reserves the bit.
  - Each user thread slot has a save area of 512 bytes beside the scheduler,
    with the two segment bases next to it (528 bytes per slot, 8,448 bytes per
    16-slot slab, up to 528 KiB across 1,024 slots).
    `scheduler::start` writes the initial state into it, over all that an
    earlier thread left: the x87 control word is 0x037F, `MXCSR` is 0x1F80,
    every register is empty or 0, and the thread pointer is the one that the
    start of the thread names. That is 0 for the first thread of a process, until
    its runtime sets it.
  - A switch has a fixed order, with interrupts masked from its start until the
    new thread is back in its own code. The scheduler lock covers the first
    step, and then the last one.
    1. Take the last look at the old thread, choose the new one, claim it, and set both
       states (S4).
    2. `FXSAVE64`, if the old thread is a user thread that has not stopped.
    3. `FNINIT`, and directly after it `FXRSTOR64`, if the new one is a user
       thread. This also applies after the kernel thread.
    4. For the same thread, load 0 into `ds`, `es`, `fs`, and `gs`, and then
       load the stored bases into `fs` and `gs`. A fault answer changes them
       on the resuming CPU, before the last mark check.
    5. For the same thread, set the kernel entry stack.
    6. Load the address space.
    7. Store the running thread and process.
    8. Change the stack.
    9. Drop the claim on the old thread, and look whether it can run again or has
       stopped. Then the new thread goes on where it was in the kernel. A thread that
       runs for the first time does this before it looks at its mark.
  - The save and the load never wait for a first use. The kernel thread has no
    area. A switch to it can leave the values of the last program in the
    registers, and no other program can read them there. None of the three instructions waits for a pending x87 error,
    so the error stays with its thread.
  - `FNINIT` clears the pointers of the last x87 error, which AMD leaves out of
    the save and the load unless an error is pending.
  - A selector that a program loads reads as 0 after a switch. The selector
    registers are not part of the kernel interface, and were not part of version
    1.0 either.
  - `thread_set_pointer` writes the slot and the register with interrupts masked,
    so no switch sees only one of them. The value is 0 or below the end of the
    window. Another value could fault in the kernel when it is loaded. The kernel
    never reads the memory at a thread pointer.
  - The errors #MF and #XM are arithmetic faults, #NM is an unavailable
    execution state, and #UD, also for AVX, `xgetbv`, and `rdfsbase`, is an
    invalid instruction. From ring 3 they are contained (U8). From the kernel
    they are fatal.
  - The runtime owns `fs`. In every thread that it starts and in the first one,
    the pointer names 64 bytes: the pointer itself, a 0, and 48 bytes for the
    runtime. The thread-local variables lie below them. The first thread of a
    1.0 program has no pointer and no such variables.
  - Checked by the `fpu-preempt` case, on the default CPU and on `max`, and by
    the `sched` case. The first covers a timer tick in ring 3, a yield, and a
    call that blocks, and switches from one program directly to another. The `threads` case covers the
    thread pointer, and `tls` the rounding modes of four threads in one program. Emulation does not raise #XM and does not keep the x87
    pointers, so neither is tested in a guest.
- **I8 — Ring 3 enters the kernel on its own stack.** Interrupts and
  exceptions taken in ring 3, and `int 0x80`, switch to `RSP0`:
  the running thread's own guarded ring-0 stack, set on every switch in the TSS of
  the running CPU. Only the four exceptions with an emergency stack do not (I6).
  For `syscall`, each CPU has its own entry stub in `IA32_LSTAR` and its own
  cache-line-aligned stack block (`arch::x86_64::entry::SYSCALL_STACKS`), updated
  in `set_kernel_entry_stack` alongside `RSP0`. Before pushing any word, the stub
  saves the untrusted user `rsp` into that CPU's scratch slot and loads the
  thread's kernel stack top, then builds the same 22-word `Frame` and returns
  through the single `iretq` of E5. No `swapgs` or `gs`-relative memory access is
  used.
  - Every entry saves all general registers in one frame, which from ring 3 lies at the
    top of this stack. That of a debug trap moves there first. That of an NMI, a double
    fault, or a machine check stays on the emergency stack, because none of them goes back
    to the program. A debug build and the entry and foreign test builds check the place of
    every other frame. Gate entries load the flags with a constant, because no gate clears
    AC and DF; they do this from any ring because they can interrupt an entry that has not
    done so yet. `syscall` clears TF, IF, DF, IOPL, NT, RF, and AC before the first
    instruction of its stub through `IA32_FMASK`.
  - Every gate turns interrupts off, and `IA32_FMASK` turns interrupts off on `syscall`.
    A system call and a user fault that may wait turn them on again, and off before they
    return. A debug build checks that such a page fault runs with interrupts on, and the
    `exceptions` case checks it for a system call.
  - `sysenter` stays disabled, no selector names a local descriptor, and no address raises
    a debug trap. `arch::init` (and secondary CPU bring-up) sets `IA32_SYSENTER_CS` to 0,
    loads a null selector for the local descriptor table, clears the breakpoints in `DR7`,
    and when CPUID reports `SYSCALL` support writes `IA32_STAR` (kernel code segment with
    0 in the `sysretq` field), `IA32_FMASK` (`0x5_7700`), and this CPU's `IA32_LSTAR`
    before setting `EFER.SCE`. Without `SYSCALL` support `EFER.SCE` stays cleared.
    `cpu_start` compares `IA32_STAR`, `IA32_FMASK`, `EFER`, and `IA32_SYSENTER_CS` across
    CPUs while each CPU keeps its own `IA32_LSTAR`.
  - A `syscall` from a foreign thread reports `EVENT_SYSCALL` with detail 0 without reading
    any native syscall number. A `syscall` from a native thread reports an invalid
    instruction fault (class 3, vector 6) naming the two-byte `0f 05` opcode (`rcx - 2`,
    without prefix bytes) while leaving `rcx` and `r11` as the CPU changed them.
  - Checked by the `exceptions`, `tickets`, `tickets-negative`, `cpu-start`, and
    `cpu-start-late` cases. `exceptions` seeds wrong values into `IA32_SYSENTER_CS`,
    `EFER.SCE`, `IA32_STAR`, `IA32_FMASK`, `IA32_LSTAR`, `LDTR`, and `DR7` before `init`
    and injects an NMI before the first instruction of `int 0x80` and CPU 0's `syscall`
    stub. `tickets` checks 100 `syscall` calls and two foreign threads taking turns on one
    CPU with checked entry stacks, `tickets-negative` checks `syscall` across all flag,
    `mov ss`, and last-bytes modes for both foreign and native processes, and `cpu-start`
    checks every secondary CPU's `IA32_LSTAR` and executes a controlled `syscall` probe
    with an unmapped stack pointer on CPU 1.

  Syscalls run with interrupts enabled; they may take normal locks, because
  the timer never preempts ring 0 (S1) and no thread gives up the CPU while
  holding one (S2). Interrupts are masked only around the switch itself. A
  thread that is switched in again gets back the interrupt state it had, so
  the rest of a call after a wait also runs with interrupts enabled. Checked
  by the `user-copy` case.

## Console and shell

- **C1. Serial input has one producer and one consumer at a time.** Boot drains COM1
  once after unmasking its I/O APIC input, with CPU interrupts still disabled.
  The boot CPU takes the COM1 interrupt. Boot, the receiver handler, and the
  return drain produce through the same rank-9 receiver lock, with local
  interrupts masked. [ADR 0062](adr/0062-several-cpus.md#serial-receiver-before-secondary-scheduling)
  describes the handoff. With a serial interrupt object, only its process can
  read the receiver through `port_read`. The handler counts receive edges.
  The kernel and its old console calls keep the bytes already in the ring.
  Closing the interrupt, including at process teardown, returns the receiver
  and drains it into the ring. After it releases the receiver, a return that
  published bytes wakes the kernel executor and one idle scheduler CPU.
  Whoever takes buffered bytes holds the input consumer lock. Once a
  user thread has parked in a console `read`, its process owns the input
  (ADR 0012, ADR 0059). The lock holds the number of processes with such a claim, and the
  shell looks at it in the hold in which it takes a byte. A claim is set and given up under
  `OBJECTS` too. A `read` whose byte went to another reader waits again and does not
  return 0. The claim ends when
  the process loses its last console handle with `READ`. A process that ends loses it
  in its teardown (O7), whether anyone waits for it or not (`delegate-end`). The kernel shell's
  `usermode` child is its foreground job
  and owns the input from the moment it starts until its end is reported, and a
  shell handles at most one line per poll, so a line typed after `usermode
  sh` never reaches the kernel shell (M12). Checked by the `input` case, and
  deterministically by the `sched` case (the claim outlives the `read`),
  the `spawn` case (typed-ahead lines reach `sh`), the `smp-holds` case (two readers
  and one byte, and a claim between two bytes of the shell), and the `serial-input`
  case (a competing producer and a reader that wakes without a tick).
- **C2. Input handling is bounded.** With the kernel as the receiver's owner, a
  receive interrupt moves at most 32 bytes. The same bound applies to the drain
  when an interrupt object returns the receiver to the kernel. The kernel re-arms
  the receive edge under the receiver lock if data is still ready. An absent
  UART reports an all-ones line status and ends the read.
  The input ring holds 255 bytes and drops the rest, and each shell
  poll takes at most 64 bytes, so a flood of input cannot monopolize the
  executor. The line editor stores at most 128
  characters, drops excess input without touching its buffer, and never
  allocates.
- **C3 — Command logic is outside the entry point.** `kernel_main` only
  starts `shell::run`. Commands live in the static table in `console/shell.rs`, and
  the generic parts are in `shell-core`.
- **C4 — Only `arch::reboot` drives the 8042 controller.** It pulses the reset
  line and falls back to a triple fault through an empty IDT. It never
  returns.
- **C5 — Untrusted metadata reaches the console only as printable text.**
  The console is the host's terminal, so an escape sequence printed from
  untrusted bytes can redraw it or make it answer with "typed" input.
  Names are printable by construction (`vfs::path::is_valid_name` refuses
  control characters; FAT short names are 0x21–0x7e), and the kernel
  shell echoes only printable ASCII. Process and thread names allow only
  ASCII letters, digits, dots, underscores, and hyphens, followed by zero
  padding. User fault lines use the console lock and these checked names.
  `http-client` refuses a reason phrase or `Location` that is not printable ASCII, the two server strings
  `fetch` prints. Data paths stay raw on purpose, as on Unix: `cat` prints
  a file, `nc` a peer's bytes, and `fetch` a body, exactly as received.

- **C6. The boot display and the panic writer have separate cursors and
  disjoint rows.** The console owns the optional x86-64 framebuffer. It
  draws bounded boot diagnostics until a future ring-3 owner takes it.
  From that point the kernel draws only a panic. The x86-64 adapter trusts
  the loader for the framebuffer's base address and mapped length. It checks
  that the range lies in the loader's dynamic window and that the format and
  layout fit the mapping. It writes validated byte offsets through volatile
  access to the existing supervisor mapping (P2). The panic handler attempts
  serial output first and takes no console or display lock. It clears and writes the reserved rows
  with IRQs masked, even if boot text was being drawn. The emergency UART
  writer bounds its output and polls. The boot writer takes the cursor and
  serial locks separately. Archive rejection diagnostics can call it with
  the disk turn. Neither output sink takes that turn.
  [ADR 0057](adr/0057-framebuffer-emergency-output.md)
- **C7. A program's output is copied in the hold and printed after it.** `write` checks its
  handle and its buffer and copies up to 1 KiB under `OBJECTS`, and then prints with only the
  console lock. The bytes of one `write` stay together, and one thread's output keeps its
  order. The writes of two threads can come in either order. A `close`, a mark, or the end of
  the process after the hold does not stop the output, which is still before the process is
  settled (O7). Checked by the `smp-holds` case, whose hook takes `OBJECTS` in between.
- **C8. Diagnostic records do not interrupt a program write.** The reaper,
  device teardown, and service exit reports publish whole records into the
  console ring. A diagnostic longer than 320 bytes ends with `...` and a newline.
  The next queued record carries the count of dropped diagnostics. Panic reports
  losses that have not been claimed for output. A console owner claims records
  before or after a whole write. The kernel shell waits for its own output and gives
  independent kernel work a turn while it waits.
  The panic owner claims pending records without the producer or console lock.
  A record already claimed for serial output is never sent again.

## Handles and objects

- **H1 — Handles are opaque tokens.** An `abi::Handle` is a 32-bit value
  (bits 0–15 slot index, bits 16–31 generation), never a pointer. A table can
  have up to 65,536 slots in this format. The
  `KernelObject` reference it resolves to never leaves the kernel, and the
  `objects` command prints only counts: no indices, generations, or
  addresses.
- **H2 — Every lookup validates in order.** `HandleTable::get` checks that the
  slot exists and is occupied, and that the generation matches (both
  `InvalidHandle`). It then checks the kind (`WrongKind`) and the required
  rights (`AccessDenied`). Close and duplicate apply the same slot and
  generation check first. Checked by the `handle-table` host tests.
- **H3 — A stale handle never becomes valid again.** Generations start at 1,
  so the raw value 0 is never valid. Close bumps the slot's generation. A slot
  whose generation would wrap past 65535 is retired permanently rather than
  reused. Checked by the stale-reuse and wraparound host tests.
  The native binding cache also matches the full handle and object ID. It checks
  rights and kind against the live table before borrowing the pair under Process.
- **H4 — Rights never increase.** Duplicate within a table (the kernel API and
  the `duplicate` syscall), delegation into another table
  (`HandleTable::attenuate`, then `insert` into the destination), and every
  `spawn` grant all require `DUPLICATE` on the source and grant a subset
  of its rights. Anything else is `AccessDenied` and allocates nothing.
  Unknown rights bits in a syscall are `InvalidArgument`. So are `EXECUTE` and
  `TRANSFER` when a 1.0 program names them. Every user grant across a process
  boundary also needs `TRANSFER` on the source. A 1.0 caller naming `DUPLICATE`
  preserves `TRANSFER` only if the source holds it. A process that has started
  and an address-space handle with `TRANSFER` can travel in a native message
  or an install. Legacy `send` and `spawn` refuse both kinds.
  The devices root, a device, and a mediated port grant can travel with `DUPLICATE` and
  `TRANSFER` like a file. An interrupt stays with its driver. Its one handle has only `READ`.
  A thread created through a process handle receives the intersection of that
  handle's rights and the rights of a thread handle.
  Moving requires `TRANSFER` and preserves the owning reference. Only a
  move can transfer a reader of a new channel. A fault-port handle can travel
  or be copied only without the receiver right. Copying a receiver with `READ`
  or moving it with any rights returns `AccessDenied`. The source handle becomes
  stale at send or install commit. A delegated handle is valid only in its destination
  table. Checked by the `handle-table` host tests and the `user-negative`,
  `process`, `handles`, `mem-negative`, `shm-negative`, `msg-negative`,
  `delegate-negative`, and the tenth boot of `exceptions`.
- **H5. Stable, charged backing.** Each table can currently install up to
  1,024 slots in slabs of 256. The free-slot index chooses the lowest installed
  free slot. A syscall that needs more room pays for the backing before
  acquiring it and waits for its user buffers to be ready. It makes room
  for its whole batch before any move, dequeue, publication or output.
  A table at its current slot limit or a failed allocation returns
  `OutOfMemory`. Installed slots keep their addresses and generations.
  Insertions into installed backing and closing handles allocate nothing.
  The reaper returns slabs before the process settles. See [ADR 0068](adr/0068-growing-handle-tables.md).
- **H6 — Task context only.** The kernel table belongs to `OBJECTS`. A process
  table belongs to its process lock, acquired below `OBJECTS`. An end sets the
  admission mark while holding both. A caller checks the process and scheduler
  marks under the table guard. Close drops the guard before final release.
  The same process guard protects member IDs, live slots, the console claim,
  and ownership of call allocations with reply reservations. Start adds a
  live slot and teardown removes it before stack reuse. Handle changes wake live slots
  except word waiters under this guard and the scheduler lock. The waiter
  checks the table after clearing its wake flag (S6). Interrupt handlers,
  kernel exceptions and panic paths take neither lock. `objects` copies
  statistics before printing.
- **H7 — Liveness, but no revocation.** Objects are reference-counted (the
  O-series): closing a handle drops one reference, and the last one destroys
  the object. Closing or narrowing away the only reader of a new endpoint
  drains its queue, even while other handles keep it alive. Losing the last
  writer wakes receivers on the peer. Handles in messages count until
  receipt or release. The boot objects (console, shell task, heap, and the root directory) are
  held by the kernel table and never destroyed. Closing the fault-port receiver
  or ending its process invalidates tickets and bindings in that hold. The reaper
  keeps the closed port alive until it has moved all its reports outward (O7). Revocation
  ([DESIGN.md](DESIGN.md#revocation)) is not implemented.
## User mode

Established in M7 (ADR 0009). The `user` and `user-negative` QEMU cases and
the `abi`/`handle-table` host tests check these rules.

- **U1. The address space owns its immutable user limits.**
  - The native window is `[0x0000_0080_0000_0000, 0x0000_0080_4000_0000)`, all
    in level-4 entry 1. Foreign processes and x86-64 wide test spaces use
    `[0x10000, 0x3fff_ffff_f000)`. Addresses below `0x10000` and the last
    page below 2^46 are unmappable.
  - User pages exist only in address spaces. Their private page tables map
    `USER_ACCESSIBLE` pages only in the limits of their own space. Every
    kernel mapping, the heap, and the physical alias stay supervisor-only.
  - Address-space operations check the target's limits. Syscall buffers
    and atomic words check the caller's. A ticketed copy also checks the
    stopped process's range against that process's limits. The range calculation checks for
    overflow and permits an empty buffer at the exclusive end.
- **U2 — W^X holds for each user mapping.** User code pages are present,
  user, and executable, with no write permission. Registers of a device are
  never executable, whatever a program asks for (D12). Read-only ELF data has
  neither write nor execute permission. User data and stack pages allow
  writes and disallow execution. `address_space_map` and
  `address_space_protect` refuse write with execute in one mapping. A protect
  that turns a writable page into code takes the write access away before it
  gives execute (G4). It never goes above the maximum of the mapping, so a
  program cannot write its loaded code or run its loaded data (U12). Two
  mappings of the same object can have different permissions. A program that
  maps a received object for execution runs what the holder of a writable
  mapping writes to those frames. The page below every user stack is reserved,
  so nothing is mapped there unless the program asks for that page.
- **U3 — User frames are initialized before mapping.** The kernel clears every
  frame of a memory object. The kernel loader copies segments through the
  physical alias before mapping them. The process builder fills segments
  through temporary writable mappings before mapping them in the child.
  The kernel loader writes the start record once the handles have their
  numbers. The process builder writes it without them and adds the values as
  each batch is installed. Both finish before the first thread runs. User code
  never sees what a frame held before.
  The `mem-objects` case checks zeroed frames.
- **U4 — Entering ring 3 grants no privilege.** One `iretq` in
  `arch/x86_64/entry.rs` is the only way to ring 3, also for a thread that has not been
  there. It loads the frame of the last entry, whose selectors, flags, and address come
  from the CPU. The kernel writes system call results and checked fault answers
  into it. An answer can change the general registers and the user-owned flags.
  It can set `rip` at most to the end of the process range and each base below
  that end. The kernel supplies the fixed flag bits. A
  debug build checks the selectors, IF, IOPL, and VM of each frame. The first frame of a
  thread (from `prepare_user_stack`) checks entry and stack against its own
  address space's limits and has RPL-3 selectors
  and `RFLAGS = 0x202` (IF=1, IOPL=0, and AC, NT, DF, and TF clear).
  At a program's first entry with a start record, `rsp` is 16-byte aligned
  at or below `STACK_TOP`. Register `rsi` holds the 8-byte-aligned record
  address. The two addresses match when the record is at the top of the
  stack. Register `rdi` holds the entry library address, currently 0. The
  other general registers start at 0 (ADR 0063).
  A program of version 1.0 has no record. It finds the granted handles in
  `rdi`..`rcx` and the argument bytes' address and length in `r8`/`r9`
  (ADR 0015). Programs of 1.1 to 1.15 did too, and this kernel refuses them (U11).
  The `spawn` case checks both conventions and the zero padding above the
  record or argument bytes. A thread that `thread_start` starts gets its two arguments in `rdi`
  and `rsi`, and every other general register is 0. The entry and stack use the
  target's address limits. The entry lies in that range, and the aligned stack
  may end at its upper limit. The thread pointer must be below that limit.
  The kernel checks the addresses without requiring mappings there. A foreign
  thread starts with `thread_start` pointer 0, skips native stack preparation,
  reports a start event with zero general registers, `RFLAGS = 0x202`, zero
  segment bases, and initial vector state, and enters ring 3 through the same
  `iretq` once its serving process answers with checked registers. The vector
  registers have their initial state (I7). IOPL stays zero. Each CPU has a TSS bitmap with an all-ones closing
  byte inside the TSS limit. The bitmap offset is past that limit when no range is
  open. When a range is open, the bitmap denies every port outside the running
  process's granted ranges. A switch closes the old process's ranges, and the kernel
  opens ports only at the return to user mode. Closing the last device handle closes
  the local bitmap in the object hold and confirms withdrawal with peers before the
  call returns. The kernel thread confirms any withdrawal left by a dropped message or
  an ended driver before reset. Accesses that need any denied byte raise #GP.
  `TSS.RSP0` points at the running thread's 16 KiB
  ring-0 stack, which has an unmapped guard page below it.
- **U5 — No kernel locks are held in ring 3.** A thread enters or resumes
  ring 3 only through the one return of U4, and no kernel path suspends holding a lock (S2). In a debug build the
  return to user mode panics with the name of a lock that is held.
- **U6 — Syscalls validate everything before acting.** The order is the
  handles among the arguments (slot, generation, kind, rights, through the
  caller's own table), then the numbers with every length bound, then the
  records and arrays that an argument points to. Each record is copied once,
  and every later check uses that copy. The call itself then checks the
  handles, the address-space limits, mapping, and access of each caller buffer, the handles
  in the records, the objects, and the resources, in that order. Only then is
  anything copied or changed (ADR 0045). Unknown syscall numbers return
  `InvalidArgument`. So do numbers from 64 on, if the program's ABI version has
  no provisional calls (ADR 0044). `spawn` is one exception to the order. It
  reports a bad image, and a missing thread or frame, before a grant that the
  caller may not give. If a page is absent, it checks the grants before it
  waits. The tables of the calls for threads are in ADR 0059, and the
  `threads-negative` case checks each row and which of two rows wins. ADR 0063
  specifies `process_create`, `process_install`, `process_end`, `process_exit_info`, and the additional
  target and name checks for thread calls. `delegate-negative` checks their order.
  On `int 0x80`, the kernel checks the thread's foreign mark before reading any
  syscall number, so a foreign thread never reaches native dispatch and reports
  a system call event instead. `tickets` and `tickets-negative` check foreign
  creation, traps, and refusal order.
  A ticketed copy checks the caller's buffer before looking up its ticket.
  The live ticket authorizes access to the stopped foreign process, so the
  kernel checks the remote mapping only after it finds that ticket.
  The calls for devices are in ADR 0060, and `udev-negative` checks them. Those of the two calls for
  a word are in ADR 0061, and `futex` checks them. `object_wait` has the other exception.
  The conditions decide which right it needs and whether the object supports them, so
  they are checked between the handle and the kind. Its table is in ADR 0061, and
  `msg-negative`, `shm-negative`, `threads`, and `udev-negative` check it. The handle in the
  record of a wait set entry is checked in the same order, after the values of the record and,
  for a change, after the entry itself. The table is in ADR 0061, and `waitset` checks each row
  and which of two rows wins. `udev-set` does so for devices and interrupts.
- **U7 — A copy happens in the same hold of `OBJECTS` as its checks, and
  cannot fail.** A system call touches user memory only in rounds
  (`syscall::user_memory`).
  - A round takes `OBJECTS`, checks everything again, and never gives up the
    CPU. If every page of its buffers is present, it copies and changes kernel
    state before it releases the lock. Each buffer helper also holds the
    owning space while it checks or walks the pages through the physical alias.
    Removing a page or a permission needs both locks, so a range stays valid
    between a successful check and the copy.
  - If a page is absent, or lies in a range that is changing (G4), the round has
    no effect. It registers the wait in the same hold, releases the lock, and
    sleeps (S6). The next round starts with
    the first check. The thread pins no page, and nothing it found before the
    wait counts afterward.
  - A call that waits for an event first waits for the changes of its output
    ranges, because only then their access is known.
  - A round that copies a record or an array first checks the handles among the
    arguments again, as every other round does.
  - A ticketed copy checks every page in both spaces before the first store.
    It reads its source into a kernel buffer owned by `OBJECTS`, then writes its
    destination through the physical mapping. Each step holds just the space
    containing the pages it touches, including when the ticket names the
    caller's own space. A failure stores no bytes.
    Running threads can still access shared memory during a successful copy.
  - `atomic_wait` reads its word in one atomic load of four bytes, through the same
    physical mapping. It settles a wait for the page differently: a page that has
    come is used also after the deadline, so another value of the word ends the call
    with 0 (W1).
  - An empty buffer names no page, so it never waits. Its address is still
    checked, except where the call documents that it ignores it.
  - A wait for a page ends without the page if the page cannot be supplied
    (`PageUnavailable`) or if the deadline has passed (`TimedOut`), even if the
    page is there by then. The first of these outcomes stays, whatever wake comes
    later, and a refusal after the deadline is `TimedOut`. A wake never moves a
    deadline.
  - The next round checks the handles and buffers again. It waits for changing
    ranges before it asks for a page or reports an earlier page refusal. So a closed
    handle or a buffer that is no longer mapped is reported first. The refusal
    stays pending across the mapping wait.
  - `channel_call` settles a passed deadline later in two rounds. The round that
    queues the request first allocates its memory, because `OutOfMemory` comes
    before `TimedOut`. The round that delivers the reply ends only if a page is
    still absent (S6). A refused page ends both as in every other call.
  - In the first round, a deadline that has already passed ends the call only if a
    page is absent, and without a wait. With its pages present, a call that would
    have to wait ends too. `channel_call` then returns `TimedOut` after every
    other failure and queues nothing.
  - A page that shows registers of a device is no buffer. The check refuses it in
    every call that takes a pointer (D12).
  - The copy goes through the physical mapping (P1), one page at a time, and
    marks a written page as accessed and modified. A checked page that is gone
    before its round ends is a broken kernel invariant and panics.
  - A program can change the memory during the copy. So the kernel reads or writes each byte with
    one instruction, aligned words with one `rep movsq` and single bytes at the two ends with
    relaxed atomic accesses (`paging::user_bytes`). The copy is any mix of the old and the new
    content, and the kernel checks and uses only the copy. Checked by the `smp-unmap` case, where a
    hook writes in the middle of a copy.
  - Another CPU can see the words of a copy to a program out of order, and one of them twice. Nothing
    may depend on the order inside a copy (ADR 0062). No check shows this, and none shows that the bytes at
    the two ends are read once.
  - File calls and `net_send` keep their device work outside the lock and on
    kernel memory (V5). A call whose effect is output checks its handle and
    buffer again in the round that delivers it. A call that has already
    changed the volume reports what it did.
  - Checked by the `user-copy` case, which makes pages absent, removes them,
    and changes their access between the rounds of each kind of call.
- **U8 — User faults are contained.** Every exception taken with CPL 3 in the
  saved frame either retries the page access or stops the thread. It adds the
  report to the first open port on its outward route, skipping the last port
  this thread received from successfully or with `Busy`. It stores the report
  and registers under `OBJECTS` in memory reserved at thread creation. The next
  level sees an outward move in the same hold. With no open port left, the
  kernel ends the process and writes the diagnostic outside the hold. The same
  exceptions from CPL 0 stay fatal, and a double fault is always fatal. Two kinds
  of page fault need no report. The first hold of the handler tells them from
  the others (`objects::page_fault`, ADR 0062).
  - The access is in a range that is changing, and the permissions after that change allow it.
    Then the thread waits for the end of this one change, on its own kernel stack
    and without a lock, and repeats the instruction. It never waits for a later change,
    because it knows a change by its number.
  - No change covers the page, and its record and its entry both allow the access. Then
    only the translation of this CPU was old, or the change is over already. The handler drops
    the translation of this page, and the thread repeats the instruction. Checked by the
    `smp-unmap` case, which counts one drop. No check shows that the drop reaches the CPU. The
    emulator drops the translation at the fault, so a missing `invlpg` would pass.

  Both need an error code with no other bits than present, write, user, and fetch. With any other
  one, or without the bit for the user, the kernel reports a real fault without
  comparing or changing page tables. Checked by the
  `smp-unmap` case with each bit, and with a reserved bit in an entry.

  An unhandled fault ends the whole process, because that thread could hold a
  lock of the program. Checked by the `fault-wait` case, and with a second thread
  of the same process by the `threads` case.
  If the CPU refuses the return to ring 3, a #GP, #NP, or #SS comes from CPL 0, at the
  address of the `iretq` that only this return uses. That also ends only the process. Its
  record has the address at which the thread would have gone on. The return to interrupted
  kernel code has another `iretq`, and a fault there is fatal. Checked by the `exceptions`
  case for a selector that does not exist, a segment that is not there, and an address that
  is not canonical, and in the kernel for the selector. The case also reads the record of twelve
  instructions that fault in different ways. Any other exception at the first `iretq` is
  fatal too, because it says nothing about the frame. The case checks that for a debug
  trap. No case has a page fault there.
- **U9 — A thread that has to stop unwinds.** The end of a process only marks
  its live threads and removes their fault reports before they can run. A
  marked thread leaves its interruptible wait and the call gives back what it
  holds: references, pins, heap memory, promised frames, and registrations. Such values may
  therefore live on the kernel stack while a call gives up the CPU. A thread
  finishes a marked mapping change before it stops if the target still lives.
  If the target has ended, the next hold returns `NotFound` and leaves the
  remaining mappings to the reaper (G4). The thread then stops at the return to user mode (S4). Its program never
  sees the result of the call. A `channel_call` whose request is queued takes its
  record back from the thread object on every way out. That returns the reserved
  slots, the memory for the reply, and a reply that was not delivered, and it
  leaves an abandoned entry for a reply that has not come. A thread that a wake for a word has
  chosen passes that wake on (W1). A thread that has closed a wait set has nothing to hand over,
  because the set is on the list of closed ones since the hold that closed it (O7).
  Releasing the last file or directory reference is the one cleanup that can
  park after a mark. It waits only for the disk turn, whose owner needs nothing
  from it. `smp-files` checks that handover. Checked by the `stop`
  case, which ends a program in every kind of wait, in each phase of a
  `channel_call`, and between the groups of each change, and compares frames,
  objects, handles, stacks, and heap memory with the start.
  - **A marked thread adds nothing.** Every hold that adds something for the caller looks for
    the mark first: a round at its start, `with_own_handles` for the other holds on the caller's
    table, `open` when filling its reserved slots, and `process::create`. The mark is set in the hold that ends the process, so no other
    look is needed (ADR 0062). A thread that has to clean up does not use `with_own_handles`.
    Checked by the `smp-holds` case, with a mark or an end directly before the hold.
- **U10 — Program images are untrusted, and the ramdisk is read-only.** The
  boot ramdisk is bootloader-owned memory (non-usable frames, never handed
  out), mapped supervisor-only in the kernel's half. The kernel records it
  once in `loader::init` and only ever reads it. Every byte of an image, and
  of every native program file in `/bin` (which is writable), is treated as
  hostile until `elf_check::validate` accepts it. Each spawn validates again.
  The native ELF policy rejects a malformed or second Axiom ABI note.
  Linux images use the separate Linux policy in the same parser.
- **U11 — Validation precedes mapping.** `process::create` allocates and maps
  nothing until the whole image passes validation: header, program header
  table, and every `PT_LOAD` segment against the window, the stack
  reservation, alignment, W^X, page-level overlap, the entry point, and the
  page budget. The version in its Axiom note is decided first (ADR 0044). An
  image without a note is version 1.0, and a version this kernel does not
  serve is `AbiMismatch`, with both versions on the console. One thread-local
  segment is allowed, except in a program of version 1.0. It maps nothing. Its
  flags, alignment, size, and place in the window are checked, and its bytes in
  the file must lie in one readable `PT_LOAD` (ADR 0059). A rejected image
  leaves every count unchanged, and a failure after validation releases what
  was created. Checked by the `elf-check` host tests and the `abi-version`,
  `elf-malformed`, and `process` cases. A creator using `process_create` supplies and
  validates the image itself. The process builder applies the same native ELF
  policy and byte limit before creating a native child. The kernel checks the
  ranges and rights of its mappings. For Linux, the checker validates load
  ranges at their final addresses and ties those ranges to the original bytes.
  If a Linux segment fails to map, the launcher ends the unpublished process.
- **U12 — Loaded segments keep W^X and zero-fill.**
  - Each segment and the stack is a memory object of its own, which only its
    mapping keeps alive. The most that mapping can ever allow is what it allows
    at the start.
  - Each page's kind comes from the validated segment permissions: R+X →
    code, R → read-only, R+W → data.
  - Only the segment's file-backed bytes are copied; the rest of each zeroed
    frame is the BSS.
  - No two segments share a page, and no segment touches the stack or its
    guard page.
  - The builder fills segments in private writable mappings and removes
    each one before mapping the segment in the child.
  - The `elf` and `delegate-spawn` cases compare the hardware-level access
    of every mapped segment page with the segment's permissions.

## Objects and processes

Established in M9 (ADR 0011). The `object-arena` host tests and the `process`
and `handles` QEMU cases check these rules.

- **O1 — Every held id owns a reference.** Each handle-table entry (kernel or
  process), a process's reference to its address space and to each created or
  live thread, a live thread's reference to its process, the reaper's reference to
  an ended process, a closed fault port, or a thread with handed-off work (O7), and each
  mapping of a memory object owns exactly one arena reference. Fault-port
  bindings and the links of stopped threads are identities without references. An unfinished
  mapping change also holds one reference to its target address space. A queued
  handle also owns one reference. A committed call owns a reference to its
  caller's endpoint and to each handle in an arrived reply. A move changes the holder of that same
  reference. An unmap or a
  protect that splits a mapping takes one more for each new part. Creating or
  duplicating a holder takes a reference, and closing or destroying it drops the
  reference. A process and its live threads hold each other. Every end of a
  process marks its threads, and a stopped thread holds nothing, so that circle
  always opens. The registry entry of a device names its object and its driver without a
  reference. A memory object of registers names the device object and the address space of
  the driver in the same way (D12). An interrupt object names its device object, and
  the entry of the registry names the interrupt objects of its device, both without a
  reference (D13). Each pin in the entry of a device owns one reference to its memory object, until the
  reset of the device is confirmed (D14). The reaper stops the device before the identity of its driver goes
  stale (O7). Only if the last handle ends the use of the device, or closes during a
  reset, the reference of that handle moves to the entry until the reset has ended
  (D11).
- **O2 — The last reference destroys; ids then go stale.** `Arena::release`
  returns the object when its count reaches zero and bumps the slot's
  generation, so every outstanding `ObjectId` fails with `Stale`. A slot whose
  generation would wrap is retired. The arena adds stable slabs of 256 slots
  up to 2,048 slots. Boot installs four slabs. A bitmap of slabs and one of
  slots select the lowest free place. Callers check room before waiting
  for user memory, and prepare all places for a batch in the ready hold
  before publication. The cap and allocation failure return `OutOfMemory`
  (`limits`, `mem-negative`).
- **O3 — The release hold detaches work.** Objects leave the arena under
  `OBJECTS`. Work that can wait or free unbounded backing runs outside this hold:
  - the reaper detaches an ended address space's memory from the arena object.
    A separate hold removes the root registration and returns its charge.
    The page tables go before the objects of the mappings. The last reference
    to the empty address space has no memory left to free.
  - a memory object frees its frames;
  - an open-file description or directory takes the disk turn and unpins its node (V3);
  - a destroyed legacy endpoint releases the handles in its queue.
    Losing a new endpoint's reader detaches a nonempty queue for release,
    even if other handles keep the endpoint alive (X2). An empty queue stays
    until the endpoint's last reference goes. A detached queue
    keeps its own backing and charge past release or reuse of the arena
    slot. The release hold detaches the endpoint and records queue backing.
    Each subsequent hold releases at most one carried reference (ADR 0070).

  A process is not destroyed this way. The reaper takes it apart in steps, and
  each step ends with at most one release outside the lock (O7). Its process
  record and handle slabs lie on the kernel heap. The reaper returns the
  slabs before settlement. Whoever drops the last reference frees the
  process record under the lock (A6). The thread object owns a heap record as well.
  A separate fault record of at most 264 bytes includes the live-ticket links.
  It goes back with the kernel stack slot, even when a handle keeps the thread
  object alive.

  A file call holds its own reference to the object it works on and releases
  it outside the lock. If the handle was closed meanwhile, that release
  destroys the object. The last release of a written description performs its
  last-close sync, even when the call holding the reference performs that release.

  A wait set whose last handle goes keeps the reference of that handle until its entries
  are out of the lists of their objects, at most 64 in each hold. The last of these holds
  takes the set out of the arena, and its memory is freed after it (W2).

  A device object holds nothing, so its end has no work outside the lock. If its last
  handle ends the use of the device, or goes during a reset, the reference of that
  handle moves to the registry entry, and the end of the reset drops it (D11).

  A pin of a device goes in a hold of its own, on the kernel thread. If its reference was the last one,
  the frames of the object are freed after that hold (D14).

  An interrupt object holds nothing either. The hold of `OBJECTS` that closes its handle masks its
  entry under `PCI`, if the device still runs for the same device object, and then takes the object out
  of the arena (D13).

  An insertion that finds no free slot destroys nothing under the lock either.
  `objects::insert_memory` takes the pages only once it has found a slot, and
  the caller keeps them outside the hold until then. A channel pair checks for
  two slots before it makes its queues. A new pair that gets no handle is dropped
  under the lock, which frees only the heap memory of its two empty queues (A6).
  A refused thread is dropped there too, with its record, and so is a refused process
  with the record of its thread and its handle table. That also frees only heap memory.
  The hooked cases (`user-copy`, `mem-objects`, and `mem-negative`) fail in a debug
  build if the pages of an object ever go while the lock is held.
- **O4. A process is reachable only through handles.** A process handle can
  be in the kernel table, a user table, or a native message if the process has
  started. The scheduler supplies the caller's process id to its live threads.
  Syscalls resolve handles only in the
  running process's own table ([DEVELOPMENT.md](DEVELOPMENT.md#non-negotiable-rules), rule 5).
  Outside a hold of `OBJECTS`, the references to a process are its handles, its
  live threads, and one of the reaper. The reaper takes it in the hold in
  which the process has ended and has no live thread. That is the stop of the last
  thread, or the end itself for a process that never ran. It keeps the reference until
  the process is settled and all that it dropped is gone. So the release
  of a handle finds in the same hold whether it was the last one. If it was, the
  process ends unless it is running with the flag to outlive its handles.
  A created process always ends with its last process handle.
- **O5 — Spawn is all or nothing.** Every resource `spawn` creates (the ring-0
  stack slot, address space, objects, and delegated references) is owned by
  the new process on success, or released on failure. The user `spawn` syscall
  reserves the parent's handle before it publishes the child. It fills the
  slot in the hold that starts the child. It cancels the reservation and
  releases the child on failure. `process_create` prepares a private handle table, process record, and
  address space outside the hold that publishes both handles. A refused call
  releases those resources without publishing either handle.
  `process_install` checks source handles, target state, and room for the whole
  batch before changing either table. It publishes all entries and the output
  in the same hold as these checks. A refused install leaves the entries in both tables and
  the output intact.
- **O6 — A process ends once.** `process::end` is the only way. It stores the
  first result, marks the live threads and the address space, and wakes its page
  and change waiters. It removes stopped threads from fault ports and their
  tickets become void in that hold. Ports received by the ending process count
  as closed immediately. It allocates nothing, so it works with every table
  full. Address space calls see the mark at once. Peers of its channels see the end after
  the last thread has stopped, and `wait`, `object_wait`, and a wait set when
  the process is settled (O7). `process_exit_info` reports `Busy` until that
  same hold. `process::ended` and `process::is_settled` are the one place that
  decides this. An ended process gets no thread, and none of its threads can start:
  `process::create_thread` and `process::start_thread` look at its state, because nothing would
  stop such a thread. An install into the process also needs it to be created.
  The first start and a competing install serialize under `OBJECTS`. Checked by
  the `delegate-negative` case. A send before the last thread has
  stopped is a send to a process that is about to end. It succeeds, and the message is dropped
  with the queue. The first reason to stop stays with each thread. `process::end` also stops the created threads. A process whose last
  live thread leaves with `thread_exit` ends as if by `exit` with code 0.
- **O7 — The reaper cleans up on the kernel thread.** It takes stopped threads
  off their processes, and takes a process apart when its last thread has stopped
  (`objects::reaper`). A process without a live thread starts there at once. Handles
  to the process change nothing about this.
  - When the reaper takes ownership of an ended process it marks that process's
    fault ports and queues them for reaping. Then the devices that the process
    drives are stopped, one in each step (D11). Then one hold withdraws the rights of all new channel ends,
    closes the wait sets of the process, and wakes nobody. The first walk
    takes each native pair once and subtracts each end's counts. The second
    closes the wait sets under `OBJECTS`. The third releases the pairs in
    index order. A mark in the stable pair control records its held ticket,
    and the frozen table keeps every pair alive. Each walk visits at most 256
    slots or 1,024 records for distinct objects. The later scans
    visit at most 256 slots each. Then the sets give up their
    entries, at most 64 in each step. Then each step tells those who watch one end and
    closes its handle. If the handle had `READ`, the same step empties the queue, and no
    other handle to that end can take it before (X2). Then the other handles close, one in each step,
    and the claim to the console goes with the last one that can read it. Then the
    reaper returns the handle backing one slab per hold, detaches the mappings
    and page tables, and releases the process's reference
    to the address space. It frees the memory outside `OBJECTS`. The address space
    stays empty with its limits if a handle or a change holds it. If the process served
    foreign children, it waits off the reaper queue until its last foreign child settles
    and re-enqueues it. Then the process
    is settled, and those who wait for it wake.
  - A settled process keeps its exit record, label, name, and whether its first thread started.
    It is gone when no handle is left and every process that it dropped is gone.
  - The ended processes get one step each in turn. The place of each walk is in
    the process. A disk step blocks its job while other jobs advance.
  - Whoever gives it work on another CPU publishes it before checking whether
    to nudge the boot CPU (I4). An idle reaper reads only the published hints and
    device deadlines. Each queue clears its hint in the same hold that removes
    its last entry. The scheduler publishes a stopped slot after its last CPU
    claim goes away (S4, ADR 0070).
  - It releases at most one reference in each step. It allocates nothing and
    needs no free slot of any table. Its ready and disk lists use one link in
    each process or handed-off thread object.
  - A `close` takes the closed wait sets apart up to its own one. Each later one has a
    `close` of its own, or the reaper takes it if that thread has to stop.
  - The reaper takes one step at a time and rotates among closed wait sets,
    closed fault ports, stopped threads, ready jobs, granted disk work, and
    stack reclamation. It skips empty
    queues and remembers the next queue across ticks. A process waits before
    closing its handles and before settling until its queued wait sets finish
    closing. One fault-port step moves at most 16 stopped threads of one
    native process or ends one foreign process with reason 5, and puts the port
    at the tail. A later step signals closed when the
    port has no reports or foreign processes and releases the reaper's reference.
  - It looks at the tick between two steps, and lets user threads run after each
    tick. These steps can take longer than a tick: the last close of a file that
    has to be written, and the release of an address space's pages or of a large memory
    object, which frees every page.
  - No handle of a process closes, and no right is withdrawn, before its last thread
    has stopped, and the end closes none of its sets before that (ADR 0046, ADR 0063). Whoever
    looks at a channel after the one hold, or starts to wait there, sees the loss at once.
  - A `close` of the last handle to a process returns when that process is gone,
    with each process whose last handle went with it. Then their slots, objects,
    frames, pins, and channel ends are free. A failed `spawn` waits in the same
    way. Two objects can go later: a device that is being reset (D11), and a closed
    fault port that still has reports to move outward. The reaper keeps its own
    reference to that port.
  - A process that another one dropped has a link to it. This includes one whose last
    handle was in a queue that a teardown discards. The links form a tree,
    because the kernel makes none that would close a circle. A closer that ends
    during its wait leaves the link, and the reaper goes on. A process with a handle
    has no link of its own. Settled processes can stay in the chain, so the
    walk follows that chain and visits at most the installed arena limit of
    2,048 objects.
  - After these steps, each turn gives every device that is due one short step of its
    withdrawal (D12) or its reset (D10). After a confirmed reset its pins go in the same turn, one
    reference in each hold, until the tick count has changed (D14). A reset waiting for a
    device yields between steps. Waiting for the reaper's disk grant leaves
    other jobs and device work ready to run.
  - Checked by the `delegate-end`, `last-close`, `stop`, and `tickets` cases, beside a device
    by `udev-reset`, as the driver of one by `udev-stop`, and with wait sets by `waitset`.
  - The `linux-probe` case checks that the service can end a guest and
    observe settlement after launcher loss, worker error or a call deadline.
    Service death with a live guest ticket ends the guest with reason 5.
    The supervisor compares resource counts after both native programs
    settle and between consecutive guests served by one live pair.
    The `linux-applets` and `linux-startup` cases perform the same resource
    check after every fresh guest.
- **O8. A thread takes a slot until it has stopped, and an object while it is
  named.** At most 1,024 user threads exist system-wide, and up to 256 in one
  process (`KERNEL_STACK_SLOTS`, `PROCESS_THREADS`). Created and live ones
  count, and those that the reaper has not reached. Each process stores its
  members and their preallocated call-cleanup slots in 16-member chunks; every
  indexed lookup checks the thread's `ObjectId` (carried alongside
  `CallerIdentity::member_index`), `handles_changed` skips `Block::Word`
  waiters directly inside `SCHEDULER`, and `process::end`, `handles_changed`,
  `ports::publish`, and `calls::revoke` walk members in 16-slot batches.
  - A thread is created, live, or stopped, and never goes back. `thread_start`
    changes the state in the hold that has checked it, so one of two callers
    starts the thread and the other gets `AlreadyExists`.
  - `thread_create` takes a slot, an object, a place in the process, and a handle
    in one hold, or it takes nothing. A created thread is not in the scheduler.
    The release of its last handle stops it, because nobody can start it any more.
    The last handle to a live thread changes nothing. A thread carries the
    address limits of its process, so `thread_start` still checks its record
    before looking at the state of a thread whose process is gone. The first
    start moves the process to running in the same hold.
  - One hold gives back the slot and the place of a stopped thread, stores its
    exit record in the object, and wakes everyone who waits for it. From then on
    only handles keep the object, so 200 threads in turn that nobody names need no
    more than one slot and one object.
  - The first thread has no special role. It can leave while others go on, and it
    can be waited for through a handle of `thread_self`.
  - A handle to a thread has no `TRANSFER`. It stays in the table that created
    or copied it. No message and no grant carries it. No call ends one native thread of a process from
    outside. A serving process ends a stopped foreign thread with `fault_answer` action 3,
    and ending the last live foreign thread ends its process with reason 1 and code 0 in
    the same hold.
  - Checked by the `threads`, `threads-negative`, `delegate-negative`, `tickets`, and
    `tickets-negative` cases.

## Root job accounting

[ADR 0067](adr/0067-root-job-accounting.md) describes the current scope.

- **J1. The job tree observes ownership.** The root job sits inline on
  `ObjectArena` (depth 1) with child `Object::Job` records up to depth 8.
  Each child job charges its arena slot, boxed record, and 32-byte `IpcNode`
  to its parent, retains itself while it has live processes, child jobs, or
  nonzero `own_bytes`, and frees empty unreferenced ancestors upward in a
  bounded iterative loop under `OBJECTS`. Every live arena slot and each
  boxed process, thread, and wait-set record contributes its layout size
  once. A process also contributes the control with its lock, table header,
  membership and reference counts, its initial 16-member thread and call-cleanup
  chunk, and any growth chunks charged to its job until the process is gone. The
  kernel pays for free and retired arena slots, vacant scheduler slab slots,
  and the installed heap backing of the root registry. The ledger also counts the
  kernel stack, scheduler slot, and fault record of each
  thread while it owns them. Each memory object contributes its supplied
  frames and frame-list capacity once, including private program backing.
  Each address space contributes its stable control, private page tables
  and allocated range records. An ELF file read contributes its temporary
  buffer. Device registers and virtual reservations contribute no data frames. The ledger
  counts handle slabs, their directory and the withdrawal index. It counts
  each channel's fixed queue backing through detachment and deallocation.
  A native pair retains its control and both fixed rings until both ends
  retire. Detached contents drain outside the pair guard.
  The root IPC counter and each non-root job's `IpcNode` chain add the rounded
  capacity of each native payload and reply buffer and the layouts of lazy ID
  tables and call records using atomic `fetch_add`/`fetch_sub` without taking
  `OBJECTS`. Because ancestor counters update one level at a time, `job_info`
  may transiently read a child's IPC usage slightly above its parent's while a
  charge or refund is in flight. `IpcPayer::drop` frees `IpcNode` chains
  iteratively; at most one chain per active in-flight payload can briefly outlive
  a freed job (`<= 1,792` bytes across CPUs, 0 at quiet recount checkpoints).
  Each wait set contributes its record and full prepaid slot and timer
  backing. Each device pin contributes its pinned bytes to the requesting
  process's job. Every process carries its `JobId` (inherited on `spawn` and
  `process_create`), counts up ancestors from `publish` to `process::end`, and
  keeps its job alive until `reaper::release_settled` frees `PROCESS_BYTES`.
  Every object, page table, range, handle slab, member chunk, thread resource,
  channel, and IPC allocation charges its ADR 0048/0072 job (local IPC reads
  immutable `Pair` and locked `ProcessLocal`, cloning no `Arc` at depth 1).
  The debug recount checks every job's `own_bytes`, subtree totals,
  `child_jobs`, live `processes`, and IPC usage.
- **J2. The charge follows the resource.** Draft processes, staged roots
  with their initial table frames, kernel stacks, and
  memory objects with their frame promises stay reserved under `OBJECTS`
  until publication. A loader reserves its file buffer before reading and
  commits it when the read succeeds. The kernel reserves slab backing
  and root-registry growth before allocation. When the root registry grows,
  the replaced table's charge returns only after its memory is back in the
  heap; a racing or failed growth cancels its reservation after freeing any
  unused allocation. An occupied or reserved slot moves its charge to
  its owner, then returns it to the kernel on release or cancellation.
  Scheduler slabs follow the same rule: the kernel reserves a slab under
  `OBJECTS`, initializes it in place on the heap outside `SCHEDULER`, commits
  it to the vacant scheduler bucket on publication, moves one slot's charge to
  a thread at creation, and returns it to the vacant bucket when the thread is
  forgotten. A detached box returns its charge after
  deallocation. A thread that has
  stopped can return its stack and saved state after the scheduler finds it
  unclaimed. A handle that retains a terminal object retains the charge for
  its slot and boxed record. Handle backing belongs to the table's job
  and its charge ends when each allocation is returned to the heap.
  A wait set reserves its record and full prepaid slot and timer capacity at
  creation and keeps that charge while closed and draining in steps, until
  deallocation returns the backing to the heap. A device pin reserves and
  commits its pinned bytes at pin time, keeps that charge across stop, handle
  close, driver exit, and failed resets, and returns it when the pin is
  removed after a confirmed reset and its fence.
  `Backing` under `MEMORY` counts installed heap extents once as physical
  backing of the root, outside the object arena's logical job totals.
  `recount_frames` walks their mappings and checks the allocator's extent.
  The same lock serializes preparation, rollback and publication.
- **J3. Counting leaves admission unchanged.** The existing capacity and
  error checks still decide each call. The `jobs-root`, `limits`, `stop`,
  `mem-objects`, `mem-negative`, `delegate-spawn`, `waitset`, `udev-reset`,
  and `udev-stop` tests compare the ledger against live records, closed wait
  sets, device pins, and arena reservations at controlled points.
- **J4. Memory charges stay with the backing.** Handles, mappings and pins
  retain the creation job's memory object. They never duplicate its payload
  charge. Each pin charges its pinned bytes separately to the pinned counter,
  including when the same pages are pinned more than once. A mapping change reserves the cost of each new table frame and
  the full replacement range-record allocation before acquiring that backing,
  refunding any replaced range buffer only after the heap can reuse it. The target
  keeps them across every hold and after unmap until the allocator can reuse
  them. Reclamation returns the charge only after the corresponding group
  of frames or heap allocation is free.

## Memory objects and address spaces

ADR 0045 defines these rules. The `mapping-table` host tests and the
`mem-objects`, `mem-negative`, and `mem-program` QEMU cases check them.

- **G1 — A memory object owns its frames until the last reference goes.** Its
  size never changes, and it has all its frames from the start. Only an object of
  registers has none (D12). Each handle and
  each mapping holds one reference (O1), so a mapping outlives the handle that
  made it, and a mapping of one page keeps the whole object. So does a pin of one page for a
  device (D14). A queued grant
  holds a reference too. Each process needs the object rights for the maximum
  permissions of its mapping, even when its initial permissions are lower.
- **G2 — An object takes only frames that it was promised.** `memory_create`
  promises all of them in one step or fails with `OutOfMemory`. The kernel then
  takes and clears 64 at a time and gives up the CPU between two groups. No other
  allocation can take a promised frame. Object promises and heap growth leave
  1,024 unpromised frames. Ordinary page-table allocation and table promises
  also leave the last 260 frames for kernel DMA work. Table promises are
  subtracted from available frames before range-table growth runs so heap
  growth cannot take frames promised to page tables. A native address space
  needs at most 515 private tables for its 1 GiB window; a wide address space
  has no fixed per-space table cap beyond grantable frames and job charge. Both frames and list backing must
  fit before any cleared page becomes visible. An object that
  goes gives back 4,096 frames in each hold of `MEMORY`. Its list goes before its frames
  stop to count.
- **G3 — Each address is free, reserved, or in one mapping.** `MappingTable`
  holds the ranges of one address space, 1,024 at most (a temporary cap until
  job quotas replace it), in order and without
  overlap. Every range lies inside the limits of the address space, which the
  operation that adds it checks. It never merges two ranges. The kernel chooses
  the lowest free range that is long enough, and never one that is reserved or
  changing. A change makes room for the ranges it adds before it begins, so a
  change that adds none, such as the unmap of whole ranges, needs no heap memory.
  A protect splits the mappings at its two ends before it begins, so another call
  cannot take that room while the protect is unfinished. `address_space_self`
  gives a program a handle with `READ` and `WRITE` alone. A creator can also
  pass the transferable address-space handle from `process_create` to the
  program that owns the space.
- **G4 — A mapping changes in steps, and a refused change has no effect.**
  - The kernel checks and marks the range while holding `OBJECTS` and the
    target space. The mark has a number and the permissions after the change,
    which are none for an unmap. A walk over a memory object's mappings
    takes one space at a time.
  - Map and protect count exact missing tables against available grantable
    frames before taking range records, counting missing subtrees in constant
    time and pausing after at most 1,024 inspected parent slots so no hold
    exceeds its instruction bound. If the count exceeds grantable frames, the
    call stops and returns `OutOfMemory` with no effect. Once counting finishes,
    the kernel promises the exact table frames and reserves their charge before
    marking the range; any failure during marking cancels both immediately.
    Small builds (at most 16 tables and 256 counted slots) install in the same
    hold. Larger builds install at most 32 tables and inspect at most 1,024
    slots per hold, taking only from the change's promised budget and
    committing each installed group's charge inside the same object hold.
    No count above the reserve is ever built. If the target ends between
    groups or a concurrent map installs a shared parent, the remaining promise
    and charge reservation are cancelled cleanly.
  - It changes at most 512 page-table entries in each hold and discards affected
    translations on the local CPU. After the last changed group of a removal
    pass, it asks every peer that has or is loading the target root to discard
    its translations. It asks once, even across gaps. A pass that changed
    nothing sends no request.
  - A protect never goes above the maximum of a mapping, and never makes a page
    writable and executable. It passes over the range up to two times. The first
    pass takes the lost access away and makes every CPU forget the old
    translations. The second one prepares pages that become executable
    (`arch::synchronize_code`) and gives the new access. A pass with nothing to
    do is left out. So no page of the range is executable while another one can
    still be written through it. The record
    shows the old permissions until the whole range has the new ones.
  - Unmap and the removal pass of protect skip ranges without leaf entries.
    Each removal group ends at the last contiguous page it changes. Unmap gives
    back its objects only after all entries are gone and every reply has arrived.
    The last step removes the mark and wakes the calls that wait for the range. If the
    program cannot read the range any more, it also ends the waits for the words in
    it (W1).
  - Until then, every other call that touches the range waits (U7), and so does a
    page fault whose access is allowed after the change (U8).
  - The change retains the address space object, which keeps the control
    charged across pauses. It reacquires the space lock for each group.
    The table holds its reserves and
    mapping references, except for a reference an unmap already took out. The
    changer releases that reference itself. Every hold checks the target state. If
    the target ends, the changer confirms any entries it already removed and
    teardown frees what remains. If only the caller ends, the changer finishes
    and then stops (U9).
  - Checked by the `stop`, `fault-wait`, `delegate-end`, and `smp-unmap` cases.
- **G5. Page tables stay until the address space is torn down.** Unmap and
  protect keep empty tables charged until teardown, bounded by grantable
  frames and job charge. The charge excludes the shared kernel tables. Teardown frees private tables
  from the leaves to the root in bounded groups of at most 32 tables and
  2,048 inspected parent slots, returning each group's charge after its
  frames are free, and checks the count of tables it detached against the
  charge. An empty address-space object can outlive its page tables and
  pays for the control until its last reference is released.
- **G6 — The cache mode belongs to the object.** An object of RAM has the normal mode,
  and one of registers is uncached (D12).
  `memory_create` refuses any flag, which covers the reserved modes too.
- **G7 — The heap of a program gives back what is free.** A segment with nothing in
  use goes back at once, except one spare that is not larger than the next growth.
  An allocation that fails leaves the heap usable, and if it was the first one, it
  leaves no handle behind. The heap uses no memory of a segment after its unmap.
  One mutex guards it, also across the calls that map and unmap a segment. A
  contender parks on the mutex's private atomic word. Checked by the `program-heap`
  host tests and the `mem-program` case, in which four threads share the heap.
- **G8 — The stack of a thread outlives the thread.** The runtime maps one range for
  each thread that it starts: a page without memory, the stack, and the block with
  its thread-local variables. Only three places in the runtime unmap it. Spawn
  does so after a failed start. Join and detached cleanup do so after the kernel
  confirms the thread stopped, the closure returned, and the worker released
  its reference to the result. So no thread runs on the range, and no value on
  its stack is still in use. In every other case the range stays until the
  process ends. A later spawn, join, or handle drop collects stopped detached
  entries. The last owner of a result destroys it in place outside the list
  lock. One rule is left to the program because the pinned compiler does not
  check it. No `async` block holds a reference to a thread-local variable
  across an `await`. Checked by `thread-program` and `futex`. The
  `thread-block` host tests and `tls` check the layout of the block.

## Scheduling

Established in M10 (ADR 0012). The `sched` and `input` QEMU cases check these
rules.

- **S1 — Only ring 3 is preempted.** Each CPU's timer switches threads only when the
  frame it interrupted is at CPL 3. Kernel code, including every syscall and
  the kernel thread's tasks, runs until it gives up the CPU itself.
- **S2 — Nothing gives up the CPU holding a lock.** Threads switch only in `yield`,
  `sleep`, a syscall that waits for an event or for an absent page, a wait for a
  file or disk turn (including object destruction), a syscall between
  two groups of the pages it clears, maps, protects, or unmaps (G2, G4), a page fault
  that waits for a change (U8), the stop of a thread at its return to user mode (S4),
  timer preemption of ring 3, and the kernel thread's idle step or kernel waits. None
  of these holds a spin lock; the scheduler's own lock is released before the switch
  saves or loads anything (I7), and switches run with interrupts disabled. The last step
  of a switch takes it once more, on the next thread or the secondary's idle
  stack. In a debug build a park, a switch, and the
  return to user mode panic if this CPU holds a lock (A6). An access confirmation
  waits with no lock and with interrupts enabled. A debug kernel checks both
  conditions. The wait answers incoming requests and keeps retrying outstanding
  peers at each local tick. After 1,000 ticks, and every 6,000 ticks afterward,
  the wait tries the console lock once per tick until it can report the pending
  peer. Checked by `smp-lock` and `smp-unmap`.
  A resumed syscall performs only its own work. All work for a stopped thread or
  an ended process runs in the reaper, on the kernel thread (O7).
- **S3 — The kernel thread always gets a turn.** It is ready whenever it is
  not running, so every round-robin cycle of the boot CPU reaches it: the boot
  CPU returns to it after at most one tick (10 ms) or one turn per live slot,
  whichever comes first, or whenever a stopped thread awaits reaping. It runs user
  threads only from its idle step and kernel waits. The reaper runs after user
  threads in the idle step and in waits for a process or the reaper. When an
  executor wake ends the idle step, the kernel thread gives ready user threads
  and the reaper one turn before polling the executor again. A kernel
  wait for the disk, console, or a peer gives user threads and devices a turn.
  It also advances ready reaper steps, including a granted disk close, unless
  a reaper or device step already owns the outer call. Device withdrawal polls pending tickets
  between steps. The shell is never polled from its own wait.
  The reaper gives user threads the CPU again
  after the step in which a tick has come. O7 names the steps that can take longer.
- **S4 — A thread stops in one place, and never frees its own stack.** Whatever
  ends a thread only sets its mark, and an atomic copy of it that the thread reads without
  a lock. A mark interrupts the CPU that claims the thread, or acts as a wake if none does.
  A thread parked for the cleanup turn stays parked until handover. `scheduler::stop_if_marked` runs with
  interrupts masked before each entry to user mode: the first one, and the return from
  every system call, fault, and interrupt. The CPU restores its I/O port permissions
  before it looks for the mark and for a foreign stop request. From a final look that
  finds neither through `iretq`, it takes no lock, confirms no other CPU's request,
  and leaves interrupts masked. A mark that comes later finds
  the thread in user mode, or on its way there with an interrupt pending. With a mark,
  the thread stores its exit record in its
  slot, becomes `Stopped`, and switches away for good without saving its vector
  state. It holds nothing but its stack by then (U9). The reaper frees the slot
  and the stack from the kernel thread (O7).
  A CPU claims the thread that it switches to in the hold that chooses it. It drops the
  claim in the last step of the switch away from that thread, on the next stack. Until
  then no other CPU takes the thread, and the reaper does not see it. A wake, a mark, or a
  byte that comes meanwhile finds it claimed, and the last step looks at the whole
  condition of the wait again. Checked by the `smp-ipc` case at each point, and by a model
  in the host tests of `cpu-state`. The `exceptions` case sets a mark directly before the
  last look: after a system call, a tick, and each kind of device interrupt, and in a
  thread that has not run yet. `fault-wait` covers a page fault that waited.
  - The scheduler writes the user slot's process, thread, address space, root,
    label and ABI before the slot can run. The record is immutable until the
    slot is unclaimed and reaped. A running CPU copies only its claimed slot's
    identity without the scheduler lock. The live thread holds its process,
    which holds its address space. The syscall still checks handles and
    mutable object state under `OBJECTS`. The `smp` case checks simultaneous
    callers of different ABI versions, slot reuse, and an end at syscall entry.
  - `fault_stop` publishes its request and reads the scheduler claim in one object hold.
    A claiming peer confirms with the caller outside both locks. A thread that changes CPUs
    still takes the final look on the CPU that returns it to user mode.
  - A report satisfies the requests that preceded its creation and carries flag 4.
    Requesting a stop while a report stands at the port leaves that report and its
    ticket intact. Resuming the thread makes it report again before the next user
    instruction. A successful request promises a new report or no user instruction
    before one. The second hold checks the original port and thread for closure or end.
  - In the single-thread Linux service, the worker owns the delivered ticket.
    The leader requests stops on the verified port and replies to each caller.
    Both update one lifecycle under a lock and perform effects outside it.
    The leader sends earlier notices before advancing a control event and
    honors a release after sending that caller's held reply.
    The worker dispatches a held event only after all callers release or cancel.
    Worker loss, a void ticket or guest settlement fails or revokes every
    remaining hold. The native exit reason confirms a staged guest exit even
    if settlement arrives before the answer result.
- **S5 — A process is taken apart after its threads have stopped.** The end of a
  process marks them, also when its last handle goes. The address space and the handles go only when no
  thread is left, so CR3 never points at a destroyed
  address space. The kernel looks at the published roots of every CPU before it frees the page
  tables (P7). Checked by the `sched` case (kills of a runnable spinner and
  of a blocked sleeper return every count to baseline) and by the `stop` case.
  The thread claim supplies a borrow of both controls for one kernel round.
  The live thread retains the process, and the process retains the space.
- **S6 — A wait registers in a hold and parks outside it.**
  A thread waits in the loop of `objects::wait` or in the file-turn queue (V5).
  - A round runs in one hold of `OBJECTS`. It removes the thread's earlier
    registrations. Then it checks the mark, the handles, whether the call can
    finish, and the deadline, in this order. If the call has to wait, the same
    hold registers the thread at each object that can end the wait. Every way out
    removes the registrations.
  - A fault wait registers at the stopped thread in the same hold that joins
    the port. Delivery links the report into that port's ticket tree without
    allocating. The tree uses full thread identities and takes at most 55 node
    visits per lookup. Resume, pass, unbind, and end remove the ticket before
    moving or freeing the record. A valid resume wakes the thread. A pass or
    unbind can move the report while the thread stays asleep.
  - A stop request wakes a foreign thread waiting for its page fault's mapping change.
    The handler checks for the request in the hold that can register or renew the wait.
    It returns to make the requested report before retrying the faulting instruction.
  - A copy that waits with a ticket registers at the stopped thread and at
    both address spaces. It wakes when that ticket is answered or withdrawn,
    either address space changes, or the receiver closes. The next round starts
    with the handle check and resolves the ticket again. A refusal from a
    space where it did not ask for a page also wakes the copy to retry.
  - A registration names an object and not a handle, so it goes away even if the
    handle was closed meanwhile. A page or an unfinished change is waited for at
    its own address space. Ending a process wakes those who wait at its address
    space. A process or address space that is gone has no registrations.
  - The thread parks without a lock (`Block`). It goes on if it was woken, if it
    is marked, or if the condition of its `Block` holds: input is there, the source of an
    interrupt has counted more messages than the thread has seen, a source of its wait set has
    its bit set, or the tick has come. The hold that chooses the next thread looks at all of them first, and
    the thread goes on without a switch if one is true. So an event between the check and
    the park is kept. The scheduler looks at them again in the last step of the switch, and
    whenever it chooses a thread.
  - A native Pair registration clears only the claimed slot's atomic wake bit
    in the hold that checks readiness and links the waiter. The owner orders
    that clear against publication. Scheduler validates the full generation
    before setting the bit and decides both park and promotion under its lock.
    Slot retirement clears the bit before reuse. The bit carries no payload.
  - In tests with CPU placement, readiness for a placed thread nudges its assigned
    CPU only when that CPU is idle. The wake leaves the idle bit set because the
    work is for that CPU. The last step of a switch applies the same rule to a
    thread made runnable while the old CPU still held its claim.
  - The cleanup park for the disk turn ends when this thread becomes its owner.
    Other wakes and marks leave it parked. The kernel thread can wait for the
    disk turn, running user threads and checking the owner without taking `OBJECTS`.
    Between idle looks the kernel thread gives the reaper a turn. The
    shell and reaper have distinct positions in the disk FIFO.
  - The deadline of `channel_call`, `object_wait`, `thread_wait`,
    `device_wait`, `interrupt_wait`, `atomic_wait`, and `wait_set_wait` is a time of the monotonic clock in nanoseconds.
    The call rounds it up to a tick once, before its first round, and later rounds use that
    tick. So no wait ends before its deadline by the clock, and a repeated call
    ends when the first one would have. It has passed when the clock is at or above
    it. All ones never passes and is not rounded. `sleep` and `wait_any` count
    ticks from their start (ADR 0061).
  - A wake says only that something changed. The next round decides. The one
    exception is a wait for a word, whose wake chooses the thread (W1). So a wake
    does not end `sleep`, and `wait_any` with a network device looks at the
    device each tick without a deadline of its own. A wait set that watches it does the
    same. One with timers parks its threads until the first of them at the latest (W3).
  - `wait_set_wait` can end a round with entries left to look at. Its thread then goes on
    in another hold without a park, also after the deadline (W4).
  - After a wait for a page, a passed deadline ends the call, even if the wake
    came in time, because the wake does not say which page arrived. The round
    after the wait checks the handles and buffers before that (U7).
  - `channel_call` waits a second time once its request is queued. That round
    looks only at the record of the call and its deadline, and registers at the
    peer of the endpoint. The reply wakes the thread itself. A reply that has
    arrived is delivered whenever its pages are present, also after the
    deadline. The deadline then ends only a wait for an absent page.
  - Checked by the `sched` case (a sleeper beside a spinner), the `input`
    case (0 switch-ins over 20 quiet ticks), the `ipc` case (0 over 10), and the
    `stop` case (registrations, early wakes, and events just before the park).
    `waitset` does the same for sets, and counts the rounds of a thread that has nothing to do.
    `udev-set` does it for sets with interrupts, and `smp-ipc` for a message in the last step of the switch.
    The `msg-call` case checks the delivery after the deadline, and `udev-reset` the
    wait for a device with two threads, a close, and a kill. `udev-blk` sends a message
    just before the park of `interrupt_wait`, and ends that wait by a stop, a close, and the end
    of the driver. `msg-call`, `msg`, `threads`, `udev-reset`, and `futex` give their call every
    kind of deadline.
- **S7 — Bounded structures.** User thread slots live in nonmoving heap slabs
  of 16 slots indexed through a fixed directory (one boot slab of 16 slots,
  growing up to 64 slabs for 1,024 user slots, each with a 528-byte save area).
  Programs can hold up to 1,024 live user threads (`KERNEL_STACK_SLOTS = 1,024`,
  at most 256 per process). Each slot carries a `ThreadPlace` (`u64`
  packing a 16-bit index and a 48-bit generation starting at 1). Slots never
  retire; at 10,000 thread starts per second on one slot, the 48-bit generation
  takes 892 years to exhaust. The kernel thread has a dedicated static slot,
  and the data and claims of 8 CPUs live in fixed arrays. No wake, stop,
  interrupt, or switch allocates. Four intrusive queues (`runnable`, `timed`,
  `polled`, `stopped`) replace full-table scans: newly ready and yielding
  threads append to `runnable`, `choose` walks `polled` only when `POLLED_EPOCH`
  (raised with Release after every console input or interrupt source state store
  and loaded with Acquire before the walk) changed or a polled deadline expired,
  and walks `timed` only when its earliest deadline expired. Each hold of
  `promote_ready_waiters` promotes at most 64 waiters; when capped, it leaves
  the seen epoch and earliest deadline unadvanced so the next switch resumes
  without a new signal or tick. An expired deadline
  of a waiter that a CPU still leaves asks for no further walk. A ready waiter
  still claimed during a walk is promoted by `switch::finish`; a promoted waiter
  whose condition another consumer cleared returns to its blocked queue with its
  deadline intact. The boot CPU returns to the kernel thread after at most one
  turn per live slot, on any tick change, when `runnable` is empty, or when a
  stopped thread awaits reaping. Each secondary
  has an idle stack and a current place distinct from all threads and from the
  disk turn's no-owner value, saving its idle stack pointer in its CPU block.
  `WaitList` holds the waiters of address-space pages and words, memory-object
  words, processes, threads, fault ports, devices, interrupts, channels, wait sets, open
  files, and the shared disk turn through prepaid per-slot `WaitLink` nodes
  (plus separate shell and reaper links for the disk turn) guarded strictly by each
  list's owning lock (never `SCHEDULER`); a thread withdraws every link under
  its owner's lock before reusing it or stopping, destroyed objects drain their
  lists under their own locks before freeing storage, and wakes drain in fixed
  16-place batches and compare exact `ThreadPlace` generations (`wake_all_many`
  deduplicates wakes across multi-list drains with a 128-byte slot bitmap, and
  disk turn handover batches marked waiters in 16-place groups). `wait_set::add`
  releases `Pair` before waking `WaitSet::waiters` while holding `OBJECTS`. Word wakes and
  mapping ends walk the FIFO `WaitList` in bounded parts (at most 64 nodes per
  hold) with no slot array on the stack, parking a prepaid marker node
  (`wait_links[0]` for user threads, `KernelSlot::walk_cursor` for the kernel
  thread) between holds; foreign walks, drains, counts, and `is_empty` skip
  markers, while `Drop` requires no markers to remain.
  Live threads of a process are visited in 16-member batches from its growable
  chunk table (up to 256 members). Processes are no longer capped at 32
  unsettled places: live and unsettled processes with address spaces are bounded
  by the 128-root registry (`MAX_ADDRESS_SPACES = 128`), user threads by
  `KERNEL_STACK_SLOTS = 1,024`, and settled processes kept alive by handles by
  the 2,048-object arena (`OBJECT_LIMIT = 2,048`). The `delegate-negative` case
  checks both `process_create` and `spawn` against the 128-root limit.
- **W1. A word wait compares and registers under Space for private words and
  under `OBJECTS` for shared words. A wake chooses from the registrations
  present in its first hold, in bounded parts.** (`objects::word`, `syscall::atomic`)
  - The hold that finds the expected value in the word registers the thread. So a
    program that stores and then calls `atomic_wake` finds the thread, or the thread
    finds the store. A wake that finds nobody leaves nothing behind.
  - A wait has one key: the address space and the address if it is private, and
    otherwise the memory object and the place in it. A wake meets exactly the waits
    with its own key. A private wake looks at no mapping. Any other wake needs write
    access. Neither needs the page. A register of a device is no word: every wait and
    every wake through the object refuses one. A private wake finds nobody there.
  - A private record lives in the claimed slot and its link belongs to Space.
    A shared record lives in the thread object and has links at both its Space
    and memory object. An unmap can release the memory object before ending
    the registration. Process admission precedes the Space hold.
  - The hold that ends a wait takes the thread out of the sets and notes the reason in the
    record. The next round returns that reason before it looks at anything else. So a
    thread takes one wake at most, and the number that `atomic_wake` returns is exact.
  - The list owner assigns each registration a monotonic order. A wake or mapping
    end fixes that order on hold 1 and walks at most 64 nodes per hold, parking
    a marker before the next node between holds. Foreign walks, counts, and
    `is_empty` skip markers; drains unlink markers with waiters so resumed walks
    stop without touching freed memory; a marked waker removes its marker and
    returns `Ended`.
  - A wake never chooses a marked thread; a chosen thread that finds a mark
    passes the wake on in bounded parts after withdrawing its registration.
  - An unmap, withdrawal, or protect that removes `READ` ends waits in the range
    in bounded parts while the range stays `Changing`, finishing in the last hold.
    Process end marks its private waiters, and each withdraws before stopping.
  - The deadline ends the wait too, if no wake has chosen the thread before. No other event
    wakes these threads: not a page that arrives, a change of another
    range, or a handle that goes (S6).
  - Checked by the `futex` case.
- **W2. An entry of a wait set exists only as long as its handle.** (`objects::wait_set`,
  the crate `wait-set`)
  - A timer is the other form of an entry. It names no handle and no object, and goes with
    a remove or with its set. No change makes one form of the other.
  - Any other entry names a handle of the process that made the set, and the object
    behind it. It has no reference. The hold that takes the handle out of the table removes
    the entry (`objects::take_handle`): a `close`, a move in a message, reply, or install, and the teardown.
    This also holds in a set that is closed and not empty yet. So the object outlives every
    entry, and a new handle in the same slot has no entry.
  - A set belongs to its process. Its handle has no `TRANSFER`, and no message and no grant
    carries it.
  - A set takes the memory for its capacity when it is made. The capacity counts, not the
    use: 1,024 entries for one set, 2,048 for the sets of one process, and 8,192 for all of
    them, which is 528 KiB with the heaps of the timers. So no add fails for want of
    memory. A process has at most 4 entries for one object, and timers count only for the
    set. An entry number is never given out twice by one set.
  - A closed set reports nothing and takes no signal. Its room counts until its last entry
    is out, and `close` returns after that. Its prepaid root charge stays until the set
    and its entry and timer arrays are returned to the heap. The closed sets are taken apart in the order in
    which they were closed, and a `close` does not wait for a set that was closed later.
- **W3. A change that can make a condition true reaches the entries in the same hold.**
  - The change wakes threads waiting for the condition and signals the ready lists of
    sets that watch it. Native channel publishers drain waiters under Pair and signal
    wait sets later in the same object hold. The condition table serves both
    `object_wait` and wait sets.
  - An add and a change look at the conditions in the hold in which they arm the entry. So
    a condition that holds already is not missed. A native add checks room first, then sets
    watcher presence, snapshots readiness, and links under Pair. The last unlink clears
    presence under Pair, including when closing a set with paused entries.
  - There are two exceptions. The end of a process tells the watchers of its new channel ends
    in the steps after the hold that withdraws the rights, and before the process is settled
    (O7). The end of an old channel does it when the object is destroyed. Whoever looks
    before that sees the loss.
  - An interrupt handler cannot do this, because it takes no kernel lock (I3). It raises the count
    of its source and then sets the bit of the source (`arch::x86_64::interrupt_signals`). A set has
    the sources of its interrupts, also of paused entries, and a thread that waits on it goes on if
    one of their bits is set (S6). A round takes the bits first, each word of them in one atomic operation, and puts the
    entries behind them on the ready list as a change does. It looks at the counts only after
    that. So a message that this round does not count sets its bit again. This also applies to
    the serial source while a process owns serial input.
  - The hold that adds or removes a source wakes the threads of the set, so that none waits with the
    old ones.
  - An interrupt has one entry at most, and none while a thread waits in `interrupt_wait`. With an
    entry, that call only acknowledges. So a bit that one round takes is missing nowhere else.
  - The network device gives no signal. A set that watches it looks at it in each round, and
    its thread parks for one tick at most.
  - A timer gives no signal either. The set has its timers in a heap by deadline, and a thread
    parks until the first one at the latest. An add or a change that makes the first
    deadline earlier wakes the threads of the set. Nothing else makes it earlier while a
    thread is parked before it. So the interrupt handler does nothing for a timer.
  - One object has at most 128 wait-set entries across all processes
    (`wait_set::MAX_OBJECT_WATCHERS = 128`, including paused and closed entries),
    checked in the counting pass of `wait_set_add` and returning `OutOfMemory`
    when full. A change walks at most 128 entries regardless of the number of
    processes. The `waitset` case checks the 129th watcher refusal across 32
    processes.
- **W4. A wait on a set looks only at entries on the ready list, at timers that are due,
  and at the network device.**
  - A round first moves the entries whose interrupts have a bit set to the back of the ready list.
    These are at most 191, one for each device vector and one for serial input. This move does
    not count as a look.
  - A round moves the timers that are due to the back of the ready list, in the order of
    their deadlines. A timer is in the heap or on the list, and never in both. It gets its
    count and its next time in the hold that reports it. So it moves once before each
    report, however short its period is, and its grid stays.
  - The next time is computed in nanoseconds without a loop over the periods. One that does
    not fit 64 bits never comes.
  - Each event is checked again in the hold that reports it, so no event is out of date
    when it is written. A condition is a level: an entry stays on the list while it holds.
    With the flag once, the report pauses the entry.
  - The wait takes entries from the front of the list and puts the reported ones behind
    those that were there at its start. So one call reports an entry once at most, and no
    entry twice before each other one that was ready with it.
  - One round looks at 128 entries at most, and the move of a timer is one look. If it
    finds nothing and more are left, the call goes on in another hold. A deadline that has
    passed ends the call only when no entry is left to look at.
  - No ready event leaves the list before all pages of the event array are there. If a page
    cannot be supplied, the events stay.
  - A wait looks at no entry and moves no timer while a range with the event array is
    changing (U7).
  - W2 to W4 are checked by the `waitset`, `timers`, and `udev-set` cases and the host tests of
    `wait-set`.
- **S8. A call belongs to its thread, and not to its process.** Several threads
  of one process can be inside calls at once, including on different CPUs.
  Each CPU preempts only ring 3 (S1).
  - What a call holds across a wait or yield is on its own kernel stack, in the
    record of its thread, or in a mark on a range. The pages of a new object are
    on the stack, and the record of a `channel_call` is in the object of the
    calling thread.
  - What a sibling can change is checked again in the hold in
    which the call takes effect (U7). So a handle that a sibling closed ends a
    wait, and two changes of one range follow one after another (G4).
  - A call that a mark reaches between two of its holds adds nothing in the later one (U9).
  - Calls on the same file description take its turn before they read or change
    its offset. A file call can keep its reference while waiting for the disk turn.
    A creating or truncating `open` reserves slots before it changes the volume.
  - Checked by the `threads` and `smp-files` cases.

## Files

Established in M11 (ADR 0013). The `vfs` host tests and the `fs` and
`fs-negative` QEMU cases check these rules.

- **V1 — Files are reachable only through handles.** There is no ambient
  root. Every path is resolved beneath a `Directory` handle from the
  caller's own table, and a `..` that would leave it is `InvalidPath`. The
  kernel's root handle reaches a process only by delegation.
- **V2 — Rights never grow through the tree.** Traversal needs `READ` on
  the base; creating, removing, or renaming entries also needs `WRITE`. A
  handle opened beneath a directory handle holds at most that handle's
  rights, and never `ADMIN`. File reads and writes need `READ` and `WRITE`
  on the file handle.
- **V3 — Pins keep nodes alive.** Each `File` or `Directory` object pins
  its node, and a file call keeps the object alive while it works without
  the lock (O3). A node is freed only when it has neither a name nor a pin. So
  an unlinked or replaced file stays readable through open handles, and no
  object ever refers to a freed node. Closing the last handle to a
  description destroys it and releases its pin. On `/disk`, where a file
  is its entry, removing or renaming a pinned node is `Busy` instead (V13).
- **V4 — Limits hold, and failures change nothing.** `RamFs` enforces node,
  data, file-size, and per-directory limits, and every allocation is
  fallible and made before any change. Writes are all or nothing. A failed
  create, write, truncate, rename, or open leaves the tree and its usage
  exactly as they were, including pins. An `open` that creates or truncates
  reserves an object slot and a handle slot before it changes the volume. The
  reserved slots are invisible to callers and returned on failure. An `open`
  whose thread has to stop after the disk work (U9) leaves the new or empty file.
  It returns both slots, unpins its node, and syncs in the same disk turn. At most 128 files and directories together are open under `/disk`.
  `vfs::open` finds a place there before it creates or truncates, and returns
  `OutOfMemory` if there is none. The volume counts its own pins, so the count
  is that of the open `File` and `Directory` objects. Other volumes have no such limit
  (`fat-write`). `RamFs::check` verifies the whole structure.
- **V5 — The file system and its disk have one turn.** Only task context can
  acquire it. An open file has its own earlier turn. A thread with a file turn
  may wait for the disk turn, and the holder of the disk turn polls for the
  device without giving up the CPU. File-system work takes place outside the
  kernel lock and uses only kernel memory (U7). The kernel lock serializes
  registration and handover. Each open file and the shared disk turn keep an
  intrusive non-allocating FIFO `WaitList` over prepaid `WaitLink` nodes (plus
  distinct static links for the shell and reaper), identifying every owner and
  waiter by generational `ThreadPlace`. Release pops the oldest eligible
  waiter, skips any non-cleanup waiter already marked to stop (waking it so it
  exits promptly), installs the next owner, and wakes it in the same hold. A
  marked caller leaves the queue or passes on a turn it has just received.
  Cleanup waits for handover even after a mark (U9). A read releases its turns
  before waiting for an output page.
  FAT32 growth holds the description turn across disk handovers. The old size
  and chain stay visible until the final disk turn, which publishes the new
  size and syncs. A mark between steps runs cleanup for the detached chain
  before the caller stops. The shell holds the disk turn through sync, the secondary CPU halt, and reset.
- **V6 — Directories stay a tree.** A directory cannot be renamed beneath
  itself, and only an empty directory can be removed. Every linked node
  except the root is named by exactly one entry.

## The disk volume

Established in M14 (ADR 0017). The `vfs` and `fat32` host tests, the
`mkfatdisk` cross-checks, and the `fat` and `disk` QEMU cases check these
rules.

- **V7 — One namespace, two volumes, tagged ids.**
  - The data disk's FAT32 volume is reachable only at `/disk`, through
    `vfs::Mounted`.
  - Every node id carries its volume in the top byte, so a handle cannot
    reach a node of the other volume by id. Backends keep that byte zero.
  - The mount point stays pinned, and cannot be removed, renamed, or
    replaced. Nothing moves between volumes.
  - V1 still holds: paths are resolved beneath a directory handle, and a
    `/disk` handle cannot climb out of the volume.
- **V8 — On-disk metadata is untrusted.**
  - The boot sector is fully validated at mount, and every FAT entry is
    classified before use (free, reserved, bad, and out-of-range values are
    `Corrupted`).
  - A file's whole chain must have exactly the clusters its size needs and
    then end, checked before any of its data is returned.
  - Directories are bounded at 4,096 slots, and chains by the cluster count.
  - Sectors outside the volume, and clusters outside the data area, are
    never read.
  - Not checked: that no cluster is in two chains. Each chain is validated
    on its own, so freeing one of two cross-linked files frees clusters
    the other still names; reading that file later fails `Corrupted` once
    they are reused or freed. Finding cross-links needs a scan of the whole
    FAT (`check`, the host's `mkfatdisk --check`), not a per-file check.
- **V9 — Cached state stays exact under writes (M15).** Metadata writes go
  through the sector cache and to the device in the same call; data writes
  drop any cached copy. Every change to a chain resets the chain cursor
  and the validated-chain memo, and the free-cluster count is kept exact
  by each allocation and free. A node id is its entry's location: it stays
  valid while the node is pinned, because pinned nodes cannot be removed
  or moved (V13).
- **V10 — Failures are typed and contained.** Device failures are `Io`
  (16), and invalid metadata is `Corrupted` (17). Either fails only the
  operation; the namespace, other files, and the kernel continue.
- **V11 — Names are presented once, consistently.**
  - A valid long name of at most 64 bytes is shown. Otherwise the 8.3 name
    is, with the NT case flags applied; otherwise the entry is hidden.
  - Lookup on the volume ignores ASCII case. The RAM file system, including
    the mount point's own name, stays case-sensitive.

## Writing the disk volume

Established in M15 (ADR 0018). The `fat32` host tests (including a
randomized model check), `mkfatdisk --check`, and the `fat-write` and
`persist` QEMU cases check these rules.

- **V12 — Writes are admitted, ordered, and leave no shared cluster.**
  - A mutation runs only on a volume mounted read-write and not degraded.
    Otherwise it is refused (`Unsupported` or `Io`) before anything is
    read.
  - The first change after a mount or sync clears the clean flag in every
    FAT copy and flushes before anything else is written.
  - Each operation writes in ADR 0018's order, so an interruption can leave
    a lost cluster, a too-long chain, or an orphaned long name. Only a
    rename's middle step leaves a cluster named twice.
  - Every FAT copy is updated, and FSInfo's counts are marked unknown.
- **V13 — Open nodes on the disk are not removed or moved.** `unlink`,
  `rmdir`, and `rename` (as source or target) of a pinned node on `/disk`
  are `Busy`. The table of the volume has room for 128 distinct open nodes, which
  is never less than V4 allows. Directories stay a tree (V6): a directory is never moved
  beneath itself, and `..` follows a move.
- **V14 — Failures are refusals, never guesses.**
  - Space is checked before the first change, so `NoSpace` changes
    nothing. FAT32 can have cleared the clean flag by then. If the call was the
    one that cleared it, the call sets it again after cleanup. A growing
  truncate can reach `NoSpace` after staging and returns the detached clusters
  before it reports the error.
  - A failed device write or flush, and any `Io` or `Corrupted` after an
    operation's first change, degrade the volume: later changes and `sync`
    return `Io`, and it is never marked clean.
  - A volume found unclean at mount is mounted read-only. Nothing is
    repaired in the kernel.
- **V15 — Durable means synced, and syncs are explicit.** `sync`, the last
  close of a written description, namespace changes, standalone `truncate`, and
  the kernel shell's `reboot` flush the device and set the clean flag. An
  `open` that has created or truncated a file and then gets no handle does so
  too. Publication and sync share a disk turn. During a staged FAT32 growth,
  syncs flush the device while leaving the clean flag clear. The final growth
  restores a deferred clean flag if no ordinary change is left to sync. While a
  detached chain exists, the checker counts its clusters as lost. `reboot`
  retains its disk turn until reset. Ordinary writes remain subject to explicit
  or last-close sync.

## Reading ext4

Established with ADR 0056. No service uses the library yet. The `ext4` host
tests check these rules on generated volumes, on volumes from e2fsprogs, and
on 20,000 damaged ones.

- **V16. Nothing on an ext4 volume is trusted.** Every field is checked
  before it becomes a block number, an index, or a length. A volume with
  metadata checksums has each one checked before the block is used. A cached
  block skips only the checksum, and only for the kind and owner for which it
  passed. It is parsed again at each use. A failed read, an eviction, or
  another kind or owner checks again.
- **V17. Damage is an error.** An invalid volume gives a typed error. It
  never causes a panic, a read outside the device, or content that breaks a
  rule of the record. The record names the damage that the reader does not
  detect.
- **V18. Every call ends.** A call makes at most 64 metadata visits and
  reads at most 64 blocks of file data. It starts a unit of work only if the
  largest cost of the unit fits. A call that stops early returns a later
  position or a short count. A unit that costs more than was reserved is a
  broken invariant, which debug builds assert.
- **V19. A mount uses fixed memory.** It allocates 68 KiB once, and the
  allocation can fail. No later call allocates.
- **V20. A failed call changes nothing.** After a device error the same call
  works again and gives the same result. A failed read leaves its cache slot
  empty. An inode or a position of another mount is `WrongVolume`.

The private ext4 recovery planner checks committed images before returning any
of them. It protects inode 8 and the addresses needed to find the journal. Its
overlay validates the primary superblock, group descriptors, and orphan file in
the state that replay would leave them.

## Writing ext4

Established with ADR 0058, for a writer that no service uses yet. The crash
tests of the `ext4` crate cut the power at every write and flush of a mix of
calls. They fail when one of these rules is broken in the way that the tests
plant. Another test changes 5,000 damaged volumes and checks each write.

- **V21. Metadata goes home only from the log.** A block outside the journal
  is written only while a mount would find the same bytes in a durable
  transaction. This holds for the superblock too. Its recovery flag and
  `orphan_present` always change together.
- **V22. A commit has two flushes.** The first makes the images durable before
  the commit block is written, and the second makes the commit block durable.
  The log is emptied only after the home blocks are durable.
- **V23. No log takes an older record.** Each header that empties the log has a
  UUID that no earlier log had, because its counter rises by one. A block of
  the log is written once under one UUID, except by the flag transaction. The
  last value of the counter is kept for the unmount. A volume that has no other
  value left takes no change before it is mounted again.
- **V24. A failure stops all writes.** After a failed write or flush, or a
  request that lost earlier writes, the volume is frozen. It repeats nothing,
  writes nothing, and every change and `sync` fails. Reads go on. A read that
  fails without a loss changes nothing. Damaged metadata that a change finds
  also freezes the volume. If the device works, the log has the earlier changes
  and the mark for errors then. Else the call reports the failure of the device.
  A read or a scan that finds damage fails, and freezes nothing.
- **V25. A refused volume is unchanged.** All checks and allocations come
  before the first write, and they see the volume as it will be after the
  replay. The entries and inodes of all files that wait are among them, with
  what the root of each tree shows alone. So are the places of the bitmaps and
  tables, which no two groups share, and the state bit for a clean volume,
  which Axiom never clears. After the first write only the device can fail, or
  damage appears in a file that waits: in a node of its tree, a bitmap, its
  attributes, its count of blocks, or a block of its root that lies in fixed
  metadata. Then the finished steps stay, the volume gets the mark for errors,
  and the next mount for writing refuses it. A mount can stop between any two
  writes and be repeated.
- **V26. Changes use fixed memory.** One operation changes at most 48 blocks
  and frees at most 256 ranges. One transaction has at most 128 blocks. At most
  256 changed blocks and 1,024 freed ranges wait in memory. The mount allocates
  the buffers for all of them. A change allocates nothing. One change makes at
  most 192 metadata visits. A step that frees blocks ends after 16 groups or 16
  leaves, and one write takes or changes at most 64 blocks in a row. Dropping
  the index of a directory makes at most 335 visits and changes at most 34
  blocks. At most 64 scans have a place, and one call goes on with one of them
  for at most 64 visits.
- **V27. A freed block waits.** A block of file data can be used again when the
  transaction that freed it is durable. A block that can have an image in the
  log waits until a checkpoint empties the log. These are tree nodes, attribute
  blocks, and blocks of a directory. The bitmap marks both as free at once, so
  an allocation also leaves out what `Space::waiting_in` names. If no other
  block is left, the call commits, and then empties the log, before it takes one.
- **V28. A file that waits has one entry on the disk.** The entry comes in the
  operation that takes the last name or sets the smaller size. It goes with the
  last block behind the end, or with the inode of a file without a name. A
  mount finishes every entry before the volume is ready. An unmount that leaves
  an entry leaves the volume in use. The last place is kept for a file that
  nobody uses.
- **V29. Damage frees nothing else.** Before a bitmap, a tree node, or a
  count of users changes, each block is compared with the end of the volume,
  the journal, the orphan file, the pointers of the resize inode, and the
  bitmaps and tables of its flexible group. A block that is already free, a
  group without a valid bitmap, or a count above the size of its group is
  damage too. So is a block that the same operation frees and writes. The whole
  operation is dropped then. A block that a file gets passes the same
  comparison, and so does one that is written in place. The bitmap must show a
  new one as free, and its group must count it. None of them has an image in
  memory, and the running operation has read none of them as metadata. So a
  bitmap that calls a node free cannot make it a block of the file whose change
  reads it, or a second node. A new block is also never the old last block of
  the file. All these checks come before the first write of file data. The
  cache forgets a block that gets bytes of a file. Metadata without an image that
  the operation has not read is not protected from a damaged bitmap.
- **V30. Old bytes stay hidden.** A new block of a file is written whole before
  the commit that names it. When a file grows, the bytes from its old end to
  the end of that block become zeros or new data before the commit. If a
  shortening that is not durable yet ended inside a block, a commit comes
  before anything is written there. A file can also have one written block that
  starts exactly at its end. All of it becomes zeros or new data then. It is
  freed before a write in front of the end adds an extent. A file does not grow
  while blocks behind its end still have to be freed. Once an earlier write may
  be lost, reads of file data fail.
- **V31. A name changes in one operation.** The entries, the inodes, the counts
  of links, `..`, and the entry of a file that waits change together. After a
  power cut all of it is there or nothing. So a name that a rename replaces
  leads to the old file or to the new one. The type in an entry comes from its
  inode. An entry that stays never moves, and a listing returns it once. A new
  entry needs a directory without a hash index, and `drop_index` is an operation
  of its own. The target of a long symbolic link is written before the commit
  that names its block.
- **V32. A change of names needs complete scans.** It takes the names and the
  directories from the places of its scans. A scan for a name or for entries
  ends when the entries of its directory change or when the directory is
  removed. A scan for the way to the root ends when any directory gets another
  parent, or when one of its two directories is removed. A step of `release` also
  ends the scans of its directory. The number of an ended
  scan is never used again in a mount. A directory loses its last name only
  after a scan found it empty, and gets another parent only after a scan found
  the parent outside of it. A change that is refused changes nothing, and its
  scans stay.

## Channels

Established in M17 (ADR 0020) and extended in M18 (ADR 0021). The
`message-queue` and `abi` host tests and the `ipc`, `services`, `service`,
`shm`, and `shm-negative` QEMU cases check these rules.

- **X1. Endpoint references in queues are acyclic.**
  - An endpoint's peer ID is generation-checked. Both native ends own the
    pair control, and each marks its side closed under that lock before
    its slot retires. The shared control keeps the backing alive.
  - An endpoint enters a queue only under X5's rules. A process handle can
    complete a cycle through a table or a queue. Once a process ends, its
    teardown breaks those links whether or not its handles are still held.
    A process that never started cannot travel, so its creator retains the
    ability to start it or let its last handle end it.
  - Endpoints reach another process through a grant, a message, or an install,
    with the rights sent and never more (H4, R3, X5).
  - Global native send, receive, and call hold Process, Space, and Pair
    through the final checks, the copy, and queue or reply commit. They
    wake native channel waiters under Pair and release Space and Pair
    before publishing wait-set notifications. The global path still
    serializes changes to the graph of carried endpoints with `OBJECTS`.
  - Eligible local rounds check the live handle and its rights under Process,
    protect the copy under Space, and change only a handle-free queue entry
    under Pair. They require both sides to be unwatched. A cached binding
    borrows the Pair through the live handle, and the claim retains the
    Process and Space controls.
- **X2 — Queued handles are owned, bounded, and released.**
  - A queued message owns one arena reference per handle. Receive moves
    those references into the receiver's table. Destroying a legacy end or
    losing a new end's reader releases its queued handles.
  - A native call can borrow one counted arena reference from its exact
    live handle and endpoint binding under Process. Close, move and
    teardown discard idle spares before publishing rights loss. A removed
    or evicted loan stays with its call until the record and Pair owner
    are gone. Cleanup returns it only to the matching borrower entry,
    or releases it through the arena.
  - The queue of a new end belongs to its one handle with `READ` (ADR 0046). Only the
    release of that handle detaches it under Pair. During teardown,
    `ipc::finish_loss` detaches it after withdrawal. That the end has no
    reader is not enough: between the two steps of a teardown (O7), other handles to
    it can close or move. The processes in the queue would then have no link to the
    process that ends, and its `close` would return too early. Checked by
    `delegate-end`.
  - Detached queues link through their own records. An endpoint adds at most
    32 references. An endpoint in that queue can have handles in its own queue,
    with no endpoints among them (X5). The driver releases references starting
    at the newest message and last handle and drains a child queue before
    returning to the parent. So 31 of the first queue can wait beside 32 of a
    second one. The `smp-holds` case reaches this bound. The record carries the
    payer and any teardown completion. Process, address-space and device
    teardown remain with their respective owners (O7, D11, ADR 0070).
    A native ring returns empty to the pair if an end survives the drain.
    A marked driver hands the chain to the reaper before stopping. Its
    thread object keeps the pending chain after the last thread handle
    closes. Its process cannot start teardown while the chain remains.
  - A `channel_call` that ends without delivery gives back nine references at
    most: its endpoint and the eight handles of a reply. A send that discards a
    reply gives back its eight handles. Each of these references is a release of
    its own, so the bound stays at 63. The endpoint of the call adds no queue,
    because its queue went with its reader.
  - Queued payloads on new channels and reply buffers reserved by calls
    share a 1 MiB allowance. Send and call reserve the allocator's rounded
    size before allocating. Queue payloads belong to the channel's job.
    A call table belongs to its endpoint's job and the reply belongs to
    the calling thread's job. Empty native buffers and legacy messages
    use their existing prepaid backing. Receipt, queue discard, and the
    end of a call return each charge once, after the allocation is freed.
    A local draft uses existing heap backing and returns its charge before
    replay. A local receive frees its payload after dropping the owner locks.
  - A committed call reserves slots in its calling process's table.
    Other operations cannot use them. Delivery fills the slots it needs.
    The thread returns the other slots when the call ends, also if the thread has
    to stop (U9).
- **X3 — Waits are woken, never lost, and never need `OBJECTS` in the
  scheduler.**
  - Enqueue and loss of the peer's last writer wake receivers. Dequeue
    wakes senders. Loss of the reader wakes senders and waits for that
    loss. For old channels the last reference still determines both
    kinds of closure. An endpoint that is destroyed also wakes the threads that
    registered at itself. Native waiters check readiness and link under Pair.
    Legacy lists stay under `OBJECTS`. Publishers unlink and wake by generational
    place under the list owner. Retirement drains the lists before directory reuse,
    and a returning or stopped thread withdraws under the owner before reusing a link.
    A change that can make a channel readable,
    writable, or closed reaches the entries of wait sets in the same hold (W3).
  - A channel wait rechecks handles and readiness after every wake. Close
    and move wake a wait on an invalidated handle. Reply arrival, rejection
    of an oversized reply, loss of the peer's reader or last writer, and
    close or move of the caller's handle wake a waiting call. The
    scheduler also wakes it at its deadline. A call rechecks its reply,
    handle, peer, and deadline under the round's owners before parking again.
    A local start links its first wait and wakes the server in the Pair hold
    that publishes the request. The caller drops all guards before parking.
- **X4 — Refusals change nothing.**
  - The send and receive failure tables in [ADR 0046](adr/0046-handles-and-messages.md)
    apply in order. A refused send keeps the source handles and the queue.
    A refused receive leaves the message queued and writes nothing.
  - Sending never waits for room. The new receive never waits for a message.
    A system call can wait on absent user pages and checks again afterward
    (U7).
  - Creation allocates queue slots. A new send allocates the payload before
    changing any handles or queue. It copies straight into that allocation.
  - A call admits the request payload, call table and reply backing
    together before it allocates them. It reserves its reply slots before
    it queues the request. Once queued, all failures return
    `OutcomeUnknown`. Delivery uses the saved reply and output buffers
    and can wait for absent output pages until the original deadline.
  - Local call admission requires an unwatched pair, present pages,
    an idle prepared reference, and zero request transfers and reply slots.
    A discarded draft frees its mapped heap allocations and returns its
    batch charge before the global path checks the request again.
- **X5 — Endpoint transfer cannot form a cycle (M18, ADR 0021).** An
  endpoint `W` enters destination `D`'s queue only if `W` is not `D`,
  `W`'s queue holds no endpoints, and `D` sits in no queue. Each endpoint
  counts the endpoints its queue holds and the queued messages carrying
  it. An arrived reply owns its endpoints in the same graph while delivery
  waits. Send, receipt, delivery, and discard keep both counts exact.
  An endpoint in a message that nobody receives counts as queued until the hold that drops
  the reference of the message, also when the queue has been detached before. So no
  endpoint gets into its queue meanwhile, and the bound of X2 holds. Only
  `objects::release_in` ends this count. A reply that a send discards was never queued.
  Checked by the `smp-holds` case for an unread message, the queue of a closed old endpoint, and
  a reply that a call gives back.
- **X6 — The readiness calls watch a bounded number of objects and lose no wake.**
  `wait_any` checks up to eight channels or network devices for receive, and
  validates all of them before it returns one. `object_wait` checks up to
  four conditions of one object (X9). The thread checks and registers in one hold
  of `OBJECTS` or, for an eligible single native end, Process and Pair (S6).
  It wakes on a relevant change or at its deadline, which
  `wait_any` counts in ticks and `object_wait` takes as a time. `wait_any` polls a
  network device at intervals of at most one tick. Neither call consumes a
  message or an exit, or reserves queue space. The deadline of `wait_any` also
  bounds a wait for the absent page of its handles (U7). `object_wait` touches no
  user memory. A wait set watches up to 1,024 objects, and a wait on it looks only at
  those for which something has happened (W4).
- **X7 — A boot service is reached only through its connect endpoint.**
  The kernel shell starts them (the network service only with a NIC);
  `usermode` grants the counting service's connect endpoint in slot 2 and
  the network service's in slot 3 (both `WRITE`, `DUPLICATE`, and
  `TRANSFER`, with slot 3 only after slot 2). The shell passes them on.
  The kernel moves each connect reader into its service at startup.
  Clients move a dedicated reader in HELLO. If a service ends, a later
  request sees `PeerClosed` and a committed call waiting for a reply sees
  `OutcomeUnknown`. Kernel-test images start no service unless a test does.
- **X8 — The counting and network connect endpoints only accept HELLO.**
  Each connect channel carries up to seven HELLO bytes and one handle.
  The service checks the endpoint's rights and the largest reply it can
  carry before accepting it. The shipped clients send requests with
  `channel_call`, which assigns the ID. A service also takes a request sent
  with `channel_send` and an ID that the client chose, and copies any nonzero
  ID into its reply. The service closes an individual client that sends an
  uncorrelatable or wrong-direction message. It answers correlated requests with invalid
  fields or handles with `BadRequest` and releases refused handles.
  [ADR 0043](adr/0043-service-message-format.md) defines the format.
- **X9 — `object_wait` checks and registers in one hold (ADR 0061).**
  - Each round looks the handle up again and checks everything again, so a close or
    a move of the handle ends the wait with `InvalidHandle`. It uses the original
    deadline.
  - The table in `objects::conditions` says which conditions an object has, and wait sets
    read the same one (W3).
  - For each condition the same hold finds out whether it holds, and registers where
    every change that can make it true wakes the thread. Readable is woken at the
    own end of a channel, and writable and closed at the end with the queue
    and the reader. Readable and closed of a fault port are woken at the port,
    when a report starts waiting or the reaper finishes. Settled is woken at
    the process, the thread, or the device.
  - The result has every watched condition that holds in that hold, and no other. A
    condition that holds wins over a deadline that has passed.
  - `process::is_settled`, the state of the thread object, and
    `objects::device::is_settled` say when an object has settled. A process has
    settled once it has given everything back: its handles, with the ends of new and
    old channels, the ends in queues that only it could read, and its memory (O7).
  - The scheduler keeps a wake that arrives between unlocking and parking.
    A local wait clears only the sticky wake while its readiness owners are held.
    It removes both links before it checks again. Retirement drains an end's
    lists before its directory slot can be reused.
  - Checked by the `msg`, `msg-negative`, `shm`, `shm-negative`, `threads`, `stop`,
    `delegate-end`, `udev-reset`, `udev-negative`, and the tenth boot of `exceptions`.
- **X10. Call IDs bind one reply to one outstanding request.** Each
  caller endpoint keeps up to 16 outstanding or abandoned IDs. Allocation
  ranges from 0x8000 through 0xFFFF and skips any ID still in the table.
  A call queues its request as an ordinary message. Send removes the
  matching entry at reply arrival, restores the caller's ID for delivery,
  and discards late, second, and unknown replies. The `msg-call` case
  exercises these rules.
  - The pair lock protects each end's ID table and active call state.
    The process owns each member's charged allocation and records the
    exact handle used to commit the request. Pair protects the live ID
    route and its generational wake target. Cleanup unlinks that route
    and the peer waiter before freeing the record and refunding its charge. The hold that
    removes the handle marks its calls under the pair lock. A duplicate
    or a new generation in the same slot has
    its own identity. Replies check the call's mark. A reply that already
    arrived stays deliverable. A copy involving an active reply takes
    the space lock before the pair lock. A caller that ends cleans up
    its call before teardown of the handle table.

## Programs and user spawn

Established in M12 (ADR 0014, ADR 0015). The `initramfs`, `mkinitramfs`,
and `abi` host tests and the `spawn`, `userland`, and `elf-malformed` QEMU
cases check these rules.

- **R1 — The boot archive has one valid encoding.** `initramfs::Archive::parse`
  checks the magic, version, reserved fields, entry count (at most 32), every
  name (`[a-z0-9._-]`, 1–32 bytes, strictly ascending), every file's size (at
  most 512 KiB), canonical 16-byte-aligned offsets, zero padding, and the
  exact end. Every bound is checked before use, so no input can make it
  read out of bounds or panic. The same inputs always build the same bytes.
- **R2 — A bad archive changes nothing; a bad program is skipped.** The boot
  installer parses the whole archive before creating anything, so a
  malformed archive leaves the file system as it was. Inside a valid
  archive, a program that fails `elf-check` is reported and skipped. The host
  packer refuses both, so neither reaches a built image. The packer also
  refuses a program whose version note is missing or not that of its own
  tree, so a note that a linker script drops, or an old build, stops the image
  build. `--archived` names a program without a note or with version 1.0.
- **R3 — Spawn takes only what it is given.** A user `spawn` loads the
  program from a `File` handle holding `READ`, validates handles first (U6),
  and delegates each grant from the caller's own table: the source needs
  `DUPLICATE`, `TRANSFER`, and every granted right (H4). A grant cannot
  copy the reader of a new channel. U6 gives the order of the errors.
  The child's table holds the grants alone and has no ambient root (V1). The start
  record names each one with its place, also if two are equal. A start that fails, at
  whichever step, leaves no frame, object, kernel stack, handle, or heap memory, and the grants keep
  the references they had. Checked by the `spawn` case.
- **R4. A child of `spawn` lives only as long as a handle to it.** The `Process` handle
  `spawn` returns holds only `READ` (no `DUPLICATE`), so it cannot be passed
  on. Closing it ends the child, and `close` returns when the child is gone (O7).
  Destroying the parent closes the parent's table, which ends the child in the
  same way. A child that ends closes its own table, which ends its children too,
  whether its parent closes the handle or not. A console claim goes with the last
  console handle that has `READ`, at the latest in the teardown (O7).
- **R5 — Program limits are shared, not duplicated.** The stack layout,
  program page budget, and the grant and argument limits for `spawn` live in
  `abi::process`. The kernel, the host packer, and the builder use the shared
  native ELF policy. The builder uses an independent read-only mapping when a
  record is larger than 384 bytes. `abi::start` writes and reads the start
  record, and the kernel never reads one. The runtime
  checks the whole record before it uses a part, and ends the program with 101 if a
  rule is broken.
- **R6 — A save never damages the file it replaces (M16, ADR 0019).**
  - `edit` reads a file whole and closes it, then writes every save to a
    temporary file created exclusively beside the target (never an
    existing name, in any case).
  - It replaces the target only by a rename, after the whole buffer is
    written. A failure before the rename leaves the target as it was, and
    removes the temporary file or names it.
  - The rename also syncs. A storage failure there can leave the new
    contents in place without confirmed durability (V14), and the editor
    says that the file may have been replaced.
  - Its buffer is 64 KiB from the heap and never grows: a larger file is not opened, and
    inserts beyond it are refused. Checked by `edit-core`'s host tests and
    the `edit` QEMU case.

## Devices

Established in M13 (ADR 0016) and extended in M19 and M24 (ADR 0022, ADR
0028), and by the device registry (ADR 0060). The `pci`, `virtio-core`,
`virtio-blk`, `virtio-net`, `cmos-rtc`, and `abi` host tests and the `block`,
`shell`, `net`, `clock`, and `device-reset` QEMU cases check these rules.

- **D1 — Device memory is never RAM.** `memory::mmio::map` refuses an
  unaligned start, overflow, or any mapped page that overlaps `Usable`,
  `KernelReserved`, `FirmwareRam`, or the loader's framebuffer. Memory
  initialization translates the existing framebuffer mapping to obtain its
  physical range.
  - Mappings are uncached, writable, no-execute, kernel-only, and
    permanent, in the MMIO window.
  - Access goes through `MmioRegion`, which bounds-checks and aligns every
    access: out of range reads all-ones and writes nothing.
  - Interrupt setup maps the local APIC page from the CPU's APIC base
    register and I/O APIC pages named by the MADT. VirtIO maps only the BARs
    named by its capabilities, and each device region must lie inside its BAR.
    MSI-X maps the table and pending bits only after verifying each physical
    range against its memory BAR and checking that the ranges do not overlap.
    The registry keeps the mapping, also if the setup fails later, so no page
    of them is mapped twice. If both share a page, one mapping holds both. The first
    assignment of a device maps them, so no later call for it needs room for that.
- **D2 — DMA memory is driver-owned RAM, never the alias.**
  - A DMA page is a zeroed frame mapped into the DMA window; the driver gets
    that address and the physical one, never the physical-memory alias.
  - The block driver's 10 pages and the network driver's 18 are permanent,
    each set owned by its driver alone. Callers' buffers and frames are
    copied through them, so the device touches nothing else.
  - The pages count in `frames_in_use`; requests allocate no frames or
    heap.
  - The disk driver of the `udev-driver` case keeps the same rule in ring 3. It pins its 10 pages once
    (D14), and the disk never gets an address of memory that a client can change.
- **D3 — Device responses are untrusted.**
  - **PCI:** enumeration, BAR decoding, and capability walks are bounded and
    validated (`pci`). A BAR whose address is no multiple of its size is not
    known. The boot measures each BAR once, before a driver uses
    it, and puts every register back. Decoding is off and interrupts are masked
    meanwhile, so no write to the screen is lost. Drivers, checks, and resets
    use these values and never probe a BAR again.
    Message setup rejects a loop, a duplicate capability,
    or a message capability that crosses a config-space boundary or overlaps
    another listed header. `pci` also finds the registers of a VirtIO device, for the kernel
    and for a program, and a structure must lie inside its BAR before anyone maps it.
  - **Setup:** the drivers require `VIRTIO_F_VERSION_1`, power-of-two
    queues large enough for their chains, and stable configuration reads
    (the network driver also a MAC).
  - **Completions** (the shared split virtqueue, M19): the used index may
    advance by at most the chains in flight, each element must name a
    chain in flight, and its length must not exceed what the device may
    write. Chain links are kept in driver memory, never read back from the
    device-visible table. The block driver adds: at least the status byte,
    exactly the expected length on success, and a known status.
  - **Received frames:** 14 to 1,514 bytes, no offloads, one buffer; a
    frame that fails is dropped and counted, never handed on.
  - **Vector:** a driver that waits for an interrupt reads the vector of its queue back before
    it turns the queue on, because the device can refuse it.
  - **On violation:** the device is reset (stopping its DMA) and the driver
    refuses requests until re-initialized. A driver whose device was taken away touches no
    register for that. Range and length checks happen
    before the device sees a request.
- **D4 — Device waits are bounded and never in interrupt context.**
  - Every request is polled for at most `TIMEOUT_TICKS` ticks (plus a
    poll-count backstop), and a timeout resets the device. The userspace disk driver brings its own
    wait (`virtio_blk::Wait`). After an interrupt leaves the ring empty, it checks the same absolute
    deadline before asking for another interrupt.
  - No interrupt handler touches PCI configuration space or DMA, takes the disk turn, or takes `NET`.
    Requests to the bound disk use the same turn as the namespace (V5). The only access to a BAR is
    the write of a mask word (I1). The network device is polled when it is used,
    and a thread
    waiting on it re-polls every tick (`wait_any`, and a wait set with an entry for it).
  - Device configuration needs the `PCI` lock, which serializes the
    address/data port pair.
- **D5 — The boot disk is never written.**
  - Only `1af4:1042` (modern virtio-blk) is bound, and only the first one;
    the boot image is on the AHCI controller.
  - Writes require the device ID to be exactly `axiom-data`, and the
    device not to be read-only.
  - The runners create a fresh data disk per case (kept only across one
    case's boots, or by `run-qemu.sh --keep-disk`) and refuse to attach
    the boot image as one.
  - Each boot gets its own UEFI variable store, so the firmware writes no
    disk either (ADR 0018).
- **D6 — Frames reach user space only through the kernel's `NetDevice`
  object (M19, ADR 0022).**
  - The kernel creates it when a NIC is bound and keeps its own handle.
    It reaches a process by delegation only: at boot, to the network
    service (`READ` and `WRITE`, without `DUPLICATE`, so it goes no
    further; M20); never through `usermode` or `sh`.
  - `net_send` needs `WRITE` and a 14–1,514-byte frame; `net_receive` and
    `net_info` need `READ`. None of them waits for the device. They can wait
    only for an absent page of the caller's buffer (U7). A frame that does not
    fit the reader's buffer stays, and so does every frame while that page is
    absent.
  - A receive buffer holding an unread frame is never re-posted, so no
    frame is overwritten; while all 16 hold frames the device keeps or
    drops new ones. A send with all 16 transmit buffers in flight is
    `Busy`.
  - `NET` comes after `OBJECTS` (readiness in `wait_any` and in a wait set), never before.
- **D7 — The wall clock is a strict reading or nothing (M24, ADR 0028,
  ADR 0061).**
  - The CMOS clock is read once at boot: two readings in a row, each
    outside an update, that agree, within bounded polls and attempts.
  - It is decoded strictly (BCD digits, 12- or 24-hour, the century
    register), and a reading that names no real UTC time from 1970 to
    9999 is refused, never adjusted.
  - The monotonic clock is the tick count times 10,000,000, so `ticks` and
    `clock_read` never disagree. The wall clock is the monotonic clock plus one
    offset, and `time` is the wall clock in whole seconds.
  - The kernel computes the offset once at boot, with checked arithmetic. It is
    from 0 to 2^63 - 1 nanoseconds. Without an offset in that range there is no
    date. `time` and `clock_read` then return `Unavailable`, and `clock_info` has
    the source 0. Nothing sets the clock after boot.
  - Checked by the `clock` case, and by the tests of `abi` for the range and the
    rounding.
- **D8 — Random bytes come only from the reviewed source, or not at all
  (M24, ADR 0028).**
  - `random` passes RDRAND's values through: no pool, no mixing, and no
    fallback to the tick count or any other value. Without RDRAND it is
    `Unavailable`.
  - Each 64-bit value gets at most 10 attempts; past that the call is
    `Busy`.
  - It is all or nothing: bytes are gathered on the ring-0 stack and
    copied to the (checked, writable) user buffer only when every one
    was filled. At most 256 bytes per call.
- **D9. Each PCI function has one owner (ADR 0060).**
  - The registry (`devices/registry.rs`) has one entry for each function of the
    boot scan. A driver of the kernel claims its function before it touches it,
    and a second claim is `Busy`. The kernel keeps a function whose setup
    failed.
  - `device_assign` gives a free function to a new device object, in the hold that
    has checked it. The entry owns the device state. It publishes the assignment identity
    and state in one atomic value for wait rounds and a reset deadline for the kernel thread.
    A function with an owner is `Busy`, before any check whether it can be given out.
  - The function stays with the device object until the end of its use (D11). The hold
    that ends a confirmed reset makes the device ready, or free if its use has ended.
    A device that is ready needs no other reset, so it is free in the hold that ends its
    use. Without a confirmation the device is stuck. It keeps its entry, with or without
    a handle, and only another `device_assign` can take it over. So a device that failed
    is never free for a moment.
  - The function whose BAR holds the boot screen belongs to the kernel from the
    start. If no measured BAR holds the screen, every display function does.
  - The registry has room for 128 functions. If the scan finds more, the boot
    log says so, and no function passes the check for being given out.
  - The checks of pages and ports (`pci`) refuse whatever is not known. Pages
    and ports need the ranges of every other function. An unknown BAR of the
    function itself refuses only that BAR, and an unknown ROM of it every page.
    Pages also need an MCFG that is absent or can be used, and ports need an
    FADT that is there and can be used. More than one of a table counts as one
    that cannot be used. The boot log names the first function and each table.
  - RAM, firmware memory, and the screen are never given out. A range that the
    firmware's memory map reserves otherwise refuses a page only if it does not
    contain the whole BAR.
- **D10. A reset counts only if the device shows it (ADR 0060).**
  - Before the reset the kernel writes the saved BARs, turns MSI-X on with the
    mask bit of the whole function, and reads both back. The reset is confirmed
    if afterward the BAR of the MSI-X table has no address, MSI-X is off, and
    the command register has no decoding and no bus mastering. The command
    register alone and a time limit prove nothing.
  - The kernel thread runs the reset of an assigned device. One step holds `PCI` and
    never waits. The kernel does not reset a function that it owns.
  - After a confirmed reset the kernel reads configuration space once more, in a step of
    its own. That is the fence: what the device wrote before the reset is in memory then.
    A device leaves its assignment only after it.
  - Checked by the `pci` host tests against a made-up device and by the
    `device-reset`, `udev-reset`, and `udev-stop` cases.
- **D11. A device object is for one use (ADR 0060).**
  - It goes from preparing to ready, running, stopping, and ended, and never back. It can
    leave out states, and a reset that fails makes it stuck. Once its function has
    gone to another object, it reads as ended. So an old handle never shows or
    changes the device of a later one.
  - `device_start` makes the caller's process the driver, and only the driver can use the
    device. A process that ends during the call before its hold is never the driver (U9). The
    use ends with `device_stop`, with the last handle, or with the last thread of the driver,
    whichever comes first. All of them go through `Entry::stop` in
    the registry. In the same hold no call can use the device any more, its interrupts are
    masked, and MSI-X and its bus mastering are off.
  - The kernel thread then withdraws the registers (D12) and resets the device, and it is
    free or stuck afterward. A device that was never started ends at once if it is ready,
    and with its first reset if it is preparing. A reset never starts inside another one.
  - No call and no end of a process waits for this. A process settles while its device is
    still stopping, and `device_wait` tells when the device has ended.
  - The release of the last handle does no step of a reset. A ready, stuck, or ended
    object goes at once. An object in a reset, or whose teardown begins with this
    release, goes when the reset has ended.
  - A program reads of a device what the boot has saved, and its state. The driver also
    reads the first 256 bytes of configuration space, and no program writes them.
  - `device_start` lets the device answer to its BARs (D12), turns MSI-X on with every entry masked,
    and turns bus mastering on, in this order. It reads each of them back, and undoes them all
    if the device does not take one. The device answers until its reset.
  - **From `device_start` on, a driver without an IOMMU is trusted with the whole machine.** Its
    device can read and write all memory and raise any interrupt, whatever the kernel checks.
    The boot log and the log line of each assignment say so. The kernel keeps the memory that the
    driver has pinned (D14). It keeps nothing for an address that the driver has from anywhere else.
  - Before a restart, bus mastering goes off in every assigned device, also in one that is
    stuck, and in one whose reset has not begun. A device that has not answered since the
    start of its reset is left alone, because the reset has turned bus mastering off
    before. The kernel publishes that decision before issuing the reset write. Reboot uses
    the published decisions without taking `PCI` after its stop protocol (I5). It leaves its
    own devices alone.
  - No handle to the devices root exists in a normal boot. Only test images make one.
  - Checked by the `udev-reset`, `udev-stop`, `udev-restart`, `udev-blk`, and `udev-negative`
    cases.

- **D12. Only the driver reaches the registers of a device, and only until its reset
  (ADR 0060).**
  - `device_memory` makes a memory object of whole pages of one memory BAR, for the
    running driver alone. `pci::check_pages` refuses a page with a part of the MSI-X
    table, of another function, or of anything that the memory map or a firmware table
    names. The object has no frame, and its handle cannot be copied or sent.
  - A device in use answers with all of its memory BARs, so `pci::check_group` refuses a
    function if one of them has no address, was not measured, or overlaps another
    function. If that is so for ports, their decoding stays off. `device_assign` decides
    it, and `device_start` writes only the result.
  - The object names the device object and the address space of the driver. The hold that
    begins a map checks both. While holding `OBJECTS`, map and protect read the published
    state of each device whose registers they check. These reads take no PCI lock. So nobody
    else maps the registers, and no map or protect begins after the use has ended.
  - Every user mapping of a register is uncached and not executable.
    `arch::x86_64::paging::map_user_range` sets both, and no other page of a program is
    uncached. The kernel itself maps no register for a driver, and reaches
    none through a user pointer (U7).
  - The kernel's cached mapping of physical memory can cover the same registers (P1). This
    is right only where the firmware's memory type registers make the range uncached, as
    [ADR 0055](adr/0055-x86-64-interrupts-and-acpi.md) says.
  - The withdrawal takes every such mapping out of the address space of the driver. The
    kernel thread runs it, with at most 512 entries in each hold. It keeps each range
    marked until the CPUs that have or are loading the driver's root have confirmed.
    It takes whole ranges and needs no memory. If another thread is changing a range,
    it waits for the end of that change.
  - Reset waits until all withdrawn entries have been confirmed, or the driver's
    address space is gone or has ended and its last thread has stopped.
  - A withdrawn range is reserved. The kernel never chooses an address in it, and a mapping
    gets it only if the program unmaps it first, or names the address and asks for a
    reserved range. Otherwise a late access faults and ends the program that makes it.
  - Checked by the `udev-negative` and `udev-stop` cases.
  - `device_ports` opens one safe I/O BAR for a running driver. It copies no
    authority into another process or handle. It requires enabled I/O decoding and
    rejects a range if a firmware block or another function can use any part of it.
    Each process has at most eight ranges. A grant change updates the range
    copies and hints in only the driver process's live scheduler slots,
    in the same object hold. Start initializes both before a slot can run.
    The reaper clears both after the last claim is released. The switch
    reads the incoming claimed slot's hint. The return to user mode reads the
    running claimed slot's ranges under the scheduler lock. Both readers
    check the full process identity. A CPU answers by closing its TSS bitmap
    and marking it for renewal. The return to user mode replaces the old
    ranges with the running slot's copy, including grants of other devices.
    `device_ports`, `device_stop`, and reset wait for the required confirmation
    outside the object and PCI holds.
- **D13. An interrupt of a device belongs to its driver, and no message is lost between a check
  and a wait (ADR 0060).**
  - `interrupt_create` makes an object for one entry of the MSI-X table, for the running driver
    alone. An entry has one object at most, and a device has at most 8 entries with a vector.
    The entry keeps its vector until the reset, so closing and opening it takes no other one.
  - The object names the device object and the source of the entry, and keeps neither. The source
    belongs to it only while the device runs for the same device object. Every use of the
    source checks that in a hold of `OBJECTS`, in which the device cannot stop.
  - The hold that stops the device takes the source out of the wait set of the interrupt. The entry
    stays, and reports the end with the value 0. The next `interrupt_create` that gets the source starts with
    the count 0 and clears the bit, under the lock of the source. So no message of one use is an
    event of another one.
  - The count of a source only grows while its object exists. `interrupt_wait` acknowledges what
    the driver has seen and returns when the count is higher. The scheduler checks the count
    itself (S6), so no wake can come too early. An event of a wait set acknowledges nothing.
  - The serial source belongs to one interrupt object and one process. One
    receiver lock serializes the owner, delivery epoch, acknowledgment, UART
    receiver registers, and errors. The handler takes that lock with interrupts
    off and counts an edge when there is an owner. Claim resets the count and
    clears the wait-set bit in one hold. Closing the object returns the receiver
    in the same object hold. Each live line-status read preserves errors for
    the current driver's next byte. Panic output uses raw UART polling after
    stopping the peers, without taking the receiver lock.
  - The MSI-X handler masks an entry at the second message without an acknowledgment. The
    acknowledged count, the flag, and the mask word change in one hold of the lock of the
    source, with interrupts off (I3). So the flag and the word never disagree while the source has its
    mask word, and a masked entry delivers again once the driver has seen every message.
  - The end of the use masks every entry and takes the mask word away from the handler, because
    the table stops answering soon after. It wakes whoever waits, and those calls return
    `NotFound`. The close of the only handle masks its entry alone.
  - The vectors come back in the last step of the teardown, after a confirmed reset and its
    fence, and only once the boot CPU has no message of them pending or in service. The device
    keeps its state until then. A stuck device keeps its vectors.
  - The MSI-X table is never mapped into a program (D12). Without interrupt remapping a device can
    still send any message as a write to memory (D11).
  - Checked by `udev-blk`, `udev-driver`, `udev-set`, `udev-negative`, `serial-input`,
    and `apic`, and by the host tests of `pci` for the writes to the table.
- **D14. No frame that a driver has pinned gets another owner before the reset of the device is
  confirmed and its fence is over (ADR 0060).**
  - `device_pin` takes whole pages of one anonymous memory object, for the running driver alone. It
    adds one reference to that object to the registry entry of the device, and writes one address for
    each page. The check of the pin, the reference, the entry, and the addresses are in one hold of
    `OBJECTS`, after everything that can fail. So no program has an address without a pin, and a
    refused call has pinned nothing.
  - The reference keeps every frame of the object (G1). No call drops it. An unmap, a protect, a close
    of the memory handle, the end of the driver, and the last handle to the device leave it alone.
  - `registry::take_pin` gives a pin back only when the reset of its device is confirmed and the fence
    is over. The kernel thread drops each reference in a hold of its own. The vectors come back after
    the last pin (D13), and only then the device is free or ready.
  - A reset that is not confirmed releases nothing. The pins stay in the entry of the stuck device,
    with or without a handle. Another `device_assign` leaves them there, and its reset releases them
    if it is confirmed. The older object then reads 0 pinned bytes.
  - A device has at most 32 pins, with 512 pages in each and 4,096 pages together. A page counts once
    for each pin that has it. The places are in the entry, so a pin needs no heap memory. Each pin
    charges its pinned bytes to the root ledger until `registry::take_pin` removes it after the
    confirmed reset and fence; a stuck pin stays charged.
  - A driver can still give its device an address that is not from `device_pin`. Without an IOMMU
    nothing stops that (D11).
  - Checked by the `udev-negative`, `udev-stop`, `udev-reset`, `udev-blk`, and `udev-driver` cases.

## The network service

Established in M20 (ADR 0024) and extended in M21–M23, M25, and M26 (ADR
0025–0027, ADR 0029, ADR 0030). The rules hold in user space
(`net-stack`, `netd`, `http-client`, and `fetch`), so a failure there
cannot reach the kernel; the `net-stack`, `net-protocol`, `http-client`,
and `netpeer` host tests and the `netd`, `dns`, `tcp`, `http`, `https`,
`route`, and `ping` QEMU cases check them; `tls-client` and `netpeer`'s
host tests check N7.

- **N1 — Received frames are untrusted.** Every Ethernet, ARP, IPv4,
  ICMP, UDP, and TCP header is validated, in a fixed order, before any
  field is used. A frame that fails is dropped and counted by one reason, and
  nothing is sent, learned, or delivered for it. IPv4 fragments are
  always dropped. UDP reaches only bound ports; the only broadcast taken
  is UDP to `255.255.255.255`. TCP reaches only bound ports (one per
  connection). Without an address, the stack answers nothing.
- **N2 — Everything is bounded.** `net-stack` and `netd` allocate nothing:
  8 ARP entries (with retry, expiry, and eviction rules), 8 UDP ports, 4
  TCP ports, 4 clients, one request in progress per client, 192 bytes of
  ping data, 8 DNS cache entries, 2 TCP connections with 4 KiB buffers
  each way, and fixed frame and message buffers. The service's state is
  one static, never built on the stack. Unsolicited
  ARP messages refresh entries but never create them.
- **N3 — Every request is answered once, and nothing spins.** The service
  attempts one correlated reply for each valid request by its deadline.
  If the reply cannot be queued, it drops that client. A failed device
  normally answers `DeviceFailed`. If an interrupted OPEN may have already
  reached the remote host, it answers `OutcomeUnknown`.
  - The service has one wait set for as long as it runs. A source that must not be read
    now has a paused entry: a client with a request in progress, a connection that is not
    open or whose send buffer has no room for a full message, and a failed device, which the
    service probes once a second. The change of the state changes the entry. A client or a connection that
    is dropped closes its channel, and the entry goes with the handle (W2). So nothing that
    the service does not handle keeps it awake.
  - Each turn does the work that depends on time and then handles each source that is ready
    once: first at most 16 frames, and then one message of each client and connection, and one
    new client. So a client finds what the frames before its request have changed, and one that
    always has a request ready holds up the others for a turn at most.
  - An event counts only for the entry number that it names. If a frame or an earlier
    event of the same turn has ended or paused its client or connection, it is ignored, also if
    a new one has the place already.
- **N4 — Configuration and names come only from matching, valid
  answers.**
  - A DHCP reply counts only for the current transaction ID and our
    hardware address, with well-formed options, the message type the
    state expects, and a usable address, mask, and server; anything else
    is counted and ignored.
  - A DNS response counts only from the configured server's port 53, for
    the query's ID and question; others are counted and ignored, and the
    query keeps waiting. Responses over 512 bytes, truncated, or not well
    formed end the lookup as `BadResponse`.
  - Compression pointers only go backwards, so name parsing always ends.
  - Every retransmission and wait has a bound, and losing the lease takes
    the address away.
- **N5 — A TCP connection takes only what is in order and in its window.**
  - A segment outside the receive window, or acknowledging data never
    sent, changes nothing but an ACK. A RST counts only at exactly
    `RCV.NXT`; any other in-window RST or SYN gets a challenge ACK.
  - Received data is in order and never beyond the buffer's free space,
    which is the window advertised, so a client that does not read stops
    the peer instead of losing data.
  - Retransmissions and window probes back off and are bounded (5 in a
    row, then `TimedOut`); `TIME-WAIT` lasts 2 s. Every connection ends,
    and its slot and port are freed.
  - A client that keeps reading gets exactly one `CLOSE` per connection,
    after all its data. If the device fails, the address is lost, or the
    client's queue or the message memory is full when the connection is
    dropped, the channel can close without one.
  - A connection belongs to the client whose `OPEN` made it. When that
    client's control channel ends for any reason, its streams are aborted
    before its place can be given out again. If a request is in progress,
    this happens once it is answered. A stream is a channel for zero
    handles, so no control end can wait in its queue or be a stream itself
    while its client owns one. So a program that is gone keeps no connection
    unless another program holds its control end.
  - Lack of memory for a message is not a lost client. The data and the
    `CLOSE` stay with the service, which tries again on the next tick.
  - The client sends shutdown at most once and sends no data afterward.
    The service aborts on a wrong-direction or malformed stream message.
    A failed send on an endpoint without `WRITE` ends only that connection.
- **N6 — HTTP responses are untrusted, and a save is whole or absent**
  (M23, ADR 0027).
  - `http-client` parses incrementally under fixed limits: a 4 KiB head,
    32 header lines, a 64-byte chunk-size line, and the caller's body
    limit. It never buffers the body. The body's length has exactly one
    source; a response with two disagreeing ones is refused, never
    guessed at.
  - Every error is final, and `fetch` takes nothing more from that
    connection.
  - `fetch` writes only to a new `file.part`. It renames that over `file`
    and syncs only after a complete 2xx response; otherwise it removes
    `file.part`, and `file` is unchanged. A storage failure during or after
    the rename is reported, and `file` may then hold the new body.
  - Every wait in `fetch` has a bound, and a stalled server ends in
    `timed out` and an aborted connection.
- **N7 — HTTPS fails closed, and certificates are `rustls-webpki`'s
  decision (M25, ADR 0029; M27, ADR 0031).**
  - `fetch` speaks TLS 1.3 only: one suite and one group, with its key
    share, so no HelloRetryRequest. Signatures are ECDSA P-256 and P-384
    and RSA (2,048 to 4,096 bits) with PKCS#1 v1.5 or PSS; the handshake
    takes ECDSA and RSA-PSS only. An `https://` URL never falls back to
    plain HTTP.
  - Before it connects it needs `time()`, `random()`, and the trust
    anchors in `/disk/etc/anchors`. Without any of them it refuses.
  - The server's certificate must:
    - come with at most 5 certificates, and chain through them to an
      anchor (Mozilla's store or the test roots) under RFC 5280
      rules (basicConstraints, server-auth EKU, validity at `time()`);
    - name the host (a DNS name or an IP address);
    - prove the key with `CertificateVerify` over the handshake transcript.
  - A body that ends with the connection must end with `close_notify`.
  - TLS state lives in the program, in statics. Its cryptography uses
    portable backends only, so what runs does not depend on the CPU.
    `tools/check-programs.sh` checks the disassembly of the release programs.
- **N8 — A packet goes to its next hop, and only to a host (M26, ADR
  0030).**
  - A destination on the local network is sent to its own MAC; any other
    to the router's. The router comes from DHCP and must itself be
    another host on the local network; without one, nothing leaves the
    network (`NoRoute`).
  - ARP is asked only for next hops, never for an off-link address.
  - Our own address, the network's own and broadcast addresses,
    `0.0.0.0/8`, loopback, multicast, and reserved addresses are never
    sent to.
  - `net-stack`'s host tests check the choice; in the `route` case,
    `netpeer` checks every frame's MAC and every ARP request.
