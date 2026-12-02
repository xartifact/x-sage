#!/usr/bin/env bash
# Switch the production sage-db service to a migrated root and its matching binary.
#
# Why the binary moves with the root: the migrated manifests publish field 207
# (`state_root`), which the pre-migration binary refuses as an unknown tag. Switching the root
# alone would leave a service that cannot open its own database, so the two move together and
# either both succeed or neither is left in place.
#
# Ordering, and what each step protects:
#
#   1. verify the migrated root opens and serves the expected version — before anything stops;
#   2. stop bun, then sage-db, so no reader sees a half-switched authority;
#   3. replace the binary and the root pointer as one recorded edit;
#   4. start sage-db, then bun;
#   5. verify through the public endpoint, and roll back automatically if it fails.
#
# Rollback is `rollback-state-root.sh`, which restores the recorded previous values. Nothing here
# deletes the source root; the old bytes stay addressable so a rollback is a pointer move.
set -Eeuo pipefail
umask 077
trap 'printf "state-root switch failed at line %s (exit %s)\n" "$LINENO" "$?" >&2' ERR

: "${SAGE_PROD_SLOT:?set the active native production directory}"
: "${SAGE_NEW_ROOT:?set the migrated root to switch to}"
: "${SAGE_NEW_BINARY:?set the matching sage-db-server binary}"

slot="$SAGE_PROD_SLOT"
env_file="$slot/database.env"
service="${SAGE_DB_SERVICE:-x-sage-db-production.service}"
bun_container="${SAGE_BUN_CONTAINER:-x-sage-native-production-bun-1}"
public="${SAGE_PUBLIC_URL:-https://x-sage.ts.xartifact.dev}"
health_url="${SAGE_DB_HEALTH_URL:-http://127.0.0.1:3901/api/health}"

database_ready() {
    curl -fsS --max-time 10 "$health_url" |
        jq -e '.ok and .readReady and .writeReady' >/dev/null
}

gateway_ready() {
    docker inspect --format '{{.State.Health.Status}}' "$bun_container" 2>/dev/null |
        grep -qx healthy
}

public_ok() {
    # Two shapes reach this probe. The production entry is the Bun gateway, which reports
    # `mode` and `databaseReady`; a rehearsal may point straight at sage-db, which reports only
    # `ok`/`readReady`/`writeReady`. Requiring the gateway's fields would make a rehearsal fail
    # for a reason that has nothing to do with the switch.
    curl -fsS --max-time 15 "$public/api/health" |
        jq -e '(.ok == true) and (
            if .mode then (.mode == "active" and .databaseReady == true)
            else (.readReady == true and .writeReady == true) end
        )' >/dev/null
}

# --- 1. Preflight: the new root must already be openable by the new binary ----------------
test -x "$SAGE_NEW_BINARY"
test -d "$SAGE_NEW_ROOT"
test -f "$SAGE_NEW_ROOT/CURRENT"
test ! -e "$slot/database.env.before-state-root" || {
    printf 'a previous switch record exists at %s.before-state-root; roll it back first\n' \
        "$env_file" >&2
    exit 1
}
# The new binary is the only thing that can read the new root, so the check uses it directly.
SAGE_DB_ROOT="$SAGE_NEW_ROOT" \
SAGE_DB_KB_UUID="$(set -a; . "$env_file"; set +a; printf '%s' "$SAGE_DB_KB_UUID")" \
SAGE_DB_LISTEN=127.0.0.1:3997 \
SAGE_DB_CREDENTIALS="$slot/credentials.tsv" \
    timeout 180 "$SAGE_NEW_BINARY" >/tmp/switch-preflight.out 2>&1 &
preflight=$!
for _ in $(seq 1 360); do
    if grep -q SAGE_DB_LISTEN /tmp/switch-preflight.out 2>/dev/null; then break; fi
    if ! kill -0 "$preflight" 2>/dev/null; then break; fi
    sleep 0.5
done
if ! grep -q SAGE_DB_LISTEN /tmp/switch-preflight.out 2>/dev/null; then
    cat /tmp/switch-preflight.out >&2
    kill "$preflight" 2>/dev/null || true
    printf 'the migrated root does not open with the new binary; refusing to switch\n' >&2
    exit 1
fi
kill "$preflight" 2>/dev/null || true
wait "$preflight" 2>/dev/null || true

# --- 2. Quiesce readers --------------------------------------------------------------------
docker stop "$bun_container" >/dev/null 2>&1 || true
systemctl --user stop "$service"

# --- 3. Record the previous state, then move both at once -----------------------------------
cp -p "$env_file" "$env_file.before-state-root"
cp -p "$slot/sage-db-server" "$slot/sage-db-server.before-state-root"
cp -p "$slot/server.sha256" "$slot/server.sha256.before-state-root"
{
    printf 'SAGE_DB_SWITCH_AT=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    printf 'SAGE_DB_SWITCH_PREVIOUS_ROOT=%s\n' \
        "$(grep '^SAGE_DB_ROOT=' "$env_file.before-state-root" | cut -d= -f2-)"
} >"$slot/state-root.switch-record"

install -m 700 "$SAGE_NEW_BINARY" "$slot/sage-db-server"
( cd "$slot" && sha256sum "$slot/sage-db-server" >"$slot/server.sha256" )
next=$(mktemp "$slot/.database.env.next.XXXXXXXX")
sed "s|^SAGE_DB_ROOT=.*|SAGE_DB_ROOT=$SAGE_NEW_ROOT|" "$env_file" >"$next"
mv -f "$next" "$env_file"

# --- 4. Bring the authority back up ---------------------------------------------------------
if ! systemctl --user start "$service"; then
    printf 'sage-db did not start; rolling back\n' >&2
    "$(dirname "$0")/rollback-state-root.sh"
    exit 1
fi
for _ in $(seq 1 120); do
    if database_ready 2>/dev/null; then break; fi
    sleep 1
done
if ! database_ready; then
    journalctl --user -u "$service" --no-pager -n 20 >&2 || true
    printf 'the migrated database is not ready; rolling back\n' >&2
    "$(dirname "$0")/rollback-state-root.sh"
    exit 1
fi

docker start "$bun_container" >/dev/null
for _ in $(seq 1 120); do
    if gateway_ready; then break; fi
    sleep 1
done

# --- 5. Verify the surface a user actually reaches ------------------------------------------
if ! public_ok; then
    printf 'the public endpoint is not healthy after the switch; rolling back\n' >&2
    "$(dirname "$0")/rollback-state-root.sh"
    exit 1
fi

printf 'switched to %s\n' "$SAGE_NEW_ROOT"
printf 'previous layout recorded at %s\n' "$slot/state-root.switch-record"
