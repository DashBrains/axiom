# ADR 0049: Revocation domains

- Status: accepted
- Date: 2026-12-28

## Decision and scope

A handle can carry guards. Each guard names a revocation domain, and the kernel checks
every guard each time the handle is used. Revoking a domain is one mark that is never
taken back. From that moment no handle with a guard in the domain, or in a domain below
it, can start anything new. A second state, **quiesced**, says that no CPU and no device
still acts on the old grant. Whether a service has finished is a matter of the service
protocol, not of the kernel.

| Part | Built by | Needs first |
| --- | --- | --- |
| Domains, guards, `handle_replace`, revocation, quiescence | Revocation domains, Service boundary stage | Jobs, messages, wait sets, several CPUs, device access |
| Guards on fault ports and their bindings | The same work | Fault ports of [ADR 0050](0050-exceptions-and-foreign-execution.md) |
| Stopping a device and releasing pins | Device access from user space, Mechanisms stage. Until domains exist, the end of the driver starts the same steps. | |
| The fence of an IOMMU | DMA domains with an IOMMU, Service boundary stage | This work |

All of this is planned. [ADR 0045](0045-memory-objects-and-user-copy.md) defines the
change of a mapping and the order of errors. [ADR 0046](0046-handles-and-messages.md)
defines moving, copying, and the reader of an endpoint.
[ADR 0048](0048-jobs-and-quotas.md) defines jobs. This record is reviewed again after it
is built, before the kernel interface is frozen.

## Terms

| Term | Meaning |
| --- | --- |
| Domain | A kernel object with a parent, or none. Its kind has the number 21. |
| Guard | A reference from a handle to a domain |
| Dead | A domain is dead if it or any domain above it was revoked. A handle is dead if one of its guards names a dead domain. |
| Withdraw | The kernel removes what a dead handle still has in place |
| Broker | A service that passes on what it receives from another service, such as the process loader, the namespace service, and the device manager |

## Domains

A domain without a parent is level 1, and a path holds at most eight domains. A handle
carries at most four guards. Both numbers are limits of this version and can rise.

| Right on a domain | Allows |
| --- | --- |
| `READ` | `domain_info`, and waiting until it is quiesced |
| `WRITE` | Guarding a handle with it, and creating a domain below it |
| `ADMIN` | Revoking it |
| `DUPLICATE`, `TRANSFER` | As for every handle |

A domain handle can travel in a message. A domain refers only to the one above it, so a
queued one cannot be part of a cycle.

**A revoked domain never comes back.** No call removes the mark, and there is no counter
that could wrap. While a live handle refers to a domain, the object stays, so nothing
else can take its place.

Closing handles never revokes a domain. A program that hands out revocable grants and
must not leave them behind when it crashes works in a domain that its supervisor made
and can revoke.

## Guards

Each guard stands for a separate reason to end, such as the life of a device driver and
the life of a login session. If one guard names a domain above that of another, the
kernel keeps only the lower one, because it dies with the upper. Nothing removes a
guard.

### Where guards come from

| Operation | Guards of the result |
| --- | --- |
| Duplicate, copy, move, `spawn` grant | Those of the source |
| Any handle **sent** through an endpoint handle | Those of the source and those of the endpoint handle |
| Any handle **received** through a reader, by a receive or in a reply | In addition, those of the reader, unless the sender [lent](#lent-memory) it |
| A handle that `process_install` of [ADR 0063](0063-delegated-process-control.md) puts into a new process | Those of the source and those of the process handle |
| The thread handle from `thread_create` for another process | Those of the process handle |
| `handle_replace` with a domain | Those of the source, and that domain. Guards on the domain handle itself do not count. |
| A child domain, a child job, or a copy-on-write child | Those of the handle to its parent |
| Another handle to an object that existed before | Those of the handle it was made through |
| Any other new object, such as a channel, a memory object, a process, and its address space | None |

If the added domain lies below a guard that is there, it takes the place of that guard.
So a holder who wants to pass on a grant and take it back later adds a domain of its
own, or one below the domain of the grant. A copy with unchanged guards cannot be taken
back alone.

What lasts beyond a call keeps the guards of every handle that the call used. A mapping
can have eight, four from the object handle and four from that of the address space. So
can the binding of a fault port. A pin has those of the device handle, see
[Devices](#devices). Each entry of a wait has those of its own handle. The limit of four
holds for handles only.

Room for four guards is part of every handle slot and of every handle in a message or a
reply. `handle_replace` and the delivery of a reply therefore need no memory for them.

### Guards follow a connection

1. A client connects through an endpoint handle with guard G. It creates a channel and
   sends one end, `b`, to the service. `b` gets G because it was sent through a guarded
   handle. The client's own end `a` has no guard.
2. The service sends a file channel or a memory object back through `b`. It gets G.
3. The client creates a second channel, such as a network stream, and sends one end,
   `z`, through `a`. The service receives `z` through `b`, so `z` gets G. The same holds
   for what the service later sends through `z`, and for what arrives there.
4. The service creates a channel for a file. It keeps one end without a guard and sends
   the other, `f`, through `b`. The client receives through `f`, so a memory object that
   arrives there gets G too. The same holds for an end that a parent guarded with
   `handle_replace` before it passed it on.
5. G is revoked. `b`, `z`, `f`, and everything that the client got through them are
   dead.

The guards of the reader are added at the receive, not at the send, because a reader can
be guarded while messages already wait. For a reply they are those that the caller's
handle has when the reply arrives. A later change of that handle makes no difference,
but a guard that dies before the delivery still counts. If the guards do not fit, the
receiver gets the handle dead, with rights 0, so a queue never blocks. The kernel lets
go of the object in that same hold, at the receive or at the arrival of the reply. If
the handle was the only reader of an endpoint, the endpoint has lost its reader from
then on.

On an old channel, which can have several handles that receive, they are those of the
one that is used.

### Lent memory

A client that lends a buffer does not want it to disappear under the service at a
logout. So the sender can mark a memory object as **lent**, by adding 2 to `operation`
in its `HandleTransfer`. The object then does not get the guards of the reader. Those of
the source and of the endpoint handle it is sent through always stay.

- A client lends the buffers that a service reads or fills for it. A service never lends
  what it gives to a client, because the client would keep it after a revocation.
- Without the mark the receiver can lose the object early, but never keeps it too long.
  A service sees the guard with `handle_info`.
- The mark adds no authority, because whoever holds normal memory can also copy its
  content to the receiver. The right to run it cannot be copied. So a transfer with
  `EXECUTE`, device memory, or any other kind cannot be lent and returns `Unsupported`.
- The mark covers one transfer. The old `send` does not have it.
- A service can still write into a lent object after the revocation. The service
  protocol has to end that.

### Which grant gets a guard for the instance

A service that is restarted gets new grants. Its old grants end in one of two ways.

- **The kill of its job** closes every handle that the old instance held. That is always
  done. What it passed on stays.
- **An instance guard** also reaches what the old instance passed on. A grant gets one
  only if everything derived from it must end with the instance, as for the device of a
  driver.

A broker gets no instance guard, neither on its connections to other services nor on the
endpoint where its clients connect. Otherwise a restart of the loader would remove the
code of running programs, and one of the namespace service would close every open file.
A grant that only the broker itself may use therefore has no `TRANSFER`, so it ends with
the kill of the job. Results that are meant to outlive the broker, such as an open file
or the grants of a driver, are named apart. The system manifest record has to check
both. A client makes every channel between itself and a service, see
[ADR 0051](0051-system-manifest-and-settings.md#guards). So memory that it lends there gets
no guard if neither the buffer nor the sending end has one. A service that passes such
memory on lends it again. A connection that the broker opens itself has `TRANSFER` at first. The broker
takes it away with `handle_replace`, and it is trusted for that.

### Order of checks

A handle is checked in this order: the slot and its generation, the guards, the kind,
the rights.

| Case | Result |
| --- | --- |
| A new call names a dead handle as an argument, in a record, or in a transfer list | `Revoked`, error code 27, in the place of `InvalidHandle`. No effect. |
| A buffer of a call lies in a mapping with a dead guard | `InvalidArgument`, as for any buffer that is not mapped |
| An old call, as [ADR 0048](0048-jobs-and-quotas.md#quotaexceeded-in-other-calls) defines it, names a dead handle | `InvalidHandle`. A call that is kept after the break returns `Revoked` when it comes through the entry library. |
| `close` of a dead handle | 0. The slot is free. |
| `handle_info` of a dead handle | `Revoked` |

## Calls and records

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `domain_create` | parent, or 0 | `WRITE` on the parent | Handle with all five rights |
| `domain_revoke` | domain | `ADMIN` | 0 |
| `domain_info` | domain, pointer to `DomainInfo` | `READ` | 0 |
| `handle_replace` | handle, rights `u32`, domain or 0 | None on the handle, `WRITE` on the domain | New handle value |

`DomainInfo` has 16 bytes: the state at offset 0 as a `u32`, a reserved `u32` at 4, and
at 8 the bytes still pinned through this domain and those below it as a `u64`. The
states are 1 live, 2 dead, 3 quiesced, and 4 stuck.

If several rows apply, the call returns the first. None of these results has an effect.

| Failure | Result |
| --- | --- |
| A handle is stale, dead, of the wrong kind, or lacks the right | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| An unknown right, or a bad pointer | `InvalidArgument` |
| `handle_replace` with a right that the handle lacks | `AccessDenied` |
| The handle to the parent or guard domain is live, but the domain was revoked | `Revoked` |
| `domain_create` below the eighth level, or a fifth guard in `handle_replace` | `Unsupported` |
| No room in the job, no memory, or no slot | `QuotaExceeded`, `OutOfMemory` |

`domain_revoke` and `domain_info` work on a dead domain and need no memory. A send whose
handle would need a fifth guard, or that lends what cannot be lent, returns
`Unsupported`, in the row of ADR 0046 on kinds that cannot travel. The sender keeps its
handles. The old `send` returns `OutOfMemory`.

### Replacing a handle

`handle_replace` narrows a handle, adds a guard, or both, in one hold of the lock. The
old value is stale afterward, and the new handle has the rights that the call names. It
needs neither `DUPLICATE` nor `TRANSFER`, because there is never a second handle and
nothing leaves the process. It uses the same slot. A slot that has reached its last use
needs a new one. If there is none, the call fails and the old handle stays as it was.

It also works on the one reader of an endpoint and on the receiver of a fault port. If
`READ` stays, so do the queue, the outstanding calls, the reports, and the tickets.
Without `READ`, the endpoint loses its reader, or the port closes.

A `channel_call` that waits for its reply goes on, and a reply that arrives later gets
the guards of the new handle. Any other wait that uses the old value ends as if the
handle had been closed. A mapping keeps the guards it was made with, so a program
replaces the handle first and maps afterward.

## Revoking

`domain_revoke` sets the mark in one hold of the lock and returns 0. It does not wait,
and a second call returns 0 too.

1. **The mark** controls what is admitted, on every CPU, because a call checks its
   handles and takes effect in one hold. It also holds at the far side of a channel. A
   send to an endpoint whose reader is dead returns `PeerClosed`, and the sender keeps
   its handles. A receive checks each handle in the message. A fault port whose receiver
   is dead counts as closed, and a ticket from a binding with a dead guard is void.
2. **Withdrawing.** A kernel worker goes through everything that has a guard in the
   domain or below it, a limited number in each hold. The domain object owns this work,
   so it goes on if the caller ends. The links exist since the guard was attached, so it
   needs no memory. After the mark nothing new can join, so it comes to an end.
3. **Quiesced**, see [below](#quiesced).

**Three results follow the withdrawal, not the mark**, because the kernel would
otherwise have to look at every handle. This is an exception to ADR 0046. No authority
is at risk, because a dead handle can send and receive nothing.

| Until the withdrawal | What others see |
| --- | --- |
| The last writer of an endpoint is dead | An empty receive returns `Busy`, and a wait goes on. A new `channel_call` is queued, moves its handles, and ends with `OutcomeUnknown`. |
| A dead endpoint lies in a queue | It still counts for the rule against cycles, so a transfer can return `TransferBlocked`. |
| All handles to one end of an old channel are dead | An old `send` to it follows its usual rules, and also returns `Busy` for a full queue. What it queues is dropped with the end. |

**Mappings.** From the mark on, a mapping with a dead guard counts as an unmap that is
not finished. A buffer in it returns `InvalidArgument`, and the kernel supplies no more
pages for it. A map, reserve, protect, unmap, or query of the range waits, as ADR 0045
says for a range that is changing. The hardware does not know the mark. A thread on any
CPU can still use pages that are mapped, until the worker has removed the entries and
every CPU has confirmed. A thread that faults in the range gets a memory access fault. A
map links its guards in the prepare step of ADR 0045, before the first page-table entry.
An unfinished map is therefore found and undone, and quiesced waits for it. If the
process of the address space has ended, the worker leaves the mapping and the change to
the teardown, and quiesced waits for that (ADR 0063).

### What is withdrawn

| What a dead handle has | What happens | What others see |
| --- | --- | --- |
| A slot, or a place in a queue or a reply | It becomes a plain dead handle that keeps only its kind. It refers to no object and no domain. | `Revoked` until the program closes it |
| The reader of an endpoint | The reader is lost for good, and the queue is dropped. | `PeerClosed` for senders, already since the mark |
| The last writer of an endpoint | The endpoint has no writer left. | Receivers and callers wake up. |
| A mapping | It is taken away by the steps of ADR 0045. The range is then free. | `NotFound` for a protect |
| A waiting call | The wait ends. | `Revoked`, or `OutcomeUnknown` for a `channel_call` whose request is queued |
| An entry in a wait set | It is removed, and the set reports the loss once. | |
| The receiver of a fault port, or a binding | The port closes, or the binding ends. | Faults go to the next handler, see ADR 0050. |
| A child domain | It is marked itself. It stays linked to its parent until it is quiesced. | |
| A pin | It stays until the device has stopped. | The bytes are in `DomainInfo`. |

Nobody can keep a revoked domain in memory by not closing a dead handle. The object goes
when its own handles are closed, and the withdrawal, the device work that counts in it,
and the record for audit in ADR 0050 are done.

What stays: data that was copied, messages that were sent, and work that a service or a
disk has accepted. A new object made through a dead handle stays, unless the
[table](#where-guards-come-from) gives it guards. A process that was created through a
guarded job handle keeps running, and killing its job ends it.

### Receiving a dead handle

A message with a dead handle is delivered like any other. `ReceivedHandle` gives a
handle value, the kind, and rights 0. Each use returns `Revoked`, and the receiver
closes it. It can also die just after it arrived.

**Mapping what somebody else can revoke.** A client can send a memory object that it got
under a guard. If the service maps it, the mapping can disappear while the service reads
it. So `handle_info` sets bit 0 of a new field `flags` if the handle has a guard. It is
a `u32` at offset 24 of `HandleInfo`, in the reserved field. A service refuses such an
object, lets the kernel copy from it, or handles the fault. A driver can pin it only if
the guards fit those of its device, see [Devices](#devices).

### Which operation wins

The operation that takes the lock first wins.

| Operation | Revocation first | Operation first |
| --- | --- | --- |
| Send through a dead endpoint, or of a dead handle | `Revoked`. The sender keeps its handles. | The handle is queued and dies there. |
| Send to an endpoint whose reader is dead | `PeerClosed`. The sender keeps its handles. | The message is dropped with the queue. |
| Receive through a dead endpoint | `Revoked` | The message arrives. Its handles with a guard in the domain die. |
| `channel_call`, by the caller's handle | `Revoked` before the request is queued, `OutcomeUnknown` afterward | A reply that has arrived is delivered. |
| Map | `Revoked`. An unfinished one is undone. | The mapping is made and then withdrawn. |
| Protect | It waits, and then returns `NotFound`. An unfinished one returns 0. | It takes effect, and the mapping is withdrawn. |
| A call with a buffer in the mapping | `InvalidArgument` | The copy is complete. |
| Any other wait on a dead handle, also for a page | `Revoked` | The call completes. |
| Creating a process with a dead grant or through a dead job handle | `Revoked`, no process | The process exists. Its grants with the guard die. |
| `handle_replace`, `domain_create` | `Revoked`, nothing changes | The new handle or domain is dead. |
| An old file call during its device work | At its end `InvalidHandle` if it still looks up the handle, otherwise its result, as in ADR 0045. The disk may have changed. | It completes. |

## Quiesced

A dead domain is quiesced when all of these are true for it and every domain below it:

- Withdrawing is finished, and every CPU has confirmed that it no longer uses an old
  translation.
- No device work that the kernel started through a guarded handle is still running.
- No device can reach a page through a pin.

A dead child stays linked to its parent until it is quiesced itself. So it cannot hide a
CPU, device work, or a pin by going away, and a parent is stuck as long as something
below it is. Quiesced is final. A program waits for it through a wait
set or reads it with `domain_info`. `PeerClosed` is no evidence for it.

**It says nothing about services.** A service can still work on a request that it
accepted before the mark, or can have passed the work to another service. Only services
know this. [ADR 0052](0052-service-lifecycle.md) defines how a service confirms that it has
finished, how long the one who asks waits, and what happens to a service that stays
silent. A driver restart needs only the kernel's part. A logout needs both.

### Devices

**A pin never depends on a client.** Pinning a memory object returns `Unsupported` if
its handle has a guard that is neither a guard of the device handle nor above one.
Otherwise a client could guard a buffer, revoke it, and so reset a device that others
use. The driver then copies through its own buffer or refuses the request.

When a guard of the device handle dies, or the driver ends, the kernel does this. The
device object owns the steps, so they do not depend on the driver.

1. It accepts no new work for the device. It removes the driver's access to the device
   on every CPU, both mappings and I/O ports.
2. It stops the device from starting transfers, resets it, and waits for its
   confirmation, up to a time limit.
3. With an IOMMU, it removes the translations and waits until the invalidation and the
   draining of transfers are complete, **also if the device did not confirm**.
4. It releases the pins.

After step 3 the frames can be used again even if the device is broken. Only the device
then stays out of use. Without an IOMMU the kernel depends on the confirmation. That
profile is weaker, and the boot log says so.

If there is no confirmation and no IOMMU, or if step 3 fails, the domain is **stuck**.
It shows this state only after withdrawing is finished and every CPU has confirmed it, so
only the device is left.
Its frames are not used again. The charge for each frame moves once from the job that
paid for it to the account of the kernel, and so does each pin that counted in the job
of the driver. `DomainInfo` goes on showing them. The end of the process and of its job
does not wait for this. The frames are released, and the domain becomes quiesced, only
after a later fence that is complete. A reset alone is enough only where no IOMMU was in
use. A wait for quiesced also ends when the domain is stuck, so the caller reads the
state.

## How it is used

| Case | Steps |
| --- | --- |
| Restart of a driver | The supervisor revokes the domain of the old instance, kills its job, and waits until the domain is quiesced. Then it starts a new instance with new grants. |
| Restart of a broker | The supervisor revokes the domain of the instance, which guards only memory that the broker made for clients, kills its job, and starts a new instance. Programs, open files, and drivers that it set up go on. |
| Logout | The session manager revokes the domain of the session, waits for the kernel and then for the services, and kills the job of the session. |
| Taking one permission from a running program | Its owner revokes the domain of that grant. |

A program start shows why the second row works. The loader reads the file over a
connection without an instance guard. It creates the process and gets a handle to the
new address space, which has no guard either. It maps the program and closes its
handles. The mappings carry no guard that ends with the loader.

## Changes to earlier records

- ADR 0044: `domain_create` without a parent joins the closed list of calls without a
  handle. It creates an object that is charged to the caller.
- ADR 0045: the error of a revoked handle is `Revoked`. A mapping with a dead guard
  counts as an unfinished unmap, and reserve and query also wait for it.
- ADR 0046: guards that come from the connection, the mark for lent memory in
  `HandleTransfer`, a dead handle in place of the rights that the sender named, the
  `flags` field of `HandleInfo`, an outstanding call after `handle_replace`, two more
  cases of `Unsupported`, `Revoked`, and the three results that follow the withdrawal.
- [Axiom design](../DESIGN.md), section 4: a holder can delegate a revocable handle with
  the same guards or with more, not only into a domain below its own. Quiesced speaks
  for CPUs and devices, and a service confirms its own part. Section 12: a grant that
  only a broker uses ends with its job, and what the broker passed on can stay. Section
  16: a logout waits for both, for a limited time.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Find and delete every derived handle in one call, as in seL4 | The [manual](https://sel4.systems/Info/Docs/seL4-manual-latest.pdf) names two cases in which its revoke stops after part of the work. A check on each use stops all handles at once. |
| One guard for each handle, or any number | One cannot follow a driver and a session. Any number has no bound on a check. |
| The service adds the guards for a connection | One service that forgets fails silently. |
| Only endpoints get guards at the receive | A file service that kept its own end of a channel could give a client memory that outlives the revocation. |
| Every handle gets them, without a mark for lent memory | A logout would take buffers away from services that still use them, and no driver could pin one. |
| Guards at the send for what a client sends | The sender would see errors that depend on the receiver, and a reader that is guarded later would be missed. |
| A hold in the kernel, by which a service delays quiesced | Any client with a guarded handle could then block a restart. A hold also proves nothing for work that was passed to another service. It can be added later. |
| An end time for a domain | No planned part needs one. Whoever made the grant sets a timer and revokes it. A later call can add it, and it would set the same mark. |
| A generation number, so that a domain can be used again | An old handle could become valid when the number wraps. |
| `domain_revoke` waits for quiesced | A device that does not answer would stop the caller. |
| Revoke when the last domain handle closes | A crash would take grants away from programs that work. |

## Consequences

- Each use of a handle checks up to four guards on up to eight levels. A send also
  checks the reader on the other side. The work that builds this records the cost for 0,
  1, and 4 guards.
- Every handle slot is larger, also without a guard.
- A handle received through a connection can have more guards than its sender gave it,
  and it can arrive dead.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| Time limit and reset of a device, and a device that stays out of use | Device access record | Before that work |

[ADR 0063](0063-delegated-process-control.md) has settled how process handles travel.

## Invariants, tests, and evidence

[Invariants](../invariants.md) that change: H2, for the check of guards. H4, because
guards never decrease. H6 and H7, which says that there is no revocation. O1 and O3,
because a dead slot no longer owns a reference. X2, X3, X5, and X6 for queues, cycles,
and waits. U1 for mappings that go away. D2 for DMA memory.

Each row of the failure, withdrawal, and race tables gets a test, on four CPUs where it
is a race, with counts back at the start. The table lists what goes beyond them.

| Test | Shows |
| --- | --- |
| A handle is duplicated, moved through three processes, and queued. Then its domain is revoked. | Every one returns `Revoked`. A handle to the same object without the guard works. |
| A holder adds a domain of its own, and one below the domain of the grant | Revoking the upper ends both, and the lower ends only what is below it |
| A client connects to the network service through a guarded handle and opens a stream. Its domain is revoked. | The control channel and the stream are dead for every holder. Another client goes on. |
| Handles wait in a queue while the service guards its reader. In a call, the reader is guarded before the reply arrives, and in another between arrival and delivery. | The first two get the guard. The third does not, but a guard it already had still ends it. |
| A file service keeps the unguarded end of a channel, and sends a memory object to the guarded end of the client. A parent guards an end that is in use, and passes it on. | The object and its mapping end with the guard |
| Client, broker, and file service in a row, with an endpoint sent each way | Each has the guard of the client's connection, and none has one of the broker |
| A broker is killed after it passed on a file and tried to pass on its own connection | The file works. The second transfer returned `AccessDenied`. |
| A received endpoint and a memory object would need a fifth guard, in a message and in a reply whose delivery waits for a page | Both arrive dead, and the next message arrives. The other end of the endpoint sees `PeerClosed` at once. |
| A client lends an unguarded and a guarded memory object, sends a third without the mark, and its domain is revoked. The service had passed the first on to a second service. | Only the first mapping stays, in both services. `handle_info` warned of the others. |
| A client guards a buffer, and a driver pins it | `Unsupported`. After the revocation the device goes on for others. |
| Child domain, child job, and copy-on-write child of a guarded handle | All dead after the revocation. A process made through the job handle runs on. |
| Another thread maps at the address of a mapping that is being withdrawn, and a program writes to that mapping in a loop on another CPU | The map waits. After quiesced, the old frame never changes again. |
| A child domain with a pin on a device that does not confirm. The parent is revoked, and every handle to the child is closed. | The parent is stuck and shows the bytes. After a later fence it is quiesced. |
| A child domain with a mapping that a CPU still uses, and no pin. The parent is revoked. | The parent is quiesced only after that CPU has confirmed |
| Memory with the guard of the device, with one above it, and with another one, is pinned | The first two work. The third returns `Unsupported`. |
| One end of an old channel has two handles, and one is revoked | The other goes on |
| A client keeps thousands of dead handles | The service's use of memory returns to the start |
| Restart of the loader and of the namespace service | Programs run on, and open files work |
| A driver is killed in the middle of a transfer while a thread writes to its registers, with and without an IOMMU, and with a device that never confirms | The frames are used again only after the fence, or never, with state stuck |

A compile check confirmed the record sizes and offsets. Nothing else here has been built
or run.
