# ADR 0052: Service lifecycle

- Status: accepted
- Date: 2026-12-29

## Decision and scope

The supervisor starts each component of the manifest and watches it. After an instance
has ended and nothing acts for it any more, a new one starts with new grants. Restarts
are limited. Clients see a closed channel, connect again, and learn that the outcome of
an open request is unknown.

A service confirms on request that it has finished with everything of clients that are
gone. This record fixes the messages and the rule for the answer. How a logout collects
the answers is designed with the session manager.

| Part | Built by | Needs first |
| --- | --- | --- |
| Start, readiness, service directory, restart, end of the supervisor, and the control protocol, which every service serves from its start | Supervisor work, Service boundary stage | Process control, jobs, wait sets |
| Emergency console | Process loader and console work, Service boundary stage | Device access |
| Revocation at a restart, kept entries, stuck devices | Device manager work, Service boundary stage | Revocation domains |
| Orderly stop with storage | Filesystem services work, Service boundary stage | The rows above |
| Questions to all services, logout | Session manager work | The row above |

All of this is planned. Today the kernel starts two services and restarts none.
[ADR 0051](0051-system-manifest-and-settings.md) defines the manifest, brokers, and
groups. [ADR 0049](0049-revocation-domains.md) defines what the kernel withdraws, and
[ADR 0043](0043-service-message-format.md) the form of the messages below. Limits in the
tables of the two protocols are contracts. All other times and counts in this record can
change with measurements.

## Terms

| Term | Meaning |
| --- | --- |
| Starter | The supervisor, or a broker for what it starts |
| Control connection | The channel on which the starter asks an instance |
| Service directory | The channel on which an instance asks its starter for grants |
| Ready | The instance has answered HELLO on its control connection |
| Gone | A client is gone when the service's own handle to its channel is revoked, or when the other end has no reader left. `handle_info` shows both without taking a message, and `object_wait` can wait for the second with the condition closed. |

## Start

1. The starter reserves the audit record of the start, see
   [ADR 0053](0053-event-log-and-audit.md). It makes the job and the domain of the
   instance. For audit itself and for the console the supervisor keeps the record.
2. It makes the connect channels for the control protocol and for the directory, new for
   each instance.
3. It creates the process with three handles: the reader of the control connect channel,
   a connect endpoint for the directory with `WRITE` only, and the domain with `WRITE`
   only. They have the roles 1 to 3 in the start record of [ADR
   0063](0063-delegated-process-control.md#the-start-record).
4. It sends HELLO of the control protocol. The instance takes its grants, hands in its
   endpoints with `SERVE`, reads its settings, and answers when clients can use it.
   **The answer is the sign that it is ready.**
5. After that, and never before, the directory hands out the endpoints of the component.

The first builders lack some of this:

| Until | What is left out |
| --- | --- |
| The audit work | The record of the start, and the wait for it |
| The device manager work | The domain: a program gets two handles, `OPEN` adds no guard, and a restart revokes nothing and waits only for the job. Entries for brokers. Giving up a reader to cancel. |

The supervisor contains the loading library of the process loader and starts every
component of the bundle itself. So no restart depends on the loader. All its waits are
in one wait set. A component is not started while a provider that it needs is not ready.
It does not wait for a `late` grant before it answers HELLO. When the first process of
an instance ends, the starter kills the whole job.

### Before storage exists

| Order | Runs | Works without storage because |
| --- | --- | --- |
| 1 | Kernel, supervisor | Programs and the manifest are in the boot bundle |
| 2 | Audit | Its store is in memory, see ADR 0053. Its grants for the event log and for its directory are `late`. |
| 3 | Event log | It keeps events in memory |
| 4 | Process loader, device manager, block drivers, volumes, filesystems, namespace | They have no settings in files |

Components with a directory grant follow. Rows 2 and 4 are essential, so the console
opens if one of these components fails for good.

## The two protocols

Both have major version 1 and minor 0, and use the numbers and rules of ADR 0043. A name
has 1 to 32 bytes. Whoever makes a channel pays for it. A **connect endpoint** in a
message is a channel end with exactly `WRITE`, `DUPLICATE`, and `TRANSFER`.

### Control, protocol 3

The starter asks, the instance answers. A message has at most 64 bytes and one handle.
One request waits at a time. A broker that was restarted connects again with HELLO. The
instance checks that the sender is not gone. Only the supervisor and the present broker
hold the connect endpoint, because no new broker starts before the job of the old one
has ended. **`USE_DIRECTORY` on the new connection is the one point at which the new
broker takes over.** In that step the instance changes to the new connection and the new
directory, and closes the old ones. Before it, the new connection takes no other
request, the old one stays, and a further HELLO takes the place of the new one.

| Operation | Request | Reply | Repeat |
| --- | --- | --- | --- |
| 1 `FINISH` | limit `u16`, 100 to 1,000 ticks | 0, or 129 `StillWorking`. Both with `ended`, a `u32`: how many instances the component has seen end, 0 if it starts none. How it is used is [open](#open-decisions). The field stays, and is 0 without a use. | Safe |
| 2 `USE_DIRECTORY` | instance number of the starter `u32`, which the supervisor gave it with `SELF`, and an endpoint for its directory with `WRITE` only | 0, or 6 `BadRequest` for a lower number than before | Safe |
| 3 `STOP` | limit `u16`, 1 to 1,000 ticks | 0. Everything is stored. Or 130 `NotStored`. | Safe |

### Service directory, protocol 4

The instance asks, the starter answers. A message has at most 128 bytes and three
handles. Up to four requests can wait, and replies come in any order. Closing the
channel ends a waiting `OPEN` or `FINISH_ALL`.

| Operation | Request | Reply | Repeat |
| --- | --- | --- | --- |
| 1 `SELF` | None | instance number `u32`, limit on the settings format `u16` | Safe |
| 2 `SERVE` | name of an endpoint that the component provides, and the connect endpoint for it | connections `u16` | Safe. The last one counts. |
| 3 `OPEN` | name of a grant, wait `u16`, 0 to 1,000 ticks. For a directory also one end of a new channel, with `READ`, `WRITE`, and `TRANSFER`. | The handle. For a directory none. | Safe |
| 4 `KEEP` | key `u32`, note of up to 32 bytes, then a job, a domain, and optionally a control connect endpoint | None | `KeyInUse` if it was kept |
| 5 `TAKE` | key `u32` | The first entry with a higher key: key, note, and copies of its handles | Safe |
| 6 `DROP` | key `u32` | None | `NotListed` if it was dropped |
| 7 `FINISH_ALL` | limit `u16`, 200 to 1,000 ticks | 0. Or 129 `StillWorking`, with the number of busy components as `u16`, and a list of the first three names. | Safe |

| Outcome | Meaning |
| --- | --- |
| 1 `TimedOut` | The provider was not ready within the wait. |
| 4 `Busy` | `KEEP` found all `entries` of the manifest used |
| 6 `BadRequest` | A key 0 in `KEEP` or `DROP`, a kept handle without the rights below, or an `OPEN` with a wrong handle |
| 8 `NotListed` | The manifest does not give this name to this component, or there is no such key |
| 9 `Stopped` | The provider has failed for good or has finished. Only an administrator can start it. |
| 10 `KeyInUse` | `KEEP` with a key that is there. The entry stays as it was. |

These have no effect. `OPEN` gives exactly the rights in the manifest. It adds the
domain of the instance that asks, and on a connect endpoint also that of the provider's
instance, but never that of a broker. Operations 4 to 7 are for brokers. Others get
`Unsupported`. A broker offers operations 1 to 3 to what it starts, with its own list.

## When an instance ends

### What counts as a failure

The first row that fits applies.

| Event | Result |
| --- | --- |
| It was stopped by its starter or an administrator | It stays stopped |
| It is not ready within `ready_within`, and a provider that is not `late` is not ready either | Its job is killed. It waits for the provider and starts again. Not a failure. |
| It ends before it was ready, refuses HELLO, or is not ready in time | Its job is killed. Failure. |
| It has left a question on the control connection unanswered for 20 seconds | Its job is killed. Failure. |
| It exits with code 0 after it was ready, and `restart` is not `always` | It has finished and stays stopped |
| It exits with code 0 10 seconds or more after it was ready, with `always` | It starts again at once. Not a failure. |
| It ends in any other way | Failure |
| A restart waits for memory or for the audit record for more than 30 seconds | Failure |

After the first failure the next instance starts at once, and after the second, third,
and fourth it starts after 1, 2, and 4 seconds. The fifth makes the component
**failed**. With `never`, the first does. The count returns to 0 after five minutes in
which the component was ready all the time, or when an administrator starts it.

A component that has failed stays stopped, and its endpoints return `Stopped`. If it is
`essential`, the supervisor opens the emergency console. It also does so when the room
that audit keeps for recovery is full, whoever filled it. It never restarts the machine
because of a component. **Components that use a failed one keep running**, and answer
their own clients with an error.

### Restart

Every step can be repeated, and a step that waits holds up no other component.

1. The directory stops handing out the endpoints of the component. An `OPEN` waits.
2. Revoke the domain of the instance.
3. Kill the job of the instance.
4. Wait until the job has ended and the domain is quiesced or stuck.
5. Compare the memory that earlier jobs still hold with the room that ADR 0051 plans for
   it. If it is more, look again every second.
6. Go through the steps of [Start](#start). If there is no room for the audit record,
   wait.

Steps 5 and 6 wait for at most 30 seconds together.

**Stuck.** Only a domain with a device can be stuck. Its driver is not started again for
this device, and drivers of other devices go on. If a later fence completes, the domain
becomes quiesced, and the restart goes on at step 5.

**What clients keep.** The guard on the connect endpoints of an ordinary component takes
back these and what it gave out. What a broker passed on goes on. Its entries, and one
channel without a reader for each of its endpoints that a client holds, stay charged to
the old job. The tool plans room for them.

### What a broker leaves behind

Drivers, sessions, and environments outlive the broker that started them. So that
somebody can still end them, the supervisor keeps handles for the broker, as the
[descriptor store](https://man7.org/linux/man-pages/man5/systemd.service.5.html) of
systemd does. Each broker has its own store and sees no other.

1. A broker makes the job, in the group that it has a grant for, and the domain, and
   keeps copies of both by `KEEP`. The job has `READ` and `ADMIN`, the domain also
   `WRITE`. Both have `DUPLICATE` and `TRANSFER`. The third handle is the connect
   endpoint for control, if the program speaks that protocol. A user's session does not.
   The supervisor trusts the broker for the group. The device manager work adds a check
   if a job then names its parent.
2. Only then does it start the program.
3. The next instance of the broker reads the entries with `TAKE`, first with key 0. It
   connects to each control endpoint, sends `USE_DIRECTORY`, and goes on.
4. The program hands in the same connect endpoints with `SERVE` again. It pays for them,
   so a restart of the broker adds no channel there. The new broker pays for a new
   control connection and a new directory, and the old ones end.
5. An entry that the broker cannot use is ended: revoke, kill, wait, `DROP`.

An entry stays until `DROP`, also when its job has ended or the broker has failed. When
an administrator stops the broker, the supervisor ends its entries by rule 5.

### What clients see

A request that was not answered has an unknown outcome. The client library returns that
to the program. It connects again and never sends the request again by itself, unless
the protocol says that repeating is safe. The library closes the connect endpoint after
HELLO and gets a new one with `OPEN` when it needs it.

## Finished

The kernel's quiesced state says nothing about a service that still works on a request.
The kernel cannot check the rules below. One test program runs against every service.

### The rule

- **The answer 0 needs evidence.** A component answers 0 only if it knows that no work
  for a client that is gone is left, neither in it nor in a service to which it passed
  the work. The supervisor answers 0 only if this holds for every instance that can
  still act. Otherwise the answer is `StillWorking`.
- **A revocation, a crash, or a restart that is seen during a round is no evidence.**
  The round then ends as not confirmed. A crash closes channels just as a service that
  has finished does, so a round has to tell the two apart. For this the kernel promises
  that a process closes no handle at its end before its last thread has stopped.
- **A stuck device that can still write into memory of the client** makes the outcome
  not confirmed, until a fence completes.
- **"Not confirmed" is an honest result.** The kernel does not use lent memory and the
  frames of a stuck device again, see ADR 0049. But a wrong 0 makes the report false. A
  write can still come after it, also into memory that the client shares.

How a round finds its evidence is [open](#open-decisions). The session manager work can
add an operation or an outcome to protocol 3 for it, which ADR 0043 allows in a minor
version. Until then nobody sends `FINISH_ALL`.

### What a service does

1. **It records a request before it can be missed.** A thread marks the connection
   before it receives, and removes the mark when the request is recorded. Marks and
   requests of all threads count.
2. For each client that is gone, it empties the queue and drops the requests that it has
   not started, also those in shared memory. It cancels what it can, and waits for the
   rest. It leaves the queues of all other clients alone.
3. **It cancels work that it passed on by giving up the reader** of its end, with
   `handle_replace`, and keeps the writer. The other service then sees that its client
   is gone, does the same, and closes its end. **Only that close or the reply ends the
   duty of the first.** Closing its own end does not. If its own handle was revoked,
   only fresh evidence from elsewhere ends the duty.
4. On a channel that it shares among clients it cannot do this. It waits for the reply
   without a time limit. If none comes, it stays busy.
5. **It closes the end of a client, for whatever reason, only when nothing that came
   through it is left:** no request, no shared ring, no thread or device that reaches
   lent memory, and no mapping of it. A reply says the same for the memory of its
   request. What has a channel of its own, such as a stream, counts with that channel.
6. It answers 0 when this is done for every client that was gone when the question came,
   or `StillWorking` at the limit. Then it goes on in the background.

A HELLO of a client that is already gone is refused. Requests of clients that are there
do not count, and neither does what the service has taken over as its own, such as
written data that waits for a sync.

### Time

Whoever is asked answers at its limit at the latest, and gives less time to those that
it asks.

**A late answer ends nobody.** The question stays open, and no second one is sent. If it
stays open for 20 seconds, the starter ends the instance, whoever asked, and restarts
it.

For this, the thread that serves the control connection never waits for a device or
another service, and never touches lent memory, because the page can depend on a slow
pager. The memory for its answer is there from the start. A service whose control thread
answers while its worker hangs is reported as busy each time, and only an administrator
ends it.

### Logout

1. The session manager sends the audit record, does not wait for it, and revokes the
   domain of the session. A new login does not wait for the rest.
2. It finishes its own work for the session, waits until the domain is quiesced or
   stuck, and asks with `FINISH_ALL`, again as long as the answer is `StillWorking`.
3. It kills the job of the session, and waits until the job has ended.
4. It writes the outcome: confirmed, or not confirmed. The second has the first three
   names from the last round that ended, if one did, and says apart from that whether
   the kernel had finished and whether a device is stuck. If audit has no room, this
   report counts as lost.

Step 2 has 30 seconds. After that step 3 follows in any case. "Not confirmed" can be the
fault of somebody else, whose requests keep a service busy. If work of this session was
left, a write can still reach the disk, and a service can still hold memory that the
session lent.

If the session manager itself ends, its next instance finds the dead domain in the store
and goes on at step 2.

**A service never lends what it gives to a client**, because the client would keep it
after the logout. The service library cannot do it, and a test checks that every memory
object from a service has a guard.

## Orderly stop

The supervisor sends `STOP` to a component when all components that use it have stopped.
`late` entries count here too. The host tool allows a cycle only through audit, and
there audit goes first. Its last record says that the stop of the storage has none. The
supervisor waits for the answer and the exit, and kills the job at the limit. A broker
stops what it started before it answers. If it has failed, the supervisor ends its
entries.

A component that ends during a stop is not started again. `NotStored` and a missing
answer appear on the console before the machine turns off.

## When the supervisor ends

If the first process ends for any reason, also with code 0, **the system has failed**.
The kernel stops every other CPU, prints the exit record to its serial output, and
halts, as after a kernel panic. It does not start another supervisor, because only the
old one held the handles to all jobs and domains.

If the serial port hangs, the print can hang too, but nothing else runs by then.
[ADR 0047](0047-kernel-architecture-interface.md) leaves the bound for it to the
platform work.

The supervisor does little. It decodes the compiled manifest, answers protocol 4, and is
a client of protocol 3, events, audit, and, for directory grants, the namespace service.
Its tables have fixed sizes.

## Alternatives

| Alternative | Why not |
| --- | --- |
| `FINISH` names the domain or the session | A service cannot match a domain to a channel, and channels opened through a broker carry no trace of the session |
| End a service that is still working, or silent for one round | One user could stop a service for all by a slow request |
| A limit on starts within a time, as in [systemd](https://man7.org/linux/man-pages/man5/systemd.unit.5.html) | A component that needs a minute to fail never reaches the number within the time |
| Reboot when an essential component fails, as [Fuchsia](https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0110_reboot_for_critical_components) does | The same fault comes back after the boot. |

## Consequences

- Rounds do not cover programs in other sessions, or old channels, which have no
  separate reader. Memory that a session shared with another one stays shared.

## Changes to earlier records

- ADR 0043: protocols 3 and 4 in the registry. Giving up the reader cancels, and a
  service closes its end only after it has finished.
- ADR 0046: flag 2 of `HandleInfo` says that the other end of a new channel has no reader
  left. So does the condition closed of `object_wait`, which
  [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#conditions) has put in the
  place of condition 3 of `WaitEntry`.
- ADR 0049: a domain is reported as stuck only after the withdrawal is finished.
- [Axiom design](../DESIGN.md), sections 12 and 16: restarts are limited in number, the
  console can open at any time, and a logout can end as not confirmed.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| How a round finds its evidence: the order and the number of questions, the use of `ended`, several askers at once, a broker that has just been restarted, and evidence that was lost | Session manager work, with code and tests | Before the first logout |
| The administrator's protocol with the supervisor: list, start, stop, put settings aside | Process loader and console work | Before that work |
| States of a driver for sleep and removal | Device manager record | Before that work |
| How many sessions one account can have, and places kept for administrators. How a session gets a new directory after a restart of its manager. | Accounts record | Before that work |
| Restart of the machine after a system failure | Boot state record | Before the installer |

## Invariants, tests, and evidence

New [invariants](../invariants.md) come with the supervisor work: no endpoint is handed
out before its provider is ready, and no instance starts before the job of the one
before it has ended. Each row of the tables of failures and outcomes gets a test. This
table lists the others.

| Test | Shows |
| --- | --- |
| A counting service is killed after it has read data and before it answers | The client reports an unknown outcome, connects to the new instance, and does not send the request again |
| A component that needs 60 seconds to fail does so in a loop, and one that is `essential` | Five starts, then `failed`. The second opens the console. |
| The device manager is killed between `KEEP` and the start of a driver, and while a driver works | No job stays without an owner. The new instance hands out endpoints of the running driver, and can end it. |
| A client keeps everything that a broker gave it, also endpoints of drivers with full queues, and the broker is restarted ten times, once domains exist | Each restart succeeds |
| A broker ends between HELLO and `USE_DIRECTORY`, and the next one connects | The driver keeps the old directory until then, and only one afterward |
| A worker is held between the receive and the start of a request. A shared channel never gets its reply. | `StillWorking` |
| A live client gives up its writer and waits for a reply. Another fills a stream that the service does not read. | `FINISH` ends and leaves both alone |
| The disk never answers, or the device manager has failed while a driver works | The logout ends after 30 seconds, not confirmed. The service lives, and another session goes on. |
| A service does not serve its control connection | It is reported in each round and ended after 20 seconds |
| The supervisor exits with 0, with 1, and by a fault | The kernel prints the exit record and halts, and the emulator reports failure |

Nothing here has been built or run.
