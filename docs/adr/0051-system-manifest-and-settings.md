# ADR 0051: System manifest and settings

- Status: accepted
- Date: 2026-12-29

## Decision and scope

One manifest describes one system. It names every component that the supervisor starts,
its grants, its limits, and what happens when it ends. A tool on the build machine
checks the manifest and refuses a system that cannot work. Nothing in the manifest gives
authority by itself. The supervisor can only pass on what the kernel gave it.

A setting belongs to the service that uses it. It is stored apart from the system image,
so a rollback of the system keeps it.

| Part | Built by | Needs first |
| --- | --- | --- |
| Manifest, host tool, supervisor, service directory | Supervisor work, Service boundary stage | Message format, jobs, process control |
| Guards, driver entries | Device manager work, Service boundary stage | Revocation domains |
| Directory grants | Namespace service work, Service boundary stage | Filesystem services |
| Groups for sessions and for environments | Session manager and environment manager work | Accounts. The Linux service. |
| Settings that survive a restart | The work on each owner, see [Settings](#settings) | Persistent storage |
| Limit on the format of settings | System generations work | The installer |

All of this is planned. Today the build script holds a fixed list of programs, and the
kernel starts two services itself. [ADR 0048](0048-jobs-and-quotas.md) defines jobs,
[ADR 0049](0049-revocation-domains.md) guards and brokers, and
[ADR 0046](0046-handles-and-messages.md) rights and channels.
[ADR 0052](0052-service-lifecycle.md) defines start, restart, and the service directory.
[ADR 0053](0053-event-log-and-audit.md) defines events and audit.

## Terms

| Term | Meaning |
| --- | --- |
| Component | A program that the manifest describes. A service is a component that others connect to. |
| Instance | One run of a component, from its start to the end of its job |
| Broker | As in ADR 0049. It passes on what it was given. An ordinary component is one that is no broker. |
| Group | A job that the supervisor makes for the jobs of others, such as all sessions |
| Generation | One installed version of the system, with its kernel, programs, and manifest |

## Source and compiled form

The source is TOML. Compositions, such as Base without Linux and Base with Linux, are
separate files that can include the same parts. An included file adds entries. It never
changes one, so each component is described in one place.

```toml
include = ["core.toml"]
brokers = ["loader", "device-manager"]
machine_memory = "256M"
programs = ["ls", "cat"]

[group.sessions]
memory = "64M"
takes_rest = true

[service.network]
program = "netd"
provides = { network = 28, network-config = 4 }
uses = ["log", "audit", "drivers",
  { name = "settings", directory = "/data/settings/network", access = "write" }]
restart = "on-failure"
memory = "2M"
client_room = "24K"
```

The host tool checks the source and writes the compiled form into the boot bundle. The
supervisor reads only that. The form is private to one image. It carries a format
number, and the supervisor refuses any other. It has a fixed limit for each table, and
its decoder refuses unknown values, truncation, and leftover bytes. If the supervisor
refuses it, it exits, which is a system failure under ADR 0052.

| Limit of the tool | Value |
| --- | --- |
| Components, programs | 256, 256 |
| Groups | 8 |
| Endpoints that one component provides | 8 |
| Grants of one component | 32 |
| Length of a name | 1 to 32 characters from `a` to `z`, `0` to `9`, and `-`. For a group 28, so that its grant `job:<group>` fits. |

These limits, the defaults below, and all amounts of memory and time can change with
measurements.

## Fields

The tool refuses an unknown field, a value outside its range, and a field given twice. A
field without a value in the last column is required.

### The composition

| Field | Meaning | Default |
| --- | --- | --- |
| `include` | Further files. A file is read once, and a file that includes itself is refused. | None |
| `brokers` | The components that may pass on their grants | None |
| `machine_memory` | The smallest memory that the system runs with | |
| `console` | The component that is the emergency console. It starts only when it is needed. | None |
| `programs` | Programs that are only packed into the bundle | None |
| `group.<name>` | `memory`, `takes_rest`, and the limits and policies of the next table | |

Only the main file can hold `brokers`, `console`, and `machine_memory`. So a part that
somebody else wrote cannot make itself a broker.

### A component

| Field | Meaning | Read by | Default |
| --- | --- | --- | --- |
| `program` | A file in the bundle | Tool, supervisor | |
| `provides` | Endpoint names, each with the number of connections it takes at a time | Tool, supervisor, the service | None |
| `client_room` | Memory for each connection | Tool, job limit | 0 |
| `uses` | Grants, see below | Tool, supervisor | None |
| `restart` | `never`, `on-failure`, or `always` | Supervisor | `on-failure` |
| `essential` | If it cannot run, the emergency console opens | Supervisor | `false` |
| `ready_within` | Seconds until it must be ready, 1 to 600 | Supervisor | 10 |
| `memory` | Its own memory, including its program | Job limit | |
| `pinned` | Memory that devices can reach | Job limit | 0 |
| `entries` | Entries that a broker can keep with the supervisor, see ADR 0052 | Tool, supervisor | 0 |
| `cpu_weight`, `class`, `latency_share` | As in ADR 0048 | Job limit | 100, `fair`, 0 |
| `executable_memory`, `foreign_execution` | The policy bits 0 and 1 of ADR 0048 | Job policy | `false` |
| `settings_format` | The newest format of its settings | System generations work | 0, no settings |

A driver has an entry `driver.<name>` with the same fields and a `match` list. The
device manager reads these entries from the bundle and starts one instance for each
device that fits. Its own record defines `match`.

No entry names a version of a protocol. One build makes both sides, and HELLO checks.

### Grants

An entry of `uses` is an endpoint name, one of the objects below, or a directory. It can
be written as a table to add options.

| Option | Meaning |
| --- | --- |
| `pass_on = true` | The handle has `TRANSFER` and `DUPLICATE`. Only for brokers. |
| `late = true` | The component gets ready without it and asks for it later. It does not count for the start order. |
| `name`, `directory`, `access` | A directory, `read` or `write`. The component asks for it by `name`, which is used once in its entry. |

| Object | What it is | Who can get it |
| --- | --- | --- |
| `console` | Output on the serial line | Any component |
| `serial` | Input from the serial line, a handle that the kernel gives at boot | One component |
| `bundle` | The programs, as read-only memory | Any component |
| `kernel-log` | The kernel's log queue, see ADR 0053 | One component |
| `kernel-audit`, `audit-store` | The kernel's audit queue, and the memory that outlives the audit service | The audit service only |
| `devices` | The right to assign devices | One component |
| `clock` | The right to set the clock | One component |
| `job:<group>` | The job of a group, with `WRITE` only | One broker |

The list is closed, and a later record can extend it. Until the network driver leaves
the kernel, `network-device` is on it too, for one component. No name stands for the
root job, or for the job of the component itself.

The supervisor hands out every grant through the service directory, with the same rights
at the start and after a restart of the provider. For a directory the component makes a
channel and sends one end with its request. The supervisor adds the guard of the
component and passes the end to the namespace service, with the path and the access of
the manifest. The namespace service adds no guard, and makes a settings directory that
is missing.

## Guards

| Component | Guard on its grants | Guard on its connect endpoints, as clients get them | `TRANSFER` on its grants |
| --- | --- | --- | --- |
| Ordinary component, driver | The domain of its instance | The same | Never |
| Broker | None | None | Only with `pass_on` |
| Session, environment | The domain of the session or environment. Its manager adds it to **every** grant. | The same | As that manager's record says |

- **The guard on the connect endpoint does the work.** A component makes its connect
  channels itself, and its starter puts the guard on every copy that it hands out. By
  ADR 0049 each channel end that a client sends through such a copy gets the guard, and
  so does everything that the service sends through that end. A restart takes all of it
  back.
- **The client makes every channel between itself and a service**, also for a file or a
  confined directory. It sends one end and pays for both queues. Memory that it lends
  keeps the guards of the buffer and of the end that it is sent through, and a driver
  cannot pin it if one of them is foreign to its device. So both must be free of guards,
  and each service that passes the buffer on lends it again.
- **An ordinary component does not pass on its grants.** What a client hands to it for
  another client ends with it too. If that has to live longer, the component must be a
  broker.
- **Everybody gets the domain made for it**, with `WRITE` only. The supervisor gives it
  to a component at the start, and a manager to the first program of a session or
  environment. A smaller scope made below that domain costs no further guard. Any other
  scope costs one.

**The longest planned path has four guards, which is what the kernel allows.** A session
opens a file and hands it to an environment through an ordinary component. The guards
are the filesystem service, the session, that component, and the environment. Clients
can build longer paths. If the handle and the sending endpoint have more than four
together, the send returns `Unsupported`. If the receiving end adds the fifth, the
handle arrives dead.

### Brokers

| Broker | Grants with `pass_on` | What outlives it |
| --- | --- | --- |
| Process loader | None. Its clients give it the job and the program. | Processes and their mappings |
| Device manager | The endpoints that its drivers use | Drivers, with their domains and devices |
| Namespace service | None. It opens files over its own connections. | Open files |
| Session manager | The endpoints that a session can have | Sessions |
| Environment manager | The endpoints that an environment can have | Environments |

Memory that a broker makes for a client gets the guard of the broker's domain.

A connection that a broker opens has `TRANSFER` at first. The broker removes it with
`handle_replace` at once. The tool cannot check these two rules, so each broker has a
test for both.

## Jobs and memory

```text
root, with the supervisor
  core            audit, the event log, and the brokers
    one job for each
  other           one limit for everything else
    components    one job for each
    drivers       one job for each driver
    sessions      one job for each session
    environments  one job for each environment
```

A session is on level 4 and has four more levels. The groups `core`, `other`, and
`components` need no entry. The tool computes the limits from the bottom up, so that
they fit at every level.

| Limit | Value |
| --- | --- |
| A component | `memory`, `client_room` for each connection that it provides, and for a broker a fixed room for each of its `entries` |
| Room for earlier instances | 64 KiB, and for a broker also the room for its `entries` once more. Until domains exist, a quarter for all. |
| `core`, `components` | The sum of their components with the room for earlier instances, and the job objects of these components |
| Another group | Its `memory`. The one with `takes_rest` gets what is left at boot, and at least its `memory`. |
| `other` | All usable memory without `core` and the part of the supervisor |
| The supervisor | Its program, its tables, the objects for groups, and the domain and two channels that it makes for each component |

`client_room` covers what one connection can cost the service: the replies, the handle
slots, and the state. The room for an entry covers its domain, its control channel, and
its directory channel. The author sets the amounts by hand, and a test with all
connections in use checks them. The service refuses a HELLO above the number for that
endpoint with outcome 4.

If the machine has less memory than `machine_memory`, the supervisor starts only what
the emergency console needs, and the console shows both numbers.

**Policies.** A group gets a policy bit only if a member or its own entry asks for it.
ADR 0053 adds two bits, which the tool derives once the audit work is done. No component
gets `ADMIN` on its own job or on its group.

**The Linux service** makes its fault port itself, because the receiver cannot leave its
process. It sends a copy with `WRITE` to its starter. Its job needs `foreign_execution`.
So the job of an environment is always in the group `environments`. If it ends with a
session, its domain lies below that of the session, and its manager kills the job.

## What the host tool refuses

| Mistake | Named in the error |
| --- | --- |
| A cycle of `uses` entries, also of `late` ones, except those of the audit service. The orderly stop needs an order too. | Every component of the cycle |
| A grant that no component provides, or that two provide | The name, and the components |
| `pass_on` or `entries` in a component that is not in `brokers`, or a grant of a driver that the device manager cannot pass on | The component |
| An object that only one component can get, granted twice | Both components |
| A program that is not in the build, or without a kernel version note | The program |
| Limits that do not fit into `machine_memory`, or latency shares above that of the root | The sum and the limit |
| A name, a number, or a table outside its range, an unknown field, or a name used twice in one entry | The file and the line |
| `provides` without `client_room`, or `essential` with `restart = "never"` | The component |

The tool reports every mistake it finds, exits with a nonzero status, and writes no
image. Components whose providers are ready start at the same time, in the order of
their names. `late` is needed because audit starts before the storage that it writes to.

**Native packages** that a user installs later are not part of the manifest. Their
grants are requests that a policy narrows or refuses, and the package record defines the
form.

## Settings

**The service that uses a setting owns it.** It checks a value, stores it, and applies
it. The generation holds only defaults.

| Setting | Owner | Authority to change it | Record |
| --- | --- | --- | --- |
| Addresses, name servers, DHCP | Network service | Endpoint `network-config` | Audit |
| Firewall rules | Network service | Endpoint `firewall` | Audit |
| Accounts, credentials, who may ask for elevation | Identity service | Endpoint `accounts` | Audit |
| Strict audit mode | Audit service | Endpoint `audit-admin` | Audit |
| Time zone of the system | Time service | Endpoint `time-config` | Event log |
| Keyboard layout of the console and the login | Input service | Endpoint `input-config` | Event log |
| Display mode and scale of the login | Display service | Endpoint `display-config` | Event log |
| Layout, time zone, contrast, and text size of one user | That user's session | The session itself | None |

- **Authorization.** The endpoint for a change is separate from the one for ordinary
  use. An administrator gets it by elevation, for one action.
- **Where.** Each owner has its own directory on the data volume, by a grant that is not
  `late`. The console can reach it. The audit service is the one exception to this and
  to the last point, see [ADR 0053](0053-event-log-and-audit.md#when-the-store-is-full).
- **A change**, one at a time: reserve the record if it goes to audit, write a new file,
  sync it, apply the value, rename the file, **sync the directory**, and answer. Until
  the rename the old file counts. If a step fails, it goes back to the old value and
  file. It answers that nothing changed only if it knows that both are back, otherwise
  with an outcome from 129 up.
- **At its start** the service removes a new file that was never renamed. Without a file
  it uses the defaults.
- **A damaged file**, or one in an unknown format, stops the start with a reason. The
  emergency console can put the file aside, and the service then starts with the
  defaults.

### Rollback

**A rollback of the system leaves the settings alone.** A password that was changed
after the update stays changed, and so does a firewall rule. The console or the recovery
system puts a setting aside that keeps the system from working.

The older generation must be able to read the file. So a component reads its newest
format and the one before, and **writes the newest format that every generation which
can still start is able to read**. This is the limit.

- The boot state holds the limit for each component. It counts the generation on trial,
  the last good one, and those that a user can choose, but not one that lacks the
  component. The supervisor passes the limit on. Without a boot state it is the
  component's own format.
- An option that this format cannot express is refused with a reason until the older
  generation is removed.
- When an old generation is removed, the boot state is changed first, and the new limit
  holds from the next boot. At that start an owner writes its file in the new format
  before it is ready. Audit does it after its directory has arrived.
- The boot state also keeps the limit of this boot and the highest one that it ever gave
  out. The update service refuses a generation that cannot read both formats, and starts
  no update before every owner has shown in this boot that its file is stored in a
  format that the next generation reads. Being ready shows it, but not for audit. For
  audit the update waits for a message that the new file is on the disk.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Units that name an order between them, as in [systemd](https://man7.org/linux/man-pages/man5/systemd.unit.5.html) | Order and access would be stated twice and could disagree. Here the grant is the dependency. |
| Start on the first request, as [launchd](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html) recommends | It shows a missing grant only at the first use, and somebody has to hold the requests. |
| One file for each component and a parent that offers grants to its children, as in [Fuchsia](https://fuchsia.dev/reference/cml) | It fits nested parts from many authors. Axiom has one flat list. |

## Changes to other documents

- [Axiom design](../DESIGN.md), sections 12 and 18.
- ADR 0043: the client makes the channel of each resource. ADR 0048: the open decision
  on the room of each service. ADR 0049: the one on guards, and the client as the maker
  of channels.
- [Architecture](../ARCHITECTURE.md), "Source layout": the host tool, which replaces the
  packer of the boot archive, and one directory for each new protocol.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| `match`, and how clients find a driver's endpoints | Device manager record | Before that work |
| How the connections of one endpoint are shared among sessions | The record of each service | Before the first login |
| The message with which audit reports the format of its stored file | System generations record | Before that work |
| Components from the system volume instead of the bundle | System generations record | Before the installer writes a disk |
| Which environments end with a session, and which belong to an account. The choice is made when one is created. | Environment manager record | Before that work |
| Endpoints that a session and an environment can have | Accounts record, environment manager record | Before each work |

[ADR 0063](0063-delegated-process-control.md#the-start-record) has settled what a
program finds at its start. The first three handles have the roles 1 to 3 there.

## Invariants, tests, and evidence

New [invariants](../invariants.md) come with the supervisor work. A component holds only
what its entry names. Only a component in `brokers` holds a grant with `TRANSFER`. The
limits below each job fit into it.

Each row of the table of mistakes gets a host test with a small manifest. This table has
the others.

| Test | Shows |
| --- | --- |
| Two hosts build the same source | The images are identical |
| Damaged compiled forms, cut at every byte and with one changed value at a time | The decoder refuses them and never panics |
| A component asks for each grant at its start and after a restart of the provider | Kind and rights are the same, and equal to what the tool printed |
| A broker tries to send a grant without `pass_on`, and an ordinary component any grant | `AccessDenied` |
| A service or driver that never calls `handle_replace` gives out memory, also over a second channel, and is restarted ten times. The clients keep everything. | All of it is dead for them, lent buffers are not, and the use of the group returns to the start |
| A client lends memory through an open file, and a driver pins it | It works, and the buffer stays with the driver after a logout |
| A file is opened through a confined directory, and the namespace service is restarted | The file still works |
| Clients fill the queues of a service on every connection of one endpoint, while another component uses up all of `other` | The service still answers an old client, and a new one on its other endpoint |
| The longest path above, and one more ordinary component in it | Four guards, and one of the two results above |
| Power is cut, or the disk reports an error, at each step of a change of settings, also of one that cannot be applied | The old or the new value. After the answer 0 always the new one. "Nothing changed" only if it is known. |
| A trial generation changes a setting, asks for one that the old format lacks, and fails its trial | The first is there afterward. The second was refused with its reason. |
| Three generations in a row, each with a newer format, and no setting is changed. The third also comes in the boot in which the first was removed. | Each update succeeds after a boot, and the early one is refused |

Nothing here has been built or run.
