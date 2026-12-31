"""Fetch and verify the pinned amd64 fixture without an OCI client."""

from contextlib import contextmanager
import gzip
import hashlib
from http.client import IncompleteRead
import io
import json
import os
from pathlib import Path
import re
import signal
import stat
import sys
import tarfile
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urljoin, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

HERE = Path(__file__).resolve().parent
CACHE = HERE.parents[2] / "target" / "linux-reference"
REGISTRY = "https://registry-1.docker.io/v2/library/busybox"
TOKEN_URL = "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/busybox:pull"
MANIFEST_TYPE = "application/vnd.oci.image.manifest.v1+json"
LAYER_TYPE = "application/vnd.oci.image.layer.v1.tar+gzip"
ATTEMPTS = 3
ATTEMPT_SECONDS = 10
MAX_REDIRECTS = 4


class FixtureUnavailable(Exception):
    """The registry or its network path could not supply the fixture."""


class BadFixture(ValueError):
    """The supplied data does not match the lock."""


def read_bounded(source, limit):
    data = source.read(limit + 1)
    if len(data) > limit:
        raise BadFixture(f"input exceeds {limit} bytes")
    return data


def load_lock():
    with (HERE / "busybox.lock.json").open("rb") as source:
        lock = json.loads(read_bounded(source, 4096))
    if lock["version"] != 1:
        raise BadFixture("unsupported fixture lock version")
    for key, maximum in (("manifest", 65536), ("layer", 2**21), ("executable", 2**21)):
        pin = lock[key]
        if type(pin["size"]) is not int or not 0 < pin["size"] <= maximum:
            raise BadFixture(f"invalid {key} size in lock")
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", pin["digest"]):
            raise BadFixture(f"invalid {key} digest in lock")
    size = lock["layer"]["tar_size"]
    if type(size) is not int or not 0 < size <= 2**22:
        raise BadFixture("invalid tar size in lock")
    return lock


class NoAutomaticRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        # urllib normally drains redirect bodies without a size limit.
        return None


def get(url, limit, headers=None):
    opener = build_opener(NoAutomaticRedirect())
    for hop in range(MAX_REDIRECTS + 1):
        request = Request(url)
        if hop == 0:
            for name, value in (headers or {}).items():
                request.add_unredirected_header(name, value)
        try:
            with opener.open(request, timeout=5) as response:
                return read_bounded(response, limit)
        except HTTPError as error:
            with error:
                if error.code in (301, 302, 303, 307, 308):
                    location = error.headers.get("Location")
                    if location is None:
                        raise BadFixture("registry redirect has no Location") from error
                    url = urljoin(url, location)
                    parsed = urlsplit(url)
                    if parsed.scheme != "https" or not parsed.hostname or parsed.username is not None:
                        raise BadFixture("registry redirected outside HTTPS") from error
                    continue
                if error.code in (404, 408, 429) or 500 <= error.code < 600:
                    raise FixtureUnavailable(f"registry HTTP {error.code}") from error
                raise BadFixture(f"registry HTTP {error.code}") from error
        except (URLError, TimeoutError, ConnectionError) as error:
            raise FixtureUnavailable("registry connection failed") from error
        except IncompleteRead as error:
            raise BadFixture("truncated registry response") from error
    raise BadFixture("registry exceeded redirect limit")


def checked(data, pin, name):
    if len(data) != pin["size"]:
        raise BadFixture(f"{name} size {len(data)}, expected {pin['size']}")
    digest = "sha256:" + hashlib.sha256(data).hexdigest()
    if digest != pin["digest"]:
        raise BadFixture(f"{name} digest {digest}, expected {pin['digest']}")
    return data


def extract(layer, tar_size, executable):
    with gzip.GzipFile(fileobj=io.BytesIO(layer)) as compressed:
        tar = read_bounded(compressed, tar_size)
    if len(tar) != tar_size:
        raise BadFixture(f"tar size {len(tar)}, expected {tar_size}")
    members = {}
    with tarfile.open(fileobj=io.BytesIO(tar), mode="r:") as archive:
        for member in archive:
            if member.name not in ("bin/busybox", "bin/["):
                continue
            if member.name in members:
                raise BadFixture(f"duplicate tar member {member.name}")
            members[member.name] = member
        alias = members.get("bin/busybox")
        payload = members.get("bin/[")
        if alias is None or not alias.islnk() or alias.linkname != "bin/[" or alias.size:
            raise BadFixture("unexpected bin/busybox tar entry")
        if (payload is None or payload.type != tarfile.REGTYPE or payload.sparse is not None
                or payload.size != executable["size"]):
            raise BadFixture("unexpected BusyBox payload tar entry")
        with archive.extractfile(payload) as source:
            return checked(read_bounded(source, payload.size), executable, "BusyBox")


def download(lock):
    auth = json.loads(get(TOKEN_URL, 32768))
    token = auth.get("token") if isinstance(auth, dict) else None
    if not isinstance(token, str) or not re.fullmatch(r"[A-Za-z0-9_.-]{1,16384}", token):
        raise BadFixture("invalid anonymous registry token")
    headers = {"Authorization": "Bearer " + token, "Accept": MANIFEST_TYPE}
    pin = lock["manifest"]
    manifest_bytes = get(f"{REGISTRY}/manifests/{pin['digest']}", pin["size"], headers)
    manifest = json.loads(checked(manifest_bytes, pin, "manifest"))
    pin = lock["layer"]
    if manifest["layers"] != [{"digest": pin["digest"], "size": pin["size"], "mediaType": LAYER_TYPE}]:
        raise BadFixture("manifest layer differs from the lock")
    del headers["Accept"]
    layer = checked(get(f"{REGISTRY}/blobs/{pin['digest']}", pin["size"], headers), pin, "layer")
    return extract(layer, pin["tar_size"], lock["executable"])


def deadline(_signal, _frame):
    raise FixtureUnavailable("registry attempt timed out")


@contextmanager
def network_deadline(seconds):
    previous = signal.signal(signal.SIGALRM, deadline)
    signal.setitimer(signal.ITIMER_REAL, seconds)
    try:
        yield
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def download_with_retry(lock):
    for attempt in range(1, ATTEMPTS + 1):
        try:
            with network_deadline(ATTEMPT_SECONDS):
                return download(lock)
        except FixtureUnavailable as error:
            if attempt == ATTEMPTS:
                raise
            print(f"fixture attempt {attempt}/{ATTEMPTS}: {error}", file=sys.stderr)
        time.sleep(attempt)


def private_cache():
    CACHE.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = CACHE.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise BadFixture(f"cache must be a private directory owned by the caller: {CACHE}")
    return CACHE


def store_private(destination, contents):
    with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as output:
        scratch = Path(output.name)
        try:
            output.write(contents)
            output.close()
            scratch.replace(destination)
        finally:
            scratch.unlink(missing_ok=True)


def fetch():
    lock = load_lock()
    destination = private_cache() / "busybox"
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    try:
        fd = os.open(destination, flags)
    except FileNotFoundError:
        store_private(destination, download_with_retry(lock))
    else:
        with os.fdopen(fd, "rb") as source:
            info = os.fstat(source.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
                raise BadFixture("cached BusyBox must be a private regular file owned by the caller")
            checked(read_bounded(source, lock["executable"]["size"]), lock["executable"], "cached BusyBox")
    return destination
