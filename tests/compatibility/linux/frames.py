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


def compare(reference, candidate, names):
    left = load(reference, names)
    right = load(candidate, names)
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
                for offset, (before, after) in enumerate(zip_longest(want, got)):
                    if before != after:
                        left_byte = "EOF" if before is None else f"0x{before:02x}"
                        right_byte = "EOF" if after is None else f"0x{after:02x}"
                        raise FrameError(
                            f"{name} {stream}: byte {offset} differs, expected {left_byte}, got {right_byte}"
                        )
