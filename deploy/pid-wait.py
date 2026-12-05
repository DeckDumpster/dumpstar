#!/usr/bin/env python3
"""Block until a process ends: pid-wait.py <pid> [timeout-seconds].

Woken by the kernel through a pidfd, never by polling a clock (sp-gjsvqd). Exit
0 when the process has ended (or never existed), 1 when the timeout ran out first.
"""
import os
import select
import sys

pid = int(sys.argv[1])
timeout = float(sys.argv[2]) if len(sys.argv) > 2 else None
try:
    fd = os.pidfd_open(pid)
except ProcessLookupError:
    sys.exit(0)
poller = select.poll()
poller.register(fd, select.POLLIN)
sys.exit(0 if poller.poll(None if timeout is None else timeout * 1000) else 1)
