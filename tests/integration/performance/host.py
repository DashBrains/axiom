"""Read host qualification evidence and measure host interference."""

from contextlib import contextmanager
import os
from pathlib import Path
import re
import select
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
    online, batteries = [], {}
    for supply in sorted((SYS / "class/power_supply").glob("*")):
        try:
            if (supply / "type").read_text().strip() == "Battery":
                batteries[supply.name] = (supply / "status").read_text().strip()
            online_file = supply / "online"
            try:
                online_file.stat()
            except FileNotFoundError:
                if not supply.is_dir():
                    raise
                connected = None
            else:
                connected = online_file.read_text().strip()
        except OSError as error:
            raise Unavailable(f"Could not read power supply {supply.name}. {error}") from error
        if connected == "1":
            online.append(supply.name)
    if not online:
        raise Unavailable("Plug in the laptop. No online AC supply was found.")
    if "Discharging" in batteries.values():
        raise Unavailable("A battery is discharging. Connect a supply that can power the laptop.")
    try:
        profile = command_output(("powerprofilesctl", "get"))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise Unavailable("Install and start power-profiles-daemon, then run powerprofilesctl get.") from error
    if profile not in ("performance", "balanced", "power-saver"):
        raise Unavailable("powerprofilesctl get did not report a recognized profile.")
    return {"online_supplies": online, "batteries": batteries, "profile": profile}


def physical_cores(topology, l3=None):
    packages, caches = {}, {}
    for cpu, package, core in sorted(topology):
        if package >= 0 and core >= 0:
            packages.setdefault(package, {}).setdefault(core, cpu)
            if l3 and cpu in l3:
                caches.setdefault((package, l3[cpu]), {}).setdefault(core, cpu)
    for cores in (*caches.values(), *packages.values()):
        if len(cores) >= 4:
            return sorted(cores.values())[:4]
    raise Unavailable("Allow four distinct physical cores on one package in the process CPU affinity.")


def schedstat(tid):
    try:
        fields = list(map(int, (PROC / str(tid) / "schedstat").read_text().split()))
    except ValueError as error:
        raise Unavailable(f"Invalid scheduler counters for thread {tid}.") from error
    if len(fields) != 3 or min(fields) < 0:
        raise Unavailable("Invalid scheduler counters.")
    return fields


def pin_threads(pid, cores, housekeeping):
    threads, helpers = {}, []
    for path in sorted((PROC / str(pid) / "task").glob("*/comm")):
        tid = int(path.parent.name)
        try:
            name = path.read_text().strip()
        except (FileNotFoundError, ProcessLookupError):
            continue
        except OSError as error:
            raise Unavailable(f"Could not read QEMU thread {tid}. {error}") from error
        match = re.fullmatch(r"CPU ([0-9]+)/KVM", name)
        if match:
            cpu = int(match[1])
            if cpu in threads:
                raise Unavailable(f"Duplicate KVM vCPU ID {cpu}.")
            threads[cpu] = tid
        else:
            helpers.append(tid)
    if sorted(threads) != list(range(len(cores))):
        raise Unavailable("Missing or unexpected KVM vCPU IDs.")
    for tid in helpers:
        set_affinity(tid, housekeeping, allow_exit=True)
    for cpu, core in enumerate(cores):
        set_affinity(threads[cpu], [core])
    return [{"tid": threads[cpu], "host_cpu": core} for cpu, core in enumerate(cores)]


def set_affinity(tid, cpus, *, allow_exit=False):
    expected = set(cpus)
    try:
        os.sched_setaffinity(tid, expected)
        if os.sched_getaffinity(tid) != expected:
            raise Unavailable(f"Could not pin thread {tid} to host CPUs {sorted(expected)}.")
    except OSError as error:
        if not (allow_exit and isinstance(error, ProcessLookupError)):
            raise Unavailable(f"Could not pin thread {tid} to host CPUs {sorted(expected)}. {error}") from error


@contextmanager
def on_cpus(cpus):
    try:
        original = os.sched_getaffinity(0)
    except OSError as error:
        raise Unavailable(f"Could not read runner CPU affinity. {error}") from error
    try:
        set_affinity(0, cpus)
        yield
    finally:
        set_affinity(0, original)


def work():
    value = 1
    for _ in range(2_000_000):
        value = (value * 1664525 + 1013904223) & 0xffffffff
    return value


def control(cpu):
    with on_cpus([cpu]):
        start = raw_ns()
        work()
        return raw_ns() - start


def delay_probe(cpu):
    worker = ("import os, time\n"
              "os.write(1, b'ready\\n')\n"
              "if os.read(0, 1) != b'g': raise SystemExit(1)\n"
              "end = time.monotonic() + 0.5\n"
              "while time.monotonic() < end: pass\n")
    with on_cpus([cpu]), process_group(
        (sys.executable, "-E", "-S", "-B", "-c", worker),
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0,
    ) as child:
        if not select.select([child.stdout], [], [], 10)[0] or child.stdout.readline() != b"ready\n":
            raise Unavailable("The runnable-delay probe did not start.")
        before = schedstat(os.getpid())
        child.stdin.write(b"g")
        child.stdin.flush()
        work()
        child.wait(timeout=10)
        after = schedstat(os.getpid())
    if child.returncode or after[1] <= before[1]:
        raise Unavailable(f"Runnable-delay counter did not advance. Run {SCHEDSTATS} and retry.")
    return [before, after]


def cpu_list(path):
    cpus = []
    for part in path.read_text().strip().split(","):
        first, sep, last = part.partition("-")
        cpus.extend(range(int(first), int(last if sep else first) + 1))
    return cpus


def isolation(host, cores):
    selected = host["cores"]
    reserved = {sibling for cpu in selected for sibling in host["siblings"][str(cpu)]}
    housekeeping = sorted(set(host["allowed"]) - reserved)
    # A four-core laptop may have no spare core. Use the last selected CPU
    # there, keeping its sibling idle and preferring to spare vCPU 0.
    housekeeping = housekeeping or [selected[-1]]
    return {"reserved": sorted(reserved), "housekeeping": housekeeping,
            "shared_housekeeping": bool(set(housekeeping).intersection(cores))}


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
    topology, siblings, l3 = [], {}, {}
    allowed = sorted(os.sched_getaffinity(0))
    for cpu in allowed:
        base = SYS / f"devices/system/cpu/cpu{cpu}"
        path = base / "topology"
        topology.append([cpu, *(int((path / name).read_text()) for name in ("physical_package_id", "core_id"))])
        siblings[str(cpu)] = cpu_list(path / "thread_siblings_list")
        for cache in sorted((base / "cache").glob("index*")):
            if (cache / "level").read_text().strip() == "3":
                l3[cpu] = tuple(cpu_list(cache / "shared_cpu_list"))
                break
    cores = physical_cores(topology, l3)
    return {"power": supply, "topology": topology, "cores": cores, "allowed": allowed,
            "siblings": siblings, "l3": {str(cpu): list(group) for cpu, group in l3.items()},
            "delay_probe": delay_probe(cores[0])}


def snapshot(affinity):
    return [raw_ns(), [schedstat(row["tid"]) for row in affinity]]
