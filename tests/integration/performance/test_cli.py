import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
import unittest

from runner import ROOT

ENTRY = "tests/integration/performance/run.py"
LAUNCHER = "tools/bench-performance.sh"


class CommandTest(unittest.TestCase):
    def assert_harness_failure(self, result, expected):
        self.assertEqual(result.returncode, 4, result)
        self.assertEqual(len(result.stderr.splitlines()), 1, result)
        self.assertIn(expected, result.stderr)

    def test_old_missing_python_and_bad_arguments(self):
        code = "import runpy, sys; sys.version_info = (3, 9); runpy.run_path(sys.argv[1], run_name='__main__')"
        old = subprocess.run((sys.executable, "-B", "-c", code, ENTRY), cwd=ROOT,
                             capture_output=True, text=True, timeout=3)
        self.assert_harness_failure(old, "Python 3.10")
        with TemporaryDirectory() as empty:
            missing = subprocess.run(("/bin/bash", LAUNCHER, "--gate"), cwd=ROOT,
                                     env={**os.environ, "PATH": empty},
                                     capture_output=True, text=True, timeout=3)
        self.assert_harness_failure(missing, "Python 3.10")
        bad = subprocess.run((sys.executable, "-B", ENTRY), cwd=ROOT,
                             capture_output=True, text=True, timeout=3)
        self.assert_harness_failure(bad, "one of the arguments")
        bad = subprocess.run((sys.executable, "-B", ENTRY, "--gate", "--kvm"), cwd=ROOT,
                             capture_output=True, text=True, timeout=3)
        self.assert_harness_failure(bad, "--kvm requires --smoke")
        env = {**os.environ, "PYTHONHOME": "/missing-python-home"}
        bad = subprocess.run(("/bin/bash", LAUNCHER, "--invalid"), cwd=ROOT, env=env,
                             capture_output=True, text=True, timeout=3)
        self.assert_harness_failure(bad, "one of the arguments")

    def test_startup_and_runtime_exceptions_use_harness_status(self):
        with TemporaryDirectory() as directory:
            scratch = Path(directory)
            entry = scratch / "run.py"
            shutil.copyfile(ROOT / ENTRY, entry)
            (scratch / "protocol.py").write_text('raise RuntimeError("broken\\nimport")\n')
            for args in (("--gate",), ("--smoke",), ("--replay", ".")):
                with self.subTest(args=args):
                    result = subprocess.run((sys.executable, "-B", entry, *args),
                                            capture_output=True, text=True, timeout=3)
                    self.assert_harness_failure(result, "broken import")

        code = """import runpy, sys
sys.path.insert(0, sys.argv.pop(1))
import runner
def broken(*_args):
    raise RuntimeError("could not\\nread host")
runner.qemu_settings = broken
runner.ROOT = runner.Path(sys.argv.pop(1))
runpy.run_path(sys.argv.pop(1), run_name="__main__")
"""
        with TemporaryDirectory() as directory:
            result = subprocess.run((sys.executable, "-B", "-c", code, str(Path(ENTRY).parent),
                                     directory, ENTRY, "--smoke"), cwd=ROOT,
                                    capture_output=True, text=True, timeout=3)
            self.assert_harness_failure(result, "could not read host")

    def test_signals_to_launcher_reap_started_qemu(self):
        with TemporaryDirectory() as directory:
            scratch = Path(directory)
            for path in (
                LAUNCHER, "tools/qemu-env.sh", "tools/programs.sh",
                ENTRY, str(Path(ENTRY).with_name("protocol.py")), str(Path(ENTRY).with_name("runner.py")),
                *(str(Path(ENTRY).with_name(name)) for name in ("budgets.py", "gate.py", "host.py")),
                "tests/compatibility/linux/alpine.py", "tests/compatibility/linux/fixture.py",
                "tests/compatibility/linux/processes.py",
            ):
                target = scratch / path
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / path, target)
            bin_dir = scratch / "bin"
            bin_dir.mkdir()
            (bin_dir / "python3").symlink_to(sys.executable)
            git = bin_dir / "git"
            git.write_text("#!/bin/bash\nif [[ $1 == rev-parse ]]; then echo test-revision; fi\n")
            git.chmod(0o700)
            ready = scratch / "ready"
            qemu = bin_dir / "qemu"
            qemu.write_text(f"""#!{sys.executable}
import os, time
from pathlib import Path
Path({str(ready)!r}).write_text(f"{{os.getpid()}} {{os.getppid()}}")
time.sleep(30)
""")
            qemu.chmod(0o700)
            firmware = scratch / "firmware"
            firmware.touch()
            env = {**os.environ, "PATH": f"{bin_dir}:{os.defpath}", "QEMU": str(qemu),
                   "OVMF_CODE": str(firmware), "OVMF_VARS": str(firmware),
                   "AXIOM_NET_PORT": "50301", "AXIOM_CPUS": "1", "TMPDIR": str(scratch)}
            for signum in (signal.SIGINT, signal.SIGTERM):
                with self.subTest(signum=signum), subprocess.Popen(
                    ("/bin/bash", LAUNCHER, "--smoke"), cwd=scratch, env=env,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                ) as tool:
                    child = owner = None
                    try:
                        deadline = time.monotonic() + 3
                        while time.monotonic() < deadline and tool.poll() is None:
                            if ready.exists():
                                fields = ready.read_text().split()
                                if len(fields) == 2:
                                    child, owner = map(int, fields)
                                    break
                            time.sleep(0.01)
                        if child is None and tool.poll() is not None:
                            self.fail(f"QEMU never reached its ready point. {tool.communicate()[1]!r}")
                        self.assertIsNotNone(child, "QEMU never reached its ready point")
                        tool.send_signal(signum)
                        tool.communicate(timeout=3)
                        self.assertEqual(tool.returncode, 128 + signum)
                        saved = max((scratch / "target/performance").iterdir(), key=lambda path: path.stat().st_mtime)
                        replay = subprocess.run(("/bin/bash", LAUNCHER, "--replay", str(saved)), cwd=scratch,
                                                env=env, capture_output=True, timeout=3)
                        self.assertEqual(replay.returncode, 128 + signum, replay.stderr)
                        with self.assertRaises(ProcessLookupError):
                            os.kill(child, 0)
                        ready.unlink()
                    finally:
                        # Contain an orphan even if this regression test fails.
                        for pid in {tool.pid, child, owner} - {None, os.getpid()}:
                            try:
                                os.kill(pid, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
