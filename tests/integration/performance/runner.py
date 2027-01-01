"""Build the smoke inputs and capture a matched pair of guest boots."""

from contextlib import suppress
from hashlib import sha256
import os
from pathlib import Path
import platform
import re
import select
import shutil
import subprocess
import sys
from tempfile import TemporaryFile
from time import monotonic, sleep

from protocol import (
    MAX_SERIAL, PREFIX, VERSION, Case, ProtocolError, Series, cases_for, check_guest, parse,
    has_wait_sets, mixed_prefixes, summarize,
)

ROOT = Path(__file__).resolve().parents[3]
sys.path.append(str(ROOT / "tests/compatibility/linux"))
from alpine import KERNEL, extract_boot
from fixture import fetch
from processes import process_group

MACHINE = "pc-q35-8.2"
KVM_VERSION = "8.2.2"
BOOT_SECONDS = 120
CASE_SECONDS = 60
STAMP_INTERVAL_NS = 4_000_000_000


class QemuExit(ProtocolError):
    pass


def command_output(args, *, seconds=10):
    with process_group(args, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        stdout, stderr = child.communicate(timeout=seconds)
        if child.returncode:
            error = ProtocolError(f"{Path(args[0]).name} exited {child.returncode}")
            error.diagnostics = diagnostic_tail(stderr or stdout)
            raise error
    return stdout.decode().strip()


def diagnostic_tail(data):
    lines = [line.decode(errors="replace")[:400] for line in data.splitlines()
             if line.strip() and not line.startswith(b"AXIOM_PERF sample ")]
    failures = ("panic", "probe failed", "illegal instruction")
    earlier = [line for line in lines[:-16] if any(word in line.lower() for word in failures)]
    return earlier[-4:] + lines[-16:]


def qemu_settings(accelerator="tcg"):
    settings = command_output(("/bin/bash", "-c", r'''
        set -euo pipefail
        repo_root=$PWD
        source tools/qemu-env.sh
        AXIOM_ACCEL=$1
        AXIOM_CPUS=1
        resolve_qemu_env x86_64
        printf '%s\0' "$qemu" "$ovmf_code" "$ovmf_vars"
    ''', "performance", accelerator))
    qemu, code, variables, _ = settings.split("\0")
    executable = shutil.which(qemu)
    if executable is None:
        raise ProtocolError("QEMU executable is unavailable")
    return str(Path(executable).absolute()), ROOT / code, ROOT / variables


def digest(path):
    checksum = sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(2**20), b""):
            checksum.update(block)
    return checksum.hexdigest()


def host_info():
    model = platform.machine()
    microcode = None
    if sys.platform == "linux":
        first_cpu = Path("/proc/cpuinfo").read_text().split("\n\n", 1)[0]
        fields = {name.strip(): value.strip() for name, _, value in
                  (line.partition(":") for line in first_cpu.splitlines())}
        model, microcode = fields.get("model name", model), fields.get("microcode")
        microcode_path = Path("/sys/devices/system/cpu/cpu0/microcode/version")
        if microcode_path.is_file():
            microcode = microcode_path.read_text().strip()
    elif sys.platform == "darwin":
        model = command_output(("sysctl", "-n", "machdep.cpu.brand_string"))
    return {"cpu_model": model, "microcode": microcode, "os": sys.platform,
            "kernel_version": platform.release()}


def qemu_args(qemu, guest, cpus, mode):
    check_guest(guest, cpus)
    if mode == "smoke":
        # QEMU 8.2.2 tests the wrong CPUID word when translating RDPID.
        accel, cpu = "tcg,thread=multi", "qemu64,+rdrand,+rdtscp,-rdpid"
    elif mode == "gate":
        accel, cpu = "kvm,kernel-irqchip=on", "host,+invtsc"
    else:
        raise ValueError("unknown QEMU mode")
    args = [
        qemu, "-machine", MACHINE, "-accel", accel, "-cpu", cpu, "-m", "256M", "-mem-prealloc",
        "-smp", f"cpus={cpus},sockets=1,cores={cpus},threads=1",
        "-drive", "if=pflash,format=raw,readonly=on,file=code.fd",
        "-drive", "if=pflash,format=raw,file=vars.fd",
        "-drive", "if=none,id=boot,format=raw,file=boot.img,snapshot=on",
        "-device", "ide-hd,drive=boot,bus=ide.0",
        "-display", "none", "-monitor", "none", "-serial", "stdio", "-nic", "none", "-no-reboot",
    ]
    if mode == "smoke":
        args.extend(("-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"))
    if cpus == 1:
        args.extend(("-drive", "if=none,id=data,format=raw,file=performance-data.img,readonly=on",
                     "-device", "virtio-blk-pci,drive=data,serial=axiom-data,disable-legacy=on"))
    if guest == "linux":
        args.extend(("-kernel", KERNEL, "-initrd", "initramfs.cpio", "-append",
                     "console=ttyS0,115200 quiet transparent_hugepage=never oops=panic panic=-1"))
    return args


def initramfs(path, busybox, probe, cpus):
    check_guest("linux", cpus)
    online = "0" if cpus == 1 else "0-3"
    init = f"""#!/busybox sh
set -e
/busybox mount -t sysfs sysfs /sys
/busybox mount -t proc proc /proc
online=$(/busybox cat /sys/devices/system/cpu/online)
[ "$online" = {online} ]
printf '\\nLinux: CPUs online: %s\\n' "$online"
/performance {cpus}
exec /busybox poweroff -f
""".encode("ascii")
    entries = (
        ("sys", 0o040755, b""), ("proc", 0o040755, b""), ("busybox", 0o100755, busybox),
        ("init", 0o100755, init), ("performance", 0o100755, probe),
        ("TRAILER!!!", 0, b""),
    )
    # Linux accepts uncompressed newc with four-byte alignment and zero mtime.
    with path.open("wb") as output:
        for inode, (name, mode, data) in enumerate(entries, 1):
            name = name.encode("ascii") + b"\0"
            fields = (inode, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name), 0)
            output.write(b"070701" + "".join(f"{value:08x}" for value in fields).encode("ascii"))
            output.write(name)
            output.write(b"\0" * (-output.tell() % 4))
            output.write(data)
            output.write(b"\0" * (-output.tell() % 4))


class Serial:
    def __init__(self, child, log):
        self.child = child
        self.log = log
        self.data = bytearray()
        self.cursor = 0

    def read(self, deadline, observed=None):
        remaining = max(0, deadline - monotonic())
        if remaining == 0 or not select.select([self.child.stdout], [], [], remaining)[0]:
            raise TimeoutError("serial deadline expired")
        block = os.read(self.child.stdout.fileno(), 8192)
        if block and observed:
            observed(len(self.data) + len(block))
        if len(self.data) + len(block) > MAX_SERIAL:
            raise ProtocolError("serial output exceeded its limit")
        self.log.write(block)
        self.data.extend(block)
        return block

    def frame(self, row, deadline, *, fields=False, clock=None):
        # Include the line ending so a longer case name cannot match a prefix.
        marker = b"\n" + PREFIX + b" " + row.encode("ascii")
        payload = rb" ([^\r\n]+)" if fields else b""
        pattern = re.compile(re.escape(marker) + payload + rb"\r?\n")
        offset = self.cursor
        arrivals = []
        observe = (lambda end: arrivals.append((end, clock()))) if clock else None
        while True:
            match = pattern.search(self.data, offset)
            if match is not None:
                self.cursor = match.end() - 1
                if clock:
                    # Match the complete reply, then date its first byte. Echoes
                    # and console chatter cannot supply the timestamp.
                    return next((stamp for end, stamp in arrivals if end > match.start() + 1), None)
                return match[1] if fields else None
            offset = max(self.cursor, len(self.data) - len(marker) - 96)
            if not self.read(deadline, observe):
                self.check_exit(deadline)
                raise ProtocolError(f"QEMU exited before {marker!r}")

    def check_exit(self, deadline):
        status = self.child.wait(timeout=max(0, deadline - monotonic()))
        if status:
            raise QemuExit(f"QEMU exited {status}")

    def finish(self, deadline):
        while self.read(deadline):
            pass
        self.check_exit(deadline)
        return self.data

    def send(self, command):
        self.child.stdin.write(command + b"\n")
        self.child.stdin.flush()


def bracket(serial, phase, clock):
    bounds = []
    for index in range(2):
        sent = clock()
        if index == 1:
            remaining = STAMP_INTERVAL_NS - (sent - bounds[0][1])
            while remaining > 0:
                sleep(remaining / 1_000_000_000)
                sent = clock()
                remaining = STAMP_INTERVAL_NS - (sent - bounds[0][1])
        serial.send(str(index).encode("ascii"))
        received = serial.frame(f"stamp {phase} {index}", monotonic() + CASE_SECONDS,
                                fields=True, clock=clock)
        if received is None:
            raise ProtocolError("stamp reply arrived before its command")
        bounds.append([sent, received])
    return bounds


def clock_cases(guest, cpus, *, wait_sets=True):
    cost = Case("stamp-cost", tuple(Series("stamp-cost", cpu, 4096) for cpu in range(cpus)))
    return (cost, *cases_for(guest, cpus, wait_sets=wait_sets))


def boot(args, work, log, guest, cpus, boot_seconds=BOOT_SECONDS, *, clock=None, setup=None, sample=None, evidence=None):
    from host import Unavailable

    check_guest(guest, cpus)
    with log.open("wb") as output, TemporaryFile(dir=work) as stderr, process_group(
        args, cwd=work, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr, bufsize=0,
    ) as child:
        serial = Serial(child, output)
        phase = "boot"
        try:
            serial.frame(f"{VERSION} boot {guest} {cpus}", monotonic() + boot_seconds)
            if setup:
                setup(child.pid)
            phase = "clock setup"
            serial.send(b"c" if clock else b"s")
            if clock:
                flags = serial.frame("clock", monotonic() + CASE_SECONDS, fields=True)
                if re.fullmatch(rb"[01] 0 [01]", flags):
                    raise Unavailable(f"{guest} guest does not expose RDTSCP.")
                evidence["before"] = bracket(serial, "before", clock)
            for case in cases_for(guest, cpus):
                phase = f"case {case.name}"
                serial.frame(phase, monotonic() + CASE_SECONDS)
                before = sample() if sample else None
                serial.send(b"g")
                serial.frame(f"case-end {case.name}", monotonic() + CASE_SECONDS)
                if sample:
                    evidence.setdefault("cases", {})[case.name] = [before, sample()]
            if clock:
                phase = "clock check"
                serial.frame("ready after", monotonic() + CASE_SECONDS)
                evidence["after"] = bracket(serial, "after", clock)
            phase = "shutdown"
            serial.finish(monotonic() + CASE_SECONDS)
            phase = "serial validation"
            return serial.data if clock else smoke_summary(serial.data, guest, cpus)
        except (ProtocolError, Unavailable, OSError, subprocess.TimeoutExpired) as cause:
            if isinstance(cause, BrokenPipeError):
                with suppress(subprocess.TimeoutExpired):
                    child.wait(timeout=0.2)
            status = child.poll()
            if status is not None or isinstance(cause, BrokenPipeError):
                with suppress(OSError, ProtocolError):
                    while select.select([child.stdout], [], [], 0)[0] and serial.read(monotonic() + 0.01):
                        pass
            outcome = f"QEMU status {status}" if status is not None else "QEMU still running"
            detail = f"{guest}/{cpus} {phase} ({outcome}): {cause}"
            end = stderr.seek(0, os.SEEK_END)
            stderr.seek(max(0, end - 16384))
            complaints = stderr.read()
            diagnostics = diagnostic_tail(complaints)
            if diagnostics:
                output.write(("\nQEMU stderr:\n" + "\n".join(diagnostics) + "\n").encode())

            if clock and phase == "boot" and isinstance(cause, QemuExit) \
                    and re.search(rb"(?m)^qemu[^:\n]*: (?!warning)", complaints):
                error_type = Unavailable
                detail = f"QEMU could not launch KVM. {detail}"
            elif isinstance(cause, Unavailable):
                error_type = Unavailable
            elif isinstance(cause, (TimeoutError, subprocess.TimeoutExpired)):
                error_type = TimeoutError
            else:
                error_type = ProtocolError
            failure = error_type(detail)
            failure.diagnostics = diagnostic_tail(serial.data)
            if diagnostics:
                failure.diagnostics += ["QEMU stderr:", *diagnostics]
            raise failure from cause


def serial_name(guest, cpus):
    return f"{guest}-{cpus}.serial"


def smoke_summary(serial, guest, cpus, *, result=None, convert=lambda ticks: ticks):
    wait_sets = has_wait_sets(serial)
    if result is None:
        result = parse(serial, guest, cpus, cases_for(guest, cpus, wait_sets=wait_sets))
    tail = result.tail.replace(b"\r\n", b"\n")
    lines = serial.replace(b"\r\n", b"\n").split(b"\n")
    if guest == "axiom":
        cpu_report = f"Axiom: CPUs: {cpus} entries, {cpus} up, 0 skipped".encode("ascii")
        if lines.count(cpu_report) != 1:
            raise ProtocolError("Axiom CPU bring-up did not match the requested topology")
        if re.search(rb"objects: (release of|giving back a reference to) [^\n]* failed: ", serial):
            raise ProtocolError("Axiom reported a failed object release")
        if tail != b"rebooting\n":
            raise ProtocolError("unexpected Axiom shutdown transcript")
    else:
        online = b"0" if cpus == 1 else b"0-3"
        if lines.count(b"Linux: CPUs online: " + online) != 1:
            raise ProtocolError("Linux CPU bring-up did not match the requested topology")
        if not re.fullmatch(rb"\[ +[0-9]+\.[0-9]+\] reboot: Power down\n", tail):
            raise ProtocolError("unexpected Linux shutdown transcript")
    counters = result.cases["message-round-trip"].counters
    if counters[("untimed-exchanges", 0)] != 1:
        raise ProtocolError("message-round-trip: expected one untimed exchange")
    for case in ("message-round-trip", "switch", "futex-wake"):
        if result.cases[case].counters.get(("inactive-nudges", 0), 0) != 0:
            raise ProtocolError(f"{case}: Axiom nudged an inactive CPU")
    rounds = 512 + 4096 + 1
    if cpus == 1:
        faults = result.cases["page-fault"].counters["verified-faults", 0]
        if faults != 256 + 4096 + 1:
            raise ProtocolError("page-fault: expected one verified fault per round")
        uid = result.cases["forwarded-getuid"].counters
        if uid["uid-returns", 0] != rounds:
            raise ProtocolError("forwarded-getuid: missing checked returns")
        if guest == "axiom" and uid["service-answers", 0] != rounds:
            raise ProtocolError("forwarded-getuid: missing service answers")
    switch = result.cases["switch"].counters
    for cpu in range(cpus):
        if min(switch["initiator-switches", cpu], switch["responder-switches", cpu]) < rounds:
            raise ProtocolError(f"switch: missing turns on CPU {cpu}")
        if switch["request-zero-wakes", cpu] > 15 * rounds or switch["reply-zero-wakes", cpu] > rounds:
            raise ProtocolError(f"switch: inconsistent wake counts on CPU {cpu}")
    summaries = {f"{name}/{cpu}": {key: value if key == "count" else convert(value)
                                    for key, value in summarize(ticks).items()}
                 for case in result.cases.values() for (name, cpu), ticks in case.ticks.items()}
    if cpus == 4:
        size = result.cases["shared-memory"].counters["bytes-per-sample", 1]
        if size != 4 * 1024 * 1024:
            raise ProtocolError("shared-memory: expected 4 MiB per sample")
        summaries["shared-memory-4/1"]["bytes_per_sample"] = size
        for prefix in mixed_prefixes(guest, wait_sets=wait_sets):
            for pairs in (1, 4):
                name = f"{prefix}-{pairs}p"
                counters = result.cases[name].counters
                overlap = counters["overlap-blocks", 0]
                if not 1 <= overlap <= 256 or (pairs == 1 and overlap != 256):
                    raise ProtocolError(f"{name}: missing overlap evidence")
                if counters.get(("inactive-nudges", 0), 0):
                    raise ProtocolError(f"{name}: Axiom nudged an inactive CPU")
                totals = []
                for cpu in range(pairs):
                    rpcs, cycles = (counters[key, cpu] for key in ("rpcs", "memory-cycles"))
                    if (rpcs, cycles) != ((16 + 256) * 64, (16 + 256) * 4):
                        raise ProtocolError(f"{name}: wrong operation totals on CPU {cpu}")
                    totals.append({"cpu": cpu, "rpcs": rpcs, "memory_cycles": cycles})
                summaries[f"{name}-4/0"].update(overlap_blocks=overlap, operations=totals)
    wake = result.cases["futex-wake"]
    attempts, zeros, acks = (wake.counters[name, 0] for name in ("attempts", "zero-wakes", "waiter-acks"))
    if acks != rounds or attempts != acks + zeros or zeros > 15 * acks:
        raise ProtocolError("futex-wake: inconsistent wake and acknowledgement counts")

    key = (f"futex-wake-{cpus}", 0)
    groups = ([], [])
    for ticks, ran in zip(wake.ticks[key], wake.waiter_ran[key], strict=True):
        groups[ran].append(ticks)
    if len(groups[1]) != wake.counters["waiter-ran", 0]:
        raise ProtocolError("futex-wake: waiter-ran count differs from sample tags")
    wake_summary = summaries[f"{key[0]}/0"]
    for name, samples in zip(("waiter-did-not-run", "waiter-ran"), groups, strict=True):
        wake_summary[name] = {"count": len(samples), "p50": convert(summarize(samples)["p50"]) if samples else None}
    wake_summary.update(attempts=attempts, zero_wakes=zeros, invalid=100 * zeros > attempts)
    return summaries


def capture_guest(*, qemu, variables, image, busybox, probe, work, run, cpus, guest, entry, mode, **options):
    # Both guests see the same disk controller and firmware. Linux's disk is empty.
    disk = work / "boot.img"
    if guest == "axiom":
        shutil.copyfile(image, disk)
    else:
        with disk.open("wb") as output:
            output.truncate(image.stat().st_size)
        initramfs(work / "initramfs.cpio", busybox, probe, cpus)
    shutil.copyfile(variables, work / "vars.fd")
    (work / "vars.fd").chmod(0o600)
    args = qemu_args(qemu, guest, cpus, mode)
    entry.update(qemu=args, images={"disk": digest(disk), "firmware_code": digest(work / "code.fd"),
                                   "firmware_vars": digest(work / "vars.fd")})
    if guest == "linux":
        entry["images"].update(kernel=digest(work / KERNEL), initramfs=digest(work / "initramfs.cpio"))
    if cpus == 1:
        entry["images"]["data_disk"] = digest(work / "performance-data.img")
    return boot(args, work, run / entry["serial"], guest, cpus, **options)
