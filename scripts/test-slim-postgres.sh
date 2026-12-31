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
failed=0
if [[ "${YQ_CASE:-}" != "idle" && "${YQ_CASE:-}" != "baseline" ]]; then
    python3 scripts/test-binary.py prepare "$tmp/test-binaries.json"
fi
run() {
    local label="$1" db="yq_$1"; shift
    if [[ -n "${YQ_CASE:-}" && "$label" != "$YQ_CASE" && ! ( "$YQ_CASE" == "legacy" && "$label" == legacy_* ) && ! ( "$YQ_CASE" == "extended" && "$label" == extra_* ) ]]; then return; fi
    createdb "$db"
    if ! YQ_TEST_DATABASE_URL="postgres://$PGUSER:$PGPASSWORD@127.0.0.1:$PGPORT/$db" \
        python3 scripts/test-binary.py run "$tmp/test-binaries.json" "$@" | tee "$tmp/result"; then failed=1; return; fi
    grep -Eq 'test result: ok\. [1-9][0-9]* passed;' "$tmp/result" || { echo "No executed tests for $db" >&2; failed=1; }
}
run recovery -p yq-life --lib life_recovers_after_three_failed_wakes_and_restart_against_real_db
run source -p yq-life --lib sourced_observation_reaches_next_wake_after_reconnect_against_real_db
run reuse -p yq-life --lib scope_and_independent_outcome_govern_actual_route_reuse
run cognition -p yq-life --lib durable_cognition_retrieves_scoped_context_completes_and_recovers
run delegation -p yq-cli --test delegation_db
run memory -p yq-memory --test scoped_memory_db
run upgrade -p yq-db --test upgrade_db
run lineage -p yq-cli --test migration_lineage_db
if [[ "${YQ_CASE:-}" == "legacy" ]]; then
    run legacy_failover -p yq-master --test provider_failover_db
    run legacy_terminal -p yq-hub --test terminal_state_db
    run legacy_steer -p yq-master --test steer_commands_db
    run legacy_tool -p yq-core --test steer_tool_db
    run legacy_slots -p yq-hub --test capacity_claim_db
    run legacy_store -p yq-hub --lib store::tests::pg_store_matches_semantics
    run legacy_boot -p yq-hub --lib tests::hub_boot_against_real_database
    run legacy_wait -p yq-cli --bin yunqiagent hub_integration_tests::wait_submit_polls_for_a_free_slot_and_returns_on_cancel
    run legacy_read -p yq-cli --bin yunqiagent hub_integration_tests::hub_read_commands_migrate_a_fresh_database
    run legacy_share -p yq-life --lib tests::share_claim_avoids_double_send_and_keeps_log_distinct
    run legacy_notify -p yq-life --lib tests::notification_failure_retry_and_restart_claim_against_real_db
    run legacy_due -p yq-life --lib tests::due_reminders_deliver_once_against_real_db
    run legacy_reschedule -p yq-life --lib tests::reschedule_moves_pending_reminder_and_refuses_settled_ones_against_real_db
    run legacy_concurrent -p yq-life --lib tests::concurrent_flushes_deliver_each_reminder_once_against_real_db
    run legacy_requeue -p yq-life --lib tests::stale_claim_is_requeued_and_delivered_against_real_db
    run legacy_route -p yq-life --lib tests::reminder_delivery_carries_the_session_key_against_real_db
    run legacy_repeat -p yq-life --lib tests::repeating_reminder_rearms_after_delivery_against_real_db
    run legacy_both -p yq-life --test reminder_both_local_once
    run legacy_routing -p yq-hub --lib routing::tests::decide_executor_reads_real_store_snapshots
    run legacy_doctor -p yq-cli --bin yunqiagent doctor::tests::doctor_reports_green_on_a_real_migrated_database
fi
if [[ "${YQ_CASE:-}" == "extended" ]]; then
    run extra_state -p yq-cli --bin yunqiagent state::tests::persisted_world_revisions_and_goal_transitions
    run extra_budget -p yq-life --lib cognition::tests::cognitive_budget_defers_without_spending_event_retry
    run extra_compact -p yq-life --lib cognition::tests::foreground_preemption_resumes_and_context_overflow_compacts
    run extra_idempotent -p yq-life --lib store::tests::activity_idempotency_and_budget_upsert_against_real_db
    run extra_replay -p yq-life --lib tests::replay_same_wake_does_not_execute_or_call_model_twice_against_real_db
    YQ_SOAK_SECONDS=12 run extra_resident -p yq-life --test stage3_soak
    run extra_start -p yq-master --lib ws::tests::worker_start_grant_round_trip_against_real_db
    run extra_vector -p yq-memory --lib embedding::tests::embedding_batches_index_and_reindex_scoped_memories
    run extra_usage -p yq-usage --test db_real
fi
case "${YQ_CASE:-}" in
    ""|idle|baseline|legacy|extended|recovery|source|reuse|cognition|delegation|memory|upgrade|lineage) ;;
    *) echo "Unknown YQ_CASE" >&2; exit 1 ;;
esac
exit "$failed"
