from hashlib import sha256
from io import BytesIO, StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
import gzip
import tarfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError, URLError

import fixture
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
                fixture.download_with_retry({})
            self.assertEqual(load.call_count, 3)
            self.assertEqual(sleep.call_count, 2)
        with patch("fixture.download", side_effect=fixture.BadFixture("wrong bytes")) as load:
            with self.assertRaises(fixture.BadFixture):
                fixture.download_with_retry({})
            self.assertEqual(load.call_count, 1)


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


if __name__ == "__main__":
    unittest.main()
