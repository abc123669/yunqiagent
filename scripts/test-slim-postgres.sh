#!/usr/bin/env bash
# Run only on a development host. Creates its own local server, database and random role password.
# PG_BINDIR must contain PostgreSQL with pgvector installed. Never uses DATABASE_URL.
set -euo pipefail
: "${PG_BINDIR:?Specify PostgreSQL binaries (postgres, initdb, pg_ctl, createdb)}"
export PATH="$PG_BINDIR:$PATH" PGHOST=127.0.0.1 PGUSER=yq_test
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
if [[ "${YQ_CASE:-}" == "baseline" ]]; then
    : "${YQ_BASELINE_BIN:?Specify the original 1db5621 CLI for the baseline control}"
    createdb yq_old_delegation
    export DATABASE_URL="postgres://$PGUSER:$PGPASSWORD@127.0.0.1:$PGPORT/yq_old_delegation"
    "$YQ_BASELINE_BIN" migrate >/dev/null
    psql -Xq -v ON_ERROR_STOP=1 -d yq_old_delegation <<'SQL'
INSERT INTO agent_goals(id,title,completion_condition,priority,status)
VALUES('99900000-0000-4000-8000-000000000001','receipt-check','observed true',50,'active');
INSERT INTO agent_goal_checks(goal_id,subject,predicate,expected)
SELECT id,'fixture:before','ready','true'::jsonb FROM agent_goals;
INSERT INTO world_facts(subject,predicate,revision,value,evidence,source)
VALUES('fixture:before','ready',1,'true','observed','offline fixture');
INSERT INTO agent_goal_delegation_policies(goal_id,allowed_executors,allowed_workspaces)
SELECT id,ARRAY['fixture'],ARRAY['/srv/synthetic'] FROM agent_goals;
INSERT INTO cognitive_task_delegations
(id,event_id,source_goal_id,fact_revision,executor_id,workspace,task_goal,reason,timeout_seconds)
SELECT '99900000-0000-4000-8000-000000000002',id,goal_id,1,'fixture','/srv/synthetic','write a receipt','offline check',60
FROM cognitive_events WHERE fact_revision=1;
SQL
    "$YQ_BASELINE_BIN" state approve-delegation 99900000-0000-4000-8000-000000000002 >/dev/null
    counts="$(psql -XAt -d yq_old_delegation -c "SELECT count(*), count(workspace_id),
          count(*) FILTER (WHERE workspace_id=ANY(ARRAY['fixture'])) FROM distributed_tasks WHERE status='queued'")"
    [[ "$counts" == "1|0|0" ]] || { echo "Unexpected baseline: $counts" >&2; exit 1; }
    echo "BASELINE approved=1 queued=1 assigned_workspace=0 eligible_under_workspace_filter=0"
    unset DATABASE_URL
fi
case "${YQ_CASE:-}" in
    baseline) exit 0 ;;
    idle) : "${YQ_IDLE_BASELINE:?}" "${YQ_IDLE_LOCAL:?}"; exit 0 ;;
esac
python3 scripts/postgres.py "${YQ_CASE:-all}"
