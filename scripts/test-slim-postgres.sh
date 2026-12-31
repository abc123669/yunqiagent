#!/usr/bin/env bash
# Run only on a development host. Creates its own local server, database and random role password.
# PG_BINDIR must contain PostgreSQL with pgvector installed. Never uses DATABASE_URL.
set -euo pipefail
: "${PG_BINDIR:?Specify PostgreSQL binaries (postgres, initdb, pg_ctl, createdb)}"
export PATH="$PG_BINDIR:$PATH" PGHOST=127.0.0.1 PGUSER=yq_slim_test
unset DATABASE_URL YQ_TEST_DATABASE_URL PGDATABASE PGSERVICE PGSERVICEFILE PGOPTIONS PGHOSTADDR
umask 077
tmp="$(mktemp -d "${TMPDIR:-/tmp}/yq-slim-pg.XXXXXXXX")"
export PGPORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
python3 -c 'import secrets; print(secrets.token_hex(24))' > "$tmp/password"
started=0
cleanup(){
    if (( started )); then
        pg_ctl -D "$tmp/data" -m fast -w stop >/dev/null || { echo "Could not stop private test server at $tmp" >&2; return; }
    fi
    # Only the mktemp tree owned by this invocation.
    rm -rf -- "$tmp"
}
trap cleanup EXIT
initdb -U "$PGUSER" --pwfile="$tmp/password" -D "$tmp/data" --no-locale -E UTF8 -A scram-sha-256 >/dev/null
pg_ctl -D "$tmp/data" -l "$tmp/server.log" -o "-p $PGPORT -c listen_addresses='127.0.0.1' -c unix_socket_directories='' -c shared_buffers=32MB" -w start >/dev/null
started=1
PGPASSWORD="$(cat "$tmp/password")"; export PGPASSWORD
if [[ -n "${YQ_IDLE_BASELINE:-}" && -n "${YQ_IDLE_LOCAL:-}" ]]; then
    createdb yq_idle
    DATABASE_URL="postgres://$PGUSER:$PGPASSWORD@127.0.0.1:$PGPORT/yq_idle" \
        python3 scripts/measure-idle.py "$YQ_IDLE_BASELINE" "$YQ_IDLE_LOCAL" "$(head -1 "$tmp/data/postmaster.pid")"
fi
run() {
    local db="yq_$1"; shift
    createdb "$db"
    YQ_TEST_DATABASE_URL="postgres://$PGUSER:$PGPASSWORD@127.0.0.1:$PGPORT/$db" \
        cargo test --locked "$@" -- --ignored --test-threads=1 | tee "$tmp/result"
    grep -Eq 'test result: ok\. [1-9][0-9]* passed;' "$tmp/result" || { echo "No executed tests for $db" >&2; return 1; }
}
run recovery -p yq-life --lib life_recovers_after_three_failed_wakes_and_restart_against_real_db
run source -p yq-life --lib sourced_observation_reaches_next_wake_after_reconnect_against_real_db
run reuse -p yq-life --lib scope_and_independent_outcome_govern_actual_route_reuse
run cognition -p yq-life --lib durable_cognition_retrieves_scoped_context_completes_and_recovers
run delegation -p yq-cli --test delegation_db
run memory -p yq-memory --test scoped_memory_db
run upgrade -p yq-db --test upgrade_db
run lineage -p yq-cli --test migration_lineage_db
