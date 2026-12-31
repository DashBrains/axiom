# Linux reference fixtures

Run `tools/ci.sh linux-reference` on x86-64 Ubuntu 24.04 with Python
3.10 or newer, Rust from the repository pin and root or passwordless
`sudo` for chroot and `mknod`. The runner stages a fresh tree for
each case, gives the child a real null device as fd 0 and sends fd 1 and fd 2 to
separate bounded regular files. The recipes set cwd, argv, environment
and umask. Cases run as uid and gid 0 with no supplementary groups.
Each case has five seconds. The host captures exit status and exact
bytes. The chroot runs only the pinned applets and locally built
probes. A chroot alone does not isolate a hostile root process.

The target runs the owned probes before fetching BusyBox. Fetch uses
anonymous HTTPS and the three sizes and SHA-256 digests in
[`busybox.lock.json`](busybox.lock.json). It checks the cache on every
use. The fetch has at most five 12-second attempts. It pauses for 2, 4,
8 and 16 seconds on transport errors, HTTP 408 and 429, or HTTP 5xx.
An unavailable fixture produces exit 3 and a size or digest mismatch
produces exit 4. HTTP 404 fails the fetch immediately with exit 3.
On macOS the runner needs `qemu-system-x86_64` and `bsdtar`. The Alpine
virt 3.23.8 x86-64 ISO uses up to three 120-second attempts, with pauses
of one and two seconds.
The runner pins the boot image. Each QEMU guest installs the current
Python package from the live Alpine 3.23 repository. The guest runs
each recipe in a chroot and returns frames over serial. Its traffic
to fetch the harness and executable stays on a temporary loopback
HTTP socket. The runner exits 5 with an incomplete comparison when
the Linux leg is absent. The runner requires a real x86-64 Linux
kernel for ABI evidence. An amd64 container on Apple silicon can
check the harness and output while its kernel still runs on ARM.

The Bash entry point invokes Python for TLS, JSON, gzip, tar, chroot
and byte comparison. This keeps the runner within the standard
library. The archive never becomes an on-disk tree. The verified
executable lives in the private `linux-reference` cache and the
chroot lives in temporary scratch under `tmp`. Both use `RUNNER_TEMP`
in CI and `target` locally. Only the private test disk carries the
executable into QEMU. Keep the executable and disk out of shared
caches, release images and uploaded artifacts.
BusyBox is GPL-2.0-only. See the
[BusyBox license](https://busybox.net/license.html) and
[GPL version 2](https://www.gnu.org/licenses/old-licenses/gpl-2.0.html)
for distribution terms.

`build-probe.sh` builds owned freestanding x86-64 Linux ELF binaries
with the pinned Rust compiler and its existing `x86_64-unknown-none`
target. `build-probe.sh lint` checks the same source with Clippy. The
first probe writes `axiom probe\n` to stdout and exits with status
37 through a raw Linux syscall. Its source is MPL-2.0, and the binary
links Rust target support from the pinned toolchain. A distributor
of the probe must provide MPL-covered source and the notices for
linked Rust components. The owned probes link no libc or external
crate. The startup probe is a static PIE without runtime relocations.
Its frames cover entry `rdx`, input vector order, auxv entries, FS base
installation and clearing, and an exit argument of `0x1234a5`, which
yields status 165. The I/O probe reports raw return values and payloads
for file and memory operations. It selects a group from the recipe so
each group starts with a fresh process.
Install `x86_64-unknown-linux-musl` in a probe job when a
probe needs musl startup or libc. The pinned target archive was
41,054,420 bytes compressed and 237,019,648 bytes as a tar stream.
The download took 4.74 seconds on the development host.

## Recipe version 1

Each recipe is at most 8,192 bytes. It starts with
`linux-fixture-v1\n`, then uses LF-terminated records with TAB
separators. Fields contain printable ASCII. Blank lines and comments
are invalid. Records can be interleaved, with parents before their
children and cases in execution order. The `cwd` record may precede
its directory, which must exist after all records are read. The
root directory is implicit and its mode is 0755. Linux and Axiom must each
start every case with a fresh copy of the declared tree.

| Record fields | Meaning |
| --- | --- |
| `cwd PATH` | One declared directory for the working directory. |
| `umask OCTAL` | One three-digit umask. |
| `env NAME=VALUE` | Up to 16 unique keys with at most 32 uppercase ASCII letters, digits or underscores. Keys start with a letter or underscore. Values may be empty and are at most 128 bytes. |
| `dir MODE PATH` | A directory. |
| `file MODE PATH HEX` | Four fields, with up to 1,024 literal file bytes in lowercase hex. For an empty file, keep the final TAB and leave the fourth field empty. |
| `exe MODE PATH` | The one executable, supplied separately. This path is also argv[0]. |
| `null MODE PATH` | The one null device, Linux character major 1, minor 3. It also supplies stdin. |
| `case ID [ARG ...]` | One to 16 unique cases, in execution order. Each has up to eight additional arguments of at most 128 bytes each. A TAB with an empty field adds an empty argument. |

A mode is a zero and three octal digits. Paths are absolute and at
most 128 bytes. Components use ASCII letters, digits, dot, hyphen
and underscore. Empty components, trailing slashes, `.` and `..`
are invalid. The tree has at most 32 entries and no duplicate
paths. Case IDs match `[a-z][a-z0-9-]{0,31}`.

## Axiom cases

Run `tools/test-serial.sh linux-applets linux-startup linux-probe linux-io`
to compare all four suites. The runner attaches the suite's recipe and
executable on a private read-only FAT32 disk. Each case uses a fresh
guest and builds its file metadata from the recipe. The kernel checks
that resources return to the baseline after each guest. The runner
checks the exact frame lines in recipe order and keeps the frame
vectors on the host. The owned probes run without fetching BusyBox.

Compare an extracted Axiom I/O stream with the following command.

```sh
python3 -B tests/compatibility/linux/reference.py compare io --axiom \
    tests/compatibility/linux/io.expected.frames axiom.frames
```

The [I/O frames](io.expected.frames) come from real x86-64 Linux on
Alpine under QEMU. Omit `--axiom` when comparing a Linux run. That switch
applies [the listed profile differences](io.axiom.tsv) to the comparison
in memory. Each row names a case and gives one exact Linux stdout line
and its exact Axiom equivalent, separated by tabs. A stale or duplicate
row fails, and stderr and terminal bytes must still match. See the
[behavior matrix](behavior.md#io-and-memory-probes) for the rationale.

## Frame version 1

Each line has this exact form, including a final LF and no trailing
spaces.

```text
LINUX_FRAME case=<id> stream=<out|err|result> seq=<n> hex=<bytes>
```

Each case starts at sequence 0 and advances by one across all
streams. Use canonical decimal sequence numbers and lowercase hex.
Each output frame contains 1 through 128 bytes. Empty streams emit
no output frames. The full stream has a 4 MiB encoded limit, with
up to 16 KiB of decoded stdout and 16 KiB of decoded stderr per case.
Cases appear contiguously and in recipe order. The last frame for
each case is its one result frame.

| Tag | Remaining result bytes |
| --- | --- |
| 0 | An unsigned 8-bit Linux exit status. |
| 1 | An unsigned 8-bit Linux signal, a signed 32-bit Linux `si_code`, and an unsigned 64-bit fault address. The producer records the observed address. |
| 2 | An unsigned 16-bit transport failure code. |

Multibyte fields are little-endian. The Linux runner uses `ptrace` for
`io-fault` to read `siginfo` and confirm that the signal ends the child.
Axiom encodes the matching native diagnosis after the service observes
the reported guest fault. Other cases require ordinary exits. A tag 2
always fails the comparison. The standalone Linux comparison allows
different output chunk boundaries and relative order between streams.
The Axiom I/O comparison also requires canonical chunk boundaries.

The harness writes current frames to `target/linux-probes`. To compare
an Axiom frame stream later, run:

```sh
python3 -B tests/compatibility/linux/reference.py compare applets \
  target/linux-probes/applets.frames path/to/axiom.frames
```

This command accepts frame lines only. A caller collecting console
logs supplies the frame lines in their original order.
