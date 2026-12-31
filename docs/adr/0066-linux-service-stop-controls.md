# ADR 0066: Linux service stop controls

- Status: implemented for one guest thread

The Linux service uses the stop boundary from [ADR
0050](0050-exceptions-and-foreign-execution.md#stopping-a-running-thread)
and the lifecycle from [ADR
0064](0064-forwarding-linux-system-calls.md#stopping-and-ending). The
worker verifies both launcher labels against the first report. The
leader calls `fault_stop` directly with the verified thread label. If
the leader admitted a request earlier, the worker waits for it to
publish the native stop before proceeding with that report.

## Control and ownership

`stop_control` creates a private channel for a controlled guest run.
The client supplies a unique ID for each active request. Each request
transfers the write end of its own reply channel. The leader keeps that
end until the request fails, is cancelled, or the hold ends. The client
gets one reply for that ID and may get one later revocation. The reply
channel has room for both messages. A caller waits for `Held` before
sending release. The leader ignores a release it reads before sending
`Held` for that caller. Cancel also removes a request that is still
pending. Closing a reply end cancels that ID. The leader drains queued commands before
canceling remaining IDs on loss of the control peer. An empty pending
hold still drains its matching marked report. The leader rejects requests
already queued at teardown with the handoff or settlement status. Setup
failure also rejects queued requests with `BeforeHandoff`. A send racing
the final drain can observe closure before the leader admits it.

Both ends of the version 1 channel come from the same library build.
Commands have one operation byte and one little-endian 64-bit ID.
Tags 1, 2 and 3 request, cancel and release. Replies use the
same layout with a ticket, zero or a failure code. Reply tags 1 to 4
mean held, cancelled, failed and revoked. A native channel has room for
four messages. A send that returns `Busy` leaves the operation with its
sender. The leader admits at most 16 callers in each run.
The leader drops malformed commands and duplicate active IDs along with
their transferred handles. A reply endpoint that cannot accept `Held`
loses its hold. Other callers keep theirs.

The leader and worker apply decisions under one lifecycle lock. The
leader owns the process, stop publication, replies, administrative end
and settlement. The worker owns the delivered registers and ticket. No
native call, channel send, wait or handler runs under the lock. A marked
report holds its event before dispatch. The worker publishes the `Held`
notices and waits for the callers to release or cancel. Before applying
a lifecycle event, the leader drains earlier worker notices and checks
under the lock that none arrived since the drain. It sends its own effects
before draining later worker notices. The worker stays parked between the
unlock and the send of `Held`. On success the leader records the
acknowledgement before reading another command. It handles failed sends
after finishing that batch and wakes the worker once all holds are gone.
An ordinary report runs through classification, dispatch and answer
without messaging the leader.

The leader watches guest settlement and worker loss and checks the run
deadline while the worker handles or answers a report. An outside end
withdraws the ticket in the kernel. The leader fails or revokes all
holds when it sees a void operation or settlement. The native exit
reason can confirm a staged exit while the answer result is in flight.
The leader keeps the receiver until the guest has settled and the worker
has joined.

| Window outside the lock | Stop or end behavior |
| --- | --- |
| After report classification | A marked report with callers stays held. A request after delivery opens the next hold while the older event follows its own disposition. An end invalidates the ticket. |
| During the handler | The leader can issue a stop or end the guest. The worker checks the lifecycle again with the handler result. Only a live ticket can proceed to an answer. |
| Between staging an exit and answering | The lifecycle rejects new stops and fails existing holds. The native settlement reason selects the staged exit or the cause that ended the guest. |
| During the native answer | The kernel decides whether answer or end wins. A resume lets the kernel deliver a pending marked report before the next user instruction. An end that wins leaves the answer with a void ticket. |
| After the answer | The worker records its result before receiving another report. Settlement can already have confirmed an exit and consumed the outcome. A late answer result adds no effects. |

## Alternatives

A shared reply queue would need backpressure in the leader's wait set.
Per-request channels give each reply queue a bound of two messages and
let the wait set observe an individual caller's loss. Each active request
uses two endpoints and one wait registration. An uncontrolled run avoids
those resources.

Giving the worker exclusive ownership of lifecycle state would require
another path to end the guest while the worker waits in a native call.
Sharing the lifecycle lets the leader apply administrative events while
the worker handles tickets.
