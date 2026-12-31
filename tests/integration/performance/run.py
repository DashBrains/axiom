"""Boot the performance smoke suite, check gate availability or replay a run."""

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import re
import signal
import shutil
import subprocess
import sys
from uuid import uuid4

from protocol import MAX_SERIAL, VERSION, ProtocolError, Result
from runner import (
    BOOT_SECONDS, CASE_SECONDS, GUESTS, KERNEL, KVM_VERSION, MACHINE, ROOT, SHAPES, capture_pair,
    command_output, extract_boot, fetch, host_info, serial_name, smoke_summary,
)
from fixture import FixtureUnavailable, read_bounded
from processes import STOP_SIGNALS, scratch_tree, stop_on_signal

SUITE_VERSION = 1
FAILURES = (ValueError, OSError, subprocess.SubprocessError, FixtureUnavailable)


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
    except FAILURES:
        return f"The performance gate requires QEMU {KVM_VERSION}."
    if version != KVM_VERSION:
        return f"The performance gate requires QEMU {KVM_VERSION}."
    return "The performance gate requires the full workload suite and KVM qualification checks."


def smoke():
    base = ROOT / "target/performance"
    now = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run = base / f"{now}-{uuid4().hex[:8]}"
    run.mkdir(parents=True, mode=0o700)
    print(f"Performance run saved in {run.relative_to(ROOT)}", flush=True)
    manifest = {
        "suite_version": SUITE_VERSION, "protocol_version": VERSION, "mode": "smoke",
        "settings": {"cpus": SHAPES, "machine": MACHINE, "ram_mib": 256, "accelerator": "tcg",
                     "boot_seconds": BOOT_SECONDS, "case_seconds": CASE_SECONDS},
        "boots": [], "pairs": {}, "failure": None, "status": int(Result.FAILURE),
    }
    stage = "host metadata"
    try:
        qemu, code, variables = (os.environ[key] for key in ("QEMU", "OVMF_CODE", "OVMF_VARS"))
        code, variables = Path(code), Path(variables)
        manifest.update(
            revision=command_output(("git", "rev-parse", "HEAD")),
            dirty=bool(command_output(("git", "status", "--porcelain"))),
            qemu_version=qemu_version(qemu),
            host=host_info(),
        )
        with scratch_tree(run) as work:
            stage = "Axiom image build"
            image = ROOT / command_output(("/bin/bash", "tools/build-image.sh", "--release"),
                                          seconds=900).splitlines()[-1]
            stage = "Alpine provisioning"
            extract_boot(work, KERNEL)
            busybox = fetch().read_bytes()
            shutil.copyfile(code, work / "code.fd")
            for cpus in SHAPES:
                stage = f"{cpus}-CPU pair"
                manifest["pairs"][str(cpus)] = capture_pair(
                    qemu=qemu, variables=variables, image=image, busybox=busybox,
                    work=work, run=run, cpus=cpus, boots=manifest["boots"],
                )
        manifest["status"] = int(Result.PASS)
    except (KeyError, IndexError, *FAILURES) as error:
        manifest["failure"] = {"stage": stage, "kind": type(error).__name__}
        print(f"Performance smoke failed during {stage}. {error}", file=sys.stderr)
        return Result.FAILURE
    except SystemExit:
        manifest["failure"] = {"stage": stage, "kind": "interrupted"}
        raise
    finally:
        if manifest["failure"] is not None:
            manifest["status"] = int(Result.FAILURE)
        (run / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print("Performance smoke passed for both guests with one and four CPUs.")
    return Result.PASS


def replay(run):
    with (run / "manifest.json").open("rb") as source:
        manifest = json.loads(read_bounded(source, 2**20))
    if (manifest["suite_version"], manifest["protocol_version"], manifest["mode"],
            manifest["status"]) != (SUITE_VERSION, VERSION, "smoke", Result.PASS):
        raise ProtocolError("expected a complete smoke run for this suite version")
    pairs = {}
    for cpus in SHAPES:
        summaries = {}
        for guest in GUESTS:
            with (run / serial_name(guest, cpus)).open("rb") as source:
                summaries[guest] = smoke_summary(read_bounded(source, MAX_SERIAL), guest, cpus)
        pairs[str(cpus)] = summaries
    if pairs != manifest["pairs"]:
        raise ProtocolError("saved summary differs from serial data")
    return pairs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--smoke", action="store_true", help="boot both guests under TCG")
    mode.add_argument("--gate", action="store_true", help="check availability of the KVM gate")
    mode.add_argument("--replay", type=Path, metavar="RUN", help="recompute a saved smoke summary")
    args = parser.parse_args()
    try:
        if args.gate:
            print(unavailable_gate(), file=sys.stderr)
            return Result.UNQUALIFIED
        if args.smoke:
            return smoke()
        print(json.dumps(replay(args.replay), indent=2))
        return Result.PASS
    except (KeyError, TypeError, *FAILURES) as error:
        print(f"Performance harness failed. {error}", file=sys.stderr)
        return Result.FAILURE


if __name__ == "__main__":
    for signum in STOP_SIGNALS:
        signal.signal(signum, stop_on_signal)
    sys.exit(main())
