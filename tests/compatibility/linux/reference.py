"""Run the fixtures on Ubuntu x86-64 and compare their result streams."""

import argparse
import gzip
import os
from pathlib import Path
import platform
import resource
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import zlib

from fixture import BadFixture, CACHE, FixtureUnavailable, HERE, checked, fetch, load_lock, read_bounded
from frames import MAX_OUTPUT, FrameError, compare, encode
from qemu_leg import LegUnavailable, check_tools, run_qemu
from recipe import load_recipe

CASE_SECONDS = 5


def check_host(qemu_guest=False):
    if sys.platform == "darwin" and not qemu_guest:
        check_tools()
        return
    if sys.platform != "linux" or platform.machine() != "x86_64":
        raise LegUnavailable("need x86-64 Linux with chroot access")
    release = platform.freedesktop_os_release()
    expected = ("alpine", "3.23.8") if qemu_guest else ("ubuntu", "24.04")
    if (release.get("ID"), release.get("VERSION_ID")) != expected:
        raise LegUnavailable(f"need {expected[0]} {expected[1]}")
    if os.getuid() != 0 or os.getgid() != 0 or os.geteuid() != 0 or os.getegid() != 0:
        raise LegUnavailable("need UID and GID 0 for the Linux chroot")


def host_path(root, guest_path):
    return root / guest_path.relative_to("/")


def stage(root, recipe, binary):
    for entry in recipe.entries:
        destination = host_path(root, entry.path)
        match entry.kind:
            case "dir":
                destination.mkdir()
            case "file":
                destination.write_bytes(entry.contents)
            case "null":
                os.mknod(destination, stat.S_IFCHR | entry.mode, os.makedev(1, 3))
            case "exe":
                destination.write_bytes(binary)
        destination.chmod(entry.mode)


def capture(root, recipe, case):
    def enter_chroot():
        os.chroot(root)
        os.chdir(recipe.cwd)
        os.setgroups([])
        os.umask(recipe.umask)
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
        resource.setrlimit(resource.RLIMIT_FSIZE, (MAX_OUTPUT + 1, MAX_OUTPUT + 1))

    args = (str(recipe.executable), *case.args)
    with (host_path(root, recipe.null).open("rb") as stdin,
          tempfile.TemporaryFile(dir=root.parent) as stdout,
          tempfile.TemporaryFile(dir=root.parent) as stderr):
        with subprocess.Popen(args, env=recipe.env, stdin=stdin, stdout=stdout, stderr=stderr,
                              preexec_fn=enter_chroot, start_new_session=True) as child:
            try:
                status = child.wait(timeout=CASE_SECONDS)
            except subprocess.TimeoutExpired as error:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
                raise FrameError(f"{case.name}: Linux case timed out") from error

        stdout.seek(0)
        stderr.seek(0)
        out = stdout.read(MAX_OUTPUT + 1)
        err = stderr.read(MAX_OUTPUT + 1)
    if len(out) > MAX_OUTPUT or len(err) > MAX_OUTPUT:
        raise FrameError(f"{case.name}: Linux case exceeded output limit")
    if status < 0:
        raise FrameError(f"{case.name}: Linux case died with signal {-status}")
    return encode(case.name, out, err, bytes((0, status)))


def run(recipe, binary):
    scratch_parent = CACHE.parent / "tmp"
    scratch_parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch_parent) as scratch:
        root = Path(scratch) / "root"
        root.mkdir()
        root.chmod(0o755)
        stage(root, recipe, binary)
        content = b"".join(frame for case in recipe.cases for frame in capture(root, recipe, case))
    sys.stdout.buffer.write(content)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("fetch", help="verify and cache BusyBox")
    commands.add_parser("check-host", help="check whether the Linux leg can run here")
    runner = commands.add_parser("run", help="run one recipe on Linux and emit its frames to stdout")
    runner.add_argument("suite", choices=("applets", "probe"))
    runner.add_argument("binary", type=Path, help="path to the verified applet or locally built probe")
    runner.add_argument("--qemu-guest", action="store_true", help=argparse.SUPPRESS)
    comparator = commands.add_parser("compare", help="validate and compare two complete frame streams")
    comparator.add_argument("suite", choices=("applets", "probe"))
    comparator.add_argument("reference", type=Path)
    comparator.add_argument("candidate", type=Path)
    args = parser.parse_args()

    try:
        if args.command == "fetch":
            print(fetch())
            return 0
        if args.command in ("check-host", "run"):
            check_host(getattr(args, "qemu_guest", False))
        if args.command == "check-host":
            return 0
        recipe = load_recipe(HERE / f"{args.suite}.recipe")
        if args.command == "run":
            with args.binary.open("rb") as source:
                if args.suite == "applets":
                    pin = load_lock()["executable"]
                    binary = checked(read_bounded(source, pin["size"]), pin, "BusyBox")
                else:
                    binary = read_bounded(source, 2**21)
            if sys.platform == "darwin":
                sys.stdout.buffer.write(run_qemu(args.suite, recipe, binary))
            else:
                run(recipe, binary)
        else:
            compare(args.reference, args.candidate, tuple(case.name for case in recipe.cases))
            print(f"{args.suite}: {len(recipe.cases)} case results match")
    except FixtureUnavailable as error:
        print(f"fixture unavailable: {error}", file=sys.stderr)
        return 3
    except (BadFixture, gzip.BadGzipFile, tarfile.TarError, zlib.error) as error:
        print(f"fixture verification failed: {error}", file=sys.stderr)
        return 4
    except LegUnavailable as error:
        print(f"Linux leg absent: {error}. Comparison incomplete.", file=sys.stderr)
        return 5
    except (ValueError, OSError, subprocess.SubprocessError, EOFError) as error:
        print(f"Linux reference failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
