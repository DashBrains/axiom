# ADR 0053: Event log and audit

- Status: accepted
- Date: 2026-12-29

## Decision and scope

Every component writes events in one format into named channels. The event log service
holds the ordinary ones, and drops and counts events under a flood. The audit service
holds the security channel. An operation on a closed list takes effect only if there is
room for its record. An operation that only takes authority away is never refused.

| Part | Built by | Needs first |
| --- | --- | --- |
| Event format, event log, kernel log queue, viewer | Event log work, Service boundary stage | Supervisor, the kernel interface candidate |
| Audit service, recovery from a full store, kernel audit queue, records in domains, jobs, and processes, the policy bits, the store in memory | Audit work, Service boundary stage | Event log, revocation domains |
| Store on disk, and removing old records | The work on the ext4 filesystem service, Safe to keep stage | Persistent storage |
| Records on accounts, sessions, and elevation | Identity and session manager work | The audit service |

All of this is planned. Today nothing is audited.
[ADR 0043](0043-service-message-format.md) defines messages,
[ADR 0048](0048-jobs-and-quotas.md) jobs, and
[ADR 0050](0050-exceptions-and-foreign-execution.md#auditunavailable)
`AuditUnavailable`. The layouts of records and messages are contracts, except for what
[recovery](#when-the-store-is-full) still needs. Sizes, shares, and times can change
with measurements.

A **label** is the number of a process, thread, job, or domain, see
[ADR 0046](0046-handles-and-messages.md#sender-label). A service writes an **intent**
before an operation and a **completion** after it. The **store** is the memory object
`audit-store`, and later also files.

## Events

A writer sends the body, and the service puts the header in front, so nobody can choose
the source.

| Header, 36 bytes | Size | Meaning |
| --- | --- | --- |
| sequence | `u64` | Rises by 1 in each channel, from 1 |
| tick | `u64` | Ticks since boot, when the service or the kernel took the event |
| time | `u64` | Seconds of UTC, 0 if not known |
| source | `u64` | Label of the sender, 0 for the kernel |
| channel | `u16` | See below |
| length | `u16` | Bytes of the body, at most 472 |

| Body | Size | Meaning |
| --- | --- | --- |
| level | `u8` | 1 error, 2 warning, 3 notice, 4 detail |
| code | `u16` | Which event it is. Each protocol or component publishes its list. |
| fields | count `u8`, at most 12 | Each has a name of 1 to 24 characters and a value |

A value has a tag byte: 1 number `u64`, 2 text up to 200 bytes, 3 bytes up to 64, 4
label `u64`, 5 claim, a text up to 200 bytes. **A claim is what the writer says about
somebody else**. No event holds a password, a key, or file content. The event of a
kernel record has the number field `kernel_sequence`. Each record of a split log line is
one event, and all but the last have the number field `more` with the value 1.

| Channel | Number | Who writes |
| --- | --- | --- |
| `kernel` | 1 | The kernel, through its log queue |
| `system` | 2 | Components of the manifest |
| `session` | 3 | Programs of sessions |
| `environment` | 4 | Linux environments |
| `security` | 16 | The audit service only |

The connect endpoint decides the channel. The supervisor writes an event for each start,
with label and component.

### Events, protocol 5

Both services speak version 1.0 of it. A message has at most 4,096 bytes and no handles.
A client can have four requests waiting. Replies come in order, except that of a `READ`
that waits. Closing the channel ends it.

| Operation | Request | Reply | Endpoint |
| --- | --- | --- | --- |
| 1 `WRITE` | lost `u32`, body | 0, or 4 `Busy` if the event was dropped | `log`, `log-session`, `log-environment` |
| 2 `READ` | boot `u32`, channel `u16`, after sequence `u64`, lowest level `u8`, source `u64` or 0, wait `u16` up to 1,000 ticks | oldest sequence `u64`, lost `u64`, count `u8`, then so many whole events. | `log-read`, `audit-read` |
| 3 `CHANNELS` | boot `u32` | number of this boot `u32`, 0 if not known, then a list of up to 8 entries: channel `u16`, name up to 16 characters, oldest, newest, and lost, each `u64` | `log-read`, `audit-read` |

Boot 0 is the present one, and so is its number from `CHANNELS`. **A position in it ends
with the connection**, by either name, because a restarted service counts from 1 again.
A reader that connects again starts with the oldest event. Older boots have the number
that the store on disk gave them, and only the audit service has any. Outcome 8
`NotAllowed` means that this endpoint lacks the operation or the channel, and 9
`NotFound` that the boot is not there. `READ` and `CHANNELS` can be repeated. A repeated
`WRITE` can store the event twice.

**One viewer** asks both services and orders the events by tick. It says when it cannot
see the security channel.

### Losses

- A writer never waits. If four requests are open, the library counts the event in
  `lost` of the next one.
- The service accepts 500 events at once and then 100 per second from each source label,
  also over several connections. It counts the rest, and writes one event about it.
- Each channel has 256 KiB in memory, which a restart of the service loses. A new event
  replaces the oldest. **A loud writer cannot stop another from writing, but it can push
  out old events.**

## Kernel queues

The kernel has a queue of records for its log and one for audit. Both are objects of
kind 23, made at boot, for 512 records. The log queue replaces the oldest, and the audit
queue never replaces one. The supervisor gets the only handles, with `READ`, `WRITE`,
`DUPLICATE`, and `TRANSFER`, and gives a copy with the first two to each instance of the
service. This kind can travel in a message, because a queue holds no handles, so no
cycle can form.

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `record_receive` | queue, `KernelRecord` array, count `u32` up to 64, pointer to `RecordInfo` | `READ` | 0 |
| `record_confirm` | queue, sequence `u64` | `WRITE` | 0 |

| `KernelRecord`, 128 bytes | Field | Size |
| --- | --- | --- |
| 0, 8 | sequence, tick | 2 `u64` |
| 16 | actor: label of the calling process, 0 for the kernel | `u64` |
| 24 | code: the operation, or the level of a log line, plus 256 if the line goes on | `u32` |
| 28 | length of the payload | `u32` |
| 32 | payload: text in UTF-8, or `AuditDetail` | 96 bytes |

| `AuditDetail`, 96 bytes | Field | Size |
| --- | --- | --- |
| 0 | scope: where the caller is, as the label of the closest job at or above its own whose end is recorded, or of the root. | `u64` |
| 8 | object: its label, or the number of a device, or 0 for the clock | `u64` |
| 16 | other: label of the second object, or 0 | `u64` |
| 24, 28 | kind of the object, kind of the second | 2 `u32` |
| 32, 36 | flags: 1 the record waited in its object. Reserved. | 2 `u32` |
| 40 | three values, by operation | 3 `u64` |
| 64 | limits, for operations 2 and 3, otherwise 0 | `JobLimits` |

`RecordInfo` has 32 bytes: the count at offset 0 as a `u32`, a reserved `u32`, and three
`u64`: at 8 the number of records lost since boot, at 16 the newest sequence, and at 24
the ends that the root counted, see [below](#by-the-kernel).

**There is one order.** A record gets its sequence in the hold in which its operation
takes effect, whether it goes into the queue or waits in an object. The queue has two
numbers:

- **Received** is the highest sequence that `record_receive` has copied out. The call
  gives the lowest ones that are not confirmed, and removes nothing.
- **Confirmed** is the highest that is no longer needed. `record_confirm` removes all
  records up to it, and can be repeated.

| Failure of `record_receive` | Result |
| --- | --- |
| The handle is stale, dead, of the wrong kind, or lacks the right | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| The count is above 64, a pointer is bad, or the two outputs overlap | `InvalidArgument` |
| No record waits, and the count is not 0 | `Busy` |
| An output page has to be copied first and there is no room, or its pager fails | `QuotaExceeded`, `OutOfMemory`, `PageUnavailable` |

`record_confirm` has the first row too, and then `InvalidArgument` for a sequence above
the received one. The order follows
[ADR 0045](0045-memory-objects-and-user-copy.md#the-stages-of-a-call), and no failure
has an effect. The whole array has to be writable, but only as many records as
`RecordInfo` counts are written. With the count 0 only `RecordInfo` is, also for an
empty queue. A wait set reports a queue while it holds a record that is not confirmed.

## What is audited

### By the kernel

This list and the next are closed.

| Code | Operation | Other object, values | Without room |
| --- | --- | --- | --- |
| 1 | A device is assigned | Values: lowest and highest I/O port, number of port ranges. The start record of the driver names the device. | Refused |
| 2 | `job_set` that raises a value | Value 1 has a bit for each raised field, from 1 for memory in the order of `JobLimits` | Refused |
| 3 | `job_create` with a policy bit | The parent. Value 1: the bits. | Refused |
| 4 | `fault_bind` of a port to a process, thread, or job other than the caller's own | The process that holds the receiver | Refused |
| 5 | The clock is set | Values: the old and the new offset | Refused |
| 16 | The first `domain_revoke` of a domain | None | Never refused |
| 17 | The first `job_kill` of a job | Value 1: the count below | Never refused |
| 18 | A process is ended by another process with `process_end` of [ADR 0063](0063-delegated-process-control.md). An end with the last handle is not recorded. | None | Never refused |

A refused operation returns `AuditUnavailable`, as the last check. Operations 2 to 4 and
16 to 18 are recorded, and 2 to 4 can be refused, **only if the job that pays for the
object has policy bit 2**. Otherwise any program could fill the store with its own child
jobs and domains.

| Policy bit | Meaning | The host tool sets it for |
| --- | --- | --- |
| 2 `recorded` | Operations on objects that this job pays for are recorded. | The root, the groups, and the brokers |
| 3 `audit reserve` | Processes of this job can use the last 64 places of the audit queue, for recovery | The root, the group `core`, and jobs whose processes do only recovery |

So the end of each component, driver, session, and environment has a record. **A broker
does operations 1 to 5 for a client, and the time service sets the clock, only after
reserving a record of its own, with the room for the kernel records that follow.** The
jobs of audit and of the console have no policy bit, so both can start while the queue
is full.

**What is not recorded is counted.** Each job whose own end is recorded has a counter. A
first `domain_revoke`, a first `job_kill`, and an end of a process by another, if they
have no record, add 1 to the closest such job at or above the one that pays, whoever
does it. By ADR 0048 a job is paid for by its parent, a process by its own job, and a
domain by the job of its maker. If the job that would count was killed before, the root
counts. The record of a job's end has its number, and `record_receive` returns that of
the root.

**Not on the list:**

- **Passing a handle in a message, `handle_replace`, `close`, `duplicate`, and
  `fault_bind` with port 0.** The first is ordinary work, and the others add no
  authority.
- **Starts and exits of programs, and the use of files.** They are too many.

Operations 16 to 18 have room in the object itself, made with it: 40 bytes for sequence,
tick, actor, scope, and code. Only the first end has a record, and what ends with its
parent has none. The object stays, and stays charged, until the record is confirmed.

### By services

A service reserves the record before the change. "Must" means that it refuses the change
without room.

| Service | Operation | Must |
| --- | --- | --- |
| Supervisor, device manager | Start of an instance: component and SHA-256 value of the manifest, which holds its grants. Its labels in the completion. | Yes |
| Session manager | Start of a session, with the names of its grants | Yes |
| | End of a session, with the outcome | Takes away |
| Identity | Elevation granted, with both actors. A change of an account or a credential. | Yes |
| | Refused login, refused elevation | No |
| Owners of settings | Each change that the table of settings in [ADR 0051](0051-system-manifest-and-settings.md) marks | Yes |
| Environment manager | Start of an environment, a change of its limits, shared folders, published ports | Yes |
| Time service | A new offset of the clock | Yes |
| Package and update service | Installing a package with its approved grants. A change of generation. | Yes |
| Console, recovery, backup tool | Each repair. A copy without encryption. | Yes |
| Display service, Linux service | A refused attempt to read another window. A refused login over SSH, as a claim. | No |
| Audit service | Strict mode, removing records, its own start and stop | Yes |

### Audit, protocol 6

The version is 1.0. A message has at most 1,024 bytes and no handles. A client can have
four requests waiting. Replies come in order. A process, known by its label, can have 32
open intents, also over several connections.

| Operation | Request | Reply | Endpoint |
| --- | --- | --- | --- |
| 1 `RESERVE` | flags `u8`, number of kernel records that follow `u8`, up to 16, body of the intent. Flag 1: must. 2: complete in itself. 4: takes away. | intent number `u64` | `audit`, `audit-reserve` |
| 2 `COMPLETE` | intent `u64`, outcome `u8`, fields as in a body, up to 128 bytes | None | The same |
| 3 `STATE` | None | strict `u8`, free and total bytes `u64` each, open intents `u16`, first and last segment `u32` each, lost `u64` | `audit-admin` |
| 4 `SET_STRICT` | `u8`, 0 or 1 | None | `audit-admin` |
| 5 `FREE` | last segment `u32` | bytes freed `u64` | `audit-admin` |

| Outcome | Meaning |
| --- | --- |
| 127 `AuditUnavailable` | There is no room. The client refuses its operation, and answers its own client the same. |
| 4 `Busy` | 32 intents are open |
| 6 `BadRequest` | Flags 1 and 4 together, or an unknown flag |
| 8 `NotAllowed` | This endpoint does not have the operation |
| 9 `NotFound` | This process never got the intent. The segment is not there. |
| 10 `Expired` | Audit has closed the intent as unknown, and this completion is not stored. The client writes the result that it knows as a new record, and tries until there is room. |

**Event 129 `ReserveFull`** has no body. Audit sends it on each `audit-reserve`
connection when the last quarter gets full, and after HELLO if it is full then.

`RESERVE` stores the intent and sets aside the room for its completion and its kernel
records. Without room, a record with flag 1 is refused. One with flag 4 gets the answer
0 with the intent number 0, and the loss is counted. So does one with neither, unless
strict mode is on. Flag 2 changes nothing here. `FREE` removes all segments up to the
one it names, by the rule [below](#removing-records).

All operations except `RESERVE` can be repeated. A repeated `RESERVE` makes a second
intent, and `COMPLETE` for an intent that it has completed does nothing and returns 0.
**A change that needs several records reserves all of them first.** If one fails, the
client completes the others as refused. **An intent keeps its room until the work has
ended.** So the client keeps its connection until then, and connects again if audit was
restarted. After 60 seconds without one the intent is closed as unknown, 128, and its
room is free. The client then begins no further step of the work.

## The store and the restart

**Audit starts first**, and the queue has room for every record until then. The
supervisor makes `audit-store`, a memory object of 1 MiB, before that and keeps a
handle. It writes the record of each start of audit afterward. The store consists of
segments. A SHA-256 value after each record covers the record and the value before it,
also across segments. **What has a wrong value does not count.**

**The audit service takes a kernel record in this order:** receive, write to the store,
confirm. **A new instance** starts after the job of the old one has ended. From the
chain up to the last good record and from what removals kept, it finds the highest
kernel sequence that was ever stored, the open intents, and the strict mode. It confirms
that sequence, receives, and skips what the store has. After damage it keeps the good
part and goes on in the next free segment, with a record that says so.

**On disk.** Once its directory arrives, the service also writes the records to files,
one set for each boot, and syncs within a second if the disk can do it. What was not
synced is lost if the machine ends. A segment in memory is used again when it is sealed
and synced. Without the filesystem it goes on in memory. The first record after the
arrival has the number of this boot, which also holds for its earlier records, the last
hash of the boot before it, and whether that one ended with an orderly stop.

**A check of the chain finds** a changed record, and a missing one before the newest. It
need not find lost newest ones, or a change by somebody who can write the whole store.

### Removing records

**A removal is recorded durably before anything is removed**, with who removes what, and
with all that is needed to check the rest of the chain and to go on after a restart.
This never needs the room that it frees. In memory it survives a restart of audit, but
no loss of power. For files it is on disk before the first is deleted. A rotation that
drops the last copy follows this rule too.

### When the store is full

| Place | For everybody | Last part | Who can use it |
| --- | --- | --- | --- |
| Kernel queue, 512 records | 448 | 64 | Recovery, by processes whose job has bit 3 |
| Store | Three quarters. Half for records without "must", in every mode. | One quarter | Recovery, by clients on `audit-reserve` and in kernel records of operations 1 to 5. Kernel records of operations 16 to 18. |

The store is full when no segment in memory can be used again, because none is on disk
or the quota there is used up.

- **Ordinary work never uses the last part, in the store or in the queue**, also if a
  broker does it that can also do recovery. How the kernel tells them apart, and how a
  kernel record finds its intent, is open until the audit work. Preferred is a separate
  process for recovery, in a job with bit 3. If that fails, a flag, a call, or a right
  is added before the kernel interface is frozen.
- Kernel records of ends take no place in the queue. They wait in their objects, and may
  use the last quarter of the store. What a service reports about an end is ordinary,
  and counts as lost without room.
- Whoever can crash a component every few minutes fills it with restarts, by estimate in
  two days.
- Recovery means restarts, repairs, and the login and elevation of an account that may
  remove records, **only after the password was right**. Every other login gets
  `AuditUnavailable`. The supervisor, the console, the managers of devices and sessions,
  and the identity service hold `audit-reserve` for it.
- If the last quarter is full too, whoever filled it, the supervisor opens the emergency
  console. The queue then fills, and operations 1 to 5 are refused as well. **The
  console can always open, free room, start audit, and put settings aside.** Its input
  needs no grant that has to be recorded. It never holds the store. If audit cannot
  start, the supervisor starts a fresh instance of it in a recovery mode, which serves
  only reading and `FREE`.

**Strict mode** also refuses operations without "must" when there is no room. If the
manifest gives audit a directory, it is strict until it has read the setting there, and
stays so if the setting is damaged.

### When audit cannot record

If audit does not run, every reservation fails, and operations 1 to 5 go on only while
the queue has room. **The one exception is the emergency console**, also while audit
runs and its last quarter is full. It works without a stored record, and each action is
printed on the serial line. The supervisor keeps up to 64 records, writes them when it
can, and counts the rest. The kernel makes no exception, so a broker or a driver waits
for a place in the queue.

A client whose `RESERVE` has no answer refuses its operation, unless it takes authority
away.

## Changes to earlier records

- ADR 0043: the shared outcome 127 `AuditUnavailable`, and protocols 5 and 6.
- ADR 0046: a label for jobs and domains, from the same count, in `HandleInfo`.
- ADRs 0048 and 0050: policy bits 2 and 3, the closed list, room for a record only where
  the job that pays has bit 2, and `AuditUnavailable` as the last failure of
  `job_create`, `job_set`, and `fault_bind`, also while no audit service runs.
- [Axiom design](../DESIGN.md), section 17.

## Alternatives

[Windows](https://learn.microsoft.com/en-us/previous-versions/windows/it-pro/windows-10/security/threat-protection/security-policy-settings/audit-shut-down-system-immediately-if-unable-to-log-security-audits)
and [Linux](https://man7.org/linux/man-pages/man8/auditctl.8.html) can stop the machine
when they cannot record. Then enough events stop the server.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| Recovery from a full store: the record of a removal, open intents and strict mode in what is removed, how the kernel tells recovery from ordinary work, the intent of a kernel record, the recovery mode, and a lost end of the chain | Audit work, with code and tests. For files the audit store record. | Before each work |
| Quota, rotation, and file names of the store on disk. A share for each source, which would allow bit 2 for one session. | Audit store record | Before that work |
| Number of a device in a record. Who can read which channel. | Device access record, accounts record | Before each work |
| Reading a sealed segment with its hashes, the right to remove only what was exported, and checkpoints outside | Remote audit export record | Before that work |

## Invariants, tests, and evidence

New [invariants](../invariants.md): an operation that can be refused has a record, or it
had no effect. An end on the list has one in its object until audit has it. A confirmed
record is in the store. Each row of the tables of operations and failures gets a test.
This table has the others.

| Test | Shows |
| --- | --- |
| One component writes events without a pause, and connects again each time | Another loses none while it writes, the count is right, and the kernel log is complete from boot |
| The audit service is killed at each step between receive, write, and confirm, and between an intent and its completion | Each kernel sequence is in the store once. The client completes the intent, or learns that it has expired. |
| A client loses its connection during its work, with a full store, and connects again at once or after 60 seconds | It completes in its room, or gets `Expired` and stores its result when there is room |
| The queue is full. Four CPUs revoke, kill, and raise limits of a group. | The first two succeed. The third returns `AuditUnavailable`. After room comes back, all records arrive in the order of their effects. |
| A program in a session changes limits, binds ports, and revokes domains without end, also with a full store and after the session's end | Nothing is refused or recorded. The numbers of the session and the root are right, also with an empty queue. |
| A client of each broker and of the time service repeats every request, with the store just below three quarters and 448 places used | Neither the store nor the queue goes further |
| The store is at the last quarter. A component crashes, and a user and an administrator log in with right and wrong passwords. | The component restarts. Only the administrator with the right password gets in, and frees room without a restart. |
| The last quarter and the kernel queue are full, or audit has failed for good, also from the boot | The console works and frees room, and its records are there later |
| One bit of the store is changed, or a record or a segment before the newest one is removed | The service starts, and a check on the host finds it |

The record layouts were compiled on both targets. Nothing else here has been built or
run.
