from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
from pathlib import Path
import re
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import gate
import host
import run
from protocol import Clock, ProtocolError, cases_for
from test_performance import transcript

SECOND = gate.SECOND
BOUNDS = [[0, 0], [SECOND, SECOND]]
POWER = {"profile": "balanced", "online_supplies": ["AC"]}


class QualificationTest(unittest.TestCase):
    def test_clock_bounds_and_limits(self):
        for offset, accepted in ((2_503_128, True), (2_503_129, False)):
            brackets = {"before": [[0, 0], [SECOND, SECOND + offset]], "after": BOUNDS}
            # Use equally wide brackets to isolate the width rule.
            brackets["after"] = brackets["before"]
            clock = Clock(True, True, True, ((0, 0), (SECOND, 0)), ((SECOND, 0), (2 * SECOND, 0)))
            if accepted:
                gate.qualified_clock(clock, brackets)
            else:
                with self.assertRaisesRegex(ValueError, "wider"):
                    gate.qualified_clock(clock, brackets)
        for stamps, bounds in (
            (((0, 0), (SECOND, 1)), BOUNDS), (((1, 0), (0, 0)), BOUNDS),
            (((0, 0), (SECOND, 0)), [[0, 1], [SECOND, SECOND]]),
        ):
            with self.assertRaises(ValueError):
                gate.rate_bounds(stamps, bounds)
        for rate, accepted in ((1_005_000_000, True), (1_005_000_001, False)):
            self.assertEqual(gate.within([SECOND, rate], 5), accepted)
        for control, accepted in ((105, True), (106, False)):
            self.assertEqual(gate.within([100, 103, control, 100], 50), accepted)
        for delay, accepted in ((5, True), (6, False), (-1, False)):
            self.assertEqual(gate.case_valid([[1, [[0, 1, 2]]], [1001, [[0, 1 + delay, 2]]]], 1), accepted)

    def test_host_checks(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            with patch.multiple(host, SYS=root, PROC=root):
                with self.assertRaisesRegex(host.Unavailable, "8.2.2"):
                    host.qualify("8.2.3")
                cpuinfo = root / "cpuinfo"
                cpuinfo.write_text("flags: rdtscp\n")
                with self.assertRaisesRegex(host.Unavailable, "constant_tsc"):
                    host.qualify("8.2.2")
                cpuinfo.write_text("flags: constant_tsc nonstop_tsc rdtscp\n")
                with self.assertRaisesRegex(host.Unavailable, "Plug in"):
                    host.qualify("8.2.2")
                supply = root / "class/power_supply/AC"
                supply.mkdir(parents=True)
                (supply / "online").write_text("1\n")
                with patch.object(host, "command_output", return_value="unknown"):
                    with self.assertRaisesRegex(host.Unavailable, "profile"):
                        host.qualify("8.2.2")
                with patch.object(host, "command_output", return_value="balanced"):
                    with self.assertRaisesRegex(host.Unavailable, "sysctl"):
                        host.qualify("8.2.2")
                with self.assertRaisesRegex(host.Unavailable, "Missing"):
                    host.pin_threads(12, [0])
                for tid in (13, 14):
                    task = root / f"12/task/{tid}"
                    task.mkdir(parents=True)
                    (task / "comm").write_text("CPU 0/KVM\n")
                with self.assertRaisesRegex(host.Unavailable, "Duplicate"):
                    host.pin_threads(12, [0])
        topology = [[0, 0, 0], [1, 0, 0], [2, 0, 1], [3, 0, 2], [4, 1, 3]]
        with self.assertRaisesRegex(host.Unavailable, "physical cores"):
            host.physical_cores(topology)
        self.assertEqual(host.physical_cores([*topology, [5, 0, 3]]), [0, 2, 3, 5])


def clock_transcript(guest, cpus, *, miss=False, median=200, tail=500, invariant=1):
    data = transcript(guest, cpus)
    workloads = re.sub(rb"(?m)^(AXIOM_PERF sample \d+) \d+", rb"\1 1000", data)
    if miss and guest == "axiom":
        marker = b"AXIOM_PERF series message-round-trip-1 0 4096\n"
        start = workloads.index(marker) + len(marker)
        end = workloads.index(b"AXIOM_PERF count", start)
        workloads = workloads[:start] + workloads[start:end].replace(b" 1000\n", b" 20001\n") + workloads[end:]
    start = workloads.index(b"\n", workloads.index(b"AXIOM_PERF 2 boot")) + 1
    setup = [f"clock {invariant} 1 1", "stamp before 0 0 0", f"stamp before 1 {SECOND} 0"]
    for cpu in range(cpus):
        setup.append(f"series stamp-cost {cpu} 4096")
        setup.extend(f"sample {i} {median if i < 2048 else tail}" for i in range(4096))
    framed = "".join(f"AXIOM_PERF {row}\n" for row in setup).encode()
    return (workloads[:start] + framed + workloads[start:]).replace(
        b"AXIOM_PERF end\n", f"AXIOM_PERF ready after\nAXIOM_PERF stamp after 0 {2*SECOND} 0\n"
        f"AXIOM_PERF stamp after 1 {3*SECOND} 0\nAXIOM_PERF end\n".encode())


class GateRunTest(unittest.TestCase):
    def test_clock_cost_and_features(self):
        entry = {"guest": "linux", "cpus": 1, "affinity": [0], "power": [POWER, POWER],
                 "measurements": {"before": BOUNDS, "after": BOUNDS,
                                  "cases": {case.name: [[0, [[0, 0, 0]]], [1000, [[1, 5, 1]]]]
                                            for case in cases_for("linux", 1)}}}
        for flags, reason in (({}, ""), ({"invariant": 0}, "invariant"),
                              ({"median": 201}, "stamp cost"), ({"tail": 501}, "stamp cost")):
            summary = gate.boot_summary(clock_transcript("linux", 1, **flags), entry, gate=True)
            self.assertIn(reason, " ".join(summary["invalid"]))
            self.assertEqual(bool(summary["invalid"]), bool(reason))

    def test_live_and_replay(self):
        for scenario, status in (("pass", 0), ("miss", 1), ("replacements", 0),
                                 ("cancelled", 130), ("dead guest", 4)):
            with self.subTest(scenario=scenario), TemporaryDirectory() as directory:
                root = Path(directory)
                probe = root / "target/linux-probes/performance-build"
                probe.parent.mkdir(parents=True)
                probe.touch()
                calls = []

                def capture(*, guest, cpus, entry, run, setup, sample, evidence, **_):
                    calls.append((guest, cpus))
                    if len(calls) == 3 and scenario in ("cancelled", "dead guest"):
                        raise SystemExit(130) if scenario == "cancelled" else ProtocolError("guest exited 9")
                    setup(21)
                    delay = 6 if scenario == "replacements" and len(calls) <= 4 else 5
                    evidence.update(before=BOUNDS, after=BOUNDS, cases={
                        case.name: [[0, [[0, 0, 0]] * cpus], [1000, [[50, delay, 1]] * cpus]]
                        for case in cases_for(guest, cpus)})
                    data = clock_transcript(guest, cpus, miss=scenario == "miss" and cpus == 1)
                    (run / entry["serial"]).write_bytes(data)
                    return data

                with patch.multiple(run, ROOT=root, qemu_version=lambda _: "8.2.2",
                                    qualify=lambda _: {"cores": [0, 1, 2, 3], "power": POWER}, host_info=dict,
                                    qemu_settings=lambda _: ("qemu", probe, probe),
                                    command_output=lambda *_, **__: str(probe), extract_boot=lambda *_: None,
                                    fetch=lambda: probe, capture_guest=capture), \
                     patch.multiple(gate, pin_threads=lambda _, cpus: list(cpus), power=lambda: POWER,
                                    control=lambda _: 100), redirect_stdout(StringIO()), redirect_stderr(StringIO()) as errors:
                    if status == 130:
                        with self.assertRaises(SystemExit) as cancelled:
                            run.execute("gate")
                        self.assertEqual(cancelled.exception.code, 130)
                    else:
                        self.assertEqual(run.execute("gate"), status, errors.getvalue())
                saved, = (root / "target/performance").iterdir()
                self.assertEqual(run.replay(saved, with_status=True)[1], status)
                if scenario == "replacements":
                    self.assertEqual(calls[:6], [("linux", 1), ("axiom", 1)] * 3)
                    rows = json.loads((saved / "manifest.json").read_text())["pairs"]
                    self.assertEqual([row["outcome"] for row in rows[:3]],
                                     ["invalid host measurements", "invalid host measurements", "pass"])
