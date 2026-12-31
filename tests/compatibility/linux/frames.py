"""Read and compare complete, ordered Linux fixture frame streams."""

from dataclasses import dataclass, field
from itertools import groupby, zip_longest
import re

from recipe import CASE_ID

CHUNK = 128
MAX_OUTPUT = 16384
MAX_LINE = 352
MAX_STREAM = 2**22
FRAME = re.compile(
    rb"LINUX_FRAME case=(" + CASE_ID + rb") stream=(out|err|result) "
    rb"seq=(0|[1-9][0-9]{0,4}) hex=((?:[0-9a-f]{2}){1,128})\n"
)
RESULT_WIDTHS = {0: 2, 1: 14, 2: 3}


class FrameError(ValueError):
    """A result stream is incomplete, invalid or different."""


@dataclass
class Result:
    out: bytearray = field(default_factory=bytearray)
    err: bytearray = field(default_factory=bytearray)
    terminal: bytes | None = None


def encode(case, stdout, stderr, terminal):
    sequence = 0
    for stream, payload in (("out", stdout), ("err", stderr), ("result", terminal)):
        for offset in range(0, len(payload), CHUNK):
            data = payload[offset:offset + CHUNK]
            yield f"LINUX_FRAME case={case} stream={stream} seq={sequence} hex={data.hex()}\n".encode("ascii")
            sequence += 1


def read_lines(source, names):
    size = 0
    for number, line in enumerate(iter(lambda: source.readline(MAX_LINE + 1), b""), 1):
        size += len(line)
        if size > MAX_STREAM:
            raise FrameError("frame stream exceeds byte limit")
        match = FRAME.fullmatch(line)
        if not match:
            raise FrameError(f"line {number}: invalid frame syntax")
        raw_name, raw_stream, raw_sequence, raw_hex = match.groups()
        name = raw_name.decode("ascii")
        if name not in names:
            raise FrameError(f"line {number}: unknown case {name}")
        yield name, raw_stream, int(raw_sequence), bytes.fromhex(raw_hex.decode("ascii"))


def parse(source, names):
    results = {}
    for name, frames in groupby(read_lines(source, names), key=lambda frame: frame[0]):
        if name in results:
            raise FrameError(f"duplicate case {name}")
        result = Result()
        seen = set()
        for expected, (_, stream, sequence, data) in enumerate(frames):
            if sequence in seen:
                raise FrameError(f"{name}: duplicate sequence {sequence}")
            if sequence != expected:
                raise FrameError(f"{name}: wrong sequence order, expected {expected}, got {sequence}")
            if result.terminal is not None:
                raise FrameError(f"{name}: frame after terminal result")
            seen.add(sequence)
            if stream == b"result":
                if len(data) != RESULT_WIDTHS.get(data[0]):
                    raise FrameError(f"{name}: invalid terminal result tag or width")
                result.terminal = data
            else:
                output = result.out if stream == b"out" else result.err
                if len(output) + len(data) > MAX_OUTPUT:
                    raise FrameError(f"{name}: {stream.decode('ascii')} exceeds output limit")
                output.extend(data)
        if result.terminal is None:
            raise FrameError(f"{name}: missing terminal frame")
        results[name] = result

    for name in names:
        if name not in results:
            raise FrameError(f"missing case {name}")
    for expected, actual in zip(names, results):
        if expected != actual:
            raise FrameError(f"wrong case order, expected {expected}, got {actual}")
    return results


def load(path, names):
    with path.open("rb") as source:
        try:
            return parse(source, names)
        except FrameError as error:
            raise FrameError(f"{path}: {error}") from error


def apply_differences(results, path):
    """Apply only exact, unique substitutions in an owned probe's stdout."""
    seen = set()
    for number, row in enumerate(path.read_bytes().splitlines(), 1):
        fields = row.split(b"\t")
        if len(fields) != 3:
            raise FrameError(f"{path}:{number}: expected case, Linux line and Axiom line")
        raw_name, before, after = fields
        if not all(field.isascii() for field in fields):
            raise FrameError(f"{path}:{number}: difference must be ASCII")
        name = raw_name.decode("ascii")
        label, separator, _ = before.partition(b" = ")
        key = (name, label)
        if (name not in results or key in seen or not separator or not label
                or not after.startswith(label + separator) or before == after):
            raise FrameError(f"{path}:{number}: invalid or duplicate difference")
        seen.add(key)

        result = results[name]
        lines = result.out.splitlines(keepends=True)
        match = before + b"\n"
        if lines.count(match) != 1:
            raise FrameError(f"{path}:{number}: expected one Linux line for {name}/{label.decode('ascii')}")
        result.out = bytearray(b"".join(after + b"\n" if line == match else line for line in lines))


def compare(reference, candidate, names, differences=None):
    left = load(reference, names)
    right = load(candidate, names)
    if differences is not None:
        apply_differences(left, differences)
    for name in names:
        expected = left[name]
        actual = right[name]
        for stream, want, got in (
            ("out", expected.out, actual.out),
            ("err", expected.err, actual.err),
            ("result", expected.terminal, actual.terminal),
        ):
            if stream == "result" and (want[0] == 2 or got[0] == 2):
                failure = want if want[0] == 2 else got
                raise FrameError(f"{name}: transport failure {int.from_bytes(failure[1:], 'little')}")
            if want != got:
                if differences is not None and stream != "result":
                    for before, after in zip_longest(want.splitlines(), got.splitlines()):
                        if before != after:
                            raise FrameError(f"{name} {stream}: expected {before!r}, got {after!r}")
                for offset, (before, after) in enumerate(zip_longest(want, got)):
                    if before != after:
                        left_byte = "EOF" if before is None else f"0x{before:02x}"
                        right_byte = "EOF" if after is None else f"0x{after:02x}"
                        raise FrameError(
                            f"{name} {stream}: byte {offset} differs, expected {left_byte}, got {right_byte}"
                        )

    if differences is not None:
        canonical = b"".join(
            frame
            for name in names
            for frame in encode(name, right[name].out, right[name].err, right[name].terminal)
        )
        with candidate.open("rb") as source:
            if source.read(MAX_STREAM + 1) != canonical:
                raise FrameError(f"{candidate}: frame chunks differ from the canonical encoding")
