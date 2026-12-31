# ADR 0066: Linux service stop controls

- Status: implemented for one guest thread

The Linux service uses the stop boundary from [ADR
0050](0050-exceptions-and-foreign-execution.md#stopping-a-running-thread)
and the lifecycle from [ADR
0064](0064-forwarding-linux-system-calls.md#stopping-and-ending). The
worker verifies the launcher labels against a report before using the
thread label to request a stop. An earlier request waits for that check.

## Control and ownership

`stop_control` creates a private channel for a controlled guest run.
The client supplies a unique ID for each active request. Each request
transfers the write end of its own reply channel. The leader keeps that
end until the request fails, is cancelled, or the hold ends. The client
gets one reply for that ID and may get one later revocation. The reply
channel has room for both messages. Release takes effect once the caller
has a hold. Cancel also removes a request that is still pending. Closing
a reply end cancels that ID. Losing the control peer cancels all its IDs.
An empty pending hold still drains its matching marked report.

Both ends of the version 1 channel come from the same library build.
Commands have one operation byte and one little-endian 64-bit ID.
Tags 1, 2 and 3 request, cancel and release. Replies use the
same layout with a ticket, zero or a failure code. Reply tags 1 to 4
mean held, cancelled, failed and revoked. A native channel has room for
four messages. A send that returns `Busy` leaves the operation with its
sender. The leader admits at most 16 callers in each run.

The leader owns the lifecycle, process handle and replies. The worker
owns fault-port operations, the delivered registers and the ticket. One
mailbox slot in each direction carries ticket work. A second slot in
each direction carries a stop request and its result. The channel orders
the slots. The leader can take requests during a handler. The worker sees
those requests before the answer command. A marked report acknowledges
the callers on that hold and waits for their release before processing
its event. An older report follows its own disposition.

The leader watches guest settlement and worker loss and checks the run
deadline while the worker handles or answers a report. An outside end
withdraws the ticket in the kernel. The leader fails or revokes all
holds when it sees a void operation or settlement. For a staged exit,
it processes the answer result before settlement. If the worker leaves,
the native exit reason confirms a staged exit that committed. The leader
keeps the receiver until the guest has settled and the worker has joined.

## Alternatives

A shared reply queue would need backpressure in the leader's wait set.
Per-request channels give each reply queue a bound of two messages and
let the wait set observe an individual caller's loss. Each active request
uses two endpoints and one wait registration. An uncontrolled run avoids
those resources.

Giving all lifecycle state to the worker would put deadlines, end and
replies on the thread that can stop responding. The leader keeps those
effects and uses the second mailbox slot for stop requests.
