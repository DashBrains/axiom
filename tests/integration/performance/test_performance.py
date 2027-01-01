import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

from budgets import evaluate_pair
from protocol import (
    AXIOM_FIRST, GUESTS, LINUX_FIRST, SHAPES, VERSION, Case, Clock, Pair, ProtocolError,
    Result, Series,
    cases_for, gate_decision, p99_budget_met, parse, summarize, topology_decision,
)
from run import SUITE_VERSION, invalid_pairs, replay, save_manifest
from runner import Serial, boot, command_output, qemu_args, serial_name, smoke_summary

PASS, MISS, INVALID, ERROR = Pair.PASS, Pair.MISS, Pair.INVALID, Pair.WORKLOAD_ERROR
DEMO = (Case("demo", (Series("demo", 0, 4),)),)


def demonstration(guest, cpus):
    rows = [f"{VERSION} boot {guest} {cpus}", "case demo", "case-end demo", "series demo 0 4"]
    rows.extend(f"sample {index} {value}" for index, value in enumerate((7, 11, 9, 8)))
    return "".join(f"AXIOM_PERF {row}\n" for row in (*rows, "end")).encode()


class StreamTest(unittest.TestCase):
    good = demonstration("axiom", 4)

    def parse(self, serial):
        return parse(serial, "axiom", 4, DEMO)

    def test_complete_serial_with_boot_chatter_and_carriage_returns(self):
        serial = b"UEFI\r\n" + self.good.replace(b"\n", b"\r\n") + b"rebooting\n"
        self.assertEqual(self.parse(serial).cases["demo"].ticks, {("demo", 0): [7, 11, 9, 8]})

    def test_multiple_cases_and_cpu_series(self):
        series = (Series("switch", 0, 2), Series("switch", 1, 1), Series("map-512", 0, 1))
        serial = b"""AXIOM_PERF 2 boot axiom 4
AXIOM_PERF case switch-map
AXIOM_PERF case-end switch-map
AXIOM_PERF series switch 0 2
AXIOM_PERF sample 0 18446744073709551615
AXIOM_PERF sample 1 0
AXIOM_PERF series switch 1 1
AXIOM_PERF sample 0 1
AXIOM_PERF series map-512 0 1
AXIOM_PERF sample 0 2
AXIOM_PERF end
"""
        self.assertEqual(parse(serial, "axiom", 4, (Case("switch-map", series),)).cases["switch-map"].ticks,
                         {("switch", 0): [2**64 - 1, 0], ("switch", 1): [1], ("map-512", 0): [2]})

    def test_wrong_fields(self):
        for old, wrong in (
            (b"2 boot", b"1 boot"), (b"axiom 4", b"linux 4"),
            (b"axiom 4", b"axiom 1"), (b"series demo", b"series unknown"),
            (b"demo 0 4", b"demo 1 4"), (b"demo 0 4", b"demo 0 3"),
            (b"sample 1", b"sample 0"), (b"sample 1", b"sample 2"),
            (b"1 11", b"1 -11"), (b"1 11", b"1 011"), (b"1 11", b"1 18446744073709551616"),
            (b"sample 0", b"unknown 0"), (b"case-end demo", b"case-end other"),
            (b"AXIOM_PERF end", b"AXIOM_PERF end trailing"),
        ):
            with self.subTest(wrong=wrong), self.assertRaises(ProtocolError):
                self.parse(self.good.replace(old, wrong))

    def test_short_doubled_or_unterminated(self):
        for serial in (
            b"", self.good[:-1], self.good[:self.good.rindex(b"AXIOM_PERF end")],
            self.good.replace(b"AXIOM_PERF sample 3 8\n", b""),
            self.good + self.good, self.good + b"AXIOM_PERF sample 4 12\n",
        ):
            with self.subTest(serial=serial), self.assertRaises(ProtocolError):
                self.parse(serial)

    def test_serial_limit(self):
        with self.assertRaisesRegex(ProtocolError, "limit"):
            self.parse(b" " * (8 * 1024 * 1024) + self.good)


    def test_bad_case_specifications_and_bare_cr(self):
        for cases in ((), (Case("empty", ()),), DEMO * 2,
                      (Case("duplicate-series", (Series("dup", 0, 1),) * 2),),
                      (*DEMO, Case("another", DEMO[0].series)),
                      (Case("duplicate-counter", (Series("s", 0, 1),), (("dup", 0),) * 2),),
                      (Case("zero-count", (Series("s", 0, 0),)),)):
            with self.subTest(cases=cases), self.assertRaises(ValueError):
                parse(self.good, "axiom", 4, cases)
        for serial in (b"noise\r" + self.good, self.good.replace(b"case demo\n", b"case demo\r")):
            with self.assertRaises(ProtocolError):
                self.parse(serial)
        with self.assertRaisesRegex(ValueError, "clock availability"):
            parse(self.good, "axiom", 4, DEMO, clock=1)

    def test_fatal_lines_before_and_after_the_terminal(self):
        for diagnostic in (b"KERNEL PANIC at", b"Kernel panic - not syncing", b"Oops:", b"BUG:"):
            for serial in (diagnostic + b"\n" + self.good, self.good + diagnostic + b"\n"):
                with self.subTest(diagnostic=diagnostic), self.assertRaisesRegex(ProtocolError, "guest reported"):
                    self.parse(serial)


def gate_frames(cpus):
    """Exercise the wire shape and sample counts from the workload table."""
    stamp_cost = tuple(Series("stamp-cost", cpu, 4096) for cpu in range(cpus))
    switch = tuple(Series("switch", cpu, 4096) for cpu in range(cpus))
    switch_counts = tuple((name, cpu) for cpu in range(cpus) for name in ("switch-ins-a", "switch-ins-b"))
    if cpus == 1:
        cases = (
            Case("stamp-cost", stamp_cost),
            Case("message", (Series("message", 0, 4096),)),
            Case("switch", switch, switch_counts),
            Case("map-unmap", tuple(Series(f"{action}-{pages}", 0, 4096)
                                   for pages in (1, 512) for action in ("map", "unmap"))),
            Case("page-fault", (Series("fault", 0, 4096),), (("faults", 0),)),
            Case("futex-wake", (Series("wake", 0, 4096),), (("zero-wakes", 0), ("wake-attempts", 0))),
            Case("forwarded-syscall", (Series("getuid", 0, 4096),)),
            Case("empty-native", (Series("empty", 0, 4096),)),
        )
    else:
        cases = (
            Case("stamp-cost", stamp_cost),
            Case("shared-memory", (Series("shared-memory", 1, 512),)),
            Case("switch", switch, switch_counts),
            Case("lock-contention", (Series("one-pair", 0, 256), Series("four-pairs", 0, 256)),
                 tuple((f"{count}-{pairs}", 0) for pairs in (1, 4)
                       for count in ("rpcs", "handles", "pages"))),
        )
    rows = [f"{VERSION} boot axiom {cpus}", "clock 1 1 0", "stamp before 0 100 0", "stamp before 1 200 0"]
    for case in cases:
        rows.extend((f"case {case.name}", f"case-end {case.name}"))
        for series in case.series:
            rows.append(f"series {series.name} {series.cpu} {series.count}")
            rows.extend(f"sample {i} 9" for i in range(series.count))
        rows.extend(f"count {name} {cpu} 10" for name, cpu in case.counters)
    rows.extend(("stamp after 0 300 0", "stamp after 1 400 0", "end"))
    return cases, "".join(f"AXIOM_PERF {row}\n" for row in rows).encode()


class WorkloadFormatTest(unittest.TestCase):
    def test_each_workload_and_clock_records_fit(self):
        for cpus in SHAPES:
            with self.subTest(cpus=cpus):
                cases, serial = gate_frames(cpus)
                result = parse(serial, "axiom", cpus, cases, clock=True)
                self.assertEqual(result.clock, Clock(True, True, False, ((100, 0), (200, 0)),
                                                    ((300, 0), (400, 0))))
                for case in cases:
                    data = result.cases[case.name]
                    self.assertEqual(data.ticks, {(s.name, s.cpu): [9] * s.count for s in case.series})
                    self.assertEqual(data.counters, dict.fromkeys(case.counters, 10))

    def test_bad_clock_records_counters_and_boundaries(self):
        cases = (Case("wake", (Series("wake", 0, 1),), (("zero", 0),)),)
        rows = (f"{VERSION} boot linux 1", "clock 1 1 0", "stamp before 0 10 0", "stamp before 1 20 0",
                "case wake", "case-end wake", "series wake 0 1", "sample 0 12", "count zero 0 0",
                "stamp after 0 30 0", "stamp after 1 40 0", "end")
        valid = "".join(f"AXIOM_PERF {row}\n" for row in rows).encode()
        parse(valid, "linux", 1, cases, clock=True)
        for old, wrong in (
            (b"clock 1 1 0", b"clock 1 2 0"),
            (b"stamp before 1 20 0", b"stamp before 0 20 0"),
            (b"stamp before 1 20 0", b"stamp before 1 20 4294967296"),
            (b"stamp after 1 40 0", b"stamp before 1 40 0"),
            (b"case wake", b"case other"),
            (b"case-end wake", b"case-end other"),
            (b"count zero 0 0", b"count zero 0 -1"),
            (b"count zero 0 0", b"count zero 0 0\nAXIOM_PERF count zero 0 0"),
        ):
            with self.subTest(wrong=wrong):
                self.assertIn(old, valid)
                with self.assertRaises(ProtocolError):
                    parse(valid.replace(old, wrong), "linux", 1, cases, clock=True)


class StatisticsTest(unittest.TestCase):
    def test_nearest_rank_and_iqr(self):
        self.assertEqual(summarize(range(100, 0, -1)),
                         {"count": 100, "p25": 25, "p50": 50, "p75": 75, "p99": 99, "iqr": 50})
        self.assertEqual(summarize([9])["iqr"], 0)
        with self.assertRaises(ValueError):
            summarize([])
        with self.assertRaises(ValueError):
            p99_budget_met([], 1)

    def test_short_p99_cannot_stop_gate(self):
        self.assertTrue(p99_budget_met([11] * 4095, 10))
        self.assertFalse(p99_budget_met([11] * 4096, 10))
        self.assertTrue(p99_budget_met([10] * 4096, 10))


class BudgetTest(unittest.TestCase):
    def summary(self, cpus):
        return {guest: {
            f"{series.name}/{series.cpu}": {
                "count": series.count, "p50": 1_000, "p99": 1_000, "invalid": False,
                "overlap_blocks": 256,
            }
            for case in cases_for(guest, cpus) for series in case.series
        } for guest in GUESTS}

    def test_latency_boundaries(self):
        caps = {
            1: {
                "message-round-trip-1/0": (10_000, 40_000), "switch-1/0": (10_000, 40_000),
                "map-1-1/0": (8_000, 30_000), "unmap-1-1/0": (8_000, 30_000),
                "map-512-1/0": (80_000, 250_000), "unmap-512-1/0": (60_000, 200_000),
                "page-fault-1/0": (15_000, 60_000), "futex-wake-1/0": (2_000, 8_000),
                "forwarded-getuid-1/0": (15_000, 60_000),
            },
            4: {f"switch-4/{cpu}": (20_000, 80_000) for cpu in (1, 2, 3)},
        }
        for cpus, series in caps.items():
            for name, (median, tail) in series.items():
                for field, value in (("p50", median), ("p99", tail)):
                    with self.subTest(name=name, field=field):
                        data = self.summary(cpus)
                        data["linux"].get("message-round-trip-1/0", {}).update(p50=6_000, p99=6_000)
                        row = data["axiom"][name]
                        row.update(p99=tail)
                        row[field] = value
                        self.assertEqual(evaluate_pair(data, cpus, host_valid=True), PASS)
                        row[field] += 1
                        self.assertEqual(evaluate_pair(data, cpus, host_valid=True), MISS)

    def test_rate_and_ratio_boundaries(self):
        shared, one, four = ("shared-memory-4/1", "lock-contention-1p-4/0", "lock-contention-4p-4/0")
        for cpus, key, value, other, other_guest, baseline, delta in (
            (1, "message-round-trip-1/0", 9_000, "message-round-trip-1/0", "linux", 4_500, 1),
            (4, shared, 3_906_250, shared, "linux", 4_000_000, 1),
            (4, shared, 2_500_000, shared, "linux", 2_000_000, 1),
            (4, one, 2_560_000, four, "axiom", 1_000_000, 1),
            (4, four, 2_560_000, one, "axiom", 1_000_000, 1),
            (4, one, 625_000, four, "axiom", 2_000_000, -1),
        ):
            with self.subTest(key=key, value=value):
                data = self.summary(cpus)
                data[other_guest][other].update(p50=baseline, p99=baseline)
                row = data["axiom"][key]
                row.update(p50=value, p99=value + 10)
                self.assertEqual(evaluate_pair(data, cpus, host_valid=True), PASS)
                row["p50"] += delta
                self.assertEqual(evaluate_pair(data, cpus, host_valid=True), MISS)

    def test_missing_series_invalid_pair_and_published_targets(self):
        data = self.summary(4)
        data["axiom"]["switch-4/0"].update(p50=100_000, p99=100_000)
        data["axiom"]["empty-call-4/0"].update(p50=100_000, p99=100_000)
        data["axiom"]["lock-contention-4p-4/0"].update(p99=10**9)
        self.assertEqual(evaluate_pair(data, 4, host_valid=True), PASS)
        self.assertEqual(evaluate_pair(data, 4, host_valid=False), INVALID)
        data["linux"]["futex-wake-4/0"]["invalid"] = True
        self.assertEqual(evaluate_pair(data, 4, host_valid=True), PASS)
        del data["axiom"]["lock-contention-4p-4/0"]
        self.assertEqual(evaluate_pair(data, 4, host_valid=True), ERROR)


    def test_budget_input_validation_and_published_values(self):
        for cpus in SHAPES:
            data = self.summary(cpus)
            data["axiom"][f"empty-call-{cpus}/0"].update(p50=100_000, p99=100_000)
            if cpus == 4:
                data["axiom"]["shared-memory-4/1"]["p99"] = 10**9
            self.assertEqual(evaluate_pair(data, cpus, host_valid=True), PASS)
            wake = data["axiom"][f"futex-wake-{cpus}/0"]
            wake["invalid"] = True
            self.assertEqual(evaluate_pair(data, cpus, host_valid=True), INVALID if cpus == 1 else PASS)
            for value in (1, None, "false"):
                wake["invalid"] = value
                self.assertEqual(evaluate_pair(data, cpus, host_valid=True), ERROR)
            del wake["invalid"]
            self.assertEqual(evaluate_pair(data, cpus, host_valid=True), ERROR)
        for field, value in (("count", 4095), ("count", 4096.0), ("p50", 0),
                             ("p50", 1001), ("p50", True), ("p99", float("inf"))):
            with self.subTest(field=field, value=value):
                data = self.summary(1)
                data["linux"]["empty-call-1/0"][field] = value
                self.assertEqual(evaluate_pair(data, 1, host_valid=True), ERROR)
        del data["linux"]["empty-call-1/0"]
        self.assertEqual(evaluate_pair(data, 1, host_valid=True), ERROR)

    def test_four_pair_overlap_boundary_in_both_guests(self):
        for guest in GUESTS:
            for overlap, outcome in ((244, PASS), (243, INVALID), (0, ERROR), (257, ERROR)):
                data = self.summary(4)
                data[guest]["lock-contention-4p-4/0"]["overlap_blocks"] = overlap
                self.assertEqual(evaluate_pair(data, 4, host_valid=True), outcome)


class DecisionTest(unittest.TestCase):
    def test_unknown_decision_input(self):
        with self.assertRaisesRegex(ValueError, "unknown pair outcome"):
            topology_decision(["pass"])
        with self.assertRaisesRegex(ValueError, "host availability"):
            gate_decision([], [], host_available=0)

    def test_initial_round(self):
        self.assertEqual(topology_decision([]).next_order, LINUX_FIRST)
        self.assertEqual(topology_decision([PASS]).next_order, AXIOM_FIRST)
        self.assertEqual(topology_decision([PASS, PASS]).next_order, LINUX_FIRST)
        for pairs, result in (([PASS] * 3, Result.PASS), ([MISS] * 3, Result.MISS),
                              ([MISS, PASS, MISS], Result.MISS), ([PASS, MISS, PASS], None)):
            with self.subTest(pairs=pairs):
                self.assertEqual(topology_decision(pairs).result, result)

    def test_retry_round_reverses_order_and_requires_three_passes(self):
        first = [PASS, MISS, PASS]
        for passes, order in enumerate((AXIOM_FIRST, LINUX_FIRST, AXIOM_FIRST)):
            with self.subTest(passes=passes):
                prior = first + [PASS] * passes
                self.assertEqual(topology_decision(prior).next_order, order)
                self.assertEqual(topology_decision(prior + [MISS]).result, Result.MISS)
        self.assertEqual(topology_decision(first + [PASS] * 3).result, Result.PASS)

    def test_replacements_stay_at_the_same_position_and_share_limit(self):
        first = [INVALID, PASS, INVALID, MISS, PASS]
        self.assertEqual(topology_decision([PASS, INVALID]).next_order, AXIOM_FIRST)
        self.assertEqual(topology_decision(first).next_order, AXIOM_FIRST)
        self.assertEqual(topology_decision(first + [INVALID]).result, Result.UNQUALIFIED)
        self.assertEqual(topology_decision(first + [PASS] * 3).result, Result.PASS)
        self.assertEqual(topology_decision([INVALID] * 3).result, Result.UNQUALIFIED)
        with self.assertRaisesRegex(ValueError, "after topology decision"):
            topology_decision([INVALID] * 3 + [PASS])

    def test_both_topologies_and_early_termination(self):
        self.assertIsNone(gate_decision([MISS] * 3, [PASS]))
        self.assertIsNone(gate_decision([PASS] * 3, [PASS, MISS, PASS]))
        self.assertEqual(gate_decision([MISS] * 3, [PASS] * 3), Result.MISS)
        self.assertEqual(gate_decision([PASS] * 3, [PASS] * 3), Result.PASS)
        self.assertEqual(gate_decision([], [ERROR]), Result.FAILURE)
        self.assertEqual(gate_decision([INVALID] * 3, []), Result.UNQUALIFIED)
        self.assertEqual(gate_decision([], [], host_available=False), Result.UNQUALIFIED)


class HarnessTest(unittest.TestCase):
    def test_qemu_devices_match_within_each_shape(self):
        for cpus in SHAPES:
            for mode in ("smoke", "gate"):
                with self.subTest(cpus=cpus, mode=mode):
                    axiom = qemu_args("qemu", "axiom", cpus, mode)
                    linux = qemu_args("qemu", "linux", cpus, mode)
                    self.assertEqual(linux[:linux.index("-kernel")], axiom)
                    self.assertEqual(axiom.count("-accel"), 1)
                    accel = axiom[axiom.index("-accel") + 1]
                    self.assertEqual(accel, {"smoke": "tcg,thread=multi",
                                             "gate": "kvm,kernel-irqchip=on"}[mode])
                    if mode == "smoke":
                        self.assertIn("-rdpid", axiom[axiom.index("-cpu") + 1].split(","))

    def test_qemu_rejects_unknown_guest_mode_and_topology(self):
        for guest, cpus, mode in (("other", 1, "smoke"), ("linux", 2, "gate"),
                                  ("axiom", 1, "kvm"), ("linux", True, "smoke")):
            with self.subTest(guest=guest, cpus=cpus, mode=mode), self.assertRaises(ValueError):
                qemu_args("qemu", guest, cpus, mode)

    def test_replay_checks_all_four_saved_streams(self):
        with TemporaryDirectory() as directory:
            run = Path(directory)
            manifest = saved_run(run)
            self.assertEqual(replay(run), manifest["pairs"])
            path = run / serial_name("linux", 4)
            path.write_bytes(path.read_bytes().replace(b"sample 2048 2049", b"sample 2048 1"))
            save_manifest(run, manifest)
            with self.assertRaisesRegex(ProtocolError, "summary differs"):
                replay(run)

    def test_replay_rejects_noninteger_metadata_and_duplicate_keys(self):
        with TemporaryDirectory() as directory:
            run = Path(directory)
            path = run / "manifest.json"
            manifest = saved_run(run)
            for key, invalid in (("suite_version", True), ("protocol_version", float(VERSION)), ("protocol_version", VERSION + 1), ("status", False)):
                with self.subTest(key=key), self.assertRaises(ProtocolError):
                    path.write_text(json.dumps({**manifest, key: invalid}))
                    replay(run)
            manifest["pairs"] = json.loads(json.dumps(manifest["pairs"]))
            manifest["pairs"]["1"]["linux"]["empty-call-1/0"]["count"] = 4096.0
            save_manifest(run, manifest)
            with self.assertRaisesRegex(ProtocolError, "paired summary differs"):
                replay(run)
            path.write_text('{"status":0,' + json.dumps(manifest)[1:])
            with self.assertRaisesRegex(ProtocolError, "duplicate manifest field"):
                replay(run)
            path.write_text('{"extra":NaN,' + json.dumps(manifest)[1:])
            with self.assertRaisesRegex(ProtocolError, "invalid JSON constant"):
                replay(run)

    def test_replay_requires_clean_tail_and_requested_cpu_count(self):
        with TemporaryDirectory() as directory:
            run = Path(directory)
            saved_run(run)
            for guest in GUESTS:
                path = run / serial_name(guest, 4)
                good = path.read_bytes()
                for serial in (good + b"unexpected\n", good + b"BUG: after shutdown\n",
                               good.replace(b"CPUs", b"wrong CPU marker"),
                               good.replace(b"AXIOM_PERF sample 4095 4096\n", b"")):
                    with self.subTest(guest=guest), self.assertRaises(ProtocolError):
                        path.write_bytes(serial)
                        replay(run)
                path.write_bytes(good)

    def test_timeout_kills_child_and_retains_serial(self):
        with TemporaryDirectory() as directory:
            work = Path(directory)
            log = work / "boot.serial"
            args = [sys.executable, "-c",
                    "import os, time; print(os.getpid(), flush=True); time.sleep(30)"]
            with self.assertRaises(TimeoutError):
                boot(args, work, log, "linux", 1, boot_seconds=0.5)
            pid = int(log.read_text())
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)

    def test_workload_exit_fails(self):
        with TemporaryDirectory() as directory:
            work = Path(directory)
            args = [sys.executable, "-c", "raise SystemExit(9)"]
            with self.assertRaisesRegex(ProtocolError, "QEMU exited 9"):
                boot(args, work, work / "boot.serial", "linux", 1)

    def test_boot_failure_preserves_guest_case_status_and_diagnostics(self):
        with TemporaryDirectory() as directory:
            work = Path(directory)
            log = work / "boot.serial"
            code = (
                "import sys; print('\\nAXIOM_PERF 2 boot linux 1'); "
                "print('AXIOM_PERF case empty-call'); print('AXIOM_PERF sample 0 1'); "
                "print('Illegal instruction'); print('\\n'.join(str(i) for i in range(24))); "
                "print('guest ended prematurely'); print('QEMU device error', file=sys.stderr); sys.exit(9)"
            )
            with self.assertRaisesRegex(ProtocolError, r"linux/1 case empty-call .*status 9") as error:
                boot((sys.executable, "-c", code), work, log, "linux", 1)
            self.assertIn("Illegal instruction", error.exception.diagnostics)
            self.assertIn("guest ended prematurely", error.exception.diagnostics)
            self.assertIn("QEMU device error", error.exception.diagnostics)
            self.assertNotIn("AXIOM_PERF sample 0 1", error.exception.diagnostics)
            self.assertIn(b"QEMU device error", log.read_bytes())

    def test_failed_command_preserves_multiple_stderr_lines(self):
        code = "import sys; sys.stderr.write('compiler diagnostic\\nerror: build failed\\n'); sys.exit(9)"
        with self.assertRaisesRegex(ProtocolError, "exited 9") as error:
            command_output((sys.executable, "-c", code))
        self.assertEqual(error.exception.diagnostics, ["compiler diagnostic", "error: build failed"])

    def test_live_requires_clean_shutdown_and_rejects_late_output(self):
        with TemporaryDirectory() as directory:
            work = Path(directory)
            good = transcript("linux", 1)
            for serial in (demonstration("linux", 1), good + b"unexpected\n", good + b"Oops:\n",
                           good.replace(b"AXIOM_PERF sample 4095 4096\n", b""),
                           good.replace(b"reboot: Power down", b"reboot: Restarting system")):
                source = work / "input.serial"
                source.write_bytes(serial)
                with self.assertRaises(ProtocolError):
                    args = [sys.executable, "-c", "import sys; sys.stdout.buffer.write(open(sys.argv[1], 'rb').read())",
                            str(source)]
                    boot(args, work, work / "boot.serial", "linux", 1)


    def test_smoke_rejects_nudges_and_missing_tail_exchange(self):
        serial = transcript("axiom", 4)
        for old, new in ((b"inactive-nudges 0 0", b"inactive-nudges 0 1"),
                         (b"untimed-exchanges 0 1", b"untimed-exchanges 0 0")):
            with self.subTest(counter=old), self.assertRaises(ProtocolError):
                smoke_summary(serial.replace(old, new), "axiom", 4)


    def test_smoke_verifies_switch_and_wake_counters(self):
        serial = transcript("axiom", 4)
        for old, new, error in (
            (b"initiator-switches 3 4609", b"initiator-switches 3 4608", "missing turns on CPU 3"),
            (b"responder-switches 2 4609", b"responder-switches 2 4608", "missing turns on CPU 2"),
            (b"switch-4 3 4096", b"switch-4 2 4096", "expected series switch-4 3"),
            (b"switch-4 3 4096", b"switch-1 3 4096", "expected series switch-4 3"),
            (b"waiter-ran 0 2048", b"waiter-ran 0 2047", "waiter-ran count differs"),
            (b"sample 4095 4096 1", b"sample 4095 4096 2", "expected a canonical unsigned integer"),
            (b"request-zero-wakes 0 0", b"request-zero-wakes 0 69136", "inconsistent wake counts"),
            (b"reply-zero-wakes 0 0", b"reply-zero-wakes 0 4610", "inconsistent wake counts"),
            (b"inactive-nudges 0 0", b"inactive-nudges 0 1", "nudged an inactive CPU"),
            (b"waiter-acks 0 4609", b"waiter-acks 0 4608", "inconsistent wake and acknowledgement"),
            (b"attempts 0 4609", b"attempts 0 4610", "inconsistent wake and acknowledgement"),
        ):
            with self.subTest(counter=old), self.assertRaisesRegex(ProtocolError, error):
                smoke_summary(serial.replace(old, new), "axiom", 4)

    def test_smoke_checks_the_end_of_an_axiom_boot(self):
        serial = transcript("axiom", 1)
        stack = b"Axiom: stack: deepest 3504 of 16384 bytes\n"
        smoke_summary(serial.replace(stack, b""), "axiom", 1)
        for bad in (serial + stack, serial + b"late output\n", serial.replace(stack, b"Axiom: stack\n"),
                    serial.replace(b"rebooting\n", b"")):
            with self.subTest(tail=bad[-60:]), self.assertRaisesRegex(ProtocolError, "shutdown transcript"):
                smoke_summary(bad, "axiom", 1)

    def test_smoke_reports_waiter_populations_and_invalid_retry_rate(self):
        wake = smoke_summary(transcript("axiom", 4), "axiom", 4)["futex-wake-4/0"]
        self.assertEqual((wake["count"], wake["p50"]), (4096, 2048))
        self.assertEqual(wake["waiter-ran"], {"count": 2048, "p50": 2048})
        self.assertEqual(wake["waiter-did-not-run"], {"count": 2048, "p50": 2047})
        for zeros, invalid in ((1, False), (46, False), (47, True)):
            with self.subTest(zeros=zeros):
                retry = transcript("axiom", 4, zeros=zeros)
                wake = smoke_summary(retry, "axiom", 4)["futex-wake-4/0"]
                self.assertEqual(wake["invalid"], invalid)

    def test_smoke_requires_memory_series_and_single_buffer_count(self):
        for cpus, old, new, error in (
            (4, b"shared-memory-4 1 512", b"shared-memory-4 2 512", "expected series shared-memory-4 1"),
            (4, b"bytes-per-sample 1 4194304", b"bytes-per-sample 1 8388608", "expected 4 MiB"),
            (1, b"map-512-1 0 4096", b"map-512-1 0 4095", "expected series map-512-1 0 4096"),
        ):
            with self.subTest(frame=old), self.assertRaisesRegex(ProtocolError, error):
                smoke_summary(transcript("linux", cpus).replace(old, new, 1), "linux", cpus)

    def test_smoke_rejects_unverified_faults_and_unanswered_calls(self):
        for guest, counter, value, error in (
            ("linux", b"verified-faults", 4353, "one verified fault"),
            ("axiom", b"verified-faults", 4353, "one verified fault"),
            ("linux", b"uid-returns", 4609, "missing checked returns"),
            ("axiom", b"service-answers", 4609, "missing service answers"),
        ):
            serial = transcript(guest, 1)
            smoke_summary(serial, guest, 1)
            for changed in (value - 1, value + 1):
                with self.subTest(guest=guest, counter=counter, changed=changed):
                    old = counter + f" 0 {value}\n".encode()
                    new = counter + f" 0 {changed}\n".encode()
                    with self.assertRaisesRegex(ProtocolError, error):
                        smoke_summary(serial.replace(old, new, 1), guest, 1)

    def test_replay_preserves_invalid_pair_and_both_guest_summaries(self):
        with TemporaryDirectory() as directory:
            run = Path(directory)
            manifest = saved_run(run, zeros=47)
            self.assertEqual(manifest["status"], Result.UNQUALIFIED)
            self.assertEqual(invalid_pairs(replay(run)), [1])
            self.assertEqual(set(manifest["pairs"]["1"]), set(GUESTS))

    def test_stream_marker_requires_a_complete_line(self):
        serial = Serial(None, None)
        serial.data.extend(b"\nAXIOM_PERF case switch-extra\r\nAXIOM_PERF case switch\r\n")
        serial.frame("case switch", 0)
        self.assertEqual(serial.cursor, len(serial.data) - 1)


class MixedTranscriptTest(unittest.TestCase):
    def test_incomplete_work_or_no_overlap_is_a_failure(self):
        good = transcript("linux", 4)
        for old, wrong, message in (
            (b"count overlap-blocks 0 256", b"count overlap-blocks 0 0", "overlap evidence"),
            (b"count rpcs 3 17408", b"count rpcs 3 17407", "operation totals on CPU 3"),
            (b"count memory-cycles 2 1088", b"count memory-cycles 2 1087", "operation totals on CPU 2"),
        ):
            with self.subTest(wrong=wrong), self.assertRaisesRegex(ProtocolError, message):
                smoke_summary(good.replace(old, wrong), "linux", 4)


def transcript(guest, cpus, *, zeros=0):
    rows = [f"{VERSION} boot {guest} {cpus}"]
    for case in cases_for(guest, cpus):
        rows.extend((f"case {case.name}", f"case-end {case.name}"))
        for series in case.series:
            rows.append(f"series {series.name} {series.cpu} {series.count}")
            if series.tagged:
                rows.extend(f"sample {index} {index + 1} {index % 2}" for index in range(series.count))
            else:
                rows.extend(f"sample {index} {index + 1}" for index in range(series.count))
        values = {"untimed-exchanges": 1, "initiator-switches": 4609,
                  "responder-switches": 4609, "attempts": 4609 + zeros, "waiter-acks": 4609,
                  "zero-wakes": zeros, "waiter-ran": 2048, "bytes-per-sample": 4 * 1024 * 1024,
                  "verified-faults": 4353, "uid-returns": 4609, "service-answers": 4609,
                  "rpcs": 17408, "memory-cycles": 1088, "overlap-blocks": 256}
        rows.extend(f"count {name} {cpu} {values.get(name, 0)}" for name, cpu in case.counters)
    data = "".join(f"AXIOM_PERF {row}\n" for row in (*rows, "end")).encode()
    if guest == "linux":
        online = "0" if cpus == 1 else "0-3"
        prefix = f"Linux: CPUs online: {online}\n".encode()
        return prefix + data + b"[    1.250000] reboot: Power down\n"
    prefix = f"Axiom: CPUs: {cpus} entries, {cpus} up, 0 skipped\n".encode()
    return prefix + data + b"rebooting\nAxiom: stack: deepest 3504 of 16384 bytes\n"


def saved_run(run, *, zeros=0):
    manifest = {"protocol_version": VERSION, "suite_version": SUITE_VERSION,
                "mode": "smoke", "status": 0, "boots": [], "pairs": {}}
    for cpus in SHAPES:
        summaries = manifest["pairs"][str(cpus)] = {}
        for guest in GUESTS:
            name = serial_name(guest, cpus)
            data = transcript(guest, cpus, zeros=zeros if (guest, cpus) == ("linux", 1) else 0)
            (run / name).write_bytes(data)
            summaries[guest] = smoke_summary(data, guest, cpus)
            manifest["boots"].append({"guest": guest, "cpus": cpus, "serial": name,
                                      "summary": summaries[guest]})
    if invalid_pairs(manifest["pairs"]):
        manifest["status"] = int(Result.UNQUALIFIED)
    save_manifest(run, manifest)
    return manifest


if __name__ == "__main__":
    unittest.main()
