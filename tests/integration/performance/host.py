"""Read host qualification evidence and measure host interference."""

from contextlib import contextmanager
import os
from pathlib import Path
import re
import subprocess
import sys
import time

from runner import KVM_VERSION, command_output, process_group

SYS = Path("/sys")
PROC = Path("/proc")
SCHEDSTATS = "sudo sysctl -w kernel.sched_schedstats=1"


class Unavailable(ValueError):
    pass


def raw_ns():
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW)


def power():
    online = sorted(supply.name for supply in (SYS / "class/power_supply").glob("*")
                    if (supply / "online").is_file() and (supply / "online").read_text().strip() == "1")
    if not online:
        raise Unavailable("Plug in the laptop. No online AC supply was found.")
    try:
        profile = command_output(("powerprofilesctl", "get"))
    except (FileNotFoundError, ValueError, subprocess.SubprocessError) as error:
        raise Unavailable("Install and start power-profiles-daemon, then run powerprofilesctl get.") from error
    if profile not in ("performance", "balanced", "power-saver"):
        raise Unavailable("powerprofilesctl get did not report a recognized profile.")
    return {"online_supplies": online, "profile": profile}


def physical_cores(topology):
    packages = {}
    for cpu, package, core in sorted(topology):
        if package >= 0 and core >= 0:
            packages.setdefault(package, {}).setdefault(core, cpu)
    for cores in packages.values():
        if len(cores) >= 4:
            return sorted(cores.values())[:4]
    raise Unavailable("Allow four distinct physical cores on one package in the process CPU affinity.")


def schedstat(tid):
    fields = list(map(int, (PROC / str(tid) / "schedstat").read_text().split()))
    if len(fields) != 3 or min(fields) < 0:
        raise Unavailable("Invalid scheduler counters.")
    return fields


def pin_threads(pid, cores):
    threads = {}
    for path in (PROC / str(pid) / "task").glob("*/comm"):
        match = re.fullmatch(r"CPU ([0-9]+)/KVM", path.read_text().strip())
        if match:
            cpu = int(match[1])
            if cpu in threads:
                raise Unavailable(f"Duplicate KVM vCPU ID {cpu}.")
            threads[cpu] = int(path.parent.name)
    if sorted(threads) != list(range(len(cores))):
        raise Unavailable("Missing or unexpected KVM vCPU IDs.")
    for cpu, core in enumerate(cores):
        os.sched_setaffinity(threads[cpu], {core})
        if os.sched_getaffinity(threads[cpu]) != {core}:
            raise Unavailable(f"Could not pin KVM vCPU {cpu} to host CPU {core}.")
    return [{"tid": threads[cpu], "host_cpu": core} for cpu, core in enumerate(cores)]


@contextmanager
def on_cpu(cpu):
    original = os.sched_getaffinity(0)
    os.sched_setaffinity(0, {cpu})
    try:
        yield
    finally:
        os.sched_setaffinity(0, original)


def work():
    value = 1
    for _ in range(2_000_000):
        value = (value * 1664525 + 1013904223) & 0xffffffff
    return value


def control(cpu):
    with on_cpu(cpu):
        start = raw_ns()
        work()
        return raw_ns() - start


def delay_probe(cpu):
    with on_cpu(cpu), process_group(
        (sys.executable, "-B", "-c",
         "from host import work; print('ready', flush=True); work()"),
        cwd=Path(__file__).parent, stdout=subprocess.PIPE,
    ) as child:
        before = schedstat(os.getpid())
        work()
        ready, _ = child.communicate(timeout=10)
        after = schedstat(os.getpid())
    if child.returncode or ready != b"ready\n" or after[1] <= before[1]:
        raise Unavailable(f"Runnable-delay counter did not advance. Run {SCHEDSTATS} and retry.")
    return [before, after]


def qualify(version):
    if version != KVM_VERSION:
        raise Unavailable(f"QEMU {KVM_VERSION} is required. Run sudo apt install qemu-system-x86 ovmf.")
    cpuinfo = (PROC / "cpuinfo").read_text()
    flags = re.findall(r"^flags\s*:\s*(.*)$", cpuinfo, re.MULTILINE)
    if not flags or not {"constant_tsc", "nonstop_tsc", "rdtscp"} <= set(flags[0].split()):
        raise Unavailable("The host must report constant_tsc, nonstop_tsc and rdtscp.")
    supply = power()
    counters = PROC / "sys/kernel/sched_schedstats"
    if not counters.is_file() or counters.read_text().strip() != "1":
        raise Unavailable(f"Enable scheduler statistics. Run {SCHEDSTATS}.")
    topology = []
    for cpu in sorted(os.sched_getaffinity(0)):
        path = SYS / f"devices/system/cpu/cpu{cpu}/topology"
        topology.append([cpu, *(int((path / name).read_text()) for name in ("physical_package_id", "core_id"))])
    cores = physical_cores(topology)
    return {"power": supply, "topology": topology, "cores": cores, "delay_probe": delay_probe(cores[0])}


def snapshot(affinity):
    return [raw_ns(), [schedstat(row["tid"]) for row in affinity]]
