"""Qualify clock and host evidence, then run the ordered budget decisions."""

from fractions import Fraction

from budgets import MIN_OVERLAP, evaluate_pair
from host import control, isolation, on_cpus, pin_threads, power, raw_ns, snapshot
from protocol import (
    GUESTS, SHAPES, Pair, ProtocolError, cases_for, gate_decision, has_wait_sets, parse, summarize,
    topology_decision,
)
from runner import clock_cases, smoke_summary

SECOND = 1_000_000_000


def rate_bounds(stamps, bounds):
    (first, cpu0), (last, cpu1) = stamps
    (sent0, got0), (sent1, got1) = bounds
    low_ns, high_ns = sent1 - got0, got1 - sent0
    if cpu0 or cpu1 or last <= first or got0 < sent0 or got1 < sent1 or low_ns < SECOND:
        raise ValueError("calibration stamps did not bound a monotonic CPU 0 interval of one second")
    ticks = (last - first) * SECOND
    return Fraction(ticks, high_ns), Fraction(ticks, low_ns)


def within(values, parts_per_thousand):
    low, high = min(values), max(values)
    return low > 0 and (high - low) * 1000 <= low * parts_per_thousand


def frequencies_agree(first, second):
    return 400 * abs(first - second) <= first + second


def qualified_clock(clock, evidence):
    if not clock.invariant_tsc or not clock.rdtscp:
        raise ValueError("guest lacks invariant TSC or RDTSCP")
    rates = []
    for phase in ("before", "after"):
        low, high = rate_bounds(getattr(clock, phase), evidence[phase])
        midpoint = (low + high) / 2
        if (high - low) * 400 > midpoint:
            raise ValueError(f"{phase} frequency bracket is wider than 0.25%")
        rates.append(midpoint)
    if not frequencies_agree(*rates):
        raise ValueError("frequency changed by more than 0.5% across the boot")
    return rates


def case_valid(bounds, cpus, active_cpus):
    (started, before), (ended, after) = bounds
    elapsed = ended - started
    if elapsed <= 0 or len(before) != cpus or len(after) != cpus or any(len(row) != 3 for row in (*before, *after)):
        return False
    return all(
        all(0 <= old <= new for old, new in zip(before[cpu], after[cpu], strict=True))
        and 200 * (after[cpu][1] - before[cpu][1]) <= elapsed
        for cpu in active_cpus
    )


def boot_summary(serial, entry, *, gate):
    guest, cpus = entry["guest"], entry["cpus"]
    wait_sets = has_wait_sets(serial)
    result = parse(serial, guest, cpus, clock_cases(guest, cpus, wait_sets=wait_sets),
                   clock=True, ready=True)
    evidence = entry["measurements"]
    reasons, rates = [], []
    if gate:
        if len(entry["power"]) != 3 or len(entry["affinity"]) != cpus:
            raise ProtocolError("incomplete power or affinity evidence")
        try:
            rates = qualified_clock(result.clock, evidence)
        except ValueError as error:
            reasons.append(str(error))
        if any(state["profile"] != entry["power"][0]["profile"] for state in entry["power"][1:]):
            reasons.append("host power changed")
        for case in cases_for(guest, cpus, wait_sets=wait_sets):
            if not case_valid(evidence["cases"][case.name], cpus, case.active_cpus):
                reasons.append(f"{case.name}: runnable delay was over 0.5% or counters were unusable")
    frequency = sum(rates) / len(rates) if rates else None
    summary = smoke_summary(serial, guest, cpus, result=result,
                            convert=lambda ticks: ticks * SECOND / frequency if frequency else ticks)
    for cpu in range(cpus):
        ticks = summarize(result.cases["stamp-cost"].ticks["stamp-cost", cpu])
        if frequency and (ticks["p50"] * SECOND > 200 * frequency or ticks["p99"] * SECOND > 500 * frequency):
            reasons.append(f"CPU {cpu}: stamp cost exceeded 200 ns p50 or 500 ns p99")
    return {"series": summary, "unit": "ns" if frequency else "ticks",
            "rate_hz": list(map(float, rates)), "exact_rates": [rate.as_integer_ratio() for rate in rates],
            "invalid": reasons}


def pair_summary(entries, cpus):
    summaries = {entry["guest"]: entry["summary"] for entry in entries}
    reasons = [f"{guest}: {reason}" for guest, boot in summaries.items() for reason in boot["invalid"]]
    if any(len(entry["controls"]) != 2 for entry in entries):
        raise ProtocolError("expected two host controls per boot")
    controls = [value for entry in entries for value in entry["controls"]]
    if not within(controls, 50):
        reasons.append("host control changed by more than 5%")
    rates = [sum(Fraction(*rate) for rate in boot["exact_rates"]) / 2 for boot in summaries.values()]
    if all(rates) and not frequencies_agree(*rates):
        reasons.append("paired frequencies differ by more than 0.5%")
    series = {guest: boot["series"] for guest, boot in summaries.items()}
    wake = f"futex-wake-{cpus}/0"
    if cpus == 1 and any(series[guest][wake]["invalid"] for guest in GUESTS):
        reasons.append("more than 1% of futex wakes returned zero")
    if cpus == 4 and any(data["lock-contention-4p-4/0"]["overlap_blocks"] < MIN_OVERLAP
                         for data in series.values()):
        reasons.append(f"fewer than {MIN_OVERLAP} four-pair blocks overlapped")
    outcome = evaluate_pair(series, cpus, host_valid=not reasons)
    if outcome == Pair.WORKLOAD_ERROR:
        raise ProtocolError("paired workload summaries are inconsistent")
    published = {}
    if all(boot["unit"] == "ns" for boot in summaries.values()):
        axiom, linux = (series[guest] for guest in ("axiom", "linux"))
        for name, row in axiom.items():
            if name not in linux:
                continue
            median, baseline = row["p50"], linux[name]["p50"]
            if not median or not baseline:
                continue
            amount = row.get("bytes_per_sample", 64 * (4 if "-4p-" in name else 1)
                             if name.startswith("lock-contention-") else 0)
            if amount:
                published[name] = {"axiom_rate": amount * SECOND / median,
                                   "linux_rate": amount * SECOND / baseline,
                                   "axiom_over_linux_rate": baseline / median}
            else:
                published[name] = {"axiom_over_linux_p50": median / baseline}
    return {"cpus": cpus, "outcome": outcome.value, "invalid": reasons, "comparison": published}


def run_pairs(attempt, pairs):
    """Collect both initial rounds before taking any optional repeats."""
    outcomes = {cpus: [] for cpus in SHAPES}
    for initial in (True, False):
        for cpus in SHAPES:
            while (status := gate_decision(*outcomes.values())) is None:
                state = topology_decision(outcomes[cpus])
                if state.result is not None or (initial and state.initial_complete):
                    break
                pair = attempt(cpus, state.next_order)
                pairs.append(pair)
                outcomes[cpus].append(Pair(pair["outcome"]))
            if status is not None:
                return status
    return gate_decision(*outcomes.values())


def capture_clock(capture, entry, host):
    options = {"clock": raw_ns, "evidence": entry.setdefault("measurements", {})}
    if host is None:
        return boot_summary(capture(**options), entry, gate=False)
    cores = host["cores"][:entry["cpus"]]
    placement = entry["placement"] = isolation(host, cores)
    entry["power"] = [host["power"], power()]
    entry["controls"] = [control(cores[0])]

    def setup(pid):
        entry["affinity"] = pin_threads(pid, cores, placement["housekeeping"])

    with on_cpus(placement["housekeeping"]):
        serial = capture(setup=setup, sample=lambda: snapshot(entry["affinity"]), **options)
    entry["controls"].append(control(cores[0]))
    entry["power"].append(power())
    return boot_summary(serial, entry, gate=True)
