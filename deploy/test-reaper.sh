#!/usr/bin/env bash
#
# Remove a --test instance when the run that owns it ends (sp-gjsvqd).
#
# Usage (started by deploy/setup.sh --test as a transient user unit, from a
# private copy of the scripts it needs, so a deleted worktree cannot strand it):
#   bash test-reaper.sh <instance> <owner-pid> <setup-pid>
#
# Waits for <owner-pid> to end however it ends (exit, failure, SIGKILL: a
# transient unit does not depend on the owner's EXIT trap), stops a setup.sh
# still running (<setup-pid>) so it cannot recreate what is removed, then runs
# `teardown.sh <instance> --purge` and deletes its own private copy.
# An instance an explicit teardown already removed is not an error.
set -uo pipefail

INSTANCE="${1:?instance}"
OWNER="${2:?owner pid}"
SETUP="${3:?setup pid}"
HERE="$(cd "$(dirname "$0")" && pwd)"
SNAP="$(dirname "$HERE")"

# Alive and not a zombie: a killed owner its parent has not yet reaped still
# answers kill -0.
alive() {
    local state
    state="$(sed -n 's/^State:[[:space:]]*\(.\).*/\1/p' "/proc/$1/status" 2>/dev/null)"
    [ -n "$state" ] && [ "$state" != Z ]
}

while alive "$OWNER"; do sleep 1; done

if alive "$SETUP"; then
    kill -TERM "$SETUP" 2>/dev/null || true
    for _ in $(seq 1 100); do alive "$SETUP" || break; sleep 0.1; done
    kill -KILL "$SETUP" 2>/dev/null || true
fi

DUMPSTAR_TEST_REAPER=1 bash "$HERE/teardown.sh" "$INSTANCE" --purge || true
cd / && rm -rf "$SNAP"
