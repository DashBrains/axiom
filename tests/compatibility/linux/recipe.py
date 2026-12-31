"""Decode the bounded fixture recipe shared by both execution legs."""

from dataclasses import dataclass
from pathlib import PurePosixPath
import re

HEADER = "linux-fixture-v1"
CASE_ID = rb"[a-z][a-z0-9-]{0,31}"
PATH = re.compile(r"/(?:[a-zA-Z0-9._-]+(?:/[a-zA-Z0-9._-]+)*)?", re.ASCII)
LIMIT = 8192
MODE = re.compile(r"0[0-7]{3}")


@dataclass(frozen=True)
class Entry:
    kind: str
    path: PurePosixPath
    mode: int
    contents: bytes = b""


@dataclass(frozen=True)
class Case:
    name: str
    args: tuple[str, ...]


@dataclass(frozen=True)
class Recipe:
    cwd: PurePosixPath
    umask: int
    env: dict[str, str]
    entries: tuple[Entry, ...]
    cases: tuple[Case, ...]
    executable: PurePosixPath
    null: PurePosixPath


def absolute_path(value):
    if len(value) > 128 or not PATH.fullmatch(value) or any(
        part in (".", "..") for part in value.split("/")
    ):
        raise ValueError(f"invalid fixture path {value!r}")
    return PurePosixPath(value)


def load_recipe(path):
    with path.open("rb") as source:
        data = source.read(LIMIT + 1)
    if len(data) > LIMIT or not data.endswith(b"\n") or re.search(rb"[^\x09\x0a\x20-\x7e]", data):
        raise ValueError("recipe must be bounded ASCII with a final newline")
    header, *lines = data[:-1].decode("ascii").split("\n")
    if header != HEADER:
        raise ValueError("invalid recipe version")

    cwd = None
    umask = None
    env = {}
    cases = {}
    entries = {}
    executable = None
    null = None
    directories = {PurePosixPath("/")}

    for line in lines:
        kind, *fields = line.split("\t")
        match kind, fields:
            case "cwd", [value] if cwd is None:
                cwd = absolute_path(value)
            case "umask", [value] if umask is None and re.fullmatch(r"[0-7]{3}", value):
                umask = int(value, 8)
            case "env", [value]:
                key, equal, setting = value.partition("=")
                if (not equal or not re.fullmatch(r"[A-Z_][A-Z0-9_]{0,31}", key)
                        or key in env or len(setting) > 128 or len(env) == 16):
                    raise ValueError(f"invalid environment entry {value!r}")
                env[key] = setting
            case "case", [name, *args]:
                if (not re.fullmatch(CASE_ID, name.encode("ascii")) or name in cases
                        or len(cases) == 16 or len(args) > 8 or any(len(arg) > 128 for arg in args)):
                    raise ValueError(f"invalid case {name!r}")
                cases[name] = Case(name, tuple(args))
            case ("dir" | "file" | "exe" | "null"), [mode, raw_path, *payload] if MODE.fullmatch(mode):
                entry_path = absolute_path(raw_path)
                if entry_path in directories or entry_path in entries or entry_path.parent not in directories:
                    raise ValueError(f"duplicate entry or missing parent for {entry_path}")
                if len(entries) == 32:
                    raise ValueError("too many tree entries")
                contents = b""
                if kind == "file":
                    if len(payload) != 1 or not re.fullmatch(r"(?:[0-9a-f]{2}){0,1024}", payload[0]):
                        raise ValueError(f"invalid file contents for {entry_path}")
                    contents = bytes.fromhex(payload[0])
                elif payload:
                    raise ValueError(f"unexpected contents for {entry_path}")
                if kind == "dir":
                    directories.add(entry_path)
                if kind == "exe":
                    if executable is not None:
                        raise ValueError("duplicate fixture executable")
                    executable = entry_path
                if kind == "null":
                    if null is not None:
                        raise ValueError("duplicate null device")
                    null = entry_path
                entries[entry_path] = Entry(kind, entry_path, int(mode, 8), contents)
            case _:
                raise ValueError(f"invalid recipe line {line!r}")

    if cwd not in directories or umask is None or executable is None or null is None or not cases:
        raise ValueError("recipe requires a directory cwd, umask, executable, null device and cases")
    return Recipe(cwd, umask, env, tuple(entries.values()), tuple(cases.values()), executable, null)
