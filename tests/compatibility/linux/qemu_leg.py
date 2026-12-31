"""Boot the pinned Alpine x86-64 reference kernel on macOS."""

from http.server import BaseHTTPRequestHandler, HTTPServer
import io
import os
from pathlib import Path
import re
import select
import shutil
import subprocess
import tarfile
import tempfile
from threading import Thread
import time

from fixture import (
    CACHE, HERE, FixtureUnavailable, checked, get, network_deadline, private_cache, read_bounded,
    store_private,
)
from frames import MAX_STREAM, FrameError, parse

ISO_NAME = "alpine-virt-3.23.8-x86_64.iso"
ISO_URL = "https://dl-cdn.alpinelinux.org/alpine/v3.23/releases/x86_64/" + ISO_NAME
ISO_PIN = {
    "size": 71303168,
    "digest": "sha256:5e0879304cfbc433bcafd007f5ef88f6c717020bf739a7636b5d5598fd1b4671",
}
REPOSITORY = "https://dl-cdn.alpinelinux.org/alpine/v3.23/main"
GUEST_ROOT = "/tmp/axiom-reference"
GUEST_SOURCE = GUEST_ROOT + "/tests/compatibility/linux"
VM_SECONDS = 55
DONE = rb"\r?\nAXIOM_LINUX_VM_END ([0-9]{1,3})\r?\n"


class LegUnavailable(Exception):
    """The host cannot run the Linux reference leg."""


def check_tools():
    for tool in ("qemu-system-x86_64", "bsdtar"):
        if shutil.which(tool) is None:
            raise LegUnavailable(f"macOS QEMU leg needs {tool}")


def provision_iso():
    path = private_cache() / ISO_NAME
    try:
        with path.open("rb") as iso:
            checked(read_bounded(iso, ISO_PIN["size"]), ISO_PIN, "Alpine ISO")
    except FileNotFoundError:
        try:
            with network_deadline(20):
                iso = checked(get(ISO_URL, ISO_PIN["size"]), ISO_PIN, "Alpine ISO")
        except FixtureUnavailable as error:
            raise LegUnavailable(f"Alpine ISO unavailable: {error}") from error
        store_private(path, iso)
    return path


def bundle(suite, binary):
    output = io.BytesIO()
    with tarfile.open(fileobj=output, mode="w") as archive:
        for name in ("reference.py", "fixture.py", "frames.py", "recipe.py", "qemu_leg.py",
                     "busybox.lock.json", f"{suite}.recipe"):
            archive.add(HERE / name, f"tests/compatibility/linux/{name}", recursive=False)
        program = tarfile.TarInfo("binary")
        program.size = len(binary)
        archive.addfile(program, io.BytesIO(binary))
    return output.getvalue()


def serve(payload):
    class Handler(BaseHTTPRequestHandler):
        timeout = 5

        def do_GET(self):
            if self.path != "/bundle":
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *_args):
            pass

    return HTTPServer(("127.0.0.1", 0), Handler)


def read_until(pipe, marker, deadline, limit):
    data = bytearray()
    offset = 0
    while time.monotonic() < deadline:
        remaining = max(0, deadline - time.monotonic())
        if not select.select([pipe], [], [], remaining)[0]:
            break
        chunk = os.read(pipe.fileno(), 8192)
        if not chunk:
            break
        data.extend(chunk)
        if len(data) > limit:
            raise FrameError("QEMU serial output exceeded its limit")
        match = marker.search(data, offset)
        if match:
            return bytes(data[:match.start()]), match.groups()
        offset = max(0, len(data) - 256)

    tail = data[-1024:].decode("ascii", errors="replace").strip()
    raise LegUnavailable(f"QEMU stopped or timed out waiting for {marker.pattern!r}. {tail}")


def send(machine, command):
    machine.stdin.write(command.encode("ascii") + b"\n")
    machine.stdin.flush()


def guest_command(suite, port):
    return (
        f"(set -e; ip link set eth0 up; ip addr add 10.0.2.15/24 dev eth0;"
        " ip route add default via 10.0.2.2; echo 'nameserver 10.0.2.3' >/etc/resolv.conf;"
        f" echo {REPOSITORY} >/tmp/axiom-repositories;"
        " apk --repositories-file /tmp/axiom-repositories add --no-cache python3;"
        f" mkdir -p {GUEST_ROOT}; cd {GUEST_ROOT};"
        f" wget -q -O bundle.tar http://10.0.2.2:{port}/bundle; tar xf bundle.tar;"
        ") >/tmp/axiom-setup 2>&1; setup=$?;"
        " if [ \"$setup\" -ne 0 ]; then cat /tmp/axiom-setup;"
        " printf '\\nAXIOM_LINUX_VM_END 125\\n';"
        " else printf '\\nAXIOM_LINUX_VM_START\\n';"
        f" python3 -B {GUEST_SOURCE}/reference.py run {suite} {GUEST_ROOT}/binary --qemu-guest;"
        " rc=$?; printf '\\nAXIOM_LINUX_VM_END %s\\n' \"$rc\"; fi"
    )


def run_qemu(suite, recipe, binary):
    check_tools()
    iso = provision_iso()
    scratch_parent = CACHE.parent / "tmp"
    scratch_parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch_parent) as directory, serve(bundle(suite, binary)) as http:
        scratch = Path(directory)
        boot_files = ("boot/vmlinuz-virt", "boot/initramfs-virt")
        subprocess.run(("bsdtar", "-xf", iso, *boot_files), cwd=scratch, check=True, timeout=5)
        deadline = time.monotonic() + VM_SECONDS
        server = Thread(target=http.serve_forever, daemon=True)
        server.start()
        args = (
            "qemu-system-x86_64", "-machine", "q35,accel=tcg", "-cpu", "max", "-m", "512",
            "-smp", "2", "-display", "none", "-monitor", "none", "-serial", "stdio", "-no-reboot",
            "-nic", "user,model=virtio-net-pci", "-cdrom", iso,
            "-kernel", boot_files[0], "-initrd", boot_files[1],
            "-append", "modules=loop,squashfs,sd-mod,usb-storage quiet console=ttyS0,115200",
        )
        try:
            with subprocess.Popen(args, cwd=scratch, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.STDOUT) as machine:
                try:
                    read_until(machine.stdout, re.compile(rb"localhost login:"), deadline, 2**16)
                    send(machine, "root")
                    read_until(machine.stdout, re.compile(rb"localhost:~#"), deadline, 2**16)
                    send(machine, "stty -echo")
                    read_until(machine.stdout, re.compile(rb"localhost:~#"), deadline, 2**16)
                    send(machine, guest_command(suite, http.server_port))
                    output, (status,) = read_until(machine.stdout, re.compile(DONE), deadline, MAX_STREAM + 2**16)
                finally:
                    machine.kill()
                    machine.wait()
        finally:
            http.shutdown()
            server.join()

    if status == b"125":
        tail = output[-2048:].decode("ascii", errors="replace").strip()
        raise LegUnavailable(f"QEMU guest provisioning failed. {tail}")
    start = re.search(rb"\r?\nAXIOM_LINUX_VM_START\r?\n", output)
    if int(status) != 0 or start is None:
        tail = output[-2048:].decode("ascii", errors="replace").strip()
        raise FrameError(f"QEMU Linux leg failed with status {status.decode('ascii')}. {tail}")
    results = output[start.end():].replace(b"\r\n", b"\n")
    parse(io.BytesIO(results), tuple(case.name for case in recipe.cases))
    return results
