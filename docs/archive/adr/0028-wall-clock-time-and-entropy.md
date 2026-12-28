# ADR 0028: Wall-clock time and entropy for user space

- Status: accepted (M24)
- Date: 2026-10-05

## Context

TLS (M25) needs two things the kernel did not offer:
- **the date,** to check certificate validity periods;
- **unpredictable bytes,** for the handshake.

User programs had only `ticks` (27): 100 per second since boot, following
emulated time under TCG. The network service seeded its DHCP transaction
IDs, DNS IDs and ports, and TCP initial sequence numbers from the MAC
address and the tick count, which an observer can predict.

Both facilities are platform mechanisms (port I/O, a CPU instruction), so
they belong in the kernel under `arch` (rule 8), behind narrow interfaces.
The plan asked for:
- a strict, host-tested clock decoder;
- an entropy source chosen and reviewed here;
- syscalls whose failure is explicit, never a silent fallback.

## Decision

### Time: the CMOS clock, read once at boot

- **Reading** (`arch::cmos`, ports 0x70 and 0x71, with interrupts off
  and NMIs left enabled):
  1. wait until no update is in progress (status A, bit 7);
  2. read the seconds, minutes, hours, day, month, year, century (0x32),
     and status B;
  3. wait again, and read them all again;
  4. keep the reading only if both agree.

  Waits are bounded (100,000 polls) and so are attempts (5 pairs):
  `Stuck` or `Unsettled` otherwise.
- **Decoding** (`kernel/cmos-rtc`, host-tested) is strict:
  - BCD or binary (status B, bit 2);
  - 24- or 12-hour (status B, bit 1, with the hour's bit 7 for PM);
  - every BCD digit at most 9;
  - a century register of at least 19 (QEMU and PC firmware keep it at
    0x32; a machine without one has no clock here);
  - a real calendar date and time from 1970 to 9999, checked by
    `abi::time::Civil::to_unix`.

  Nothing is adjusted or guessed.
- **Keeping time:** the kernel keeps the reading's Unix seconds and the
  tick it was taken at. Time is that reading plus whole elapsed seconds
  of ticks. The clock is not read again, so `time` never touches a port
  and never waits.
- **`time` (syscall 28)** returns those seconds, or `Unavailable` (new
  error 20) if the boot reading failed. `abi::time` defines the value:
  UTC, proleptic Gregorian, no leap seconds. `Civil` converts it both ways
  (H. Hinnant's day algorithms, tested over every day from 1970 to 2200).
- **Trust and accuracy:** the clock says what the machine says (under
  QEMU, the host's clock or `-rtc base=`). There is no NTP and no way to
  set it. Ticks follow emulated time under TCG and drift from the host
  under load (0 s measured over a test's few seconds), so long uptimes
  drift.

### Entropy: RDRAND

| | RDRAND | VirtIO RNG (`virtio-rng-pci`) |
|---|---|---|
| Kernel code | one instruction and a CPUID check, under `arch` | a third driver on `virtio-core`: a queue, DMA buffers, polling |
| Under QEMU | `-cpu qemu64,+rdrand`; TCG emulates it from the host's random numbers (QEMU 8.2 and 11.1 both support it) | a device attached per run |
| Real hardware | Intel CPUs since 2012, AMD since 2015 | virtual machines only |
| Trust | the CPU vendor's generator, unauditable | the host's `/dev/urandom` |

**Chosen: RDRAND.** It is the smaller mechanism (rule 10), needs no new
driver, and also exists on real hardware. Its trust is the CPU vendor's;
that is documented, not mitigated.
- **`arch::rdrand`:** `present` (CPUID leaf 1, ECX bit 30) and `attempt`
  (one RDRAND; `None` when the carry flag says nothing was ready).
- **`devices::entropy`:**
  - up to 10 attempts per 64-bit value (Intel's guidance), then `Failed`;
  - no pool, no mixing, no kernel CSPRNG, and no fallback;
  - test kernels can inject failed attempts, to show the bound.
- **`random` (syscall 29)** fills up to 256 bytes (`MAX_RANDOM`) of a
  writable user buffer. It checks, in order:
  1. the length (`InvalidArgument`);
  2. that a source exists (`Unavailable`, for every length);
  3. the user memory.

  It gathers the bytes on the ring-0 stack and copies them out only when
  all were filled, so it is all or nothing. A source that fails is
  `Busy`: try again later.
- **QEMU's CPU:** `qemu64` is QEMU's default model, so `-cpu
  qemu64,+rdrand` changes nothing but RDRAND. `run-qemu.sh` and every
  case use it, except the `clock` case's second boot (`-cpu qemu64`),
  which shows the absence.

### The network service seeds from `random`

`netd` takes 8 bytes from `random` at start to seed its generators, and
falls back to the MAC and the start tick only if that fails. A new
operation, `SEED` (8, protocol version 1, additive), reports which:
`Entropy` or `Predictable`. `net` prints it.

Between seeds, identifiers still come from the service's own generators
(xorshift for TCP, and DHCP's and DNS's). Those are not cryptographic, and
their outputs reveal their state.

### Tests

- **Host:**
  - `cmos-rtc` (7):
    - BCD, binary, and 12-hour readings;
    - every refusal by reason;
    - every value of every register;
    - a simulated chip that is updating, changes midway, never settles,
      or never finishes updating.
  - `abi` (3 new): `Civil` against known Unix times, every day from 1970
    to 2200, and impossible dates.
  - `net-protocol`: `SEED` and its reply.
- **`clock` (QEMU, two boots, with the NIC):** every session runs with
  `-rtc base=2024-02-29T12:00:00`, so dates are deterministic.
  - **Boot 1** (RDRAND, 11 checks):
    - `time` from ring 3, against the pinned time and a fresh CMOS
      reading;
    - `random`'s fills and refusals;
    - injected failures: 10 make the call `Busy`, 9 are retried;
    - `netd` reports `Entropy`.
  - **Boot 2** (no RDRAND, 7 checks): `Unavailable` for every length,
    and `netd` reports `Predictable`.
- **`userland`** runs `date`; **`ping`**'s `net` shows the identifiers'
  source.

## Consequences

- **What now exists:** UTC seconds and hardware random bytes for user
  programs, with explicit failures. M25 can check certificate dates and
  seed a TLS handshake.
- **Limits:**
  - the clock is read once and drifts with the ticks; a machine without
    a century register has none;
  - RDRAND's output is trusted as the CPU gives it, and real hardware
    without it has no source (a VirtIO RNG driver would be the next one);
  - `netd`'s identifiers are seeded, not drawn from `random` each time;
  - the failure path of RDRAND itself (as opposed to injected failures)
    is not exercised, because QEMU's never fails.
