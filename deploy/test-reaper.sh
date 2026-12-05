#!/usr/bin/env bash
#
# Remove a --test instance when the run that owns it ends (sp-gjsvqd).
#
# Usage (started by deploy/setup.sh --test as a transient user unit, from a
# private copy of the scripts it needs, so a deleted worktree cannot strand it):
#   bash test-reaper.sh <instance> <owner-pid> <setup-pid>
#
# Waits for <owner-pid> to end however it ends (exit, failure, SIGKILL: a
# transient unit does not depend on the owner's EXIT trap; woken by a pidfd), stops a setup.sh
# still running (<setup-pid>) so it cannot recreate what is removed, then runs
# `teardown.sh <instance> --purge` and deletes its own private copy.
# An instance an explicit teardown already removed is not an error.
set -uo pipefail

INSTANCE="${1:?instance}"
OWNER="${2:?owner pid}"
SETUP="${3:?setup pid}"
HERE="$(cd "$(dirname "$0")" && pwd)"
SNAP="$(dirname "$HERE")"

# The kernel wakes pid-wait.py when the process ends (a pidfd), so nothing here
# checks on a clock.
python3 -I "$HERE/pid-wait.py" "$OWNER"

# A setup.sh still running is told to stop, then killed if it has not within 10 s.
if ! python3 -I "$HERE/pid-wait.py" "$SETUP" 0; then
    kill -TERM "$SETUP" 2>/dev/null || true
    python3 -I "$HERE/pid-wait.py" "$SETUP" 10 || kill -KILL "$SETUP" 2>/dev/null || true
    python3 -I "$HERE/pid-wait.py" "$SETUP"
fi

DUMPSTAR_TEST_REAPER=1 bash "$HERE/teardown.sh" "$INSTANCE" --purge || true
cd / && rm -rf "$SNAP"
