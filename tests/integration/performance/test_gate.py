from contextlib import nullcontext, redirect_stderr, redirect_stdout
from copy import deepcopy
from fractions import Fraction
from io import StringIO
import json
from pathlib import Path
import re
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

import gate
import host
import run
import runner
from protocol import Clock, Pair, ProtocolError, Result, cases_for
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
            self.assertEqual(gate.frequencies_agree(399_000_000, rate - 604_000_000), accepted)
        for control, accepted in ((105, True), (106, False)):
            self.assertEqual(gate.within([100, 103, control, 100], 50), accepted)
        for delay, accepted in ((5, True), (6, False), (-1, False)):
            self.assertEqual(gate.case_valid([[1, [[0, 1, 2]]], [1001, [[0, 1 + delay, 2]]]], 1, (0,)), accepted)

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
                (supply / "type").write_text("USB_C\n")
                with patch.object(host, "command_output", return_value="unknown"):
                    with self.assertRaisesRegex(host.Unavailable, "profile"):
                        host.qualify("8.2.2")
                with patch.object(host, "command_output", return_value="balanced"):
                    with self.assertRaisesRegex(host.Unavailable, "sysctl"):
                        host.qualify("8.2.2")
                with self.assertRaisesRegex(host.Unavailable, "Missing"):
                    host.pin_threads(12, [0], [1])
                for tid in (13, 14):
                    task = root / f"12/task/{tid}"
                    task.mkdir(parents=True)
                    (task / "comm").write_text("CPU 0/KVM\n")
                with self.assertRaisesRegex(host.Unavailable, "Duplicate"):
                    host.pin_threads(12, [0], [1])
        topology = [[0, 0, 0], [1, 0, 0], [2, 0, 1], [3, 0, 2], [4, 1, 3]]
        with self.assertRaisesRegex(host.Unavailable, "physical cores"):
            host.physical_cores(topology)
        self.assertEqual(host.physical_cores([*topology, [5, 0, 3]]), [0, 2, 3, 5])

    def test_host_preflight_with_usb_and_l3(self):
        with TemporaryDirectory() as directory, patch.object(host, "command_output", return_value="balanced"):
            root = Path(directory)
            (root / "cpuinfo").write_text("flags: constant_tsc nonstop_tsc rdtscp\n")
            (root / "sys/kernel").mkdir(parents=True)
            (root / "sys/kernel/sched_schedstats").write_text("1")
            for name, kind, field, value in (("USB", "USB_C", "online", "1"),
                                             ("BAT0", "Battery", "status", "Charging")):
                supply = root / "class/power_supply" / name
                supply.mkdir(parents=True)
                (supply / "type").write_text(kind)
                (supply / field).write_text(value)
            for cpu in range(10):
                base = root / f"devices/system/cpu/cpu{cpu}"
                (base / "topology").mkdir(parents=True)
                (base / "cache/index3").mkdir(parents=True)
                for name, value in (("topology/physical_package_id", "0"),
                                    ("topology/core_id", str(cpu % 5)),
                                    ("topology/thread_siblings_list", f"{cpu % 5},{cpu % 5 + 5}"),
                                    ("cache/index3/level", "3"),
                                    ("cache/index3/shared_cpu_list", "0,5" if cpu % 5 == 0 else "1-4,6-9")):
                    (base / name).write_text(value)
            with patch.multiple(host, SYS=root, PROC=root, delay_probe=lambda _: [[0, 0, 0], [1, 1, 1]]), \
                 patch.object(host.os, "sched_getaffinity", return_value=set(range(10)), create=True):
                qualified = host.qualify("8.2.2")
                self.assertEqual(qualified["cores"], [1, 2, 3, 4])
                self.assertEqual(qualified["power"]["online_supplies"], ["USB"])
                self.assertEqual(host.isolation(qualified, qualified["cores"])["housekeeping"], [0, 5])
                self.assertEqual(host.isolation({**qualified, "allowed": list(range(1, 5))},
                                                qualified["cores"])["housekeeping"], [4])
                status = root / "class/power_supply/BAT0/status"
                status.write_text("Discharging")
                with self.assertRaisesRegex(host.Unavailable, "discharging"):
                    host.power()
                status.rename(status.with_suffix(".missing"))
                with self.assertRaisesRegex(host.Unavailable, "BAT0"):
                    host.power()

    def test_pin_threads_handles_exiting_helpers_and_affinity_errors(self):
        with TemporaryDirectory() as directory, patch.object(host, "PROC", Path(directory)):
            for tid, name in ((13, "CPU 0/KVM"), (14, "qemu-system"), (15, "worker")):
                task = Path(directory) / f"12/task/{tid}"
                task.mkdir(parents=True)
                (task / "comm").write_text(name)
            masks = {}

            def set_cpu(tid, mask):
                if tid == 15:
                    raise ProcessLookupError("worker exited")
                masks[tid] = mask

            with patch.object(host.os, "sched_setaffinity", side_effect=set_cpu, create=True), \
                 patch.object(host.os, "sched_getaffinity", side_effect=masks.__getitem__, create=True):
                self.assertEqual(host.pin_threads(12, [0], [1, 2]), [{"tid": 13, "host_cpu": 0}])
                self.assertEqual(masks, {13: {0}, 14: {1, 2}})
            with patch.object(host.os, "sched_setaffinity", side_effect=PermissionError, create=True):
                with self.assertRaisesRegex(host.Unavailable, "pin thread"):
                    host.pin_threads(12, [0], [1, 2])

    def test_delay_probe_waits_for_ready_and_requires_movement(self):
        for delay in (0, 1):
            child = Mock(returncode=0)
            child.stdout.readline.return_value = b"ready\n"
            counters = Mock(side_effect=[[0, 0, 0], [1, delay, 1]])
            order = Mock()
            order.attach_mock(child.stdout.readline, "ready")
            order.attach_mock(counters, "schedstat")
            with patch.multiple(host, on_cpus=lambda _: nullcontext(),
                                process_group=lambda *_, **__: nullcontext(child), schedstat=counters, work=lambda: None), \
                 patch.object(host.select, "select", return_value=([child.stdout], [], [])):
                if delay:
                    self.assertEqual(host.delay_probe(0)[-1][1], 1)
                else:
                    with self.assertRaisesRegex(host.Unavailable, "did not advance"):
                        host.delay_probe(0)
            self.assertEqual(order.mock_calls[0][0], "ready")


def clock_transcript(guest, cpus, *, miss=False, median=200, tail=500, invariant=1,
                     rate=SECOND, after_rate=None, workload_ticks=1000):
    data = transcript(guest, cpus)
    workloads = re.sub(rb"(?m)^(AXIOM_PERF sample \d+) \d+",
                       lambda m: m[1] + f" {workload_ticks}".encode(), data)
    if miss and guest == "axiom":
        marker = b"AXIOM_PERF series message-round-trip-1 0 4096\n"
        start = workloads.index(marker) + len(marker)
        end = workloads.index(b"AXIOM_PERF count", start)
        workloads = workloads[:start] + workloads[start:end].replace(b" 1000\n", b" 20001\n") + workloads[end:]
    start = workloads.index(b"\n", workloads.index(b"AXIOM_PERF 2 boot")) + 1
    setup = [f"clock {invariant} 1 1", "stamp before 0 0 0", f"stamp before 1 {rate} 0"]
    for cpu in range(cpus):
        setup.append(f"series stamp-cost {cpu} 4096")
        setup.extend(f"sample {i} {median if i < 2048 else tail}" for i in range(4096))
    framed = "".join(f"AXIOM_PERF {row}\n" for row in setup).encode()
    return (workloads[:start] + framed + workloads[start:]).replace(
        b"AXIOM_PERF end\n", f"AXIOM_PERF ready after\nAXIOM_PERF stamp after 0 {2*rate} 0\n"
        f"AXIOM_PERF stamp after 1 {2*rate+(after_rate or rate)} 0\nAXIOM_PERF end\n".encode())


def clock_entry(guest, cpus):
    return {"guest": guest, "cpus": cpus, "affinity": list(range(cpus)), "power": [POWER] * 3,
            "controls": [100, 100], "measurements": {"before": BOUNDS, "after": BOUNDS,
            "cases": {case.name: [[0, [[0, 0, 0]] * cpus], [1000, [[1, 5, 1]] * cpus]]
                      for case in cases_for(guest, cpus)}}}


class GateRunTest(unittest.TestCase):
    def test_failed_manifest_write_preserves_existing_evidence(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "manifest.json"
            path.write_text("saved evidence")
            write = Path.write_text

            def partial_write(path, data):
                write(path, data[:2])
                raise OSError("disk full")

            with patch.object(Path, "write_text", partial_write), self.assertRaisesRegex(OSError, "disk full"):
                run.save_manifest(root, {})
            self.assertEqual(path.read_text(), "saved evidence")
            self.assertFalse((root / "manifest.json.tmp").exists())

    def test_host_refusal_keeps_qemu_diagnostic_and_permission_hint(self):
        error = ProtocolError("bash exited 1")
        error.diagnostics = ["cannot access /dev/kvm (read/write permission required)"]
        with TemporaryDirectory() as directory, patch.object(run, "ROOT", Path(directory)), \
             patch.object(run, "qemu_settings", side_effect=error), \
             redirect_stdout(StringIO()), redirect_stderr(StringIO()) as stderr:
            self.assertEqual(run.execute("gate"), 3)
            self.assertIn(error.diagnostics[0], stderr.getvalue())
            self.assertIn("sudo usermod -aG kvm", stderr.getvalue())

    def test_clock_cost_and_features(self):
        entry = clock_entry("linux", 1)
        for flags, reason in (({}, ""), ({"invariant": 0}, "invariant"),
                              ({"median": 201}, "stamp cost"), ({"tail": 501}, "stamp cost")):
            summary = gate.boot_summary(clock_transcript("linux", 1, **flags), entry, gate=True)
            self.assertIn(reason, " ".join(summary["invalid"]))
            self.assertEqual(bool(summary["invalid"]), bool(reason))

    def test_drift_power_and_active_case_boundaries(self):
        for after_rate, invalid in ((401_000_000, False), (401_000_001, True)):
            row = gate.boot_summary(clock_transcript("linux", 4, rate=399_000_000, after_rate=after_rate,
                                                     median=20, tail=100), clock_entry("linux", 4), gate=True)
            self.assertEqual(bool(row["invalid"]), invalid)
        data = clock_transcript("linux", 4)
        entry = clock_entry("linux", 4)
        for name, active, inactive in (("empty-call", 0, 1), ("shared-memory", 2, 0),
                                       ("lock-contention-1p", 0, 3)):
            after = entry["measurements"]["cases"][name][1]
            after[1] = [row[:] for row in after[1]]
            after[1][inactive][1] = 6
            self.assertEqual(gate.boot_summary(data, entry, gate=True)["invalid"], [])
            after[1][active][1] = 6
            self.assertIn(name, " ".join(gate.boot_summary(data, entry, gate=True)["invalid"]))
            after[1][active][1] = 5
        entry["power"][-1] = {**POWER, "profile": "performance"}
        self.assertIn("host power changed", gate.boot_summary(data, entry, gate=True)["invalid"])
        entry["power"] = []
        with self.assertRaisesRegex(ProtocolError, "power"):
            gate.boot_summary(data, entry, gate=True)

    def test_pair_uses_boot_means_exact_durations_and_four_controls(self):
        def leg(guest, **settings):
            entry = clock_entry(guest, 1)
            entry["summary"] = gate.boot_summary(clock_transcript(guest, 1, **settings), entry, gate=True)
            return entry

        linux = leg("linux", rate=398_100_000, after_rate=399_900_000, median=20, tail=100,
                    workload_ticks=300)
        axiom = leg("axiom", rate=400_500_000, after_rate=401_500_000, median=20, tail=100,
                    workload_ticks=300)
        for control, expected in ((105, Pair.PASS), (106, Pair.INVALID)):
            axiom["controls"][-1] = control
            self.assertEqual(gate.pair_summary([linux, axiom], 1)["outcome"], expected.value)
        axiom["controls"] = [100]
        with self.assertRaisesRegex(ProtocolError, "controls"):
            gate.pair_summary([linux, axiom], 1)
        axiom = leg("axiom", rate=400_500_001, after_rate=401_500_001, median=20, tail=100,
                    workload_ticks=300)
        self.assertIn("paired frequencies", " ".join(gate.pair_summary([linux, axiom], 1)["invalid"]))
        linux = leg("linux", rate=3 * SECOND, median=600, tail=1500, workload_ticks=6000)
        for ticks, expected in ((6000, Pair.PASS), (6001, Pair.MISS)):
            axiom = leg("axiom", rate=3 * SECOND, median=600, tail=1500, workload_ticks=ticks)
            self.assertEqual(axiom["summary"]["series"]["futex-wake-1/0"]["p50"], Fraction(ticks, 3))
            self.assertEqual(gate.pair_summary([linux, axiom], 1)["outcome"], expected.value)
        for median, tail in ((601, 1500), (600, 1501)):
            axiom = leg("axiom", rate=3 * SECOND, median=median, tail=tail, workload_ticks=6000)
            self.assertIn("stamp cost", " ".join(gate.pair_summary([linux, axiom], 1)["invalid"]))

    def test_live_and_replay(self):
        for scenario, status in (("pass", 0), ("miss", 1), ("replacements", 0),
                                 ("exhausted", 3), ("repeat", 0), ("cancelled", 130),
                                 ("after pair", 143), ("dead guest", 4), ("kvm-smoke", 0)):
            with self.subTest(scenario=scenario), TemporaryDirectory() as directory:
                root = Path(directory)
                probe = root / "target/linux-probes/performance-build"
                probe.parent.mkdir(parents=True)
                probe.touch()
                calls = []

                def capture(*, guest, cpus, entry, run, evidence, setup=None, **_):
                    calls.append((guest, cpus))
                    if len(calls) == 3 and scenario in ("cancelled", "dead guest"):
                        raise SystemExit(130) if scenario == "cancelled" else ProtocolError("guest exited 9")
                    if setup:
                        setup(21)
                    delay = 6 if scenario == "exhausted" or (scenario == "replacements" and len(calls) <= 4) else 5
                    evidence.update(before=BOUNDS, after=BOUNDS, cases={
                        case.name: [[0, [[0, 0, 0]] * cpus], [1000, [[50, delay, 1]] * cpus]]
                        for case in cases_for(guest, cpus)})
                    miss = cpus == 1 and (scenario == "miss" or (scenario == "repeat" and len(calls) == 3))
                    data = clock_transcript(guest, cpus, miss=miss)
                    (run / entry["serial"]).write_bytes(data)
                    return data

                def compare(entries, cpus):
                    if scenario == "after pair":
                        raise SystemExit(143)
                    return gate.pair_summary(entries, cpus)

                with patch.multiple(run, ROOT=root, qemu_version=lambda _: "8.2.2", pair_summary=compare,
                                    qualify=lambda _: {"cores": [0, 1, 2, 3], "power": POWER,
                                                       "allowed": list(range(5)),
                                                       "siblings": {str(cpu): [cpu] for cpu in range(4)}}, host_info=dict,
                                    qemu_settings=lambda _: ("qemu", probe, probe),
                                    command_output=lambda *_, **__: str(probe), extract_boot=lambda *_: None,
                                    fetch=lambda: probe, capture_guest=capture), \
                     patch.multiple(gate, pin_threads=lambda _, cpus, background: list(cpus), power=lambda: POWER,
                                    control=lambda _: 100, on_cpus=lambda _: nullcontext()), \
                     redirect_stdout(StringIO()), redirect_stderr(StringIO()) as errors:
                    if status in (130, 143):
                        with self.assertRaises(SystemExit) as cancelled:
                            run.execute("gate")
                        self.assertEqual(cancelled.exception.code, status)
                    else:
                        self.assertEqual(run.execute("kvm-smoke" if scenario == "kvm-smoke" else "gate"),
                                         status, errors.getvalue())
                saved, = (root / "target/performance").iterdir()
                self.assertEqual(run.replay(saved, with_status=True)[1], status)
                if scenario == "replacements":
                    self.assertEqual(calls[:6], [("linux", 1), ("axiom", 1)] * 3)
                    rows = json.loads((saved / "manifest.json").read_text())["pairs"]
                    self.assertEqual([row["outcome"] for row in rows[:3]],
                                     ["invalid host measurements", "invalid host measurements", "pass"])
                if scenario == "repeat":
                    self.assertEqual(calls[-6:], [(guest, 1) for guest in ("axiom", "linux", "linux", "axiom", "axiom", "linux")])
                if scenario == "pass":
                    self.check_tampering(saved)

    def check_tampering(self, saved):
        path = saved / "manifest.json"
        original = path.read_bytes()
        manifest = json.loads(original)
        for field in ("controls", "power", "measurements"):
            changed = deepcopy(manifest)
            changed["boots"][0][field] = []
            path.write_text(json.dumps(changed))
            with self.assertRaisesRegex(ProtocolError, "manifest_sha256"):
                run.replay(saved)
        for changed_boots in (manifest["boots"][1:], [manifest["boots"][1], manifest["boots"][0], *manifest["boots"][2:]]):
            run.save_manifest(saved, {**manifest, "boots": changed_boots})
            with self.assertRaises(ProtocolError):
                run.replay(saved)
        path.write_bytes(original)
        serial = saved / manifest["boots"][0]["serial"]
        data = serial.read_bytes()
        serial.write_bytes(data.replace(b"sample 0 1000", b"sample 0 1001", 1))
        with self.assertRaisesRegex(ProtocolError, "serial file changed"):
            run.replay(saved)
        serial.write_bytes((saved / manifest["boots"][1]["serial"]).read_bytes())
        with self.assertRaisesRegex(ProtocolError, "serial file changed"):
            run.replay(saved)
        serial.rename(serial.with_suffix(".missing"))
        with self.assertRaisesRegex(ProtocolError, "serial files differ"):
            run.replay(saved)


class SerialClockTest(unittest.TestCase):
    def test_bracket_uses_raw_time_after_early_sleep_and_first_reply_byte(self):
        class FakeSerial(runner.Serial):
            def __init__(self):
                self.data, self.cursor = bytearray(), 0
                self.now = 0
                self.commands = []
                self.blocks = []

            def send(self, command):
                self.commands.append((command, self.now))
                line = b"AXIOM_PERF stamp before " + command + b" 100 0\n"
                self.blocks.extend((b"\r\necho\r\n", line[:5], line[5:]))

            def read(self, deadline, observed=None):
                block = self.blocks.pop(0)
                self.now += 10
                self.data.extend(block)
                if observed:
                    observed(len(self.data))
                return block

            def sleep(self, seconds):
                self.now += int(seconds * SECOND) - (1000 if seconds >= 1 else 0)

        serial = FakeSerial()
        with patch.object(runner, "sleep", side_effect=serial.sleep) as sleeps:
            before, after = runner.bracket(serial, "before", lambda: serial.now)
        self.assertEqual(before, [0, 20])
        self.assertEqual(after[0] - before[1], runner.STAMP_INTERVAL_NS)
        self.assertEqual(after[1] - after[0], 20)
        self.assertEqual(sleeps.call_count, 2)

    def test_boot_clock_commands_and_case_snapshots(self):
        script = """
import sys
def emit(row):
    print("AXIOM_PERF " + row, flush=True)
def command(expected):
    assert sys.stdin.readline() == expected + "\\n"
print("booting", flush=True)
emit("2 boot linux 1")
command("c")
emit("clock 1 1 1")
for phase in ("before", "after"):
    if phase == "after":
        emit("ready after")
    for index in range(2):
        command(str(index))
        emit(f"stamp {phase} {index} {index} 0")
    if phase == "before":
        for name in sys.argv[1:]:
            emit("case " + name)
            command("g")
            emit("case-end " + name)
emit("end")
"""
        names = [case.name for case in cases_for("linux", 1)]
        events, evidence = [], {}
        def clock():
            events.append("clock")
            return len(events) * runner.STAMP_INTERVAL_NS

        with TemporaryDirectory() as directory:
            work = Path(directory)
            runner.boot((sys.executable, "-c", script, *names), work, work / "boot.serial", "linux", 1,
                        clock=clock, setup=lambda _: events.append("setup"),
                        sample=lambda: events.append("sample") or len(events), evidence=evidence)
        self.assertEqual(events[0], "setup")
        self.assertEqual(set(evidence["cases"]), set(names))
        for before, after in evidence["cases"].values():
            self.assertEqual(after, before + 1)
        for phase in ("before", "after"):
            self.assertGreaterEqual(evidence[phase][1][0] - evidence[phase][0][1], runner.STAMP_INTERVAL_NS)

    def test_boot_reports_kvm_refusal_missing_rdtscp_and_broken_pipe(self):
        startup = 'import sys; print("qemu-system-x86_64: KVM is unavailable", file=sys.stderr); sys.exit(1)'
        missing = 'import sys; print("\\nAXIOM_PERF 2 boot linux 1", flush=True); sys.stdin.readline(); print("AXIOM_PERF clock 1 0 1", flush=True)'
        exits = 'import os, sys; os.close(0); print("\\nAXIOM_PERF 2 boot linux 1", flush=True); print("guest stopped", file=sys.stderr)'
        for script, error, diagnostic in ((startup, host.Unavailable, "KVM is unavailable"),
                                           (missing, host.Unavailable, "clock 1 0 1"),
                                           (exits, ProtocolError, "guest stopped")):
            with TemporaryDirectory() as directory:
                work = Path(directory)
                log = work / "guest.serial"
                with self.assertRaises(error) as failure:
                    runner.boot((sys.executable, "-c", script), work, log, "linux", 1,
                                clock=lambda: 0, evidence={})
                self.assertIn(diagnostic, " ".join(failure.exception.diagnostics))
                self.assertIn(diagnostic, log.read_text())
