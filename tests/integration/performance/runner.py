"""Build the smoke inputs and capture a matched pair of guest boots."""

from hashlib import sha256
import os
from pathlib import Path
import platform
import re
import select
import shutil
import subprocess
import sys
from time import monotonic

from protocol import (
    DEMO, GUESTS, MAX_SERIAL, SHAPES, ProtocolError, check_guest, demonstration, parse,
    summarize,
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


def command_output(args, *, seconds=10):
    with process_group(args, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        stdout, stderr = child.communicate(timeout=seconds)
        if child.returncode:
            complaint = stderr.decode(errors="replace").strip().splitlines()
            if complaint:
                raise ProtocolError(complaint[-1])
            raise subprocess.CalledProcessError(child.returncode, args)
    return stdout.decode().strip()


def qemu_settings():
    settings = command_output(("/bin/bash", "-c", r'''
        set -euo pipefail
        repo_root=$PWD
        source tools/qemu-env.sh
        resolve_qemu_env x86_64
        printf '%s\0' "$qemu" "$ovmf_code" "$ovmf_vars"
    '''))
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
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            name, _, value = line.partition(":")
            if name.strip() == "model name":
                model = value.strip()
                break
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
        accel, cpu = "tcg,thread=multi", "qemu64,+rdrand"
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
    if guest == "linux":
        args.extend(("-kernel", KERNEL, "-initrd", "initramfs.cpio", "-append",
                     "console=ttyS0,115200 quiet transparent_hugepage=never oops=panic panic=-1"))
    return args


def initramfs(path, busybox, cpus):
    check_guest("linux", cpus)
    online = "0" if cpus == 1 else "0-3"
    init = f"""#!/busybox sh
set -e
/busybox mount -t sysfs sysfs /sys
online=$(/busybox cat /sys/devices/system/cpu/online)
[ "$online" = {online} ]
printf '\\nLinux: CPUs online: %s\\n' "$online"
/busybox cat /demo
exec /busybox poweroff -f
""".encode("ascii")
    entries = (
        ("sys", 0o040755, b""), ("busybox", 0o100755, busybox),
        ("init", 0o100755, init), ("demo", 0o100644, demonstration("linux", cpus)),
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

    def read(self, deadline):
        remaining = max(0, deadline - monotonic())
        if remaining == 0 or not select.select([self.child.stdout], [], [], remaining)[0]:
            raise TimeoutError("serial deadline expired")
        block = os.read(self.child.stdout.fileno(), 8192)
        if len(self.data) + len(block) > MAX_SERIAL:
            raise ProtocolError("serial output exceeded its limit")
        self.log.write(block)
        self.data.extend(block)
        return block

    def expect(self, marker, deadline):
        offset = self.cursor
        while True:
            end = self.data.find(marker, offset)
            if end >= 0:
                self.cursor = end + len(marker)
                return
            offset = max(self.cursor, len(self.data) - len(marker) + 1)
            if not self.read(deadline):
                raise ProtocolError(f"QEMU exited before {marker!r}")

    def send(self, command):
        self.child.stdin.write(command + b"\r")
        self.child.stdin.flush()

    def finish(self, deadline):
        while self.read(deadline):
            pass
        status = self.child.wait(timeout=max(0, deadline - monotonic()))
        if status:
            raise ProtocolError(f"QEMU exited {status}")
        return self.data


def boot(args, work, log, guest, cpus, boot_seconds=BOOT_SECONDS):
    check_guest(guest, cpus)
    with log.open("wb") as output, process_group(
        args, cwd=work, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
    ) as child:
        serial = Serial(child, output)
        deadline = monotonic() + boot_seconds
        if guest == "axiom":
            serial.expect(b"axiom> ", deadline)
            deadline = monotonic() + CASE_SECONDS
            serial.send(b"usermode sh")
            serial.expect(b"axiom$ ", deadline)
            for frame in demonstration(guest, cpus).splitlines():
                serial.send(b"echo " + frame)
                serial.expect(b"axiom$ ", deadline)
            serial.send(b"exit")
            serial.expect(b"usermode: exited with 0", deadline)
            serial.expect(b"axiom> ", deadline)
            serial.send(b"reboot")
            serial.expect(b"\r\nrebooting\r\n", deadline)
        return smoke_summary(serial.finish(deadline), guest, cpus)


def serial_name(guest, cpus):
    return f"{guest}-{cpus}.serial"


def smoke_summary(serial, guest, cpus):
    result = parse(serial, guest, cpus, DEMO)
    tail = result.tail.replace(b"\r\n", b"\n")
    lines = serial.replace(b"\r\n", b"\n").split(b"\n")
    if guest == "axiom":
        cpu_report = f"Axiom: CPUs: {cpus} entries, {cpus} up, 0 skipped".encode("ascii")
        if lines.count(cpu_report) != 1:
            raise ProtocolError("Axiom CPU bring-up did not match the requested topology")
        if tail != b"axiom$ exit\n\nusermode: exited with 0\naxiom> reboot\nrebooting\n":
            raise ProtocolError("unexpected Axiom shutdown transcript")
    else:
        online = b"0" if cpus == 1 else b"0-3"
        if lines.count(b"Linux: CPUs online: " + online) != 1:
            raise ProtocolError("Linux CPU bring-up did not match the requested topology")
        if not re.fullmatch(rb"\[ +[0-9]+\.[0-9]+\] reboot: Power down\n", tail):
            raise ProtocolError("unexpected Linux shutdown transcript")
    return {f"{name}/{cpu}": summarize(ticks)
            for (name, cpu), ticks in result.cases["demo"].ticks.items()}


def capture_pair(*, qemu, variables, image, busybox, work, run, cpus, boots):
    summaries = {}
    for guest in GUESTS:
        # Both guests see the same disk controller and firmware. Linux's disk is empty.
        disk = work / "boot.img"
        if guest == "axiom":
            shutil.copyfile(image, disk)
        else:
            with disk.open("wb") as output:
                output.truncate(image.stat().st_size)
            initramfs(work / "initramfs.cpio", busybox, cpus)
        shutil.copyfile(variables, work / "vars.fd")
        (work / "vars.fd").chmod(0o600)
        args = qemu_args(qemu, guest, cpus, "smoke")
        entry = {"guest": guest, "cpus": cpus, "affinity": None, "controls": None,
                 "qemu": ["qemu-system-x86_64", *args[1:]], "serial": serial_name(guest, cpus),
                 "images": {"disk": digest(disk), "firmware_code": digest(work / "code.fd"),
                            "firmware_vars": digest(work / "vars.fd")}}
        if guest == "linux":
            entry["images"].update(kernel=digest(work / KERNEL), initramfs=digest(work / "initramfs.cpio"))
        boots.append(entry)
        entry["summary"] = summaries[guest] = boot(args, work, run / entry["serial"], guest, cpus)
    return summaries
