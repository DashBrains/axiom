"""Run the paired performance suite or replay saved evidence."""

import sys

if __name__ == "__main__" and sys.version_info < (3, 10):
    print("Performance harness failed. Python 3.10 or newer is required.", file=sys.stderr)
    sys.exit(4)

import argparse
from functools import partial
from datetime import datetime, timezone
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import signal
import shutil
from subprocess import SubprocessError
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
        BOOT_SECONDS, CASE_SECONDS, KERNEL, MACHINE, ROOT,
        capture_guest, command_output, digest, extract_boot, fetch, host_info, qemu_settings,
        serial_name, smoke_summary,
    )
    from fixture import open_fixture, read_bounded
    from processes import STOP_SIGNALS, defer_stop, scratch_tree, stop_on_signal
    from gate import boot_summary, capture_clock, pair_summary, run_pairs
    from host import Unavailable, qualify
except (Exception, SystemExit) as error:
    if __name__ != "__main__":
        raise
    sys.exit(failure(error))


SUITE_VERSION = 10


def qemu_version(executable):
    output = command_output((executable, "--version"))
    version = re.match(r"QEMU emulator version (\d+\.\d+\.\d+)(?:\s|$)", output)
    if not version:
        raise ProtocolError("could not identify the QEMU version")
    return version[1]


def invalid_pairs(pairs, shapes=(1,)):
    return [cpus for cpus in shapes if any(
        pairs[str(cpus)][guest][f"futex-wake-{cpus}/0"]["invalid"] for guest in GUESTS
    )]


def execute(mode):
    gate = mode == "gate"
    accelerator = "tcg" if mode == "smoke" else "kvm"
    base = ROOT / "target/performance"
    now = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run = base / f"{now}-{uuid4().hex[:8]}"
    run.mkdir(parents=True, mode=0o700)
    manifest = {
        "suite_version": SUITE_VERSION, "protocol_version": VERSION, "mode": mode,
        "settings": {"cpus": SHAPES, "machine": MACHINE, "ram_mib": 256, "accelerator": accelerator,
                     "boot_seconds": BOOT_SECONDS, "case_seconds": CASE_SECONDS},
        "boots": [], "pairs": [] if gate else {}, "failure": None, "status": int(Result.FAILURE),
    }
    stage = "host metadata"
    try:
        try:
            qemu, code, variables = qemu_settings(accelerator)
            manifest["qemu_version"] = qemu_version(qemu)
            qualified = qualify(manifest["qemu_version"]) if gate else None
        except (OSError, ValueError, SubprocessError) as error:
            if gate:
                diagnostics = getattr(error, "diagnostics", ())
                detail = " ".join((str(error), *diagnostics))
                access_issue = any(text in detail.lower() for text in ("permission", "could not open /dev/kvm"))
                hint = (' Run sudo usermod -aG kvm "$USER" and sign in again.'
                        if "/dev/kvm" in detail and access_issue else "")
                raise Unavailable(f"Host qualification failed. {detail}{hint}") from error
            raise
        if qualified:
            manifest["qualification"] = qualified
        manifest.update(
            revision=command_output(("git", "rev-parse", "HEAD")),
            dirty=bool(command_output(("git", "status", "--porcelain"))),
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
            capture = partial(capture_guest, qemu=qemu, variables=variables, image=image,
                              busybox=busybox, probe=probe, work=work, run=run,
                              mode="smoke" if accelerator == "tcg" else "gate")

            def attempt(cpus, order):
                nonlocal stage
                entries = []
                for guest in order:
                    stage = f"{cpus}-CPU {guest} boot"
                    name = serial_name(guest, cpus)
                    if gate:
                        name = f"{len(manifest['boots']):02d}-{name}"
                    entry = {"guest": guest, "cpus": cpus, "serial": name,
                             "affinity": None, "controls": None}
                    entries.append(entry)
                    manifest["boots"].append(entry)
                    guest_boot = partial(capture, cpus=cpus, guest=guest, entry=entry)
                    entry["summary"] = guest_boot() if mode == "smoke" else capture_clock(guest_boot, entry, qualified)
                if gate:
                    return pair_summary(entries, cpus)
                return {entry["guest"]: entry["summary"] for entry in entries}

            if gate:
                manifest["status"] = int(run_pairs(attempt, manifest["pairs"]))
            else:
                for cpus in SHAPES:
                    manifest["pairs"][str(cpus)] = attempt(cpus, GUESTS)
                invalid = mode == "smoke" and invalid_pairs(manifest["pairs"])
                manifest["status"] = int(Result.UNQUALIFIED if invalid else Result.PASS)
    except Unavailable as error:
        record_failure(manifest, stage, error, Result.UNQUALIFIED if gate else Result.FAILURE)
        print(str(error), file=sys.stderr)
        for line in getattr(error, "diagnostics", ()):
            print(f"  {line}", file=sys.stderr)
    except Exception as error:
        record_failure(manifest, stage, error, Result.FAILURE)
        failure(error, f" during {stage}")
    except SystemExit as error:
        record_failure(manifest, stage, "interrupted", error.code)
        raise
    finally:
        try:
            save_manifest(run, manifest)
        except SystemExit as error:
            record_failure(manifest, "saving evidence", "interrupted", error.code)
            save_manifest(run, manifest)
            raise
        print(f"Results in {run.relative_to(ROOT)}.")
    if gate:
        print(f"Performance gate exit status {manifest['status']}.")
    elif mode == "kvm-smoke":
        print("KVM smoke is a functional check. It provides no result of the gate.")
    elif manifest["status"] == Result.PASS:
        print("Performance smoke passed for both guests with one and four CPUs.")
    elif manifest["status"] == Result.UNQUALIFIED:
        print("Performance smoke has invalid pairs. More than 1% of wake attempts returned zero.")
    return manifest["status"]


def record_failure(manifest, stage, error, status):
    manifest["status"] = int(status)
    manifest["failure"] = {"stage": stage, "detail": str(error), "status": int(status)}
    if diagnostics := getattr(error, "diagnostics", ()):
        manifest["failure"]["diagnostics"] = list(diagnostics)


def manifest_checksum(manifest):
    evidence = {key: value for key, value in manifest.items() if key != "manifest_sha256"}
    return sha256(json.dumps(evidence, sort_keys=True, default=float).encode()).hexdigest()


def save_manifest(run, manifest):
    with defer_stop():
        manifest["serial_sha256"] = {path.name: digest(path) for path in run.glob("*.serial")}
        manifest["manifest_sha256"] = manifest_checksum(manifest)
        draft = run / "manifest.json.tmp"
        try:
            draft.write_text(json.dumps(manifest, indent=2, default=float) + "\n")
            draft.replace(run / "manifest.json")
        finally:
            draft.unlink(missing_ok=True)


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


def replay(run, *, with_status=False):
    with open_fixture(run / "manifest.json", os.getuid()) as source:
        manifest = json.loads(read_bounded(source, 2**20), object_pairs_hook=unique_object,
                              parse_constant=invalid_constant)
    require_fields(manifest, protocol_version=VERSION)
    mode = manifest.get("mode")
    version = manifest.get("suite_version")
    if type(version) is not int or (version != SUITE_VERSION and (mode, version) not in (
        ("smoke", 8), ("smoke", 9), ("kvm-smoke", 9),
    )):
        raise ProtocolError("invalid manifest field suite_version")
    if version == SUITE_VERSION:
        require_fields(manifest, manifest_sha256=manifest_checksum(manifest))
        serials = manifest["serial_sha256"]
        if set(serials) != {path.name for path in run.glob("*.serial")}:
            raise ProtocolError("saved serial files differ from the manifest")
        for name, checksum in serials.items():
            with open_fixture(run / name, os.getuid()) as source:
                if sha256(read_bounded(source, MAX_SERIAL)).hexdigest() != checksum:
                    raise ProtocolError(f"saved serial file changed: {name}")
    if mode == "gate":
        pairs, status = replay_gate(run, manifest)
        return (pairs, status) if with_status else pairs
    if mode not in ("smoke", "kvm-smoke"):
        raise ProtocolError("invalid manifest field mode")
    boots = manifest.get("boots")
    event = manifest.get("failure") or {}
    cancelled = event.get("status") in (130, 143)
    shapes = [(cpus, guest) for cpus in SHAPES for guest in GUESTS]
    if not isinstance(boots, list) or len(boots) > len(shapes) or (not cancelled and len(boots) != len(shapes)):
        raise ProtocolError("expected four saved boots")

    pairs = {}
    for index, (entry, (cpus, guest)) in enumerate(zip(boots, shapes)):
        name = serial_name(guest, cpus)
        require_fields(entry, guest=guest, cpus=cpus, serial=name)
        if cancelled and index == len(boots) - 1 and "summary" not in entry:
            break
        with open_fixture(run / name, os.getuid()) as source:
            data = read_bounded(source, MAX_SERIAL)
        summary = smoke_summary(data, guest, cpus) if mode == "smoke" else boot_summary(data, entry, gate=False)
        if json.dumps(entry.get("summary"), sort_keys=True) != json.dumps(summary, sort_keys=True):
            raise ProtocolError(f"saved summary differs from {name}")
        pairs.setdefault(str(cpus), {})[guest] = summary
    if cancelled:
        require_fields(manifest, status=event["status"])
        pairs["failure"] = event
        return (pairs, event["status"]) if with_status else pairs
    if json.dumps(pairs, sort_keys=True) != json.dumps(manifest.get("pairs"), sort_keys=True):
        raise ProtocolError("saved paired summary differs from serial data")
    wake_shapes = SHAPES if version < SUITE_VERSION else (1,)
    status = int(Result.UNQUALIFIED if mode == "smoke" and invalid_pairs(pairs, wake_shapes) else Result.PASS)
    require_fields(manifest, status=status)
    return (pairs, status) if with_status else pairs


def replay_gate(run, manifest):
    saved = manifest["pairs"]
    pairs, boots = [], manifest["boots"]

    def attempt(cpus, order):
        entries = []
        for guest in order:
            if not boots:
                raise EOFError("incomplete recorded pair")
            entry = boots.pop(0)
            name = f"{len(manifest['boots']) - len(boots) - 1:02d}-{serial_name(guest, cpus)}"
            require_fields(entry, guest=guest, cpus=cpus, serial=name)
            if "summary" not in entry:
                raise EOFError("incomplete recorded boot")
            if not entry.get("power") or entry["power"][0] != manifest["qualification"]["power"]:
                raise ProtocolError("boot power evidence differs from host qualification")
            with open_fixture(run / name, os.getuid()) as source:
                summary = boot_summary(read_bounded(source, MAX_SERIAL), entry, gate=True)
            if json.dumps(entry["summary"], sort_keys=True) != json.dumps(summary, sort_keys=True, default=float):
                raise ProtocolError(f"saved summary differs from {name}")
            entry = {**entry, "summary": summary}
            entries.append(entry)
        if manifest.get("failure") and len(pairs) == len(saved):
            raise EOFError("interrupted after recording both boots")
        return pair_summary(entries, cpus)

    boots = list(boots)
    try:
        status = int(run_pairs(attempt, pairs))
        if manifest.get("failure") is not None:
            if manifest["failure"].get("status") not in (130, 143):
                raise ProtocolError("recorded failure after a completed gate")
            status = manifest["failure"]["status"]
    except EOFError:
        event = manifest.get("failure")
        status = event.get("status") if isinstance(event, dict) else None
        if type(status) is not int or status not in (3, 4, 130, 143):
            raise ProtocolError("gate evidence stopped before a decision")
    if boots or json.dumps(pairs, sort_keys=True, default=float) != json.dumps(saved, sort_keys=True):
        raise ProtocolError("saved gate order or paired decisions differ from the evidence")
    require_fields(manifest, status=status)
    return {"pairs": pairs, "failure": manifest.get("failure"), "status": status}, status


class Parser(argparse.ArgumentParser):
    def error(self, message):
        raise ValueError(message)


def main():
    parser = Parser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--smoke", action="store_true", help="boot both guests under TCG")
    mode.add_argument("--gate", action="store_true", help="run the qualified KVM gate")
    mode.add_argument("--replay", type=Path, metavar="RUN", help="recompute a saved run")
    parser.add_argument("--kvm", action="store_true", help="use KVM for functional smoke only")
    args = parser.parse_args()
    if args.kvm and not args.smoke:
        parser.error("--kvm requires --smoke")
    if args.replay:
        pairs, status = replay(args.replay, with_status=True)
        print(json.dumps(pairs, indent=2, default=float))
        return status
    return execute("gate" if args.gate else "kvm-smoke" if args.kvm else "smoke")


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
