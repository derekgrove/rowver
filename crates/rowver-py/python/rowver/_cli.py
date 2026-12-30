"""Entry point for the `rvr` CLI installed by the `rowver` Python package."""

import os
import signal
import sys

from ._rowver import quiet_on_closed_pipe, rvr


def main():
    """Run `rvr` with the current process arguments and exit with its status code."""
    # Restore default SIGINT handling so Ctrl-C terminates the Rust code immediately.
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    quiet_on_closed_pipe()
    # Forward raw OS-encoded arguments so non-UTF-8 arguments are rejected consistently with the native binary.
    sys.exit(rvr([os.fsencode(arg) for arg in sys.argv[1:]]))
