"""Provision boot files from the pinned Alpine x86-64 ISO."""

import os
import subprocess

from fixture import (
    FixtureUnavailable, checked, get, open_fixture, private_cache, read_bounded,
    retry_download, store_private,
)
from processes import process_group

ISO_NAME = "alpine-virt-3.23.8-x86_64.iso"
ISO_URL = "https://dl-cdn.alpinelinux.org/alpine/v3.23/releases/x86_64/" + ISO_NAME
ISO_PIN = {
    "size": 71303168,
    "digest": "sha256:5e0879304cfbc433bcafd007f5ef88f6c717020bf739a7636b5d5598fd1b4671",
}
ISO_ATTEMPT_SECONDS = 120
KERNEL = "boot/vmlinuz-virt"
INITRAMFS = "boot/initramfs-virt"


def provision_iso():
    path = private_cache() / ISO_NAME
    try:
        with open_fixture(path, os.getuid()) as iso:
            return checked(read_bounded(iso, ISO_PIN["size"]), ISO_PIN, "Alpine ISO")
    except FileNotFoundError:
        try:
            iso = retry_download(lambda: get(ISO_URL, ISO_PIN["size"]), ISO_ATTEMPT_SECONDS, (1, 2))
        except FixtureUnavailable as error:
            raise FixtureUnavailable(f"Alpine ISO unavailable: {error}") from error
        checked(iso, ISO_PIN, "Alpine ISO")
        store_private(path, iso)
        return iso


def extract_boot(directory, *files, keep_iso=False):
    iso = directory / ISO_NAME
    iso.write_bytes(provision_iso())
    try:
        with process_group(("bsdtar", "-xf", ISO_NAME, *files), cwd=directory) as child:
            status = child.wait(timeout=5)
            if status:
                raise subprocess.CalledProcessError(status, child.args)
    finally:
        if not keep_iso:
            iso.unlink()
