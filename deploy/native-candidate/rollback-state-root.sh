#!/usr/bin/env bash
# Restore the pre-switch root and binary recorded by switch-state-root.sh.
#
# This is a pointer move plus a binary restore: the previous root was never modified, so rolling
# back cannot lose data committed under the migrated root — but it also cannot see it. Anything
# written after the switch lives only in the new root, and this script does not merge the two.
# That is why the switch script rolls back automatically when its own verification fails, before
# any writer reaches the new authority.
#
# Idempotent: running it twice with no switch record present is a no-op with a clear message, so a
# failed rollback can be retried rather than leaving an operator guessing.
set -Eeuo pipefail
umask 077
trap 'printf "state-root rollback failed at line %s (exit %s)\n" "$LINENO" "$?" >&2' ERR

: "${SAGE_PROD_SLOT:?set the active native production directory}"

slot="$SAGE_PROD_SLOT"
env_file="$slot/database.env"
service="${SAGE_DB_SERVICE:-x-sage-db-production.service}"
bun_container="${SAGE_BUN_CONTAINER:-x-sage-native-production-bun-1}"
# The readiness probe's port is configurable so this script can be exercised against an isolated
# slot, where the production service and container do not exist. Defaults match the live layout.
health_url="${SAGE_DB_HEALTH_URL:-http://127.0.0.1:3901/api/health}"

if [[ ! -f "$env_file.before-state-root" ]]; then
    printf 'no switch record at %s.before-state-root; nothing to roll back\n' "$env_file" >&2
    exit 0
fi
# The binary must come back too: the old root carries no `state_root`, but the new binary is
# written to prefer it when present, and keeping the pair matched is what makes the state
# unambiguous rather than "whichever reader happened to run".
for required in "$slot/sage-db-server.before-state-root" "$slot/server.sha256.before-state-root"; do
    if [[ ! -f "$required" ]]; then
        printf 'the switch record exists but %s is missing; refusing a partial rollback\n' \
            "$required" >&2
        exit 1
    fi
done

docker stop "$bun_container" >/dev/null 2>&1 || true
systemctl --user stop "$service"

install -m 700 "$slot/sage-db-server.before-state-root" "$slot/sage-db-server"
cp -p "$slot/server.sha256.before-state-root" "$slot/server.sha256"
cp -p "$env_file.before-state-root" "$env_file"

if ! systemctl --user start "$service"; then
    printf 'the restored service failed to start; the rollback record is kept\n' >&2
    exit 1
fi
for _ in $(seq 1 120); do
    if curl -fsS --max-time 5 "$health_url" |
        jq -e '.ok and .readReady and .writeReady' >/dev/null 2>&1; then
        ready=1
        break
    fi
    sleep 1
done
if [[ "${ready:-0}" != 1 ]]; then
    printf 'the restored database is not ready; the rollback record is kept for inspection\n' >&2
    exit 1
fi

docker start "$bun_container" >/dev/null
for _ in $(seq 1 120); do
    if docker inspect --format '{{.State.Health.Status}}' "$bun_container" 2>/dev/null |
        grep -qx healthy; then
        break
    fi
    sleep 1
done

# Kept, not deleted: a rollback that erases its own provenance cannot be audited, and the record
# is what tells the next operator which root is authoritative right now.
printf 'rolled back to %s\n' \
    "$(grep '^SAGE_DB_ROOT=' "$env_file" | cut -d= -f2-)"
printf 'the switch record is kept at %s.before-state-root\n' "$env_file"
