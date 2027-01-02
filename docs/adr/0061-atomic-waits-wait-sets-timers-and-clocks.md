# ADR 0061: Atomic waits, wait sets, timers, and clocks

- Status: accepted
- Date: 2026-12-30

## Decision and scope

A thread can sleep until another thread says that a word in memory has changed. A program can watch
many objects and timers through one wait set, and the cost of a wait does not grow with the set. All
deadlines of provisional calls are points on the monotonic clock, in nanoseconds.

| Part | State |
| --- | --- |
| Clocks 1 and 2, `clock_read`, `clock_info`, the offset with its range, and the deadlines of `channel_call`, `thread_wait`, and `device_wait` | Decided here and built, with the numbers 97 and 98 in ABI version 1.9. The runtime makes deadlines. |
| [Waiting for a word](#waiting-for-a-word) | Decided here and built, with the numbers 99 and 100 in ABI version 1.10. The runtime has the two calls as functions. |
| [Runtime locks and detached threads](#the-runtime) | Built. The heap and thread results use the mutex, and the shared address-space handle uses the one-time cell. |
| `object_wait` with the [conditions](#conditions) of channels, processes, threads, and devices | Decided here and built, with the number 101 in ABI version 1.11. It has replaced `channel_wait`. The runtime has the call as a function. |
| 256 handles, 1,024 objects, and the limit of 128 open files and directories under `/disk` ([Limits](#limits)) | Decided here and built. No call and no record changes, so the version stays 1.11. |
| [The end of a process](#when-a-process-ends) in several holds, without wait sets | Decided here and built, in the order of [ADR 0063](0063-delegated-process-control.md#the-end-of-a-process). No call and no record changes, so the version stays 1.11. |
| [Wait sets](#wait-sets) with channels, processes, threads, and the network device | Decided here and built, with the kind 24 and the numbers 102 to 106 in ABI version 1.12. The runtime has the type `WaitSet`. |
| [Timers](#timers) in sets | Decided here and built, as entries with the condition 16, in ABI version 1.13. No call is new. The runtime has the types `Timer` and `TimerEntry`. |
| [`netd` and `wcd` in sets](#which-waits-stay) | Decided here and built. The runtime no longer offers `wait_any`. No call and no record changes, so the version stays 1.13. |
| [Interrupts](#interrupts) and devices in sets | Decided here and built, in ABI version 1.19. No call and no record is new. The runtime has `Event::deliveries`. |
| Everything else below, unless a row names other work | Decided here, not built |
| The clock object, `clock_set`, and reading clock 3 | Later, with the move of the clock to a service in the Service boundary stage |
| Readable and closed for a fault port, in `object_wait` and wait sets | Built in ABI 1.22 with [ADR 0050](0050-exceptions-and-foreign-execution.md). |
| The conditions of jobs, domains, and record queues | Later, with the work that builds each object |
| The policy bit for the date, and the charge for entries | Later, with jobs and quotas in the Service boundary stage |
| Counting the time asleep | Later, with system sleep |
| All of this on ARM64 | Later, with ARM64 user mode in the Service boundary stage |

Priority inheritance, robust locks, and Linux `futex`, `epoll`, and `timerfd` are not included. A
foreign process never reaches a native call ([ADR 0050](0050-exceptions-and-foreign-execution.md)),
so the Linux service implements those three itself.

## Terms

| Term | Meaning |
| --- | --- |
| Word | Four bytes of normal memory at an address that is a multiple of 4 |
| Hold | One stretch of time with the kernel lock, as in [ADR 0045](0045-memory-objects-and-user-copy.md#the-stages-of-a-call) |
| Mark | The sign on a thread that it has to stop, as in [ADR 0059](0059-threads-thread-local-storage-and-vector-state.md) |
| Entry | One object or timer in a wait set, with the conditions to watch |
| Ready list | The entries of a set for which something has happened since they were last found without a condition |
| Deadline | A value of the monotonic clock in nanoseconds. With 0 a call looks once and does not wait for anything to happen. All ones never passes. |

## Clocks

### The model

| | Monotonic clock | Wall clock | Clock with sleep |
| --- | --- | --- | --- |
| Number | 1 | 2 | 3, not accepted yet |
| Value | Nanoseconds since boot, without system sleep | Nanoseconds of UTC since the Unix epoch | Nanoseconds since boot, with system sleep |
| Source | The tick count times 10,000,000 | Clock 3 plus one offset | Clock 1 plus the time asleep |
| Goes back | Never, across threads and CPUs | It can jump in both directions. | Never |
| Who sets it | Nobody | The kernel at boot. Later, whoever holds the clock object. | Nobody |
| Not available | Never | No offset is set, or a policy hides the date. | Until `clock_set` exists |

All of them have a resolution of 10 ms today. The date read at boot is good to one second.

**The tick stays the only source.** [ADR 0055](0055-x86-64-interrupts-and-acpi.md) calibrates a
periodic timer of 100 Hz, and lost ticks stay lost. `ticks` and clock 1 are one counter in two
units, so they never disagree. No planned part needs a finer clock yet: the shortest deadline in a
service protocol is one tick. One can come later, and then only the resolution that `clock_info`
returns changes.

**A deadline has passed when the clock is at or above it.** The kernel rounds it up to a tick, so no
wait ends early by the clock. To sleep for at least a duration, a program adds one resolution to it,
because it can read the clock just before its next step. The runtime does so.

### Calls and units

`clock_read(clock)` returns the value. `clock_info(clock, info)` writes this record:

| `ClockInfo`, 24 bytes | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | resolution | `u64` | The step of the clock in nanoseconds. It does not say how far the clock is wrong. |
| 8 | changes | `u64` | For clock 2: how often it got a new offset or the machine woke from sleep since the reading at boot, which does not count. Otherwise 0 |
| 16 | source | `u32` | For clock 2: 0 none, 1 the hardware clock at boot, 2 a clock object. Otherwise 0 |
| 20 | reserved | `u32` | 0 |

**No timer runs on the wall clock, and nothing wakes a program when it changes.** A program that
waits for a date therefore wakes at an interval of its own choice, reads clock 2, and compares
again.

**The deadline of every provisional call** is an absolute number of nanoseconds on clock 1. This
includes `channel_call`, `thread_wait`, `device_wait`, and `interrupt_wait`. The 1.0 calls `sleep`
and `wait_any` keep relative ticks. So do the times in service messages ([ADR
0043](0043-service-message-format.md)) and in event and audit records ([ADR
0053](0053-event-log-and-audit.md)).

**Why absolute.** A thread that wakes for nothing waits again with the same number, and one deadline
covers several calls. Zircon and `timerfd` have absolute deadlines too. Messages stay relative,
because the receiver starts counting when it reads the request.

**`time` and `ticks` stay** with the promises of [ADR
0044](0044-kernel-abi-version-and-entry-library.md#calls-that-need-no-handle). `ticks` is clock 1
divided by 10,000,000, and `time` is clock 2 in whole seconds.

### Setting the wall clock

An offset is what clock 2 is ahead of clock 3, from 0 to 2^63 - 1 nanoseconds. That range ends in
April 2262, and the sum with the clock always fits 64 bits.

**At boot** the kernel computes the offset from the hardware clock with checked arithmetic. A date
for which it is outside the range counts as no date. This includes dates after the range, which
`time` accepted before, and a reading of 1970 that is smaller than the time since boot.

**Later** a clock object, kind 25, sets it. The kernel makes one at boot and gives the supervisor
the only handle, with `WRITE`, `DUPLICATE`, and `TRANSFER`. This is the grant `clock` of [ADR
0051](0051-system-manifest-and-settings.md). It can travel in a message, because it holds no handle.

`clock_set(clock, offset)` sets the offset. A date would be old by the time the call runs. The
caller computes the offset from clock 3, so that a sleep of the machine before the call does no
harm. Clock 3 becomes readable with `clock_set` or before it.

**A new offset takes effect at once and for everyone.** The offset, the source, and the number of
changes are read and set only in a hold, so no reader sees a new offset with an old number of
changes, or the reverse. The kernel does not spread a change over time or correct the rate. It keeps
the last offset if the service ends, and it never writes the hardware clock.

**System sleep.** Clock 1 stops, so a deadline does not pass while the machine sleeps. On wakeup the
kernel reads the hardware clock again and adds to clock 3 the time since its reading before the
sleep. A negative difference counts as 0. So certificate checks need not wait for an answer from the
network. The offset stays as it was: after boot only a clock object sets it. The number of changes
grows, and the kernel logs the time it added. Who reads the hardware clock once its ports belong to
a service is an [open decision](#open-decisions).

**Hiding the date.** Bit 4 of a job's policy ([ADR 0048](0048-jobs-and-quotas.md)) permits reading
clock 2. The root job has it, and a child cannot have it if its parent lacks it. Without it `time`,
`clock_read`, and `clock_info` return `Unavailable` for that clock. If only the offset is missing,
`clock_info` still answers, with the source 0.

### Everything without a handle

`clock_read`, `clock_info`, `atomic_wait`, `atomic_wake`, and `wait_set_create` join the closed list
of ADR 0044. The first two read a clock, and the last one creates an object charged to the caller.
The two in the middle act on memory that the caller has mapped: waiting needs read access, and
waking other processes needs write access.

**Some CPU instructions also tell a program something.** On x86-64 they are `rdtsc`, `rdtscp`,
`rdpid`, `cpuid`, `rdrand`, and `rdseed`, and without UMIP also `sgdt`, `sidt`, `sldt`, `str`, and
`smsw`. The kernel does not trap them, so a program can measure short times. They are not part of
the ABI, and nothing promises that the time-stamp counters of two CPUs agree.

## Waiting for a word

`atomic_wait(address, expected, flags, deadline)` returns 1 after a wake, and 0 if the word does not
hold `expected`. `atomic_wake(address, count, flags)` returns the number of threads woken. Flag 1 is
**private**. `count` is from 1 to the largest `u32`, which means all.

### Which waits meet

| | Without a flag | Private |
| --- | --- | --- |
| Key | Memory object and offset in it | Address space and address |
| Meets | Every mapping of the object, in any process and at any address | Threads of one process that use the same address |
| `atomic_wake` needs | A mapping with write access now | Nothing. The address is only a number inside the user range. |

- **The flag is a statement by the program.** Both sides must agree. A private wait never sees a
  wake without the flag, and the reverse. Without a flag the result is right for every word, so that
  is the default. Private saves the lookup of the mapping. It also makes a late wake harmless: one
  thread releases a lock, another takes it and unmaps the memory, and the first one then wakes an
  address with nothing behind it.
- **The key is the object, not the page.** A page that leaves memory and comes back, or that a
  copy-on-write mapping copies, keeps its key. A copy-on-write child is an object of its own, so its
  word is not the word of its parent.
- **`atomic_wait` needs read access** in both forms. A consumer can wait on a page that it can only
  read. Waking through the object needs write access, so a reader cannot make others run.
- **32 bits, one width**, as `futex(2)`. `WaitOnAddress` takes 1, 2, 4, and 8 bytes. A later flag
  can add widths.

### No wake is lost

`atomic_wait` runs in the rounds of [ADR
0059](0059-threads-thread-local-storage-and-vector-state.md#one-form-for-every-wait). After the look
at the mark, one hold does this, in this order:

1. If a wake has chosen this thread, return 1. If its mapping has ended, return `InvalidArgument`.
2. Check the mapping, and wait if the range is changing or the page is absent.
3. Load the word with one atomic load, through the kernel's own mapping.
4. If the value is not `expected`, return 0.
5. If the deadline has passed, return `TimedOut`.
6. Register the thread under its key.

Then it parks without the lock. The program that wakes stores the new value first and calls
`atomic_wake` second. A wake works through the waiters that were present at its first hold, in
bounded parts, oldest first, so no hold grows with the number of threads (W1 says the mechanism).
The first hold of the wake and the registration hold of a wait cannot overlap, so there are two
cases:

- **The wake came first.** Its hold released the lock after the store, and step 3 runs after taking
  the same lock. So the load sees the store or a later one, on any CPU and any architecture. The
  wait returns 0.
- **The wait came first.** The wake finds the registered thread. It writes "chosen" into the
  thread's record and sets the wake flag. A thread that has not parked yet finds the flag in the
  park.

**A wake is exact.** The waker takes the thread out of the registrations itself. A chosen thread
returns 1 also if its deadline passes or its page goes away before it runs. The kernel chooses the
thread that has waited longest, but does not promise this order.

**A thread that has to stop takes no wake from others.** A wake skips a thread that has a mark. A
chosen thread that finds a mark in its next round passes the wake on in that same hold, to the next
waiter under the same key. So the number that `atomic_wake` returns stays right. One case is left:
the call has returned 1, and the thread is ended before its program acts on it. The kernel cannot
see that.

**A program that shares a word with a process that can end on its own**, or that it does not trust,
therefore wakes all, waits with a deadline, or also watches a channel to it. A reader of the page
can take a wake too.

**A result of 1 is still a hint**, as in Linux and Zircon. A new use of the same memory can receive
a late wake meant for the old one. The program looks at the word again.

### What ends a wait

| Event | The waiting thread |
| --- | --- |
| Its range is unmapped, or loses read access | `InvalidArgument`, also if something else is mapped there before it runs |
| Its range becomes read-only | Goes on |
| A guard of the mapping is revoked ([ADR 0049](0049-revocation-domains.md)) | `InvalidArgument`, because the withdrawal counts as an unmap |
| The last handle to the memory object is closed | Goes on, because the mapping keeps the object. |
| A handle is closed or moved | Goes on, and is not woken. A wait on a word depends on no handle. |
| The page leaves memory | Goes on. The next check brings it back or returns `PageUnavailable`. |
| Its process ends or is killed | Never returns |
| Another process that shares the word ends | Goes on. If that process held a lock, nobody releases it. A deadline or the closed channel of the peer has to end the wait. |

**The hold that finishes the change of a mapping ends the waits.** An address space has one set with
all threads that wait on a word in it, for both forms of the key. A memory object has a second one
with those that wait without the flag. The record of a thread has the address of its word beside the
key. The last hold of an unmap, a protect, or a withdrawal looks through the set of the address
space, compares each address with the range, takes the threads that it finds out of both sets, and
notes that their mapping has ended. So none of them can take a wake that is meant for the next user
of the address.

A thread that still waits for its page does not wait on the word yet. It checks the mapping that it
finds, and no wake meets it. If the page comes together with the deadline, steps 4 and 5 decide: 0
for another value, and `TimedOut` for the same one.

### Who pays

There is no table of futexes and no allocation, so a wait never fails for lack of memory. A thread
has at most one such wait. Its key, its address, its place in the order, and "chosen" or "ended" are
fields of the thread object, which the thread's job pays for. There are 32 threads today, so a set
is one machine word and a wake looks at 32 records at most. When jobs remove that limit, an index by
object and offset, and one by address space and address, take the place of the sets. Otherwise a
program that can only read a page could make every wake on it slow. No call changes.

**No requeue.** Linux and Zircon can move waiters from a condition variable to its mutex. A process
has at most 16 threads, and Rust's condition variable does without it. A later call can add it.

## Conditions

The same conditions work in `object_wait` and in a wait set. An argument is any combination of bits.
A condition says that a call is worth trying, and the call can still find that another thread was
faster.

| Bit | Name | Object | Right | Holds while |
| --- | --- | --- | --- | --- |
| 1 | readable | Channel | `READ` | A message is queued, or the other end has no writer left. |
| | | Fault port | `READ` | The port is open and a report waits. |
| | | Record queue | `READ` | It has a record that is not confirmed. |
| | | Interrupt, in a set only | `READ` | The count is above the last acknowledgment, or the device is not running any more. |
| 2 | writable | Channel | `WRITE` | The other queue has room, or the other end has no reader left. |
| 4 | closed | Channel made by `channel_create` | `WRITE` | The other end has no reader left. |
| | | Fault port | `WRITE` | The receiver is gone and the reaper has moved all reports away. |
| 8 | settled | Process | `READ` | It has ended, its exit can be read, and [everyone who watches its new channels](#when-a-process-ends) has been told. Its handles and its memory are gone ([ADR 0063](0063-delegated-process-control.md)), and every foreign process created on its ports has settled ([ADR 0050](0050-exceptions-and-foreign-execution.md#when-a-port-closes)). |
| | | Thread | `READ` | It has stopped. |
| | | Job | `READ` | It has ended. |
| | | Domain | `READ` | It is quiesced or stuck. |
| | | Device | `READ` | It is not preparing or stopping. |
| 16 | timer | None, in a set only | | See [Timers](#timers). |

**A stuck domain** can become quiesced later, and nobody can wait for that. A program pauses such an
entry and looks at the domain again from time to time, until the work on revocation wants a
condition for it.

`object_wait(handle, conditions, deadline)` waits for one object and returns the watched bits that
hold. It has replaced `channel_wait`, which watched up to eight channels. A wait for room on one channel and
for something on another object at once needs a set.

**Settled of a process has one definition in the kernel.** `wait` and `object_wait` both follow it. A
process has settled at the end of its teardown, when its handles and its memory are gone and everyone
who watches its channels [has been told](#when-a-process-ends). Before the end of a process was split
into steps, it had settled once its last thread had stopped.

The network device is polled. Until its driver leaves the kernel, it has the condition readable in a
set. Each round looks at it once, and the thread parks until the next tick at most. An entry for it that
shows no frame counts as one look in every round.

**The table is `objects/conditions.rs`.** It says for each object which conditions it has, whether one
holds, which right it needs, and where a thread waits for it. `object_wait` and the sets both read it.
A call that changes an object names the conditions that can have become true in one place, which wakes
the threads and signals the entries.

## Wait sets

### The object

A wait set has the kind 24. `wait_set_create(capacity, flags)` takes the memory for all its entries
at once, from 1 to 1,024, and the flags are 0. So an add never fails for lack of kernel memory, and
the job of the set pays a known amount.

`READ` allows `wait_set_wait`. `WRITE` allows adding, changing, and removing entries. `DUPLICATE`
allows copies in the same process. There is no `TRANSFER`. A set belongs to the process that made
it, because its entries name handles of that process. So no set can lie in a queue and close a
cycle.

**The sets of one process have at most 2,048 entries, and all sets together 8,192**, which is 528
KiB of the 4 MiB heap. The capacity counts, not the use. Until jobs charge for entries, four
programs together can use up this allowance for all programs.

### Entries

`wait_set_add(set, record)` returns an entry number. `wait_set_change(set, entry, record)` and
`wait_set_remove(set, entry)` use it. A set never gives out the same number twice.

| `SetEntry`, 48 bytes | Field | Size | Object | Timer |
| --- | --- | --- | --- | --- |
| 0 | handle | `Handle` | The object | 0 |
| 8 | key | `u64` | Any value, returned with each event | The same |
| 16 | conditions | `u32` | Any of the bits 1, 2, 4, and 8. 0 pauses the entry. | 16 |
| 20 | flags | `u32` | 1 once | 0 |
| 24 | deadline | `u64` | 0 | The first time it is due |
| 32 | period | `u64` | 0 | Nanoseconds, 0 for one shot |
| 40 | reserved | `u64` | 0 | 0 |

- **An add checks the conditions in the same hold.** If one holds already, the next wait reports it.
  So the program need not look before it adds.
- **Conditions are levels.** An entry is reported by every wait for as long as a condition holds. A
  service reads one message and comes back for the next. With an edge it would have to drain each
  channel to the end, and one busy client could keep it there.
- **Once.** The entry is paused after one report. `wait_set_change` arms it again and checks the
  conditions in the same hold. Threads that share a set use this, because otherwise two of them can
  get the same channel.
- **A change** replaces everything except the handle, which has to be the same number as in the add.
  An object never becomes a timer, or the reverse. This is checked before the handle in the record.
- **The number can come too late.** If another thread already waits on the set, it can get the event
  before this one has stored the entry number. A program that compares numbers adds the entry
  paused, stores the number, and then arms it with a change. A timer is added with the deadline all
  ones instead.
- **Duplicates are allowed**, up to 4 entries of one process for one object, in all its sets
  together, and at most 128 entries for one object across all processes (including paused and
  closed sets). A refused add past either cap returns `OutOfMemory`, like a full set. Every
  change of the object walks through its entries, so the explicit 128-entry cap preserves the
  walk bound even after the 32-process limit is removed. One program that controls 32 processes
  with handles to a shared object can fill all 128 slots; a 33rd watcher then sees `OutOfMemory`
  from `wait_set_add` until jobs add per-job quotas.
- **An interrupt has one entry.** While it exists, `interrupt_wait` with deadline 0 acknowledges as
  usual. Any other deadline returns `Busy` with no effect. The reverse holds too: while a thread waits
  in `interrupt_wait`, an add is `Busy`. A paused entry counts as one.
- **A device** has the condition settled, in a set as for `object_wait`. An entry reports every state
  but preparing and stopping, so a program adds it when it waits for the end of a reset. At the end of a use
  the device keeps stopping until its last [pin](0060-device-access-from-user-space.md#memory-for-the-device) and
  its vectors are back, so the event comes after that.
- **A set in a set** is refused with `WrongKind`. It would bring cycles and a walk of unknown depth
  into each send.

### Reports

`wait_set_wait(set, events, count, deadline)` returns the number of events, from 1 to `count`.
`count` is from 1 to 64. An empty set can be waited on.

| `SetEvent`, 32 bytes | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | key | `u64` | From the entry |
| 8 | entry | `u64` | Entry number |
| 16 | conditions | `u32` | The watched conditions that hold now. 0 if the entry is lost |
| 20 | flags | `u32` | 1 lost |
| 24 | value | `u64` | Timer: how many times it was due. Interrupt: the count, or 0 if the device is not running any more. Otherwise 0 |

**Each event is checked again in the hold that reports it.** After that another thread, or an
earlier event of the same batch, can change things.

**Fairness.** The ready list has an order. A wait takes entries from the front. Timers that have
become due join the back like every other entry, so neither timers nor channels can hold up the
other. A due timer leaves the heap, and gets its count and its next time when it is reported. So it
moves at most once before each report, however short its period is. An entry that is reported and
stays ready goes to the back when the round is over. So one call reports it at most once, and no
ready entry is reported twice before every other entry that was ready with it has been reported
once. `wait_any` returns the first ready handle in the order of the array, and a client that
never stops hides the ones behind it.

**One round looks at 128 entries at most**, and moving a due timer to the ready list counts as one
look. When the timer's turn on the list comes, in the same round or in a later one, that is another
look. A round can meet entries that were ready and are not any more. Each of them was put on the list
by one change, and the round takes it off. If the round finds nothing to report and more is left, the
call goes on in another hold without parking. So a set in which 128 timers are due needs a second hold
before the first report, and one in which all 1,024 are due needs nine at most.

**One round has one time.** It reads the clock once, for the timers and for the deadline of the call. A
timer that is due at the deadline is therefore reported.

**The pages of the array.** If an event is there and a page is absent, the call waits for the page,
also after the deadline. Otherwise a program that only polls might never get the event. The events
stay in the set until they can be written.

**Several threads can wait on one set.** An entry that becomes ready wakes all of them. The first
one takes the event, and the others find nothing or something else and go on. Waking only one would
need a rule for a woken thread that then fails, for example because the page of its event array
cannot be supplied.

### When a handle goes away

| What happened to the handle in the entry | The entry |
| --- | --- |
| The program closed it, moved it in a message, reply, or `process_install`, or used `handle_replace` | Is removed in the same hold, without a report. This also holds in a set that is being closed. |
| A guard of the handle was revoked | Is reported once as lost, with its key, and is then gone. A paused entry too |
| Another handle to the same object was closed or revoked | Stays |
| A send with this handle failed, and the handle stays | Stays |

**The program's own action needs no report.** It knows what it did, and a late report could carry a
key that already belongs to a new client. `epoll`, `kqueue`, and Zircon are silent too, `epoll` only
with the last copy of a descriptor. With several threads, or with events that the program has read
but not yet handled, the entry number tells an old client from a new one.

**A revocation comes from outside**, so the set says it. A dead entry reports nothing else from the
revocation on. The loss is reported at the latest when the withdrawal reaches the entry. It needs no
memory, because the entry itself is the report and keeps its place. Only the report and
`wait_set_remove` take it away, and closing the dead handle does not.

### Cost

An object has a list of the entries that watch it. An entry needs no reference to the object,
because its handle holds one. In the hold of a change it walks that list, puts each entry that
watches this condition on the ready list of its set, and wakes the threads of that set. A thread
registers once in a round, so it is woken once. The walk skips entries that are on the list already and those of a set that is being closed. A send
to a channel with one watcher touches one entry, however many the set has. At worst it touches all entries of the object.

### Closing a set

The hold that drops the last handle marks the set as closed and puts it at the end of a list of closed
sets. The list is linked through the sets, so it needs no memory. The `close` then takes the sets apart,
from the first one to its own: it takes the entries out of the lists of their objects, 64 in each hold,
and returns when its own set is gone. So the program can use the room and its interrupts again at once.
If the thread is ended in the middle, it has nothing to hand over. The reaper goes on with the list,
and the process waits before closing its handles and before settling while any closed set of its own
remains on the list. So these entries are out too before the process counts as settled. A thread that
waits on a set whose handle another thread closes gets `InvalidHandle`.

Two threads that close two sets at once work on one list, and the later one can take steps for the
earlier one. A `close` leaves the sets behind its own alone, so programs that go on closing sets do not
hold it up. No set stays behind: each one on the list has a `close` that has not returned yet, or its
thread had to stop and the reaper takes it.

### When a process ends

ADR 0059 lets the peers of a process see its end in one hold. With 256 handles that hold must not
also walk every list. So the work is split. [ADR 0063](0063-delegated-process-control.md) has the
whole order of the end, for all processes:

1. **One hold changes only state.** The hold that takes off the last thread also stops up to 15
   threads that never started. It gives the process to the reaper and changes nothing that a peer
   sees. The first step of the reaper for this process is a hold of its own. In it every end of a new
   channel that the process holds loses the reader and the writers that the process had. Its sets are
   marked as closed. Everyone who looks from now on sees this. The step looks at up to 256 handles,
   and it walks no list of entries.
2. **Later holds tell the others.** They are steps in the turn of this process, and the reaper gives
   each ended process one step in turn. The sets go first, 64 entries in each hold. Then each hold
   tells the threads and entries that watch one end. The ends stay alive in the table of the process
   until that is done, so nothing needs memory. After its signal an end leaves the table without a
   second change of its rights. Its reference is dropped in the same step. If its handle had `READ`,
   its queue is emptied outside the hold, also if somebody still has a handle to the process or
   another handle to the end.
3. **The teardown** closes the other handles, and then empties the address space.
4. **The process is settled.** Now `wait`, `process_exit_info`, and those who wait for the process
   see its end.

Ends of old channels close in the teardown, as today, and so before the process is settled. A thread
that starts to wait at a peer in between checks the state in the hold in which it registers, so it
does not wait at all.

### Interrupts

An interrupt handler takes no kernel lock (I3), so it cannot touch a set. A fixed array has one bit
for each interrupt source. The handler raises the count of ADR 0060 and then sets the bit. A second
array says which interrupt object got each source last, and only the kernel lock covers it.

- **A set has a mask of its sources.** "One of these bits is set" is a condition of the park, as
  input and time are. The scheduler looks at it when it chooses a thread, so nothing depends on a
  turn of the kernel thread.
- **The next round** clears each bit that it finds, puts the entry on the ready list, and checks the
  count as for every other entry. It also wakes the other threads of the set, because the bit no
  longer does so and this round can still fail.
- **Adding or removing a source** wakes the threads of the set, so that they park with the new mask.
- **The mask has the sources of all entries, also of paused ones.** A message for a paused entry
  costs one round that finds nothing. The handler masks an MSI-X source at the second message without an
  acknowledgment. The serial source counts receive edges and has no mask. Its line stays asserted
  while the receiver has unread input. A pause changes no mask. The change that arms the
  entry looks at the count.
- **All bits of a round are taken before its first look,** and the entries behind them go to
  the back of the ready list. The ready bits cover at most 190 message sources and the serial
  source. This move
  does not count against the 128 looks of the round, and the look at each entry does.
- **A bit can be old.** An acknowledgment leaves it set, and the next round then looks once and
  finds nothing.
- **The end of a use** takes the source out of the mask in the hold that stops the device, and signals
  the entry. A remove and a close of the interrupt do it in the hold that takes out the entry. A set that is
  closed takes its mask with it, and nobody waits there any more. When a source goes to its next owner, its count starts at 0 and its bit is cleared under the lock of the source. So nothing
  of one use shows up in the next one.
- **The entry stays after the end of the device** and is readable until the program removes it.
  Its value is 0 then, because the source can already count for another driver. `interrupt_wait` returns
  `NotFound`. Every wait reports the entry from then on and returns at once, so a driver removes it, or closes
  the interrupt, when it sees the 0. An interrupt whose device has ended can also be added, and is reported at once.
- **`interrupt_wait` with deadline 0 acknowledges.** The driver calls it after an event with the
  count that it has handled. If more has come, it gets the new count at once. Otherwise it gets
  `TimedOut`, and the acknowledgment holds.

## Timers

**A timer is an entry in a wait set and no object.** A one-shot timer is due once at its deadline. A
periodic one is due at its deadline and after each period.

- **One report for all that was missed.** The value of the event is the number of times the timer
  was due since the last report. A slow program gets one event with the value 5, not five events.
- **The grid stays.** The next time is the last one plus the period, in nanoseconds and not in
  ticks, so no period drifts. If the next time does not fit 64 bits, or is all ones, the timer is
  never due again.
- **A one-shot timer is paused after its report**, as if its deadline were all ones, and
  `wait_set_change` starts it again.
- **Cancelling** is `wait_set_remove`, or a change to the deadline all ones. After either call
  returns, no wait reports the old time. A change also drops what was due and not reported. An event
  that was read before stays read.
- **A deadline in the past** is due at once. All ones is never due.

A set keeps its timers in a heap by deadline. The thread that waits parks until the earliest of its
own deadline and the first timer. So there is no global timer queue, and the interrupt handler does
no work for a timer. An add or a change that makes the first deadline of the set earlier wakes the
threads of the set, and no other one does.

**No thread sleeps past a timer.** A thread that parks has found the ready list empty, so every timer
that can pass is in the heap, and the thread parks until the first one at the latest. After that the
first deadline becomes earlier only by an add or a change, which wake the thread, or because another
thread reports a timer and gives it its next time. But that timer was due, so the first deadline had
passed, and the thread that parked goes on as well. For the same reason a thread can put a timer on the
ready list and then fail or end: every other thread was parked until that time at the latest.

**An entry is in the heap or on a list, and never in both.** A timer knows its place in the heap, so a
change and a remove take it out anywhere, in at most 11 levels. A timer that is never due is in
neither. The slot of an entry has either what an object needs or what a timer needs, so it did not
grow. The heap is an array of two bytes for each entry, which `wait_set_create` takes with the slots.

**No slack and no shortest period.** Slack lets a kernel join deadlines that lie close together,
which the tick does already. The reserved field can hold a slack when the clock gets finer. A period
below the resolution makes the timer due at each tick.

## Which waits stay

**A call that gives a value stays. A call that only says "look" is `object_wait` or a set.**

| Call | Fate |
| --- | --- |
| `wait_any` | Kept for 1.0 programs until the break, then removed. No program in the tree uses it, and the runtime does not offer it. |
| `wait` | Removed at the break, as ADR 0044 says. `object_wait` with settled, then `process_exit_info` |
| `channel_wait` | Gone. It was provisional. No call gets its number 73 again, and a call with it returns `InvalidArgument` like every unknown one. |
| `channel_call`, `thread_wait`, `device_wait`, `interrupt_wait` | Stay, with a deadline. They return a reply, an exit, a state, and a count. |
| `sleep`, `ticks`, `time` | Stay as ADR 0044 says |

A sleep until a deadline needs no new call. It is `atomic_wait` on a private word that nobody wakes.
A late wake for an old use of the address can still end it, so the runtime repeats it until the
deadline.

**Services.** `netd` has one set with the network device, its connect endpoint, its clients, and
its connections. A client with a request in progress is paused instead of left out. So is a connection
that is not open, or whose send buffer has no room for a full message, and a device that has failed. The
nearest of its own deadlines is that of the wait. Its protocols already keep their own times, so timers in the set
would be a second copy of these. `wcd` has no rotation of clients of its own, because the set has
one. `wait_service` uses `object_wait`.

**One turn of `netd`** does the work that depends on time, waits once, and handles each event of that
wait. It takes the frames first, at most 16, and then one message of each client and each connection,
and one new client. So nothing that is ready waits longer than a turn. The set lists the device behind the
clients that are ready, but a frame can change what a client finds. The last ACK of a connection, for
example, frees the place that an `OPEN` of the same turn needs. A frame or an earlier event of a turn can
end or pause the client or the connection of a later one, and even give its place to a new one. The
service finds the source of an event by its entry number and passes over a paused one, so an event whose
source is gone finds nobody. `wcd` takes one event from each wait, and one
event is never out of date.

## The runtime

The locks in `runtime/native` use private words. A panic ends the program, so locks do not poison.

| Type | How | Used by |
| --- | --- | --- |
| `Mutex` | One word: 0 free, 1 locked, 2 locked and perhaps waited for. An unlock that finds 2 wakes one thread. Without contention there is no call. | The heap, programs with threads |
| `Condvar` | One word that counts notifications. A wait reads it before it releases the mutex. | Programs with threads |
| `Once` | One word: not started, running, running and waited for, done. The end wakes all. | The runtime's own statics |
| `WaitSet`, `Event`, `Deadline` | The calls above. `Deadline::after(duration)` adds one resolution. A sum that does not fit is all ones. | Services |

- **A thread that has waited for a `Mutex` takes it with 2, not 1**, because others may still wait.
- **The count of a `Condvar` wraps.** If exactly 2^32 notifications come between the read and the
  wait, that wait misses them. Rust's standard library accepts the same.
- **Parking a thread** is one more use of a word. It is not built before a program needs it. Rust's
  standard library builds all its locks and its parking on wait, wake one, and wake all, so these
  two calls are enough for a later port.
- **The heap lock and thread results** use the mutex. A contender used to yield repeatedly.
  With priorities or several CPUs, that can keep the owner from running. The shared
  address-space handle uses the one-time cell. These changes remove `spin` from the runtime.
  Recursive acquisition of a mutex blocks. Calling `call_once` on the same cell from
  its initializer also blocks, while `get` returns no value until initialization finishes.
- **Wait errors end the program**, except that a finite condition-variable wait returns a timeout
  after it reacquires the mutex. `PageUnavailable` means that the kernel cannot supply the lock's
  page. `InvalidArgument` means that it has rejected the wait word or that the mapping has ended.
  An unexpected timeout on an infinite wait, any other error, or a refused private wake also
  panics. A private wake carries only an address. It is valid even after another thread frees the
  memory, and a waiter that receives it checks the state again.

**Detached threads.** A dropped `JoinHandle` adds its thread to a list before releasing its
reference to the result. Each `spawn`, `join`, or drop walks the list once and polls each handle
with deadline 0. A detached thread keeps its handle until a poll finds it stopped. A thread that
polls itself gets `InvalidArgument`, which counts as still running. A self-join also returns
`InvalidArgument` and detaches the thread.

- **The last reference owner destroys an unused result in place.** The worker does so if the
  join handle has released its reference. If the worker has released its reference first, the
  thread dropping the join handle does so. The list holds no result.
- **The range is freed only after the thread stopped, its closure returned, and the worker
  released its result.** If the worker leaves with `thread_exit` inside the closure or while
  destroying the result, its handle can be collected, and its range stays until process exit.
  Values on its stack can still be in use.
- **`spawn` allocates the list item** before the thread starts. A drop can detach a thread even
  when the heap has no space.
- **The list lock covers linking, polling and unlinking entries.** Unmapping, closing handles,
  and freeing entries happen after release. A result can hold another `JoinHandle` whose
  destructor takes the list lock. The heap and list locks are never held together.
- **There is no background sweep.** If a detached thread stops and no later `spawn`, `join`, or
  handle drop runs, its handle and range remain until the process ends.

## Calls and records

The provisional numbers start at 97, after those of ADR 0060, in this order. If these calls are
merged first, they start at 85. Each step of the plan that changes a call raises the minor version.

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `clock_read` | clock `u32` | None | Nanoseconds |
| `clock_info` | clock `u32`, pointer to `ClockInfo` | None | 0 |
| `atomic_wait` | address, expected `u32`, flags `u32`, deadline | None | 1 or 0 |
| `atomic_wake` | address, count `u32`, flags `u32` | None | Number of threads |
| `object_wait` | handle, conditions `u32`, deadline | By condition | The watched bits that hold |
| `wait_set_create` | capacity `u32`, flags `u32` | None | Handle |
| `wait_set_add` | set, pointer to `SetEntry` | `WRITE` | Entry number |
| `wait_set_change` | set, entry `u64`, pointer to `SetEntry` | `WRITE` | 0 |
| `wait_set_remove` | set, entry `u64` | `WRITE` | 0 |
| `wait_set_wait` | set, pointer to `SetEvent`, count `u32`, deadline | `READ` | Number of events |
| `clock_set` | clock object, offset `u64` | `WRITE` | 0 |

Object kinds: 24 wait set, 25 clock. All entry numbers are above 0.

### Failures

The order is that of the [stages of a
call](0045-memory-objects-and-user-copy.md#the-stages-of-a-call). For one call the first row that
applies wins, and no failure has an effect. These rows are the same everywhere and are not repeated:

- A handle among the arguments is stale, dead, of another kind, or lacks the right: `InvalidHandle`,
  `Revoked`, `WrongKind`, `AccessDenied`. `Revoked` comes with ADR 0049.
- A `u32` argument does not fit 32 bits: `InvalidArgument`.
- For `object_wait` only a stale or dead handle comes first. Then the rows below apply in their order,
  because the conditions decide which right is needed and whether the kind supports them. The same
  holds for the handle in a `SetEntry`, after the values of the record. A paused entry has no
  condition, so it needs no right, but its handle must be of a kind with conditions.
- A record or an array is outside the range, not mapped, or without the access: `InvalidArgument`.
  One of its pages cannot be supplied: `PageUnavailable`.

| Call | Case | Result |
| --- | --- | --- |
| `clock_read`, `clock_info` | A clock other than 1 and 2. Later 3 is accepted too. | `InvalidArgument` |
| | A policy hides clock 2. For `clock_read` also: no offset is set. | `Unavailable` |
| `atomic_wait` | An unknown flag, or an address that is no multiple of 4 | `InvalidArgument` |
| | A wake has chosen the thread. | 1 |
| | The mapping has ended while the thread waited. | `InvalidArgument` |
| | The word is outside the range, not mapped, not readable, or in device memory. | `InvalidArgument` |
| | The page cannot be supplied, or has not come by the deadline. | `PageUnavailable`, `TimedOut` |
| | The word does not hold `expected`. | 0, also if the deadline has passed |
| | The deadline has passed. | `TimedOut` |
| `atomic_wake` | An unknown flag, a count of 0, or an address that is no multiple of 4 or outside the range | `InvalidArgument` |
| | Not private, and the word is not mapped, not writable, or in device memory | `InvalidArgument` |
| | Nobody waits. | 0 |
| `object_wait` | No condition, an unknown bit, or timer | `InvalidArgument` |
| | The kind has no conditions at all, or it is an interrupt, a network device, or a wait set. | `WrongKind` |
| | The kind has conditions, but not all of those asked for, or closed on an old channel | `Unsupported` |
| | The right for one of the conditions is missing. | `AccessDenied` |
| | The caller's own thread | `InvalidArgument` |
| | One holds. | The watched bits that hold, also if the deadline has passed |
| | The deadline has passed. | `TimedOut` |
| `wait_set_create` | A capacity of 0 or above 1,024, or a flag | `InvalidArgument` |
| | More than 2,048 entries in the process or 8,192 in all, no memory, no object, or no handle slot | `OutOfMemory`, later `QuotaExceeded` |
| `wait_set_add`, `wait_set_change`, `wait_set_remove` | A value in the record that its table does not accept | `InvalidArgument` |
| | Change and remove: no such entry | `NotFound` |
| | Change: another handle than in the entry, or a timer made of an object, or an object of a timer | `InvalidArgument` |
| | The handle in the record | As for `object_wait`, but interrupts and the network device are accepted |
| | Add: a second entry for an interrupt, also in another set, or a thread is blocked in `interrupt_wait` | `Busy` |
| | Add: the set is full, or the process has 4 entries for the object. | `OutOfMemory` |
| `wait_set_wait` | A count of 0 or above 64 | `InvalidArgument` |
| | An event is there, and a page of the array cannot be supplied. | `PageUnavailable`. The events stay. |
| | An event is there. | The number, also if the deadline has passed |
| | The deadline has passed. | `TimedOut` |
| `clock_set` | An offset above 2^63 - 1 | `InvalidArgument` |
| | No room in the audit queue ([ADR 0053](0053-event-log-and-audit.md)) | `AuditUnavailable` |

The driver of a device can map its registers, and these rows refuse a word there. A private wake looks at
no mapping, so it returns 0 there: no thread can wait at such a word.

A wake through the object waits while the range is changing. It does not need the page. All of the
array of `wait_set_wait` has to be writable, and only as many events as the result counts are
written.

## Limits

One set with 64 channels did not fit the old tables. A process had 16 handles, and 64 channels are
128 objects, which was all the kernel had. These limits have risen before the sets, and jobs remove
them later:

| Limit | Before | Now | What has changed with it |
| --- | --- | --- | --- |
| Handles in a process | 16 | 256 | The table is on the heap, where it takes 3 KiB. Only the 24 bytes that name the allocation move over a kernel stack. The teardown keeps no array of that length, because the table itself is its list. A heap without room for the table refuses the new process with `OutOfMemory`. |
| Objects | 128 | 1,024 | The table is on the heap too, and is made at boot. The record of a thread has an allocation of its own, so an entry has 96 bytes and not 184. The table takes 96 KiB, and nothing in the image. |

A handle has 16 bits for the slot, so 256 slots do not change its format.

**Memory for 1,024 objects.** The kernel's heap has 4 MiB. The largest load that was measured is 992
ends of new channels with full queues. With four messages of 256 bytes and eight handles in each queue,
2,681,280 bytes are in use. The files of the RAM root take 1,060,864 of these. If they took their
whole budget of 2 MiB, 476,736 bytes would still be free. The bytes of all messages have a budget
of 1 MiB, which that load uses almost completely, so longer messages do not add to it. As many ends of old
channels, which reserve their queues when they are made, need 2,427,328 bytes.

**Memory for wait sets.** A slot of a set has 64 bytes, and its place in the heap of the timers 2, so
8,192 entries take 528 KiB. Each set has another 128 bytes. Twelve sets of four programs with all 8,192
entries take 542,208 bytes. Beside the largest load above, 970,816 bytes would still be free. If the
files of the RAM root also took their whole budget, the heap would be too small by 65,472 bytes.
`wait_set_create` takes its memory at once, so it is one of the calls that would return `OutOfMemory`
then.

**Memory for interrupts.** The bits take 32 bytes, and the array of the last owners 1 KiB. Both are in the
image. Each set has a mask of 32 bytes, and so has the record of each thread that waits.

These numbers leave out two things. An end that was used for a `channel_call` also has a record for 16
calls, and memory objects have lists of their pages. The budgets of the RAM root, of messages, and of
page lists together are larger than the heap. The heap has no part that is set aside for one kind of
object. A call that finds no room there returns `OutOfMemory` and leaves nothing behind.

**Files on the disk.** At most 128 files and directories together are open under `/disk`. `open`
checks this before it creates or truncates anything and returns `OutOfMemory`. The volume counts its
own open nodes, one for each `File` or `Directory` object, so there is no second count that could
differ. A copy of a handle, a grant, and a moved handle name the same object and need no place. The
limit holds for each kind of volume that is mounted there. The FAT32 volume has room for 128 pins, so
it never runs out of them after `open` has created a file (V4). Files elsewhere have no such limit.

## Together with several CPUs

The wait-set machinery supports several CPUs. The serial interrupt source has the boot-CPU
condition in D13. The record on several CPUs builds on this section. These are
the longest holds that this work adds. None covers a park, a page wait, or a wait for another CPU.

| Hold | At most |
| --- | --- |
| A round of `wait_set_wait` | 128 looks, and 64 events with 2 KiB to copy. A timer that a look moves to the ready list, or that is reported, moves through 11 levels of the heap. Before the looks, one step onto the ready list for each interrupt that has its bit set, 191 at most, including serial input. The first one also wakes the threads of the set. A look at a message interrupt or a device searches the list of up to 128 functions in this estimate. It was calculated for the 190 device vectors and comes to about 260,000 instructions in release. The serial source adds one ready bit and has no PCI lookup. [Calculation in ADR 0062](0062-several-cpus.md#a-round-with-interrupts) |
| A change of one object, such as a send, and an add | A walk of 128 entries, and one wake of up to 32 threads |
| A send or a call that moves 8 channel ends | For each end, a walk of its 128 entries and of the 128 of its peer. With the peer of the channel itself 2,176 entries |
| `atomic_wake`, and the end of a mapping | 32 waiting threads |
| One step in closing a set | 64 entries |
| The hold that ends a process, or takes off its last thread | 15 threads that never started |
| The hold that takes the rights of an ended process | 256 handles, without a walk |
| Each later hold there | One end with 128 entries, or 64 entries of a set |

- **Interrupt sources.** A handler raises the count, sets the bit, and only then looks for an idle
  CPU to interrupt. A CPU that goes idle says so first and then looks at the conditions of the
  parked threads, these bits included. Both sides need a full fence between the two steps. A round
  clears a bit before it reads the count. The array has no lock. Its 256 bits are four more words to
  compare for each parked thread whose set has a source.
- **The load of `atomic_wait`** reads all four bytes at once. A copy byte by byte would not do, also
  if each byte is atomic.
- **Marks** are set in a hold, and `atomic_wake` looks at them in its own.
- **Clock 2** is read and set in a hold. Clock 1 is one atomic counter that one CPU advances, so a
  read on another CPU that follows a read here is not smaller.
- **A record that is written where the kernel lock cannot be taken**, such as a kernel log line,
  cannot signal a set directly. The record queue of ADR 0053 needs a bit for that, as interrupts
  have.
- **`str`** tells a program its CPU if the kernel finds its data through the task register, see
  [open decisions](#open-decisions).

## Changes to earlier records

| Record | Change |
| --- | --- |
| [0044](0044-kernel-abi-version-and-entry-library.md) | Five calls join the closed list, and three open decisions are settled. The offset counts from clock 3, which equals the monotonic clock until system sleep exists. |
| [0046](0046-handles-and-messages.md) | `channel_wait` and `WaitEntry` are gone. The timeout of `channel_call` is a deadline. One that has passed, 0 included, returns `TimedOut` without an effect. |
| [0048](0048-jobs-and-quotas.md) | Policy bit 4. A device interrupt sets a bit outside its object. The limits in "Today" are the new ones. The limit of entries for one object has to be decided again. |
| [0049](0049-revocation-domains.md) | The report of a dead entry is settled. `handle_replace` removes an entry silently. |
| [0052](0052-service-lifecycle.md) | A service waits for the loss of a client with `object_wait` or a set, no longer with `channel_wait`. |
| [0053](0053-event-log-and-audit.md) | The time that a wakeup adds is a line of the event log and no audit record, because nobody sets the clock then. The record queue needs a signal without the kernel lock. |
| [0055](0055-x86-64-interrupts-and-acpi.md) | The periodic tick stays. TSC-deadline mode is not used. |
| [0059](0059-threads-thread-local-storage-and-vector-state.md) | `thread_wait` takes a deadline. Threads can be detached. The peers see the end of a process in one hold as before, but they are woken in later ones, and `wait` returns after that. |
| [0060](0060-device-access-from-user-space.md) | `device_wait` and `interrupt_wait` take deadlines. There is no acknowledge call. A device whose state changes also shows its interrupts as readable. |

## Alternatives

| Alternative | Why not |
| --- | --- |
| Waiting by physical address | A page that moves or is copied would lose its waiters. |
| A global hash table of waiters | It needs a size, and one program could fill the chain of another. |
| Packets in a queue, as a Zircon port | The kernel would have to keep a packet after its condition has passed, and each event needs a new subscription. |
| A timer object | It costs a handle, an object, and an entry for each timer. No planned part sends a timer to another process or waits for one without a set. |
| A one-shot timer now | It needs a second time source and a new calibration, and QEMU without KVM does not emulate the deadline mode of the APIC timer. |

## Consequences

- These [invariants](../invariants.md) change: S6 for the new waits, X3, X6, and X9 for
  `object_wait`, O3, O6, O7, and U9 for the teardown of a set and the end of a process, A6 for the
  bits that a handler sets, U6 for the new records, V4 for the limit of open files, D7 for the range
  of dates, and G7 and G8 for the heap lock and detached threads. W1 to W4 are new, see
  [Tests](#tests-and-evidence).
- A program that forgets to pause an entry whose condition always holds runs without sleeping. That
  is the price of levels.

## Order of work

Every case passes after each step, and each step is right without the later ones.

| Step | Content | Needs | Files |
| --- | --- | --- | --- |
| 1 | `clock_read`, `clock_info`, the offset in nanoseconds with its range. Deadlines for `channel_call`, `channel_wait`, `thread_wait`, and those calls of ADR 0060 that exist. `Deadline` in the runtime. | | `scheduler/clock.rs`, `scheduler/mod.rs`, `devices/wall_clock.rs`, `syscall/`, `protocols/kernel-abi/`, `runtime/native/`, `tests/clock.rs`, `proxy.rs`, and every caller of these calls in `system/`, `tests/kernel/`, and `kernel/src/tests/` |
| 2 | `atomic_wait`, `atomic_wake`, the case `futex` | 1 | new `objects/word.rs`, `objects/wait.rs`, `objects/mod.rs`, `address_space.rs`, `process/mod.rs`, `scheduler/`, `memory/mod.rs`, `arch/x86_64/paging.rs`, new `syscall/atomic.rs`, `syscall/mod.rs`, `memory.rs`, `user_memory.rs`, `protocols/kernel-abi/`, `runtime/native/`, `kernel/Cargo.toml`, new `tests/futex/`, `tools/test-serial.sh`, `tools/build-image.sh`, `tests/kernel/threadtest/` |
| 3 | `Mutex`, `Condvar`, `Once`, the heap lock, detached threads, no `spin`, and their rows of the case `futex` | 2 | `runtime/native/`, `tests/kernel/threadtest/`, `tests/futex/`, test-only hooks in `syscall/atomic.rs` and `scheduler/clock.rs` |
| 4 | 256 handles, 1,024 objects, the limit under `/disk`. The heap in use with 1,024 objects is measured before step 6 relies on it. The end of a process in several holds is [step 2 of ADR 0063](0063-delegated-process-control.md#order-of-work), which says what this step keeps until then. | | `kernel/handle-table/`, `objects/mod.rs`, `reaper.rs`, `process/mod.rs`, `ipc/mod.rs`, `filesystem/`, `system/filesystem/vfs/`, `system/filesystem/fat32/`, new `tests/limits.rs`, tests that fill a table |
| 5 | `object_wait` in place of `channel_wait`, with all callers and tests | 1 | new `syscall/object_wait.rs`, `syscall/ipc.rs`, `syscall/mod.rs`, `device.rs`, `messages.rs`, `process.rs`, `objects/wait.rs`, `objects/device.rs`, `ipc/mod.rs`, `process/mod.rs`, `scheduler/mod.rs`, `protocols/kernel-abi/`, `runtime/native/`, `tests/msg.rs`, `msg_negative.rs`, `shm.rs`, `shm_negative.rs`, `stop.rs`, `threads.rs`, `threads_beside.rs`, `user_copy.rs`, `deadlines.rs`, `last_close.rs`, `msg_call.rs`, `futex/mappings.rs`, `devices/`, `tools/test-serial.sh`, `docs/` |
| 6 | Wait sets with channels, processes, threads, and the network device, and the case `waitset` | 4, 5; step 2 of ADR 0063 | new crate `kernel/wait-set/` for the lists, new `objects/wait_set.rs`, new `objects/conditions.rs`, `objects/wait.rs`, `objects/mod.rs`, `device.rs`, `reaper.rs`, `process/mod.rs`, `ipc/mod.rs`, `scheduler/`, new `syscall/wait_set.rs`, `syscall/mod.rs`, `object_wait.rs`, `handles.rs`, `ipc.rs`, `messages.rs`, `message_call.rs`, `user_memory.rs`, `protocols/kernel-abi/`, `runtime/native/`, `kernel/Cargo.toml`, new `tests/waitset/`, `tools/check-layout.sh`, `tools/build-image.sh`, `tools/test-serial.sh`, a program in `tests/kernel/threadtest/` |
| 7 | Timers in sets with their heap of deadlines, and the case `timers` | 6 | `kernel/wait-set/`, `objects/wait_set.rs`, `syscall/wait_set.rs`, `protocols/kernel-abi/`, `runtime/native/`, `kernel/Cargo.toml`, `tools/test-serial.sh`, the test program |
| 8 | `netd` and `wcd` move, and the runtime loses `wait_any` | 6 | `system/networking/netd/`, `system/utilities/wcd/`, `runtime/native/`, `tests/kernel/threadtest/src/floats.rs`, `kernel/Cargo.toml`, new `tests/held_service.rs`, `tests/hooks.rs`, `mod.rs`, `service_ipc.rs`, `netclient.rs`, `netd.rs`, `tcp.rs`, `dns.rs`, `services.rs`, `ipc.rs`, `shm.rs`, `tools/test-serial.sh`, `docs/` |
| 9 | Interrupts and devices in sets, and the conditions of interrupts | 6; steps 2a and 4 of ADR 0060 | `objects/device.rs`, `objects/wait_set.rs`, `scheduler/mod.rs`, `arch/x86_64/message_interrupts.rs`, new `arch/x86_64/interrupt_signals.rs`, new `objects/interrupt_entries.rs`, `objects/conditions.rs`, `kernel/wait-set/`, `syscall/wait_set.rs`, `syscall/device.rs`, `protocols/kernel-abi/`, `runtime/native/`, and the case `udev-set`. The serial input uses this path since ABI 1.23. |

Paths without a leading folder are in `kernel/src/`. The crate has no `unsafe` code and has host
tests.

**Beside the steps of ADR 0060.** Steps 3 and 8 change no kernel code outside tests, so they can run
beside any of them. Step 4 can run beside steps 5 and 7 there. Steps 1, 2, 5, 6, 7, and 9 change
waits, the process, or the address space. Each of them runs alone, or a device step that runs at the
same time merges first. The minor version and the numbers go to whichever is merged first.

**Beside the work on several CPUs.** This work comes first. The change of the kernel's locks there
touches single lines in many files, so it merges between two steps here. Two more parts can come
early. The data of each CPU changes the scheduler, so it runs beside steps 3 and 8 only. The start
of the other CPUs, without threads for them, can also run beside steps 4 and 5. Everything else
there follows this work. If the interrupt objects do not exist by then, step 9 comes later. The
turns for the file system there never run beside step 4.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| Which programs lose policy bit 4 | Jobs and quotas | With that work |
| The limit of entries for one object without a limit of processes | Jobs and quotas | With that work |
| Whether the kernel traps `rdtsc` for some programs, and whether it turns on UMIP where the CPU has it | Kernel interface candidate | Before the freeze |
| A condition for a changed wall clock | The time service or the Linux service | With whichever needs it first. No call changes. |
| Who reads the hardware clock after a wakeup, once its ports belong to a service: a reader that stays in the kernel, or the service before any other program runs | System sleep | With that work |
| Stuck as a condition of its own | Revocation | With that work |
| A clock finer than the tick, with a one-shot timer | The first part that needs it, such as sound or a frame timer | With that part. No call changes. |
| Requeue, other widths | The first program that shows the need | Can come after the freeze |

## Tests and evidence

New invariants:

- **W1.** A wait on a word compares and registers in one hold. A wake chooses in one hold, and never
  a thread with a mark. The hold that ends a mapping ends the waits in it.
- **W2.** An entry of a set exists only as long as its handle, or as the report of its loss.
- **W3.** Every change of an object that can make a condition true puts the entries that watch it on
  their ready lists in the same hold. There are three exceptions: the end of a process does it
  before the process is settled, a revocation does it with its withdrawal, and the end of an old
  channel does it when the object is destroyed. Three things have another signal: a timer has the
  heap, an interrupt its bit, and the network device the next tick.
- **W4.** A wait on a set checks only entries on the ready list, due timers, and the network device.

Each case runs in debug and in release. No check depends on the speed of the host or uses a time
limit of its own. A case waits until the kernel reports that a thread is parked, and it moves the
clock with the test hook that exists. A lost wakeup is a thread that is still parked after the clock
has passed its deadline by hand, or one that returns `TimedOut` instead of 1. Each case also has the
failure rows of its calls, with pairs where the first row wins.

| Case | Check | Change that must fail it |
| --- | --- | --- |
| `futex` | A hook stores and wakes between two rounds, after the check and before the park, and before the first round. After a wake that came too early the changed word returns 0, and the unchanged one waits. | The load in an earlier hold than the registration. A park that ignores the flag. A wake that is remembered |
| `futex` | Two processes map one object at different addresses and offsets, and meet in both directions. A neighbor word does not wake. A private wait does not meet a wake through the object, or the reverse, or the same address in another process. | The address, or only the object, as the key. One key for both forms |
| `futex` | Three threads wait. A wake with 2 returns 2, and exactly two return 1. A chosen thread returns 1 although the clock then passes its deadline or its page is unmapped. | A count of flags instead of chosen threads. The deadline checked first. |
| `futex` | Two processes wait on one word. The one that has waited longer is killed before the wake, and in a second run between the wake and its next round. The other one returns 1 each time, and the wake returns 1. | A wake that chooses a marked thread, or one that is not passed on |
| `futex` | A thread waits. Another one unmaps the page, maps something else there, and a new thread waits at the address with the value it finds. One wake returns 1. The new thread gets it, and the old one returns `InvalidArgument`. Once private, and once through an object that a second mapping keeps alive. | Waiters that stay registered, or only those of the private form taken out |
| `futex` | Protect to nothing ends the wait, and protect to read-only does not. An unmap elsewhere and the close of another handle leave the thread parked, and the kernel's count of its rounds stays. | A wake for every thread of the process |
| `futex` | The page is absent. It arrives changed: 0. Unchanged: the thread waits. Refused: `PageUnavailable`. The deadline passes first: `TimedOut`. A wake on an absent page works at once. | A wake that needs the page, or a wait that skips the check after it |
| `futex` | A read-only mapping can wait, and cannot wake. The last handle to the object closes during a wait, and the process is killed during another. All counts return to the start. | No check of the access. A waiter that is not taken out |
| `futex` | Four threads each add 1 to a plain counter 1,000 times under one `Mutex`, and give up the CPU with `yield_now` between the load and the store. The sum is exact. The kernel finds all four threads parked on a word before releasing the initial guard. The several-CPU cases reuse this. | A lock that excludes nobody. An unlock that wakes only from state 1. A waiter that takes the lock with 1 |
| `futex` | 500 items go through a `Condvar`. One notification wakes three parked waiters. A short future wait parks and times out after the test advances the clock. Four threads reach one `Once`, and the first yields inside. The work runs once, and all four go on. | A notification that wakes one, a condition wait that ignores its deadline, or a `Once` that wakes one |
| Runtime lock host tests | The mutex's wake stub notifies the condition variable from inside unlock. The wait sees the changed word in two successive rounds. Miri checks data publication by the mutex and `Once`. | A condition snapshot after unlock, a sequence that never advances after the first notification, or weakened publication order |
| `futex` | 200 threads are spawned and dropped without `join`, up to eight at a time. The test empties the list and checks mapped bytes, frames, objects and handles. A live entry precedes and follows a stopped entry in separate rounds. A worker drops its own handle. A detached worker and an unused result destructor call `thread_exit`. Another result owns nested handles, and one must acquire a lock held across spawn. One handle is dropped with the heap full. | Stopping a walk at a live thread, freeing a stack too soon, destroying a result during a sweep, moving a large result to the dropping stack, or allocating during detach |
| `clock` | Clock 1 equals `ticks`, and clock 2 equals `time`, each pair read with interrupts masked, or between two reads of `ticks` that agree. `clock_info` has the right fields. Without a date `time` and `clock_read` return `Unavailable`, and `clock_info` has the source 0. | A second counter |
| `clock` | A made-up reading together with a tick count, as a host test too. With 0 ticks 9,223,372,036 s is a date, and one second more is none. With 15 ticks 9,223,372,037 s is a date, and one second more is none. The start of 1970 with ticks counted is none. | An offset that wraps |
| `stop`, with step 2 of ADR 0063 | A process with 256 channel ends is killed. One hold takes their rights and walks no list, and each later hold tells the watchers of one end. Every peer that waits is woken. A thread that starts to wait between two of these holds returns at once. `wait` returns after the last one. In another run a parent keeps the process handle, and a channel end lies in the queue of the ended process. The peer of that end sees the loss. | One long hold. A process that is settled before its peers know. Ends that stay until the last handle to the process goes, or that lose their writer twice |
| `fat-write` | 100 files and 28 directories are open under `/disk`. An `open` that would create one more returns `OutOfMemory`, and there is no new file. A file elsewhere still opens. | A limit for files alone, or a check after the file was created |
| `mem-negative` | Several address spaces fill the 1,024 objects, because one has only 256 ranges. | An object that one refusal leaves behind |
| `limits` | A process fills its 256 handles, uses the slots again in another order, spawns with a grant from the last one, and ends with every slot in use. Each call that makes an object is refused when none is free. Almost all objects are channel ends with full queues. A heap with holes of 2 KiB refuses a process, and one more hole of 3 KiB lets it start. A full heap refuses a thread, and a process at each of its records. Two programs with channel ends stop before the reaper runs. | 255 handles or fewer objects. A slot that keeps its generation. An end that forgets a slot. Half a channel that stays. A stack slot that a refused process or thread keeps. A reaper that halts with ends left, or that takes the next thread before them |
| `msg`, `threads`, `stop`, `udev-reset` | `object_wait` with each condition of a channel, a process, a thread, and a device, already true and becoming true, also after the peer has ended. The caller's own thread is refused. `msg-negative` and `udev-negative` have the other rows of the failures. | One missing signal for each row of the table |
| `waitset` | One set with 64 channels. Each gets a message in turn, and then all of them. Every key is reported. For one message the kernel counts the same number of checked entries with 8, 64, and 900 entries. | A limit below 64. A scan |
| `waitset` | Three channels stay ready. With a count of 1, each is reported once in every three waits. With a count of 64, one wait returns exactly three events. | An entry that stays at the front, or one that is put back within the round |
| `waitset` | A condition becomes true before the add, between the check and the park, and between the report and the re-arm. A thread is parked on an empty set, and an entry is added. | An add or a change that does not check |
| `waitset` | Two threads in one set, with once. Every message is handled by one of them. An entry is added paused, its number stored, and then armed: no event has an unknown number. | An entry that is not paused |
| `waitset` | The handle is closed, moved in a message, moved by a send that fails, and closed while a duplicate stays. The slot gets a new handle and a new entry. | An entry found by its object alone, or one that outlives its handle |
| `waitset` | One process adds 4 entries for an object, and the fifth is refused. A second process then adds its own. The same for 2,048 entries in one process, and for 8,192 with four. | One limit for all processes |
| `waitset` | A set with 900 entries closes. The next call makes a new set of the same size and adds the same objects. In a second run the thread is killed in the middle, and in a third its process, whose handle a parent keeps. All counts are as at the start directly after `wait` returns, and no hold takes more than 64 entries. A thread that waits on the set gets `InvalidHandle`. | Entries left to the kernel thread. A set that lives on through its waiter |
| `waitset` | Two threads close a set each, and one `close` begins between two steps of the other one. Two sets are closed behind a third one, and only the reaper takes them. All are freed, and a `close` leaves the later ones alone. | A set that is lost from the list. A `close` that empties the whole list |
| `waitset` | A thread is parked in a set. Each condition of a channel, a process, and a thread becomes true once by a call, once by a `close`, and once by the end of a process, with new and with old channels. It gets each event. | A signal that reaches only waiting threads |
| `waitset` | 300 entries were ready and are not any more, and the one behind them is. The wait returns it. | A wait that parks after one hold |
| `waitset` | An event is ready and the page of the array is absent. With a deadline that has passed the call returns the event after the page has come. If the page cannot be supplied, the events are still there for the next wait. | Events taken before the page check. A deadline checked before the event |
| `timers` | A one-shot timer fires into a set beside a channel. After the first report of a periodic one the clock jumps by 5.5 periods: one event with the value 5, and the next due time is on the grid. A period of 1.5 ticks stays on its grid for 100 periods. 200 timers with a period below one tick are all reported, and the call returns. | One event for each period, or a new grid from now. A next time in ticks |
| `timers` | A change to an earlier time while a thread is parked, to a later one, to never, and of a timer that is already due. A remove between due and wait gives no event. | No wake of the parked thread. A due entry that stays on the list |
| `timers` | 1,000 timers are added in shuffled order. Every third one is removed, and some are changed. Exactly the others come out, by deadline. A timer that is due at every tick and a channel that is always ready are both reported, with a count of 1. | A heap that loses an element after a remove. One of the two always first |
| `timers` | Several threads wait on one set with one timer. Each time is an event for one of them, and the others wait for the next one. One thread finds the timer due and fails, because its page cannot be supplied, and the other one gets the event. | A thread that sleeps past a timer because another one has moved it |
| `timers` | A set with 900 timers closes while a thread waits on it. A process with such a set ends by an exit, in a wait, and in the middle of the close. | A hold that takes out more than 64 timers |
| `timers` | Deadlines 1 ns before, at, and after a tick. 0 and all ones. A period whose next time does not fit is reported once and never again. A page that cannot be supplied leaves a due timer due. | Rounding down. A time that wraps |
| `netd` | The existing cases, in which the services now hold one handle more. The first client always has a request ready. Three others, two connections, a frame, and a timeout get their turn before it gets a third answer. The kernel stops the service after each round of a call. For the frame it holds the service until the answer of the host is there, so no count depends on the host. A new client is accepted beside the first one. | The old fixed order. A loop that empties one queue before it goes on. Work that depends on time only after a wait without an event |
| `netd` | A client sends two requests without waiting, and another one goes while its request is in progress. The service sleeps meanwhile. One wait returns three events. The first ends a client with its connection, the second opens a connection in the same place, and the third is for the data of the old one. The new connection keeps its data. | A client that is not paused, or whose events are only skipped. A source found by its place alone |
| `netd` | A RST is there before the wait that also returns a client. The `OPEN` of this client gets the place of the connection that the RST ends. If the CLOSE after the RST has no room, the data that the client of that connection sent stays in its channel. | Frames after the clients. An event of a paused entry that is still handled |
| `tcp`, `dns` | An upload larger than the send buffer goes on after the peer has acknowledged. With a closed window the service sleeps. A request behind an `OPEN` or a lookup is answered after it, and data for a connection that is not open stays in its channel. | A connection that is never armed again, or armed too early. One that is only skipped. A client that is read while its request is in progress |
| `services` | The first client of `wcd` always has a request ready, and three others are answered. | A fixed order |
| Later, with the clock object and system sleep | A new offset, a jump back, the largest offset and one more, a full audit queue. `ticks` is unaffected. After a sleep between the computation of an offset and `clock_set` the date is right, and the number of changes has grown. | An offset that waits, or a rate. An offset computed from clock 1 |
| Later, with revocation | A revoked handle is reported once as lost, also when its set is full, when the entry is paused, and after the dead handle was closed. | A lost report that needs a free place |
| `udev-set` | A message comes before the add, directly after the look at the count, between the round and the park, for a paused entry, and inside the acknowledgment of the last one. Each is an event. With once, a second one waits for the change. | A bit that is cleared after the look at the count. A handler that sets no bit. A park that does not look at the bits |
| `udev-set` | Two sources in one set. Each has a bit of its own, and an acknowledgment of one leaves the other. Two messages between two rounds are two events of the next one. With room for one event, both take turns. | One bit for all sources. A round that signals only one of its entries |
| `udev-set` | Two threads wait, and the one that takes the bit fails with `PageUnavailable`: the other one gets the event. With once, each of two messages goes to one thread. | No wake for the second thread |
| `udev-set` | An interrupt is added, removed, closed, and moved to another set while a thread waits. | An add or a remove that wakes nobody. A mask that keeps the source |
| `udev-set` | The driver, another process, and the last handle end the use, and the driver exits. The entry reports the end with the value 0. The next driver gets the same source, and its messages are no event of the old entry, also in the same set. | A mask or a bit that outlives the use, also for a paused entry. The count of the next owner in an old event |
| `udev-set` | A device in its first reset has no event, and one that is ready, running, ended, or stuck has. A stuck one keeps its event when another driver gets the function. With several pins, the event comes with the last one. | No signal at the end of a reset. A signal while a pin is left |
| `udev-set` | An entry and a wait exclude each other in both orders, and the deadline 0 acknowledges beside an entry. Each failure row, and which of two wins. | `Busy` for the deadline 0. An acknowledgment before `Busy` |
| `udev-set` | An ordinary program pins a page, waits in one set for a channel, a timer, its disk, and the interrupt of the disk, and reads a sector. | |
| `smp-ipc` | A message comes between the save of the registers of a thread that waits on a set and the last step of its switch. The thread stays claimed, and then runs. | A last step that does not look at the bits |

Host tests cover the layouts of the three records, the ready list, the lists of an object, the heap,
the rounding of deadlines, and the range of the offset. Miri runs on the crate of the set if it gets
`unsafe` code.

**Rows of `waitset` that wait for a later step.** `handle_replace` and the revocation of a guard come
with the calls themselves. No call ends one thread or another process yet, so in the case another
thread of the process calls `exit` while the first one closes the set. A `close` cannot settle a
process or a thread that a set watches, because the entry goes with the handle. An old channel has no
condition closed.

**Checked for this record.** The sizes and offsets of `SetEntry`, `SetEvent`, and `ClockInfo` were
compiled on the host. So were a kernel entry with the fields described here, which has 64 bytes as in
the kernel now, also with timers, and the handle table with 16 and 256 slots, which has 192 and 3,072
bytes. The case `limits` measures the heap with the most objects that the calls can make.

**Not checked.** Only the parts that the table at the top calls built ran in QEMU. The case `futex`
puts a store and a wake at each point of the proof under [No wake is lost](#no-wake-is-lost), but on
one CPU. The case `stop` ends a process with 256 channel ends step by step, and `waitset` one with 900 entries
in a set. `udev-set` puts a message directly after the look at a count, between a round and the park, and into an
acknowledgment, also on one CPU. No test has 128 entries of 32
processes for one object, and no case has more than two interrupts in a set. A measurement had ten. That no wake is lost on
several CPUs, and the bounds of the holds, come from reading the code. That a program can use `rdtsc`
and `str` comes from the kernel's code, which never sets the bits that forbid them.

## Sources

- Zircon: [futex](https://fuchsia.dev/fuchsia-src/reference/kernel_objects/futex),
  [`futex_wait`](https://fuchsia.dev/reference/syscalls/futex_wait),
  [`object_wait_async`](https://fuchsia.dev/reference/syscalls/object_wait_async),
  [`port_wait`](https://fuchsia.dev/reference/syscalls/port_wait),
  [`interrupt_bind`](https://fuchsia.dev/reference/syscalls/interrupt_bind),
  [`timer_set`](https://fuchsia.dev/reference/syscalls/timer_set),
  [timer slack](https://fuchsia.dev/fuchsia-src/concepts/kernel/timer_slack),
  [clock](https://fuchsia.dev/fuchsia-src/reference/kernel_objects/clock),
  [`clock_get_monotonic`](https://fuchsia.dev/reference/syscalls/clock_get_monotonic).
- seL4, [reference manual](https://sel4.systems/Info/Docs/seL4-manual-latest.pdf), chapter 5 on
  notifications.
- Microsoft: [`WaitOnAddress`](https://learn.microsoft.com/en-us/windows/win32/api/synchapi/nf-synchapi-waitonaddress),
  and [waking one thread instead of all](https://devblogs.microsoft.com/oldnewthing/20200323-00/?p=103584).
- Linux man-pages 6.20: [`futex(2)`](https://man7.org/linux/man-pages/man2/futex.2.html),
  [`FUTEX_WAIT`](https://man7.org/linux/man-pages/man2/FUTEX_WAIT.2const.html),
  [`FUTEX_CMP_REQUEUE`](https://man7.org/linux/man-pages/man2/FUTEX_CMP_REQUEUE.2const.html),
  [`epoll(7)`](https://man7.org/linux/man-pages/man7/epoll.7.html),
  [`epoll_ctl(2)`](https://man7.org/linux/man-pages/man2/epoll_ctl.2.html),
  [`epoll_wait(2)`](https://man7.org/linux/man-pages/man2/epoll_wait.2.html),
  [`timerfd_create(2)`](https://man7.org/linux/man-pages/man2/timerfd_create.2.html),
  [`clock_gettime(2)`](https://man7.org/linux/man-pages/man2/clock_gettime.2.html).
- FreeBSD, [`kqueue(2)`](https://man.freebsd.org/cgi/man.cgi?query=kqueue&sektion=2), for timers as
  entries of a set.
- Rust 1.90.0, the
  [mutex](https://github.com/rust-lang/rust/blob/1.90.0/library/std/src/sys/sync/mutex/futex.rs),
  [condition variable](https://github.com/rust-lang/rust/blob/1.90.0/library/std/src/sys/sync/condvar/futex.rs),
  and [the functions below them](https://github.com/rust-lang/rust/blob/1.90.0/library/std/src/sys/pal/unix/futex.rs).
