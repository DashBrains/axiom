"""Own subprocess groups across normal exit, failure and interruption."""

from contextlib import ExitStack, contextmanager, suppress
import os
from pathlib import Path
import signal
import subprocess
from tempfile import TemporaryDirectory

STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM)


def stop_on_signal(number, _frame):
    for signum in STOP_SIGNALS:
        signal.signal(signum, signal.SIG_IGN)
    raise SystemExit(128 + number)


@contextmanager
def defer_stop():
    # Finish acquiring or releasing the child before unwinding on a signal.
    pending = []

    def remember(number, _frame):
        pending.append(number)

    handlers = {signum: signal.signal(signum, remember) for signum in STOP_SIGNALS}
    try:
        yield
    finally:
        for signum, handler in handlers.items():
            signal.signal(signum, handler)
        if pending:
            signal.raise_signal(pending[0])


@contextmanager
def process_group(args, **options):
    child = None
    try:
        with defer_stop():
            child = subprocess.Popen(args, start_new_session=True, **options)
        yield child
    finally:
        if child is not None:
            with defer_stop(), child:
                with suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGKILL)
                child.wait()


@contextmanager
def scratch_tree(parent):
    cleanup = ExitStack()
    try:
        with defer_stop():
            path = cleanup.enter_context(TemporaryDirectory(dir=parent))
        yield Path(path)
    finally:
        with defer_stop():
            cleanup.close()
