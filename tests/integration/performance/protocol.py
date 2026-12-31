"""Versioned serial frames, statistics and paired-run decisions."""

from dataclasses import dataclass
from enum import Enum, IntEnum

VERSION = 1
PREFIX = b"AXIOM_PERF"
MAX_SERIAL = 8 * 1024 * 1024
P99_MIN_SAMPLES = 4096


class ProtocolError(ValueError):
    pass


@dataclass(frozen=True)
class Series:
    name: str
    cpu: int
    count: int


DEMO = (Series("demo", 0, 4),)


def demonstration(guest, cpus):
    rows = [f"{VERSION} boot {guest} {cpus}", "series demo 0 4"]
    rows.extend(f"sample {index} {value}" for index, value in enumerate((7, 11, 9, 8)))
    rows.append("end")
    return b"".join(PREFIX + b" " + row.encode("ascii") + b"\n" for row in rows)


def serial_frames(serial):
    if len(serial) > MAX_SERIAL:
        raise ProtocolError("serial output exceeded its limit")
    for line in serial.splitlines(keepends=True):
        if line.startswith(PREFIX):
            yield line.replace(b"\r\n", b"\n")


def parse(serial, guest, cpus, expected):
    """Read exactly the requested series from a complete serial transcript."""
    frames = iter(serial_frames(serial))

    def expect(row):
        actual = next(frames, None)
        if actual != PREFIX + b" " + row.encode("ascii") + b"\n":
            raise ProtocolError(f"expected {row}")

    expect(f"{VERSION} boot {guest} {cpus}")
    result = {}
    for series in expected:
        expect(f"series {series.name} {series.cpu} {series.count}")
        ticks = []
        for sequence in range(series.count):
            start = PREFIX + f" sample {sequence} ".encode("ascii")
            line = next(frames, b"")
            value = line[len(start):-1]
            if (not line.startswith(start) or not line.endswith(b"\n")
                    or len(value) > 20 or not value.isdigit()
                    or (len(value) > 1 and value.startswith(b"0"))
                    or int(value) >= 2**64):
                raise ProtocolError(f"{series.name} cpu {series.cpu}: invalid sample {sequence}")
            ticks.append(int(value))
        result[(series.name, series.cpu)] = ticks
    expect("end")
    if next(frames, None) is not None:
        raise ProtocolError("frame after terminal marker")
    return result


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
        else:
            valid += 1
            passes += attempt == Pair.PASS
            if valid == 3 and passes != 2:
                outcome = Result.PASS if passes == 3 else Result.MISS
            if valid > 3 and (attempt == Pair.MISS or valid == 6):
                outcome = Result.PASS if passes == 5 else Result.MISS
    return Topology(outcome, valid >= 3, ORDER[valid] if outcome is None else None)


def gate_decision(one, four, host_available=True):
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
