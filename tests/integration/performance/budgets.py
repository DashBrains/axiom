"""Evaluate the stop budgets from paired, clock-converted summaries."""

from fractions import Fraction
from math import isfinite

from protocol import GUESTS, P99_MIN_SAMPLES, Pair, cases_for

MIN_OVERLAP = 244


def positive_duration(value):
    return (type(value) in (int, Fraction) or (type(value) is float and isfinite(value))) and value > 0


def evaluate_pair(summaries, cpus, *, host_valid):
    """Take percentiles in nanoseconds. Host qualification supplies host_valid."""
    if type(host_valid) is not bool or not isinstance(summaries, dict):
        return Pair.WORKLOAD_ERROR
    invalid = not host_valid
    for guest in GUESTS:
        data = summaries.get(guest)
        if not isinstance(data, dict):
            return Pair.WORKLOAD_ERROR
        for case in cases_for(guest, cpus, wait_sets=False):
            for series in case.series:
                row = data.get(f"{series.name}/{series.cpu}")
                if not isinstance(row, dict) or type(row.get("count")) is not int or row["count"] != series.count:
                    return Pair.WORKLOAD_ERROR
                median, tail = row.get("p50"), row.get("p99")
                if not positive_duration(median) or not positive_duration(tail) or median > tail:
                    return Pair.WORKLOAD_ERROR
        wake = data[f"futex-wake-{cpus}/0"].get("invalid")
        if type(wake) is not bool:
            return Pair.WORKLOAD_ERROR
        invalid |= cpus == 1 and wake
        if cpus == 4:
            overlap = data["lock-contention-4p-4/0"].get("overlap_blocks")
            if type(overlap) is not int or not 1 <= overlap <= 256:
                return Pair.WORKLOAD_ERROR
            invalid |= overlap < MIN_OVERLAP

    if invalid:
        return Pair.INVALID
    axiom, linux = (summaries[guest] for guest in ("axiom", "linux"))

    def capped(key, median, tail):
        row = axiom[key]
        return row["p50"] <= median and (row["count"] < P99_MIN_SAMPLES or row["p99"] <= tail)

    if cpus == 1:
        limits = (
            ("message-round-trip-1/0", 10_000, 40_000), ("switch-1/0", 10_000, 40_000),
            ("map-1-1/0", 8_000, 30_000), ("unmap-1-1/0", 8_000, 30_000),
            ("map-512-1/0", 80_000, 250_000), ("unmap-512-1/0", 60_000, 200_000),
            ("page-fault-1/0", 15_000, 60_000), ("futex-wake-1/0", 2_000, 8_000),
            ("forwarded-getuid-1/0", 15_000, 60_000),
        )
        message = "message-round-trip-1/0"
        passed = (all(capped(*row) for row in limits)
                  and axiom[message]["p50"] <= 2 * linux[message]["p50"])
    else:
        shared = "shared-memory-4/1"
        transfer = axiom[shared]["p50"]
        one = axiom["lock-contention-1p-4/0"]["p50"]
        four = axiom["lock-contention-4p-4/0"]["p50"]
        # Durations express the rate limits without rounding rates to integers.
        passed = (all(capped(f"switch-4/{cpu}", 20_000, 80_000) for cpu in (1, 2, 3))
                  and transfer <= 3_906_250 and 4 * transfer <= 5 * linux[shared]["p50"]
                  and one <= 2_560_000 and four <= 2_560_000 and 5 * four <= 16 * one)
    return Pair.PASS if passed else Pair.MISS
