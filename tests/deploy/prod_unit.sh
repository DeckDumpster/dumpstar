#!/usr/bin/env bash
# tier: T2
# covers: deploy/*.container deploy/deploy.sh deploy/setup.sh
# tests/deploy/prod_unit.sh — the production Quadlet unit, against real podman and
# real systemd (design row S5). Container tier.
#
# Builds a throwaway instance through the repository's own tooling
# (`deploy/setup.sh <name> --test`; any name but `prod`) and holds three things:
#
#   1. THE UNIT STARTS and serves /health on loopback.
#   2. LOOPBACK ONLY: the same port answers on 127.0.0.1 and does NOT answer on the
#      host's other address. A positive control proves the probe can see an exposed
#      listener (a probe that cannot fail proves nothing).
#   3. THE SERVING CHECK FAILS WHEN THE CONTAINER IS KILLED. deploy/heartbeat.sh
#      (the unit behind dumpstar-heartbeat@.timer) exits 0 while the origin serves
#      and non-zero the moment it does not.
#
# The server refuses to start without Cloudflare Access; `setup.sh --test` already
# serves a real RS256 JWKS (the Rust dumpstar-test-jwks, via tests/lib/access.sh)
# and writes access.env, so this script configures nothing. No part of this
# touches prod or the public hostname.
#
#   bash tests/deploy/prod_unit.sh [instance]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"

# shellcheck source=tests/lib/ports.sh
. "$REPO_DIR/tests/lib/ports.sh"
# shellcheck source=tests/lib/wait.sh
. "$REPO_DIR/tests/lib/wait.sh"
# shellcheck source=deploy/diagnostics-lib.sh
. "$REPO_DIR/deploy/diagnostics-lib.sh"

INSTANCE="${1:-produnit-$(printf '%s' "$REPO_DIR" | sha1sum | cut -c1-6)}"
if [ "$INSTANCE" = prod ]; then
	echo "refusing: this test never touches the prod instance" >&2
	exit 2
fi
SERVICE="dumpstar-${INSTANCE}"
CONTAINER="systemd-${SERVICE}"
CONF_DIR="${HOME}/.config/dumpstar/${INSTANCE}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/produnit.XXXXXX")"

pass=0
fail=0
check() { # check <label> <expected> <actual>
	if [[ "$2" == "$3" ]]; then
		echo "  PASS  $1 (= $3)"
		pass=$((pass + 1))
	else
		echo "  FAIL  $1 (expected $2, got $3)"
		fail=$((fail + 1))
	fi
}
log() { printf '\n=== %s ===\n' "$*"; }

# shellcheck disable=SC2329  # invoked via trap
cleanup() {
	bash "$REPO_DIR/deploy/teardown.sh" "$INSTANCE" --purge >/dev/null 2>&1 || true
	rm -rf "$WORK"
}
trap cleanup EXIT

APP_PORT="$(free_port)"

log "setup: a --test instance on loopback port ${APP_PORT}"
bash "$REPO_DIR/deploy/teardown.sh" "$INSTANCE" --purge >/dev/null 2>&1 || true
bash "$REPO_DIR/deploy/setup.sh" "$INSTANCE" "$APP_PORT" --test
QUADLET_DIR="${HOME}/.config/containers/systemd"
check "the --test units are not wanted by default.target (never started at boot)" 0 \
	"$(cat "$QUADLET_DIR/${SERVICE}.container" "$QUADLET_DIR/dumpstar-litestream-${INSTANCE}.container" | grep -c '^WantedBy=default.target' || true)"

# setup.sh ran as this script's child, so its test issuer must be tied to this
# script: anchored to setup.sh itself it would already be gone (sp-utsdtw).
JWKS_PID="$(systemctl --user show -p MainPID --value "$(cat "$CONF_DIR/test-jwks.unit")")"
check "the test JWKS unit is anchored to the process that ran setup.sh" 1 \
	"$(tr '\0' ' ' <"/proc/${JWKS_PID}/cmdline" | grep -c -- "--exit-with $$ " || true)"

log "1. the unit starts and serves /health on loopback"
systemctl --user start "$SERVICE" || { dump_unit_diagnostics "$SERVICE"; exit 1; }
health() { curl -sf -m 3 -o /dev/null "http://127.0.0.1:${APP_PORT}/health"; }
up=down
wait_until 60 0.25 health && up=up || true
check "the unit serves /health on 127.0.0.1:${APP_PORT}" up "$up"
if [ "$up" != up ]; then
	dump_unit_diagnostics "$SERVICE"
	printf '\n=== %d passed, %d failed ===\n' "$pass" "$((fail + 1))"
	exit 1
fi
check "the body is ok" ok "$(curl -sf -m 3 "http://127.0.0.1:${APP_PORT}/health")"
check "the unit publishes loopback only" 1 \
	"$(grep -c "^PublishPort=127\.0\.0\.1:${APP_PORT}:8080$" "${HOME}/.config/containers/systemd/${SERVICE}.container" || true)"

log "2. the port does not answer on the host's other address"
OTHER_IP="$(hostname -I 2>/dev/null | tr ' ' '\n' | grep -v '^127\.' | grep -E '^[0-9]+\.' | head -1 || true)"
if [ -z "$OTHER_IP" ]; then
	echo "  SKIP  no non-loopback IPv4 address on this host"
else
	# Positive control: the test JWKS server setup.sh started binds 0.0.0.0, so it
	# IS seen on that address; a probe that cannot see it proves nothing.
	CONTROL_PORT="$(sed -n 's|^DUMPSTAR_ACCESS_JWKS_URL=.*:\([0-9]*\)/.*|\1|p' "$CONF_DIR/access.env")"
	seen=no
	wait_until 10 0.25 curl -s -m 2 -o /dev/null "http://${OTHER_IP}:${CONTROL_PORT}/cdn-cgi/access/certs" && seen=yes || true
	check "control: an exposed listener is reachable on ${OTHER_IP}" yes "$seen"
	exposed=no
	curl -s -m 3 -o /dev/null "http://${OTHER_IP}:${APP_PORT}/health" && exposed=yes || true
	check "the unit's port is NOT reachable on ${OTHER_IP}" no "$exposed"
fi

log "3. the serving check fails when the container is killed"
rc=0
bash "$REPO_DIR/deploy/heartbeat.sh" "$INSTANCE" >/dev/null 2>&1 || rc=$?
check "serving check passes while the origin serves" 0 "$rc"

podman kill "$CONTAINER" >/dev/null
rc=0
bash "$REPO_DIR/deploy/heartbeat.sh" "$INSTANCE" >/dev/null 2>&1 || rc=$?
check "serving check fails with the container killed" 1 "$rc"

# And it recovers: the unit restarts the container (Restart=on-failure), so the
# check going red was the outage, not a check that can only ever say no.
rc=1
retry() { bash "$REPO_DIR/deploy/heartbeat.sh" "$INSTANCE" >/dev/null 2>&1; }
wait_until 90 1 retry && rc=0 || true
check "serving check passes again once the unit restarts the container" 0 "$rc"

# A --test instance lasts as long as the run that owns it (sp-gjsvqd): the owner
# is SIGKILLed, so no EXIT trap runs, and the instance must still go. Both cases
# reuse the image this instance holds, so neither builds one.
export DUMPSTAR_PREBUILT_IMAGE="${DUMPSTAR_PREBUILT_IMAGE:-localhost/dumpstar:${INSTANCE}}"

leftovers() { # leftovers <instance> — what of it is still on the host, empty when none
	local i="$1" out=""
	compgen -G "${QUADLET_DIR}/dumpstar-${i}*.container" >/dev/null && out+=" quadlet"
	podman container exists "systemd-dumpstar-${i}" 2>/dev/null && out+=" container"
	podman volume exists "dumpstar-${i}-data" 2>/dev/null && out+=" volume"
	podman image exists "dumpstar:${i}" 2>/dev/null && out+=" image"
	[ -e "${HOME}/.config/dumpstar/${i}" ] && out+=" configdir"
	echo "${out# }"
}
gone() { [ -z "$(leftovers "$1")" ]; }

OWNERS=()
# shellcheck disable=SC2329  # invoked via trap
reap_owners() {
	local p
	for p in "${OWNERS[@]}"; do pkill -KILL -P "$p" 2>/dev/null || true; kill -KILL "$p" 2>/dev/null || true; done
	for p in "${KILL_INSTANCES[@]}"; do bash "$REPO_DIR/deploy/teardown.sh" "$p" --purge >/dev/null 2>&1 || true; done
}
KILL_INSTANCES=()
trap 'reap_owners; cleanup' EXIT

log "3b. a --test setup does not move dumpstar:latest"
# A --test setup of an image whose ID differs from whatever latest names: were
# latest moved, its ID would change. The sentinel is the suite's own image plus
# a label, so it builds in a moment and still runs the seeding container.
latest_id() { podman image inspect -f '{{.Id}}' dumpstar:latest 2>/dev/null || echo none; }
K0="${INSTANCE}-k0"
SENTINEL="localhost/dumpstar-sentinel:${INSTANCE}"
printf 'FROM %s\nLABEL sentinel=%s\n' "${DUMPSTAR_PREBUILT_IMAGE:-localhost/dumpstar:${INSTANCE}}" "$INSTANCE" \
	| podman build -q -t "$SENTINEL" - >/dev/null
LATEST_BEFORE="$(latest_id)"
DUMPSTAR_PREBUILT_IMAGE="$SENTINEL" bash "$REPO_DIR/deploy/setup.sh" "$K0" --test >/dev/null
bash "$REPO_DIR/deploy/teardown.sh" "$K0" --purge >/dev/null 2>&1 || true
podman rmi "$SENTINEL" >/dev/null 2>&1 || true
check "dumpstar:latest names the same image before and after" "$LATEST_BEFORE" "$(latest_id)"

log "4. the owner is SIGKILLed after setup returned: the instance is removed"
K1="${INSTANCE}-k1"
KILL_INSTANCES+=("$K1")
bash -c 'bash "$1" "$2" --test >"$3" 2>&1; : >"$3.done"; exec tail -f /dev/null' _ \
	"$REPO_DIR/deploy/setup.sh" "$K1" "$WORK/k1.log" &
OWNER=$!
OWNERS+=("$OWNER")
wait_until 300 0.25 test -e "$WORK/k1.log.done" || true
check "setup returned and the instance exists while its owner lives" yes \
	"$([ -e "${QUADLET_DIR}/dumpstar-${K1}.container" ] && [ -n "$(leftovers "$K1")" ] && echo yes || echo no)"
kill -KILL "$OWNER"
pkill -KILL -P "$OWNER" 2>/dev/null || true
wait_until 120 0.5 gone "$K1" || true
check "nothing of the instance is left once its owner is killed" "" "$(leftovers "$K1")"

log "5. the owner is SIGKILLed while setup is still running: the instance is removed"
K2="${INSTANCE}-k2"
KILL_INSTANCES+=("$K2")
bash -c 'bash "$1" "$2" --test >"$3" 2>&1; : >"$3.done"; :' _ \
	"$REPO_DIR/deploy/setup.sh" "$K2" "$WORK/k2.log" &
OWNER=$!
OWNERS+=("$OWNER")
wait_until 300 0.05 test -e "${QUADLET_DIR}/dumpstar-${K2}.container" || true
kill -KILL "$OWNER"
wait_until 120 0.5 gone "$K2" || true
check "nothing of the instance is left once its owner is killed mid-setup" "" "$(leftovers "$K2")"

printf '\n=== %d passed, %d failed ===\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
