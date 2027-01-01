"""Evaluate the stop budgets from paired, clock-converted summaries."""

from protocol import GUESTS, P99_MIN_SAMPLES, Pair, cases_for


def evaluate_pair(summaries, cpus, *, host_valid):
    """Take percentiles in nanoseconds. Host qualification supplies host_valid."""
    for guest in GUESTS:
        data = summaries.get(guest, {})
        for case in cases_for(guest, cpus):
            for series in case.series:
                row = data.get(f"{series.name}/{series.cpu}", {})
                if row.get("count") != series.count or not 0 < row.get("p50", 0) <= row.get("p99", 0):
                    return Pair.WORKLOAD_ERROR

    axiom, linux = (summaries[guest] for guest in ("axiom", "linux"))
    if not host_valid or any(data[f"futex-wake-{cpus}/0"]["invalid"] for data in (axiom, linux)):
        return Pair.INVALID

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
