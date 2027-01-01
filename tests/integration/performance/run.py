"""Boot the performance smoke suite, check gate availability or replay a run."""

import sys

if __name__ == "__main__" and sys.version_info < (3, 10):
    print("Performance harness failed. Python 3.10 or newer is required.", file=sys.stderr)
    sys.exit(4)

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import re
import signal
import shutil
from uuid import uuid4

def failure(error, stage=""):
    detail = " ".join(str(error).split()) or type(error).__name__
    print(f"Performance harness failed{stage}. {detail}", file=sys.stderr)
    for line in getattr(error, "diagnostics", ()):
        print(f"  {line}", file=sys.stderr)
    return 4


try:
    from protocol import GUESTS, MAX_SERIAL, SHAPES, VERSION, ProtocolError, Result
    from runner import (
        BOOT_SECONDS, CASE_SECONDS, KERNEL, KVM_VERSION, MACHINE, ROOT,
        capture_pair, command_output, extract_boot, fetch, host_info, qemu_settings,
        serial_name, smoke_summary,
    )
    from fixture import open_fixture, read_bounded
    from processes import STOP_SIGNALS, scratch_tree, stop_on_signal
except (Exception, SystemExit) as error:
    if __name__ != "__main__":
        raise
    sys.exit(failure(error))


SUITE_VERSION = 8


def qemu_version(executable):
    output = command_output((executable, "--version"))
    version = re.match(r"QEMU emulator version (\d+\.\d+\.\d+)(?:\s|$)", output)
    if not version:
        raise ProtocolError("could not identify the QEMU version")
    return version[1]


def unavailable_gate():
    if sys.platform != "linux" or platform.machine() != "x86_64":
        return "The performance gate requires a Linux x86-64 host with KVM."
    if not os.access("/dev/kvm", os.R_OK | os.W_OK):
        return "The performance gate requires read and write access to /dev/kvm."
    try:
        version = qemu_version(os.environ.get("QEMU", "qemu-system-x86_64"))
    except FileNotFoundError:
        return f"The performance gate requires QEMU {KVM_VERSION}."
    if version != KVM_VERSION:
        return f"The performance gate requires QEMU {KVM_VERSION}."
    return "The performance gate requires the KVM qualification checks."


def invalid_pairs(pairs):
    return [cpus for cpus in SHAPES if any(
        pairs[str(cpus)][guest][f"futex-wake-{cpus}/0"]["invalid"] for guest in GUESTS
    )]


def smoke():
    base = ROOT / "target/performance"
    now = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run = base / f"{now}-{uuid4().hex[:8]}"
    run.mkdir(parents=True, mode=0o700)
    manifest = {
        "suite_version": SUITE_VERSION, "protocol_version": VERSION, "mode": "smoke",
        "settings": {"cpus": SHAPES, "machine": MACHINE, "ram_mib": 256, "accelerator": "tcg",
                     "boot_seconds": BOOT_SECONDS, "case_seconds": CASE_SECONDS},
        "boots": [], "pairs": {}, "failure": None, "status": int(Result.FAILURE),
    }
    stage = "host metadata"
    try:
        qemu, code, variables = qemu_settings()
        manifest.update(
            revision=command_output(("git", "rev-parse", "HEAD")),
            dirty=bool(command_output(("git", "status", "--porcelain"))),
            qemu_version=qemu_version(qemu),
            host=host_info(),
        )
        with scratch_tree(run) as work:
            stage = "Axiom image build"
            image = ROOT / command_output(("/bin/bash", "tools/build-image.sh", "--release",
                                           "--test-case", "performance"), seconds=900).splitlines()[-1]
            stage = "Linux probe build"
            command_output(("/bin/bash", "tests/compatibility/linux/build-probe.sh", "build",
                            "performance"), seconds=60)
            probe_file = ROOT / "target/linux-probes/performance-build"
            probe = probe_file.read_bytes()
            stage = "Axiom performance data disk"
            command_output(("cargo", "run", "-q", "-p", "mkfatdisk", "--",
                            str(work / "performance-data.img"), f"performance={probe_file}"),
                           seconds=120)
            stage = "Alpine provisioning"
            extract_boot(work, KERNEL)
            busybox = fetch().read_bytes()
            shutil.copyfile(code, work / "code.fd")
            for cpus in SHAPES:
                stage = f"{cpus}-CPU pair"
                manifest["pairs"][str(cpus)] = capture_pair(
                    qemu=qemu, variables=variables, image=image, busybox=busybox, probe=probe,
                    work=work, run=run, cpus=cpus, boots=manifest["boots"],
                )
        invalid = invalid_pairs(manifest["pairs"])
        manifest["status"] = int(Result.UNQUALIFIED if invalid else Result.PASS)
    except Exception as error:
        manifest["failure"] = {"stage": stage, "kind": type(error).__name__}
        return failure(error, f" during {stage} in {run.relative_to(ROOT)}")
    except SystemExit:
        manifest["failure"] = {"stage": stage, "kind": "interrupted"}
        raise
    finally:
        if manifest["failure"] is not None:
            manifest["status"] = int(Result.FAILURE)
        (run / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    if invalid:
        shapes = ", ".join(map(str, invalid))
        print(f"Performance smoke has invalid pairs with CPU counts {shapes}. "
              f"More than 1% of wake attempts returned zero. Results in {run.relative_to(ROOT)}.")
        return Result.UNQUALIFIED
    print(f"Performance smoke passed for both guests with one and four CPUs. Results in {run.relative_to(ROOT)}.")
    return Result.PASS


def unique_object(fields):
    result = {}
    for key, value in fields:
        if key in result:
            raise ProtocolError(f"duplicate manifest field {key!r}")
        result[key] = value
    return result


def invalid_constant(value):
    raise ProtocolError(f"invalid JSON constant {value}")


def require_fields(record, **expected):
    if not isinstance(record, dict):
        raise ProtocolError("expected a manifest object")
    for key, value in expected.items():
        actual = record.get(key)
        if type(actual) is not type(value) or actual != value:
            raise ProtocolError(f"invalid manifest field {key}")


def replay(run):
    with open_fixture(run / "manifest.json", os.getuid()) as source:
        manifest = json.loads(read_bounded(source, 2**20), object_pairs_hook=unique_object,
                              parse_constant=invalid_constant)
    require_fields(manifest, suite_version=SUITE_VERSION, protocol_version=VERSION,
                   mode="smoke")
    boots = manifest.get("boots")
    if not isinstance(boots, list) or len(boots) != len(SHAPES) * len(GUESTS):
        raise ProtocolError("expected four saved boots")

    pairs = {}
    for shape, cpus in enumerate(SHAPES):
        summaries = {}
        for leg, guest in enumerate(GUESTS):
            name = serial_name(guest, cpus)
            entry = boots[shape * len(GUESTS) + leg]
            require_fields(entry, guest=guest, cpus=cpus, serial=name)
            with open_fixture(run / name, os.getuid()) as source:
                summary = smoke_summary(read_bounded(source, MAX_SERIAL), guest, cpus)
            if json.dumps(entry.get("summary"), sort_keys=True) != json.dumps(summary, sort_keys=True):
                raise ProtocolError(f"saved summary differs from {name}")
            summaries[guest] = summary
        pairs[str(cpus)] = summaries
    if json.dumps(pairs, sort_keys=True) != json.dumps(manifest.get("pairs"), sort_keys=True):
        raise ProtocolError("saved paired summary differs from serial data")
    require_fields(manifest, status=int(Result.UNQUALIFIED if invalid_pairs(pairs) else Result.PASS))
    return pairs


class Parser(argparse.ArgumentParser):
    def error(self, message):
        raise ValueError(message)


def main():
    parser = Parser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--smoke", action="store_true", help="boot both guests under TCG")
    mode.add_argument("--gate", action="store_true", help="check availability of the KVM gate")
    mode.add_argument("--replay", type=Path, metavar="RUN", help="recompute a saved smoke summary")
    args = parser.parse_args()
    if args.gate:
        print(unavailable_gate(), file=sys.stderr)
        return Result.UNQUALIFIED
    if args.smoke:
        return smoke()
    pairs = replay(args.replay)
    print(json.dumps(pairs, indent=2))
    return Result.UNQUALIFIED if invalid_pairs(pairs) else Result.PASS


if __name__ == "__main__":
    try:
        for signum in STOP_SIGNALS:
            signal.signal(signum, stop_on_signal)
        result = main()
    except SystemExit as error:
        if error.code not in (0, 130, 143):
            result = failure(error)
        else:
            raise
    except Exception as error:
        result = failure(error)
    sys.exit(result)
