#!/usr/bin/env python3
"""Carry paused plans out of a restored #158 database, never a live DSN.

The SQLx history and sample data are synthetic; all SQL up to and including
the pinned main 029 migration is real. Requires pg_dump and pg_restore.
"""
import argparse
import concurrent.futures
import hashlib
import json
from pathlib import Path
import secrets
import subprocess
import uuid

from clean_target_smoke import busy
from isolated_pg import dsn, fingerprint, isolated_pg
from migration_lineage_smoke import REPEAT_HASH, check, database, prefix, restore_copy


def uid(n):
    return str(uuid.UUID(int=n))


def selected(*ids):
    return [s for n in ids for s in ("--goal", uid(n))]


def seed(cluster, ddl):
    version = database(cluster, "main_158")
    prefix(version)
    version.sql(ddl + f"""
        INSERT INTO _sqlx_migrations VALUES (29,'life reminder repeat',now(),true,decode('{REPEAT_HASH}','hex'),0);
        INSERT INTO life_reminders(content,due_at,repeat_rule,session_key,channel,status,claimed_at) VALUES
          ('合成日提醒',now(),'daily','合成路由','qq','pending',NULL),
          ('合成周提醒',now(),'weekdays','合成路由','both','delivering',now()),
          ('合成已发提醒',now(),NULL,NULL,'local','delivered',NULL),
          ('合成取消提醒',now(),'daily',NULL,'local','cancelled',NULL);
        INSERT INTO sessions(session_id,role,content) VALUES(gen_random_uuid(),'user','未经归属的消息');
        INSERT INTO memories(kind,content) VALUES('user','合成旧记忆');
        INSERT INTO agent_goals(id,title,completion_condition,priority,status)
          SELECT lpad(to_hex(i),32,'0')::uuid, '航海图'||i, '核对潮汐'||i, i,
            CASE i WHEN 2 THEN 'paused' WHEN 5 THEN 'completed' WHEN 6 THEN 'failed' ELSE 'active' END
          FROM generate_series(1,66) i;
        UPDATE agent_goals SET outcome='有结果' WHERE id IN ('{uid(5)}','{uid(6)}','{uid(7)}');
        UPDATE agent_goals SET title='password=synthetic-only' WHERE id='{uid(9)}';
        UPDATE agent_goals SET completion_condition='两段'||chr(10)||'内容' WHERE id='{uid(12)}';
        INSERT INTO agent_goal_dependencies VALUES
          ('{uid(2)}','{uid(1)}'),('{uid(3)}','{uid(2)}'),('{uid(3)}','{uid(1)}'),
          ('{uid(8)}','{uid(5)}'),('{uid(10)}','{uid(11)}'),('{uid(11)}','{uid(10)}');
        INSERT INTO agent_goal_checks(goal_id,subject,predicate,expected,memory_session,may_propose_goals)
          VALUES('{uid(1)}','合成核验','状态','true','合成会话',true);
        INSERT INTO agent_goal_delegation_policies(goal_id,allowed_executors,allowed_workspaces,auto_submit)
          VALUES('{uid(1)}',ARRAY['合成执行器'],ARRAY['合成路径'],true);
        INSERT INTO agent_goal_checks(goal_id,subject,predicate,expected)
          SELECT lpad(to_hex(i),32,'0')::uuid,'合成核验','状态','true' FROM generate_series(61,66) i;
        INSERT INTO cognitive_events(id,source,goal_id,priority,status)
          SELECT lpad(to_hex(i+140),32,'0')::uuid,'authorization',lpad(to_hex(i),32,'0')::uuid,1,
            CASE i WHEN 61 THEN 'queued' WHEN 62 THEN 'running' WHEN 63 THEN 'needs_review' ELSE 'quiet' END
          FROM generate_series(61,66) i;
        INSERT INTO distributed_tasks(task_id,idempotency_key,goal,requested_workdir)
          VALUES('{uid(301)}','合成记录','合成任务','合成路径');
        UPDATE agent_goal_checks SET distributed_task_id='{uid(301)}' WHERE goal_id='{uid(64)}';
        INSERT INTO cognitive_task_delegations(event_id,source_goal_id,fact_revision,executor_id,workspace,task_goal,reason,timeout_seconds)
          VALUES('{uid(205)}','{uid(65)}',1,'合成执行器','合成路径','合成任务','合成理由',60);
        INSERT INTO cognitive_goal_proposals(event_id,source_goal_id,fact_revision,subject,predicate,title,
          reason,expected_value,completion_condition,priority)
          VALUES('{uid(206)}','{uid(66)}',1,'合成核验','状态','合成目标','合成理由','是','合成判断',1);
    """)
    old = restore_copy(cluster, version)
    # pg_restore uses setval(), so a sequence's WAL preallocation counter
    # (log_cnt) may differ. The next value and is_called must not change.
    names, primary = fingerprint(version)
    restored_names, restored = fingerprint(old)
    assert names == restored_names
    for table, a, b in zip(names, primary.splitlines(), restored.splitlines(), strict=True):
        if a != b:
            assert table in ("memories_id_seq", "sessions_id_seq"), table
            query = f"SELECT last_value,is_called FROM {table}"
            assert version.sql(query) == old.sql(query)
    secret = secrets.token_hex(24)
    old.sql(f"""
        CREATE ROLE plan_reader LOGIN NOINHERIT PASSWORD '{secret}';
        ALTER ROLE plan_reader SET default_transaction_read_only=on;
        GRANT USAGE ON SCHEMA public TO plan_reader;
        GRANT SELECT(version,success,checksum) ON _sqlx_migrations TO plan_reader;
        GRANT SELECT(status,channel,repeat_rule) ON life_reminders TO plan_reader;
        GRANT SELECT(id,title,completion_condition,priority,status,outcome,updated_at)
          ON agent_goals TO plan_reader;
        GRANT SELECT(goal_id,dependency_id) ON agent_goal_dependencies TO plan_reader;
        GRANT SELECT(enabled,goal_id,distributed_task_id) ON agent_goal_checks TO plan_reader;
        GRANT SELECT(enabled) ON agent_goal_delegation_policies TO plan_reader;
        GRANT SELECT(goal_id,status) ON cognitive_events TO plan_reader;
        GRANT SELECT(source_goal_id,status,distributed_task_id) ON cognitive_task_delegations TO plan_reader;
        GRANT SELECT(source_goal_id,status) ON cognitive_goal_proposals TO plan_reader;
    """)
    assert old.sql("""SELECT has_column_privilege('plan_reader','life_reminders','content','SELECT'),
        has_column_privilege('plan_reader','life_reminders','session_key','SELECT'),
        has_column_privilege('plan_reader','agent_goal_checks','memory_session','SELECT'),
        has_table_privilege('plan_reader','sessions','SELECT'),
        has_table_privilege('plan_reader','memories','SELECT')""") == "f|f|f|f|f"
    return version, old, secret


def exercise(cluster, ddl):
    original, old, secret = seed(cluster, ddl)
    root_before, source_before = fingerprint(original), fingerprint(old)
    target = database(cluster, "personal_trial")
    target.command("migrate")
    before = fingerprint(target)

    def url(r):
        return dsn(cluster.env["PGPORT"], "plan_reader", secret, r.db)

    def run(*args, source=old, dest=target, ok=True, extra=None, human=False):
        env = dict(cluster.env, YQ_MAIN_RESTORE_URL=url(source),
                   YQ_COMPANION_TRIAL_URL=dest.env["DATABASE_URL"], TOKIO_WORKER_THREADS="2")
        env.update(extra or {})
        env = {k: v for k, v in env.items() if v is not None}
        options = [] if human else ["--json"]
        p = subprocess.run([cluster.binary, "carry-goals", *options, *args], env=env, cwd=cluster.tmp,
                           text=True, capture_output=True, timeout=15)
        assert p.returncode in (0, 1, 2)
        assert not any(s in p.stdout + p.stderr for s in (
            secret, env["PGPASSWORD"], "postgres", "合成", "未经归属的消息", "synthetic-only"))
        if ok is not None:
            assert (p.returncode == 0) == ok, (args, p.stderr[:180])
        if p.returncode != 0:
            assert not p.stdout
            return None
        return p.stdout if human else json.loads(p.stdout)

    # Ignore normal application configuration, even if it points at a valid DB.
    (Path(cluster.tmp) / ".env").write_text("YQ_MAIN_RESTORE_URL=" + url(old) + "\n")
    run(ok=False, extra={"YQ_MAIN_RESTORE_URL": None, "DATABASE_URL": url(old)})
    run(ok=False, extra={"YQ_MAIN_RESTORE_URL": old.env["DATABASE_URL"]})
    run(ok=False, extra={"YQ_MAIN_RESTORE_URL": url(old) + "&dbname=other_restore"})
    run(ok=False, source=original)
    audit = run(extra={"YQ_COMPANION_TRIAL_URL": None})
    assert audit["read_only"] and "confirm" not in audit and "航海图" not in str(audit)
    data = audit["kept_on_main"]
    assert data["enabled_checks"] == 7 and data["enabled_delegation_policies"] == 1
    assert data["goal_counts"] == {"active": 63, "paused": 1, "completed": 1, "failed": 1}
    assert data["preliminary_candidates"] == 57
    human = run(human=True)
    assert "工作日" in human and "在途，结果未知" in human and "航海图" not in human
    assert {(i["status"], i["channel"], i["rule"], i["count"]) for i in data["reminders"]} == {
        ("pending", "local", "once", 1), ("pending", "qq", "daily", 1),
        ("delivering", "both", "weekdays", 1), ("delivered", "local", "once", 1),
        ("cancelled", "local", "daily", 1)}
    first = run("--list")
    rest = run("--list", "--after", first["next_after"])
    listed = first["candidates"] + rest["candidates"]
    assert len(first["candidates"]) == 50 and rest["next_after"] is None
    assert [g["id"] for g in listed] == [uid(i) for i in range(1,61) if i not in (5,6,7)]
    assert "核对潮汐" not in str(listed) and listed[5]["title"] is None
    assert listed[2]["prerequisites"] == [uid(1), uid(2)]
    assert "下一页" in run("--list", human=True)
    print("PASS pinned main #158 dump/restore; limited reader, 5 reminder buckets, 8 retained grants, 50+7 candidates")

    for ids in ((3,), (5,), (6,), (7,), (8,), (9,), (10,11), (12,), (71,), (1,1), tuple(range(1,34))):
        run(*selected(*ids), ok=False)
    for i in range(61,67):
        run(*selected(1,i), ok=False)
    run("--confirm", "no", ok=False)
    chosen = selected(1,2,3)
    plan = run(*chosen)
    code = plan["confirm"]
    assert code in run(*chosen, human=True)
    assert plan["read_only"] and plan["target_status"] == "paused" and len(code) == 24
    assert [g["id"] for g in plan["goals"]] == [uid(1), uid(2), uid(3)]
    assert len(plan["dependencies"]) == 3 and run(*selected(3,1,2)) == plan
    assert "航海图4" not in str(plan) and "核对潮汐4" not in str(plan)
    run(*chosen, "--confirm", "0"*24, ok=False)
    run(*selected(1), "--confirm", code, ok=False)
    apply = [*chosen, "--confirm", code]
    with busy(target):
        run(*apply, ok=False)
    assert fingerprint(target) == before
    print("PASS explicit complete DAG only; no terminal, inconsistent, absent, cyclic, sensitive or partial selections")
    print("PASS queued, running, needs-review, task-bound, pending delegation and proposal refused even with a valid goal")

    # Keep the audit subject untouched; vary disposable clones only.
    changed = database(cluster, "other_restore", old.db)
    run(*apply, source=changed, ok=False)
    prior = run(*chosen, source=changed)["confirm"]
    changed.sql(f"UPDATE agent_goals SET completion_condition='改口' WHERE id='{uid(2)}'")
    run(*chosen, "--confirm", prior, source=changed, ok=False)
    changed.sql("GRANT UPDATE(title) ON agent_goals TO plan_reader")
    run(*chosen, source=changed, ok=False)
    changed.sql("""REVOKE UPDATE(title) ON agent_goals FROM plan_reader;
        INSERT INTO _sqlx_migrations VALUES (30,'future',now(),true,decode(repeat('ab',48),'hex'),0)""")
    run(*chosen, source=changed, ok=False)
    blank = database(cluster, "blank_trial")
    run(*apply, dest=blank, ok=False)
    assert not blank.sql("SELECT to_regclass('_sqlx_migrations')")
    other = database(cluster, "other_trial", target.db)
    run(*apply, dest=other, ok=False)
    alternate = run(*chosen, dest=other)["confirm"]
    other.sql("INSERT INTO life_rhythm(key,value,origin) VALUES('quiet_hours','[]','user_set')")
    occupied = fingerprint(other)
    run(*chosen, "--confirm", alternate, dest=other, ok=False)
    assert fingerprint(other) == occupied
    rollback = database(cluster, "rollback_trial", target.db)
    rollback.sql("ALTER TABLE agent_goal_dependencies ADD CONSTRAINT no_edges CHECK(false)")
    alternate = run(*chosen, dest=rollback)["confirm"]
    run(*chosen, "--confirm", alternate, dest=rollback, ok=False)
    assert fingerprint(rollback) == before == fingerprint(target)
    print("PASS changed source, permissions, future ledger, swapped or occupied target rejected; late edge error rolled back all goals")

    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        results = list(ex.map(lambda _: run(*apply, ok=None), range(4)))
    success, = [result for result in results if result is not None]
    mapping = success["old_to_new"]
    assert not success["read_only"] and success["dependencies_copied"] == 3
    assert set(mapping) == {uid(1), uid(2), uid(3)} and set(mapping).isdisjoint(mapping.values())
    assert "核对潮汐" not in str(success)
    after = fingerprint(target)
    assert before[0] == after[0]
    assert {name for name,a,b in zip(before[0],before[1].splitlines(),after[1].splitlines()) if a != b} == {
        "agent_goals", "agent_goal_dependencies"}
    rows = {g["id"]: g for g in json.loads(target.command("state", "goals"))}
    assert len(rows) == 3
    for i in (1,2,3):
        g = rows[mapping[uid(i)]]
        assert (g["title"],g["completion_condition"],g["priority"]) == (f"航海图{i}",f"核对潮汐{i}",i)
        assert g["status"] == "paused" and g["outcome"] is None and g["blocked"] == (i != 1)
    assert set(target.sql("SELECT goal_id,dependency_id FROM agent_goal_dependencies").splitlines()) == {
        f"{mapping[uid(a)]}|{mapping[uid(b)]}" for a,b in ((2,1),(3,1),(3,2))}
    assert json.loads(target.command("companion", "--json", "pulse"))["created"] == 0
    assert not json.loads(target.command("state", "check-status", mapping[uid(1)]))
    run(*apply, ok=False)
    assert check(target, "companion_3")["next"] is None
    assert fingerprint(target) == after and check(old, "main_repeat_029")["compatible"] is False
    assert fingerprint(old) == source_before and fingerprint(original) == root_before
    print("PASS 4 confirmations, 1 commit; 3 new paused UUIDs and 3 edges only; no polling, grants, reminders or source changes")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    parser.add_argument("--main-158-sql", type=Path, required=True)
    args = parser.parse_args()
    ddl = args.main_158_sql.read_bytes()
    if hashlib.sha384(ddl).hexdigest() != REPEAT_HASH:
        parser.error("Not the pinned #158 SQL bytes; no server started or SQL applied.")
    with isolated_pg(args.binary.resolve(strict=True)) as cluster:
        exercise(cluster, ddl.decode())
