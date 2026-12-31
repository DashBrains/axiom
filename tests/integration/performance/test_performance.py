import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

from protocol import (
    AXIOM_FIRST, DEMO, LINUX_FIRST, VERSION, Pair, ProtocolError, Result, Series,
    demonstration, gate_decision, p99_budget_met, parse, summarize, topology_decision,
)
from run import SUITE_VERSION, replay
from runner import GUESTS, SHAPES, boot, qemu_args, serial_name, smoke_summary

PASS, MISS, INVALID, ERROR = Pair.PASS, Pair.MISS, Pair.INVALID, Pair.WORKLOAD_ERROR


class StreamTest(unittest.TestCase):
    good = demonstration("axiom", 4)

    def parse(self, serial):
        return parse(serial, "axiom", 4, DEMO)

    def test_complete_serial_with_boot_chatter_and_carriage_returns(self):
        serial = b"UEFI\r\n" + self.good.replace(b"\n", b"\r\n") + b"rebooting\n"
        self.assertEqual(self.parse(serial), {("demo", 0): [7, 11, 9, 8]})

    def test_multiple_cases_and_cpu_series(self):
        series = (Series("switch", 0, 2), Series("switch", 1, 1), Series("map-512", 0, 1))
        serial = b"""AXIOM_PERF 1 boot axiom 4
AXIOM_PERF series switch 0 2
AXIOM_PERF sample 0 18446744073709551615
AXIOM_PERF sample 1 0
AXIOM_PERF series switch 1 1
AXIOM_PERF sample 0 1
AXIOM_PERF series map-512 0 1
AXIOM_PERF sample 0 2
AXIOM_PERF end
"""
        self.assertEqual(parse(serial, "axiom", 4, series),
                         {("switch", 0): [2**64 - 1, 0], ("switch", 1): [1], ("map-512", 0): [2]})

    def test_wrong_fields(self):
        for old, wrong in (
            (b"1 boot", b"2 boot"), (b"axiom 4", b"linux 4"),
            (b"axiom 4", b"axiom 1"), (b"series demo", b"series unknown"),
            (b"demo 0 4", b"demo 1 4"), (b"demo 0 4", b"demo 0 3"),
            (b"sample 1", b"sample 0"), (b"sample 1", b"sample 2"),
            (b"1 11", b"1 -11"), (b"1 11", b"1 011"), (b"1 11", b"1 18446744073709551616"),
            (b"sample 0", b"unknown 0"), (b"end", b"end trailing"),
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


class StatisticsTest(unittest.TestCase):
    def test_nearest_rank_and_iqr(self):
        self.assertEqual(summarize(range(100, 0, -1)),
                         {"count": 100, "p25": 25, "p50": 50, "p75": 75, "p99": 99, "iqr": 50})
        self.assertEqual(summarize([9])["iqr"], 0)
        with self.assertRaises(ValueError):
            summarize([])

    def test_short_p99_cannot_stop_gate(self):
        self.assertTrue(p99_budget_met([11] * 4095, 10))
        self.assertFalse(p99_budget_met([11] * 4096, 10))
        self.assertTrue(p99_budget_met([10] * 4096, 10))


class DecisionTest(unittest.TestCase):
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

    def test_replay_checks_all_four_saved_streams(self):
        with TemporaryDirectory() as directory:
            run = Path(directory)
            pairs = {}
            for cpus in SHAPES:
                pairs[str(cpus)] = {}
                for guest in GUESTS:
                    data = demonstration(guest, cpus)
                    (run / serial_name(guest, cpus)).write_bytes(data)
                    pairs[str(cpus)][guest] = smoke_summary(data, guest, cpus)
            manifest = {"protocol_version": VERSION, "suite_version": SUITE_VERSION,
                        "mode": "smoke", "status": 0, "pairs": pairs}
            (run / "manifest.json").write_text(json.dumps(manifest))
            self.assertEqual(replay(run), pairs)
            path = run / serial_name("linux", 4)
            path.write_bytes(path.read_bytes().replace(b"sample 0 7", b"sample 0 1"))
            with self.assertRaisesRegex(ProtocolError, "summary differs"):
                replay(run)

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

    def test_linux_must_power_down_after_terminal_marker(self):
        with TemporaryDirectory() as directory:
            work = Path(directory)
            frames = demonstration("linux", 1)
            args = [sys.executable, "-c", f"import sys; sys.stdout.buffer.write({frames!r})"]
            with self.assertRaisesRegex(ProtocolError, "Linux did not power down"):
                boot(args, work, work / "boot.serial", "linux", 1)


if __name__ == "__main__":
    unittest.main()
