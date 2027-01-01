"""Versioned serial frames, statistics and paired-run decisions."""

from dataclasses import dataclass
from enum import Enum, IntEnum
import re

VERSION = 2
PREFIX = b"AXIOM_PERF"
MAX_SERIAL = 8 * 1024 * 1024
P99_MIN_SAMPLES = 4096
GUESTS = ("linux", "axiom")
SHAPES = (1, 4)
FATAL = re.compile(rb"kernel panic|\boops:|\bbug:", re.IGNORECASE)


class ProtocolError(ValueError):
    pass


@dataclass(frozen=True)
class Series:
    name: str
    cpu: int
    count: int
    tagged: bool = False


@dataclass(frozen=True)
class Case:
    name: str
    series: tuple[Series, ...]
    counters: tuple[tuple[str, int], ...] = ()
    active_cpus: tuple[int, ...] = (0,)


@dataclass(frozen=True)
class Clock:
    invariant_tsc: bool
    rdtscp: bool
    serializing_lfence: bool
    before: tuple[tuple[int, int], ...]
    after: tuple[tuple[int, int], ...]


@dataclass(frozen=True)
class CaseData:
    ticks: dict[tuple[str, int], list[int]]
    counters: dict[tuple[str, int], int]
    waiter_ran: dict[tuple[str, int], list[int]]


@dataclass(frozen=True)
class Boot:
    cases: dict[str, CaseData]
    clock: Clock | None
    tail: bytes


def cases_for(guest, cpus, *, wait_sets=True):
    check_guest(guest, cpus)
    counters = (("untimed-exchanges", 0),)
    if guest == "axiom" and cpus == 4:
        counters += (("inactive-nudges", 0),)
    inactive = (("inactive-nudges", 0),) if guest == "axiom" else ()
    switch_counters = tuple((name, cpu) for cpu in range(cpus) for name in (
        "initiator-switches", "responder-switches", "request-zero-wakes", "reply-zero-wakes",
    )) + inactive
    wake_counters = (("attempts", 0), ("zero-wakes", 0), ("waiter-acks", 0),
                     ("waiter-ran", 0)) + inactive
    memory = (
        Case("shared-memory", (Series("shared-memory-4", 1, 512),), (("bytes-per-sample", 1),), (1, 2))
        if cpus == 4 else
        Case("map-unmap", tuple(Series(f"{op}-{pages}-1", 0, 4096)
                                for pages in (1, 512) for op in ("map", "unmap")))
    )
    uid_counters = (("uid-returns", 0),)
    if guest == "axiom":
        uid_counters += (("service-answers", 0),)
    faults = (
        Case("page-fault", (Series("page-fault-1", 0, 4096),), (("verified-faults", 0),)),
        Case("forwarded-getuid", (Series("forwarded-getuid-1", 0, 4096),), uid_counters),
    ) if cpus == 1 else ()
    mixed = tuple(
        Case(f"{prefix}-{pairs}p", (Series(f"{prefix}-{pairs}p-4", 0, 256),),
             (("overlap-blocks", 0),) + tuple(
                 (counter, cpu) for cpu in range(pairs) for counter in ("rpcs", "memory-cycles")
             ) + inactive, tuple(range(pairs)))
        for prefix in mixed_prefixes(guest, wait_sets=wait_sets) for pairs in (1, 4)
    ) if cpus == 4 else ()
    return (
        Case("empty-call", (Series(f"empty-call-{cpus}", 0, 4096),)),
        Case("message-round-trip", (Series(f"message-round-trip-{cpus}", 0, 4096),), counters),
        Case("switch", tuple(Series(f"switch-{cpus}", cpu, 4096) for cpu in range(cpus)),
             switch_counters, tuple(range(cpus))),
        Case("futex-wake", (Series(f"futex-wake-{cpus}", 0, 4096, tagged=True),), wake_counters),
        memory,
        *faults,
        *mixed,
    )


def mixed_prefixes(guest, *, wait_sets):
    if guest == "axiom" and wait_sets:
        return ("lock-contention", "wait-set-global", "wait-set-local")
    return ("lock-contention",)


def has_wait_sets(serial):
    return b"\nAXIOM_PERF case wait-set-global-1p" in serial


def check_guest(guest, cpus):
    if guest not in GUESTS or type(cpus) is not int or cpus not in SHAPES:
        raise ValueError("unknown guest or CPU topology")


def check_cases(expected, cpus):
    def name_ok(name):
        return re.fullmatch(r"[a-z][a-z0-9-]{0,31}", name) is not None

    if not expected or len(set(case.name for case in expected)) != len(expected):
        raise ValueError("expected distinct, nonempty cases")
    seen_series = set()
    for case in expected:
        if not name_ok(case.name) or not case.series:
            raise ValueError("invalid case name or empty case")
        series = tuple((item.name, item.cpu) for item in case.series)
        for keys in (series, case.counters):
            if len(set(keys)) != len(keys):
                raise ValueError(f"{case.name}: duplicate series or counter")
            for name, cpu in keys:
                if not name_ok(name) or type(cpu) is not int or not 0 <= cpu < cpus:
                    raise ValueError(f"{case.name}: invalid name or CPU")
        if seen_series.intersection(series):
            raise ValueError(f"{case.name}: duplicate series across cases")
        seen_series.update(series)
        if any(type(item.count) is not int or item.count <= 0 for item in case.series):
            raise ValueError(f"{case.name}: invalid sample count")


def integers(fields, limits):
    if len(fields) != len(limits):
        raise ProtocolError("wrong number of numeric fields")
    values = []
    for field, limit in zip(fields, limits):
        if (not field.isdigit() or len(field) > 20
                or (len(field) > 1 and field.startswith(b"0")) or int(field) >= limit):
            raise ProtocolError("expected a canonical unsigned integer")
        values.append(int(field))
    return values


def parse(serial, guest, cpus, expected, *, clock=False, ready=False):
    """Read the exact ordered cases and clock records expected for one boot."""
    check_guest(guest, cpus)
    check_cases(expected, cpus)
    if type(clock) is not bool:
        raise ValueError("clock availability must be a boolean")
    if len(serial) > MAX_SERIAL:
        raise ProtocolError("serial output exceeded its limit")
    if FATAL.search(serial):
        raise ProtocolError("guest reported a panic, oops or BUG")
    if b"\rAXIOM_PERF" in serial:
        raise ProtocolError("frame after a bare carriage return")

    frames = iter(re.finditer(rb"^AXIOM_PERF[^\n]*(?:\n|$)", serial, re.MULTILINE))

    context = ""

    def expect(row, *limits):
        frame = next(frames, None)
        line = frame[0] if frame else b""
        if line.endswith(b"\r\n"):
            line = line[:-2] + b"\n"
        prefix = PREFIX + b" " + row.encode("ascii")
        if not limits and line == prefix + b"\n":
            return frame.end()
        if limits and line.startswith(prefix + b" ") and line.endswith(b"\n"):
            try:
                return integers(line[len(prefix) + 1:-1].split(b" "), limits)
            except ProtocolError as error:
                raise ProtocolError(f"{context}{row}: {error}") from error
        raise ProtocolError(f"{context}expected {row}")

    def stamps(phase):
        return tuple(tuple(expect(f"stamp {phase} {index}", 2**64, 2**32)) for index in range(2))

    expect(f"{VERSION} boot {guest} {cpus}")
    if clock:
        flags = expect("clock", 2, 2, 2)
        before = stamps("before")
    cases = {}
    for case in expected:
        context = f"{case.name}: "
        if not (ready and case.name == "stamp-cost"):
            expect(f"case {case.name}")
            expect(f"case-end {case.name}")
        ticks, waiter_ran = {}, {}
        for series in case.series:
            expect(f"series {series.name} {series.cpu} {series.count}")
            key = (series.name, series.cpu)
            if series.tagged:
                samples = [expect(f"sample {seq}", 2**64, 2) for seq in range(series.count)]
                ticks[key] = [value for value, _ in samples]
                waiter_ran[key] = [tag for _, tag in samples]
            else:
                ticks[key] = [expect(f"sample {seq}", 2**64)[0] for seq in range(series.count)]
        counters = {(name, cpu): expect(f"count {name} {cpu}", 2**64)[0]
                    for name, cpu in case.counters}
        cases[case.name] = CaseData(ticks, counters, waiter_ran)
    context = ""
    if ready:
        expect("ready after")
    calibration = Clock(*map(bool, flags), before, stamps("after")) if clock else None
    end = expect("end")
    if next(frames, None) is not None:
        raise ProtocolError("frame after terminal marker")
    return Boot(cases, calibration, bytes(serial[end:]))


def summarize(values):
    ordered = sorted(values)
    if not ordered:
        raise ValueError("a series needs at least one sample")

    def percentile(percent):
        return ordered[(len(ordered) * percent + 99) // 100 - 1]

    p25, p75 = percentile(25), percentile(75)
    return {"count": len(ordered), "p25": p25, "p50": percentile(50),
            "p75": p75, "p99": percentile(99), "iqr": p75 - p25}


def p99_budget_met(values, ceiling):
    if not values:
        raise ValueError("a series needs at least one sample")
    return len(values) < P99_MIN_SAMPLES or summarize(values)["p99"] <= ceiling


class Pair(Enum):
    PASS = "pass"
    MISS = "budget miss"
    INVALID = "invalid host measurements"
    WORKLOAD_ERROR = "workload failure"


class Result(IntEnum):
    PASS = 0
    MISS = 1
    UNQUALIFIED = 3
    FAILURE = 4


LINUX_FIRST = ("linux", "axiom")
AXIOM_FIRST = ("axiom", "linux")
ORDER = (LINUX_FIRST, AXIOM_FIRST, LINUX_FIRST, AXIOM_FIRST, LINUX_FIRST, AXIOM_FIRST)


@dataclass(frozen=True)
class Topology:
    result: Result | None
    initial_complete: bool
    next_order: tuple[str, str] | None = None


def topology_decision(attempts):
    """Invalid attempts repeat their position. Two replacements cover both rounds."""
    valid = passes = invalid = 0
    outcome = None
    for attempt in attempts:
        if outcome is not None:
            raise ValueError("attempt after topology decision")
        if attempt == Pair.WORKLOAD_ERROR:
            outcome = Result.FAILURE
        elif attempt == Pair.INVALID:
            invalid += 1
            if invalid > 2:
                outcome = Result.UNQUALIFIED
        elif attempt in (Pair.PASS, Pair.MISS):
            valid += 1
            passes += attempt == Pair.PASS
            if valid == 3 and passes != 2:
                outcome = Result.PASS if passes == 3 else Result.MISS
            if valid > 3 and (attempt == Pair.MISS or valid == 6):
                outcome = Result.PASS if passes == 5 else Result.MISS
        else:
            raise ValueError("unknown pair outcome")
    return Topology(outcome, valid >= 3, ORDER[valid] if outcome is None else None)


def gate_decision(one, four, host_available=True):
    if type(host_available) is not bool:
        raise ValueError("host availability must be a boolean")
    states = (topology_decision(one), topology_decision(four))
    results = tuple(state.result for state in states)
    if Result.FAILURE in results:
        return Result.FAILURE
    if not host_available or Result.UNQUALIFIED in results:
        return Result.UNQUALIFIED
    if all(state.initial_complete for state in states):
        if Result.MISS in results:
            return Result.MISS
        if all(result == Result.PASS for result in results):
            return Result.PASS
    return None
