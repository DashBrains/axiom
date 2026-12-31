"""Read the terminal SIGSEGV from the owned x86-64 Linux fault probe."""

import ctypes
import os
import signal
import struct
import subprocess
from time import monotonic, sleep

from frames import FrameError

PTRACE_TRACEME = 0
PTRACE_CONT = 7
PTRACE_GETSIGINFO = 0x4202


class FaultTrace:
    def __init__(self):
        self.ptrace = ctypes.CDLL(None, use_errno=True).ptrace
        self.ptrace.argtypes = (ctypes.c_uint, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)
        self.ptrace.restype = ctypes.c_long

    def request(self, request, pid, data=0):
        if self.ptrace(request, pid, None, data) == -1:
            error = ctypes.get_errno()
            raise OSError(error, os.strerror(error))

    def enable(self):
        self.request(PTRACE_TRACEME, 0)

    def wait_stop(self, child, deadline, expected):
        while monotonic() < deadline:
            pid, status = os.waitpid(child.pid, os.WNOHANG)
            if not pid:
                sleep(0.001)
                continue
            if not os.WIFSTOPPED(status):
                child.returncode = os.waitstatus_to_exitcode(status)
                raise FrameError(f"io-fault: exited {child.returncode} before signal {expected}")
            if os.WSTOPSIG(status) != expected:
                raise FrameError(f"io-fault: expected stop {expected}, got {os.WSTOPSIG(status)}")
            return
        raise subprocess.TimeoutExpired(child.args, 0)

    def signal_result(self, child, deadline):
        self.wait_stop(child, deadline, signal.SIGTRAP)
        self.request(PTRACE_CONT, child.pid)
        self.wait_stop(child, deadline, signal.SIGSEGV)

        # PTRACE_GETSIGINFO returns a Linux x86-64 siginfo_t. Its fault union
        # starts with an aligned pointer after the three 32-bit header fields.
        info = ctypes.create_string_buffer(128)
        self.request(PTRACE_GETSIGINFO, child.pid, ctypes.addressof(info))
        number, _, code, address = struct.unpack_from("<iii4xQ", info)
        if number != signal.SIGSEGV or code <= 0:
            raise FrameError(f"io-fault: unexpected siginfo {number}/{code}")

        self.request(PTRACE_CONT, child.pid, number)
        if child.wait(timeout=max(0, deadline - monotonic())) != -number:
            raise FrameError(f"io-fault: signal {number} did not terminate the probe")
        return struct.pack("<BBiQ", 1, number, code, address)
