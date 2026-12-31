from hashlib import sha256
from http.client import BadStatusLine, HTTPResponse, IncompleteRead, InvalidURL
from io import BytesIO, StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import gzip
import os
import select
import signal
import ssl
import subprocess
import sys
import tarfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError, URLError

import fixture
import qemu_leg
import reference
from frames import FrameError, compare, encode, parse
from recipe import load_recipe


def frame(name, sequence, stream=b"out", data=b"61"):
    return b"LINUX_FRAME case=%b stream=%b seq=%d hex=%b\n" % (
        name.encode("ascii"), stream, sequence, data,
    )


def case(name, data=b"a"):
    return b"".join(encode(name, data, b"", b"\0\0"))


class FramesTest(unittest.TestCase):
    names = ("echo", "ls")

    def compare(self, candidate):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            reference = root / "reference.frames"
            reference.write_bytes(case("echo") + case("ls"))
            actual = root / "candidate.frames"
            actual.write_bytes(candidate)
            compare(reference, actual, self.names)

    def test_changed_byte(self):
        with self.assertRaisesRegex(FrameError, "echo out: byte 0 differs, expected 0x61, got 0x62"):
            self.compare(case("echo", b"b") + case("ls"))

    def test_missing_case(self):
        with self.assertRaisesRegex(FrameError, "missing case ls"):
            self.compare(case("echo"))

    def test_missing_last_frame(self):
        with self.assertRaisesRegex(FrameError, "ls: missing terminal frame"):
            self.compare(case("echo") + frame("ls", 0))

    def test_duplicate(self):
        with self.assertRaisesRegex(FrameError, "echo: duplicate sequence 0"):
            self.compare(frame("echo", 0) + case("echo") + case("ls"))
        with self.assertRaisesRegex(FrameError, "duplicate case echo"):
            self.compare(case("echo") + case("ls") + case("echo"))

    def test_wrong_order(self):
        with self.assertRaisesRegex(FrameError, "wrong case order, expected echo, got ls"):
            self.compare(case("ls") + case("echo"))
        with self.assertRaisesRegex(FrameError, "echo: wrong sequence order, expected 0, got 1"):
            self.compare(frame("echo", 1) + frame("echo", 0) + case("ls"))

    def test_unknown_name(self):
        with self.assertRaisesRegex(FrameError, "unknown case other"):
            self.compare(case("other") + case("ls"))

    def test_bad_syntax_and_terminal(self):
        good = frame("echo", 0)
        for bad in (
            good[:-1], good.replace(b"seq=0", b"seq=00"), good.replace(b"hex=61", b"hex=6A"),
            good.replace(b"hex=61", b"hex=6"), good.replace(b"hex=61", b"hex=" + b"61" * 129),
            good.replace(b"hex=61", b"hex="), good.replace(b"stream=out", b"stream=stdout"),
        ):
            with self.subTest(bad=bad), self.assertRaisesRegex(FrameError, "invalid frame syntax"):
                parse(BytesIO(bad), self.names)
        for terminal in (b"00", b"0100", b"02", b"0300"):
            with self.subTest(terminal=terminal), self.assertRaisesRegex(FrameError, "invalid terminal"):
                parse(BytesIO(frame("echo", 0, b"result", terminal)), self.names)
        with self.assertRaisesRegex(FrameError, "frame after terminal result"):
            parse(BytesIO(case("echo") + frame("echo", 2)), self.names)

    def test_chunking_and_transport_failure(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            a = root / "a"
            b = root / "b"
            a.write_bytes(case("echo", b"ab") + case("ls"))
            b.write_bytes(
                frame("echo", 0, data=b"61") + frame("echo", 1, data=b"62")
                + frame("echo", 2, b"result", b"0000") + case("ls")
            )
            compare(a, b, self.names)
            failure = frame("echo", 0, b"result", b"020100")
            a.write_bytes(failure + case("ls"))
            b.write_bytes(failure + case("ls"))
            with self.assertRaisesRegex(FrameError, "echo: transport failure 1"):
                compare(a, b, self.names)

    def test_approved_differences_require_one_exact_linux_line(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            linux, axiom, differences = (root / name for name in ("linux", "axiom", "changes"))
            linux.write_bytes(case("echo", b"operation = -14\nother = 65\n"))
            axiom.write_bytes(case("echo", b"operation = 1\nother = 65\n"))
            row = b"echo\toperation = -14\toperation = 1\n"
            differences.write_bytes(row)
            compare(linux, axiom, ("echo",), differences)
            for changes, error in (
                (row * 2, "invalid or duplicate difference"),
                (row.replace(b"-14", b"-12"), "expected one Linux line"),
                (row.replace(b"operation = 1", b"another = 1"), "invalid or duplicate difference"),
            ):
                differences.write_bytes(changes)
                with self.subTest(changes=changes), self.assertRaisesRegex(FrameError, error):
                    compare(linux, axiom, ("echo",), differences)
            differences.write_bytes(row)
            axiom.write_bytes(case("echo", b"operation = 1\nother = 97\n"))
            with self.assertRaisesRegex(FrameError, "other = 65.*other = 97"):
                compare(linux, axiom, ("echo",), differences)
            axiom.write_bytes(b"".join(encode("echo", b"operation = 1\nother = 65\n", b"", b"\x00\x01")))
            with self.assertRaisesRegex(FrameError, "echo result: byte 1 differs"):
                compare(linux, axiom, ("echo",), differences)


class FixtureTest(unittest.TestCase):
    def test_bounds_and_digest(self):
        blob = b"ELF"
        pin = {"size": len(blob), "digest": "sha256:" + sha256(blob).hexdigest()}
        self.assertEqual(fixture.checked(blob, pin, "binary"), blob)
        with self.assertRaisesRegex(fixture.BadFixture, "input exceeds"):
            fixture.read_bounded(BytesIO(blob), 2)
        with self.assertRaisesRegex(fixture.BadFixture, "size"):
            fixture.checked(b"EL", pin, "binary")
        with self.assertRaisesRegex(fixture.BadFixture, "digest"):
            fixture.checked(b"ELZ", pin, "binary")

    def test_extract_exact_member(self):
        binary = b"ELF"
        pin = {"size": len(binary), "digest": "sha256:" + sha256(binary).hexdigest()}

        def archive(target="bin/[", duplicate=False):
            raw = BytesIO()
            with tarfile.open(fileobj=raw, mode="w") as tar:
                alias = tarfile.TarInfo("bin/busybox")
                alias.type = tarfile.LNKTYPE
                alias.linkname = target
                tar.addfile(alias)
                if duplicate:
                    tar.addfile(alias)
                member = tarfile.TarInfo("bin/[")
                member.size = len(binary)
                tar.addfile(member, BytesIO(binary))
            data = raw.getvalue()
            return gzip.compress(data), len(data)

        tar, size = archive()
        self.assertEqual(fixture.extract(tar, size, pin), binary)
        with self.assertRaisesRegex(fixture.BadFixture, "exceeds"):
            fixture.extract(tar, size - 1, pin)
        with self.assertRaisesRegex(fixture.BadFixture, "unexpected bin/busybox"):
            fixture.extract(*archive("../outside"), pin)
        with self.assertRaisesRegex(fixture.BadFixture, "duplicate tar member"):
            fixture.extract(*archive(duplicate=True), pin)

    def test_redirect_drops_authorization(self):
        redirect = HTTPError(
            fixture.TOKEN_URL, 307, "", {"Location": "https://cdn.example/blob"}, BytesIO(b"unread")
        )
        with patch("fixture.build_opener") as build:
            open_url = build.return_value.open
            open_url.side_effect = (redirect, BytesIO(b"ELF"))
            self.assertEqual(fixture.get(fixture.TOKEN_URL, 3, {"Authorization": "Bearer demo"}), b"ELF")
            first, second = (call.args[0] for call in open_url.call_args_list)
            self.assertEqual(first.get_header("Authorization"), "Bearer demo")
            self.assertEqual(second.full_url, "https://cdn.example/blob")
            self.assertIsNone(second.get_header("Authorization"))

    def test_registry_unavailable_and_wrong_bytes(self):
        opener = "fixture.build_opener"
        for error in (HTTPError(fixture.TOKEN_URL, 404, "", {}, BytesIO()),
                      HTTPError(fixture.TOKEN_URL, 429, "", {}, BytesIO()), URLError("offline")):
            with self.subTest(error=error), patch(opener) as build:
                build.return_value.open.side_effect = error
                with self.assertRaises(fixture.FixtureUnavailable):
                    fixture.get(fixture.TOKEN_URL, 32768)
        with patch("fixture.download", side_effect=fixture.FixtureUnavailable("offline")) as load, \
             patch("fixture.time.sleep") as sleep, patch("fixture.sys.stderr", new_callable=StringIO):
            with self.assertRaises(fixture.FixtureUnavailable):
                fixture.retry_download(lambda: fixture.download({}))
            self.assertEqual(load.call_count, 5)
            self.assertEqual([call.args[0] for call in sleep.call_args_list], [2, 4, 8, 16])
        with patch("fixture.download", side_effect=fixture.FixtureMissing("not found")) as load:
            with self.assertRaises(fixture.FixtureMissing):
                fixture.retry_download(lambda: fixture.download({}))
            load.assert_called_once()
        with patch("fixture.download", side_effect=fixture.BadFixture("wrong bytes")) as load:
            with self.assertRaises(fixture.BadFixture):
                fixture.retry_download(lambda: fixture.download({}))
            self.assertEqual(load.call_count, 1)


    def test_guards_for_cache_and_binary(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            regular = root / "regular"
            regular.write_bytes(b"ELF")
            regular.chmod(0o644)
            with fixture.open_fixture(regular, os.getuid()) as source:
                self.assertEqual(source.read(), b"ELF")
            with self.assertRaisesRegex(fixture.BadFixture, "owned"):
                with fixture.open_fixture(regular, os.getuid() + 1):
                    self.fail("accepted the wrong owner")

            link = root / "link"
            link.symlink_to(regular)
            fifo = root / "fifo"
            os.mkfifo(fifo)
            writable = root / "writable"
            writable.touch()
            writable.chmod(0o666)
            for path in (link, fifo, root, writable):
                with self.subTest(path=path), self.assertRaises(fixture.BadFixture):
                    with fixture.open_fixture(path, os.getuid()):
                        self.fail("accepted an unsafe file")

            (root / qemu_leg.ISO_NAME).symlink_to(regular)
            (root / "busybox").symlink_to(regular)
            with patch.object(qemu_leg, "private_cache", return_value=root):
                with self.assertRaises(fixture.BadFixture):
                    qemu_leg.provision_iso()
            with patch.object(fixture, "private_cache", return_value=root):
                with self.assertRaises(fixture.BadFixture):
                    fixture.fetch()
            with patch.object(fixture, "CACHE", root / "cache"):
                (root / "tmp").symlink_to(root, target_is_directory=True)
                with self.assertRaisesRegex(fixture.BadFixture, "scratch"):
                    fixture.scratch_directory()

    def test_http_body_transport_errors_retry(self):
        for failure in (BadStatusLine("no status"), InvalidURL("bad URL"), ssl.SSLError("TLS error"),
                        IncompleteRead(b"short", 1), ConnectionResetError()):
            with self.subTest(failure=failure), patch("fixture.build_opener") as build, \
                 patch("fixture.time.sleep"), patch("fixture.sys.stderr", new_callable=StringIO):
                reply = build.return_value.open.return_value
                reply.__enter__.return_value.read.side_effect = failure
                with self.assertRaises(fixture.FixtureUnavailable):
                    fixture.retry_download(lambda: fixture.get(fixture.TOKEN_URL, 100))
                self.assertEqual(build.call_count, 5)

        raw = BytesIO(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nshort")
        reply = HTTPResponse(SimpleNamespace(makefile=lambda *_: raw))
        reply.begin()
        with patch("fixture.build_opener") as build:
            build.return_value.open.return_value = reply
            with self.assertRaisesRegex(fixture.FixtureUnavailable, "truncated"):
                fixture.get(fixture.TOKEN_URL, 100)

    def test_invalid_token_is_fixture_verification_failure(self):
        for payload in (b"<html>error</html>", b"\xff"):
            with self.subTest(payload=payload), patch.object(fixture, "get", return_value=payload) as get, \
                 patch.object(reference, "fetch", side_effect=lambda: fixture.retry_download(lambda: fixture.download({}))), \
                 patch.object(reference.sys, "argv", ["reference.py", "fetch"]), \
                 patch.object(reference.sys, "stderr", new_callable=StringIO) as stderr:
                self.assertEqual(reference.main(), 4)
                self.assertIn("fixture verification failed", stderr.getvalue())
                get.assert_called_once()

    def test_iso_uses_the_large_file_deadline_and_retries(self):
        data = b"iso"
        pin = {"size": len(data), "digest": "sha256:" + sha256(data).hexdigest()}
        with TemporaryDirectory() as directory, patch.object(qemu_leg, "private_cache", return_value=Path(directory)), \
             patch.object(qemu_leg, "ISO_PIN", pin), \
             patch.object(qemu_leg, "get", side_effect=(fixture.FixtureUnavailable("offline"), data)) as get, \
             patch.object(fixture, "network_deadline", wraps=fixture.network_deadline) as deadline, \
             patch.object(fixture.time, "sleep"), patch.object(fixture.sys, "stderr", new_callable=StringIO):
            self.assertEqual(qemu_leg.provision_iso(), data)
            self.assertEqual(qemu_leg.provision_iso(), data)
            self.assertEqual(get.call_count, 2)
            self.assertEqual([call.args for call in deadline.call_args_list], [(120,), (120,)])


class RunnerTest(unittest.TestCase):
    def test_each_case_starts_with_a_new_tree(self):
        recipe = load_recipe(fixture.HERE / "applets.recipe")
        with TemporaryDirectory() as directory:
            parent = Path(directory)
            staged = []

            def stage(root, _recipe, _binary):
                (root / "original").write_bytes(b"original")
                staged.append(root)

            def capture(root, _recipe, _case):
                self.assertEqual((root / "original").read_bytes(), b"original")
                self.assertFalse((root / "new").exists())
                (root / "original").write_bytes(b"modified")
                (root / "new").touch()
                return (b"frame",)

            with patch.object(reference, "scratch_directory", return_value=parent), \
                 patch.object(reference, "stage", side_effect=stage), \
                 patch.object(reference, "capture", side_effect=capture), \
                 patch.object(reference.sys, "stdout", SimpleNamespace(buffer=BytesIO())):
                reference.run(recipe, b"ELF")
            self.assertEqual(len(staged), len(recipe.cases))
            self.assertEqual(list(parent.iterdir()), [])

    def test_groups_and_scratch_end_on_success_failure_timeout_and_signals(self):
        # The grandchild holds stdout open. Reading EOF proves the whole group exited.
        payload = """
import os, signal, subprocess, sys, time
from processes import STOP_SIGNALS, process_group, scratch_tree, stop_on_signal
for signum in STOP_SIGNALS:
    signal.signal(signum, stop_on_signal)
grandchild = "import time; time.sleep(30)"
leader = (
    "import os,subprocess,sys,time; subprocess.Popen([sys.executable,'-c',sys.argv[1]]); "
    "print(os.getpgrp(), flush=True); "
    "time.sleep(30) if sys.argv[2] in ('hold','timeout') else sys.exit(int(sys.argv[2]))"
)
mode, scratch = sys.argv[1:]
with scratch_tree(scratch):
    with process_group((sys.executable, "-c", leader, grandchild, mode)) as child:
        try:
            status = child.wait(timeout=1 if mode == "timeout" else 10)
        except subprocess.TimeoutExpired:
            status = 124
sys.exit(status)
"""
        for mode, signum, expected in (
            ("0", None, 0), ("19", None, 19), ("timeout", None, 124),
            ("hold", signal.SIGINT, 130), ("hold", signal.SIGTERM, 143),
        ):
            with self.subTest(mode=mode, signum=signum), TemporaryDirectory() as directory:
                group = None
                completed = False
                with subprocess.Popen(
                    (sys.executable, "-Bc", payload, mode, directory),
                    cwd=fixture.HERE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                ) as runner:
                    try:
                        self.assertTrue(select.select([runner.stdout], [], [], 5)[0])
                        group = int(runner.stdout.readline())
                        if signum is not None:
                            runner.send_signal(signum)
                        _, errors = runner.communicate(timeout=5)
                        completed = True
                        self.assertEqual(runner.returncode, expected, errors.decode())
                    finally:
                        if runner.poll() is None:
                            runner.kill()
                        if not completed and group is not None:
                            try:
                                os.killpg(group, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                self.assertEqual(list(Path(directory).iterdir()), [])


class RecipeTest(unittest.TestCase):
    def test_recipe_rejects_unrooted_tree(self):
        recipe = (fixture.HERE / "applets.recipe").read_bytes()
        self.assertEqual([c.name for c in load_recipe(fixture.HERE / "applets.recipe").cases],
                         ["echo", "ls", "cat", "missing"])
        with TemporaryDirectory() as directory:
            path = Path(directory) / "bad.recipe"
            path.write_bytes(recipe.replace(b"/fixtures/hello.txt\t", b"/fixtures/../hello.txt\t"))
            with self.assertRaisesRegex(ValueError, "invalid fixture path"):
                load_recipe(path)

    def test_recipe_v1_empty_fields_and_record_order(self):
        text = (
            b"linux-fixture-v1\ncwd\t/sub\ncase\techo\t\nfile\t0644\t/empty\t\n"
            b"env\tEMPTY=\ndir\t0755\t/sub\numask\t022\nexe\t0755\t/hello\nnull\t0666\t/null\n"
        )
        with TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.recipe"
            path.write_bytes(text)
            recipe = load_recipe(path)
            self.assertEqual(str(recipe.cwd), "/sub")
            self.assertEqual(recipe.cases[0].args, ("",))
            self.assertEqual(recipe.env["EMPTY"], "")
            self.assertEqual(recipe.entries[0].contents, b"")

            for bad in (text.replace(b"/empty\t", b"/empty"), text + b"\n", text + b"# comment\n"):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    path.write_bytes(bad)
                    load_recipe(path)


if __name__ == "__main__":
    unittest.main()
