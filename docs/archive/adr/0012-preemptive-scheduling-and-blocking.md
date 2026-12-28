# ADR 0012: Preemptive user scheduling, blocking waits, and console input

- Status: accepted (M10); input sharing amended in M11
- Date: 2026-09-30

## Context

After M9, `process::wait` ran a child to completion on the caller's CPU:
- one thread ran at a time;
- a program that never made a syscall froze the kernel, shell included;
- `ring3` kept the only saved kernel context in globals (`RESUME_RSP`,
  `ACTIVE`, the result statics).

Console input was polled by the shell under the console lock, with COM1's
IRQ masked (C1). User programs had no way to read input or wait for time.

M10 adds preemptive scheduling of user threads and blocking waits on one CPU,
without priorities, SMP, or user-space `spawn`/`wait` (M12).

## Decision

**Threads and contexts (`kernel/src/scheduler.rs`).**
- Nine scheduler slots: one per ring-0 stack slot (8 user threads), plus the
  kernel thread. A thread's scheduler slot is its ring-0 stack slot, so the
  queues are fixed arrays, not allocations.
- States: `Free`, `Runnable`, `Running`, `Blocked(Input | Until(tick))`, and
  `Finished(result)`.
- A saved context is a stack pointer (`CONTEXTS[slot]`). `switch_context`
  (naked) pushes the callee-saved registers and `RFLAGS` on the current stack,
  stores `rsp`, loads the next thread's `rsp`, and pops. A thread's ring-3
  state is the interrupt or syscall frame already on its ring-0 stack.
- `prepare_user_stack` builds a new thread's first context: a kernel context
  that "returns" into the `user_start` trampoline, which loads the four entry
  arguments, clears every other register, and `iretq`s (U4).
- On every switch, the scheduler sets `TSS.RSP0` (user threads), CR3 (the
  thread's root, or the kernel's own table for the kernel thread), and the
  running process and root that syscalls use. The `ring3` globals are gone.

**The kernel as a thread.** The boot context becomes the kernel thread. It
runs the cooperative executor (shell task included) and never enters ring 3.
- It is always runnable, so every round-robin cycle reaches it.
- Its idle step (`task::idle`) first runs user threads
  (`run_user_threads`), and halts only if none can run.
- Kernel tasks keep the `Task` interface; the shell is not rewritten.

**Preemption rules (S1, S2).**
- A naked timer entry saves every general register and calls
  `timer_interrupt`. That handler counts the tick, sets the wake flag, and
  sends EOI. Only if the saved frame is at CPL 3 does it charge the tick to
  the running thread and switch to the next ready thread.
- Kernel code, including every syscall, is never preempted. It gives up the
  CPU only at explicit points: `yield`, a blocking syscall, `exit`, a
  contained fault, or the kernel thread's idle step. None of these holds a
  lock. On one CPU, every existing spin lock therefore stays deadlock-free.
- Switches run with interrupts disabled. The scheduler lock is released
  before the stack switch.

**Thread exit (S4).** `exit` and contained faults call `finish_current`.
It marks the thread `Finished(result)` and switches away for good, still on
its own ring-0 stack.
- The stack is reclaimed later, from the kernel thread.
- `try_wait` reaps the result and frees the scheduler slot. Closing the
  process frees the ring-0 stack slot through the M9 object chain.

**Kill (S5).** Destroying a process removes its thread from the scheduler
first, whatever its state (`Runnable`, `Blocked`, or `Finished`). Only then
are its address space and stack released. The destroyer is the kernel
thread, so the victim is never the running thread.

**Waiting.**
- `process::start` hands a thread to the scheduler.
- `process::try_wait` never blocks. It starts a ready process, or reaps a
  finished one. The shell polls it from its task, so `usermode` returns at
  once and reports the child's exit later.
- `process::wait`, a blocking wait for the kernel thread, loops on `try_wait`
  and `kernel_yield` (test kernels only). A blocking wait for user-space
  parents arrives with user `spawn` in M12.
- **User threads block on:**
  - console input (`read`);
  - a deadline in ticks (`sleep`).

  A blocked thread is never switched in until its condition holds (S6). The
  scheduler checks the condition when it looks for the next thread, so a
  wake-up cannot be lost between a check and the block.

**Console input (C1, I1 revised).**
- The COM1 receive interrupt (IRQ 4) is enabled: 1-byte FIFO trigger, OUT2
  set, and the IRQ unmasked at the PIC.
- Its handler moves up to 32 bytes into a 256-byte lock-free ring (single
  producer), dropping bytes when the ring is full. It then sets the wake flag
  and sends EOI. It takes no lock and allocates nothing.
- Consumers (the shell task and the `read` syscall) never run concurrently,
  because neither is preempted, so the ring needs only atomics.
- **Sharing:** once a user thread has blocked in a console `read`, it owns
  the input until it is reaped or killed, like a foreground job. The shell
  reads nothing meanwhile; otherwise, input goes to the shell.
  - *Amended in M11.* M10 gave the reader the input only while it was
    waiting in `read`. A reader that reads a line in several calls is
    runnable between them, and preemptible in ring 3. Under QEMU 8.2 the
    shell took the rest of the line in that gap: the `input` case failed in
    the Ubuntu container. The claim now lasts for the thread's lifetime, and
    the `sched` case checks it deterministically.
  - *Extended in M12.* The kernel shell's `usermode` child owns the input
    from the moment it starts, and a shell handles one line per poll
    (ADR 0015).

**SIMD and FPU policy.** The kernel saves no x87/SSE/AVX state, so it
disables them:
- `CR0.EM` is set, and `CR4.OSFXSR`, `OSXMMEXCPT`, and `OSXSAVE` are cleared;
- any x87 instruction raises #NM, and any SSE/AVX instruction raises #UD;
- both are contained in ring 3 (U8).

The kernel itself is soft-float. Saving SIMD state per thread is future
work, needed before any user program may use it.

**ABI (frozen by rule 9).**
- `READ = 6`: `read(handle, pointer, length)`.
  - It validates like `write` before anything else: the handle names the
    console with `READ`; `length` is at most `MAX_WRITE_LEN`; and the whole
    buffer is in the window and mapped user-writable.
  - It then blocks until input is available, and copies the bytes already
    available, up to `length` (at most 256 per call). It returns the count
    in `rdx`, and a zero-length read returns 0 at once.
- `SLEEP = 7`: `sleep(ticks)` blocks for at least `ticks` timer ticks. A
  deadline past `u64::MAX` saturates, so the thread sleeps until killed.
  `sleep(0)` yields.
- `YIELD = 5` now gives up the CPU to the next ready thread (the kernel
  thread included) and returns when the caller is scheduled again.

## Consequences

- A spinning program no longer freezes the kernel. The `sched` case shows a
  kernel task polled while a spinner is charged ticks. It also shows two
  spinners sharing the CPU, and a sleeper that is not polled.
- The `input` case shows a blocked reader staying off the CPU until input
  arrives, while the shell runs beside it and leaves the input alone.
- The M9 counts return to baseline after exit, fault, and kill (runnable or
  blocked), including threads that exit while others run.
- Round-robin only, with no priorities or time-slice accounting beyond
  ticks. The kernel thread runs at least once per cycle, so a busy executor
  lengthens every user thread's wait.
- The shell depends on the COM1 receive interrupt. A UART that never raises
  it gives the shell no input.
- User programs cannot use x87 or SIMD.
- Still one CPU, and no user-space `spawn`/`wait`, signals, or shared memory.
