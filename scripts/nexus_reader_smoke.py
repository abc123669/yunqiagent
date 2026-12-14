#!/usr/bin/env python3
"""Check individual Nexus projection grants in a newly initialized local PG.

The test creates roles only inside a private loopback-only cluster that is stopped
and removed on exit. Pass an optional 043 binary to exercise the upgrade path.
"""
import argparse
import http.server
import json
from pathlib import Path
import secrets
import threading

from continuity_replay import Capture, invoke
from isolated_pg import dsn, isolated_pg

SCOPES = ("home", "today", "inbox", "pickup", "manner")


def exercise(r, previous):
    identities = {"fixture_owner": r.env["DATABASE_URL"]}

    def c(*args):
        return json.loads(r.command("companion", "--json", *map(str, args)))

    def request(role, scope):
        env = {k: r.env[k] for k in ("HOME", "PATH", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH") if k in r.env}
        env["YQ_NEXUS_DATABASE_URL"] = identities[role]
        data = json.dumps(dict(kind="read", scope=scope)) + "\n"
        response = json.loads(invoke([r.binary, "nexus-stdio"], env, r.tmp, data))
        assert response["protocol"] == "yunqi.nexus/1"
        return response

    def read(scope):
        row = request("reader_" + scope, scope)
        assert row["kind"] == "read", (scope, row)
        return row["reply"]

    def fingerprint():
        tables = ("sessions", "companion_paths", "companion_steps", "companion_handoff",
                  "companion_reviews", "companion_drafts", "companion_notes", "companion_checkins",
                  "companion_tuning", "companion_heads", "companion_events", "life_reminders")
        return [r.sql(f"SELECT md5(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text)::text) FROM {t} t")
                for t in tables]

    if previous:
        invoke([str(previous), "migrate"], r.env, r.tmp)
        assert r.sql("SELECT max(version) FROM _sqlx_migrations") == "43"
        invoke([str(previous), "companion", "note"], r.env, r.tmp, "关于旧手记，我还要看底稿。\n")
        for scope in SCOPES:
            assert request("fixture_owner", scope)["code"] == "storage"
    r.command("migrate")
    r.command("migrate")
    if previous:
        assert r.sql("SELECT count(*) FROM companion_notes") == "1"
    for scope in SCOPES:
        role = "reader_" + scope
        temporary = secrets.token_hex(32)
        identities[role] = dsn(r.env["PGPORT"], role, temporary)
        r.sql(f"CREATE ROLE {role} LOGIN NOINHERIT PASSWORD '{temporary}'; GRANT USAGE ON SCHEMA public TO {role}")
        assert request(role, scope)["code"] == "storage"
        r.sql(f"GRANT SELECT ON public.companion_nexus_{scope} TO {role}")
        # Verify the database grant, not just the data chosen by the renderer.
        assert r.sql(f"""
            SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
            WHERE n.nspname='public' AND c.relkind IN ('r','v','m','p')
              AND has_any_column_privilege('{role}',c.oid,'SELECT,INSERT,UPDATE,REFERENCES')
            ORDER BY c.relname
        """) == "companion_nexus_" + scope
        assert r.sql(f"""
            SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
            WHERE n.nspname='public' AND c.relkind IN ('r','v','m','p')
              AND has_table_privilege('{role}',c.oid,'INSERT,UPDATE,DELETE,TRUNCATE')
        """) == "0"
        assert r.sql(f"""
            SELECT count(*) FROM information_schema.columns
            WHERE table_schema='public' AND table_name='companion_nexus_{scope}'
              AND column_name IN ('content','quote','loop_quote','choice_quote','payload',
                 'source_hash','source_id','session_id','turn_no','body','noticed_at')
        """) == "0"
        assert read(scope)
        for other in SCOPES:
            if other != scope:
                assert request(role, other)["code"] == "storage", (role, other)
    print("PASS isolated loopback-only PG, no default projections, five individually granted scopes, no base columns or writes")

    i = c("start", "远湾手帐", "仅交接可见的目标")["id"]
    step = c("add", i, "先挑机位", "--due", "2099-01-01T00:00:00Z")["id"]
    c("handoff", i)
    c("pulse")
    r.command("companion", "note", data="关于新手记，我还要核对私人船票。\n")
    item, *_ = c("checkin", "candidates")
    c("checkin", "plan", item["turn_no"], "2h")
    r.sql("""UPDATE companion_checkins SET planned_at=now()-interval '4 days',due_at=now()-interval '1 day';
             INSERT INTO companion_drafts(path_id,version,basis,route,state,origin,payload)
             SELECT path_id,version,basis,repeat('b',64),'ready','manual',
                    jsonb_build_object('title','私有草稿标题','paragraphs',jsonb_build_array('私有草稿正文'))
             FROM companion_brief""")
    r.chat("以后叫我小蜻蜓。")
    r.chat("回答太长了。")
    r.sql("UPDATE companion_tuning SET noticed_at=now()-interval '2 days'")
    r.chat("回答太长了。")
    r.chat("以后聊到线性代数时，回答详细一点。")
    r.chat("关于孤帆，我还要确认一段航线原话。")
    c("start", "孤帆", "仅本机可见的目标")
    c("pulse")
    before = fingerprint()
    calls = len(r.server.captured)
    for scope in SCOPES:
        result = read(scope)
        if scope != "manner":
            assert "远湾手帐" in result and "先挑机位" in result, (scope,result)
        assert ("仅交接可见的目标" in result) == (scope == "pickup")
        assert not any(s in result for s in ("旧手记", "新手记", "底稿", "私人船票", "私有草稿",
            "航线原话", "回答太长了", "仅本机可见", "小蜻蜓")), (scope,result)
    assert "待审作品 1 份" in read("home")
    assert "未结事项" in read("inbox")
    assert "多日反馈" in read("manner") and "线性代数" in read("manner")
    assert all(x["guidance"] in read("manner") for x in c("manner"))
    assert before == fingerprint() and calls == len(r.server.captured)
    print("PASS 12 table fingerprints, no reads sent to model, no raw quotes, private notes, identity or draft payloads")

    r.chat("以后请回答详细一点。")
    assert "多日反馈" not in read("manner") and "一般 · 你明确指定" in read("manner")
    r.sql("DELETE FROM sessions WHERE id=(SELECT source_id FROM companion_tuning ORDER BY turn_no DESC LIMIT 1)")
    assert "一般 · " not in read("manner")
    r.chat("聊到线性代数时，恢复默认回答长度。")
    assert "还没有足够依据" in read("manner")
    r.chat("关于远湾手帐，我决定改用长焦。")
    assert all("先挑机位" not in read(s) for s in SCOPES)
    assert "先复核" in read("pickup")
    c("revise", step, "--title", "核对长焦机位")
    assert "核对长焦机位" in read("pickup")
    r.chat("关于远湾手帐，之前的决定作废。", "repl")
    r.inspect("desktop", "/回忆 远湾手帐", ["已撤回", "之前的决定作废"], ["改用长焦"])
    assert c("pickup")["choice_state"] == "withdrawn"
    assert "决定已撤回" in read("pickup")
    assert all("核对长焦机位" not in read(s) for s in SCOPES)
    # Even a newly added step is not a replacement for an explicit decision.
    c("add", i, "备选机位", "--due", "2099-01-02T00:00:00Z")
    c("pulse")
    assert "决定已撤回" in read("inbox")
    assert "备选机位" in str(c("show", i))
    assert c("pickup")["step_title"] is None and c("pickup")["due_at"] is None
    assert all("备选机位" not in str(c(s)) for s in ("home", "today", "inbox"))
    assert all("备选机位" not in read(s) for s in SCOPES)
    r.inspect("desktop", "/接着", ["决定已撤回"], ["备选机位", "核对长焦机位"])
    r.probe("withdrawn handoff", "接着上次。", ["决定已撤回"], ["备选机位", "核对长焦机位"])
    assert r.checks[-1]["passed"], r.checks[-1]
    r.chat("关于远湾手帐，改成广角，之前的决定作废。")
    r.inspect("repl", "/回忆 远湾手帐", ["改成广角"], ["改用长焦", "之前的决定作废"])
    assert c("pickup")["choice_state"] == "decided" and "先复核" in read("pickup")
    print("PASS standalone withdrawal across REPL, desktop, CLI and scoped Nexus; replacement suffix stays historical")
    r.sql(f"UPDATE companion_paths SET rest_until=now()+interval '1 day' WHERE id={i}")
    assert all("远湾手帐" not in read(s) for s in SCOPES)
    r.sql(f"UPDATE companion_paths SET rest_until=NULL WHERE id={i}")
    r.chat("以后我说远湾手帐，指的是远湾原本。")
    r.command("continuity", "mute", "远湾原本")
    assert all("远湾手帐" not in read(s) for s in SCOPES)
    assert c("pickup") is None and "远湾手帐" not in str(c("home"))
    r.inspect("desktop", "/接着", ["没有可用的接力点"], ["远湾手帐"])
    r.sql("REVOKE SELECT ON public.companion_nexus_home FROM reader_home")
    assert request("reader_home", "home")["code"] == "storage"
    assert read("today")
    print("PASS corrected and erased sources, paused recommendations, muted aliases and independent grant withdrawal")


def main():
    if not __debug__:
        raise RuntimeError("Run with assertions enabled.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    parser.add_argument("--previous", type=Path, help="optional previous 043 CLI")
    args = parser.parse_args()
    previous = args.previous.resolve(strict=True) if args.previous else None
    with isolated_pg(args.binary.resolve(strict=True)) as r, \
            http.server.ThreadingHTTPServer(("127.0.0.1", 0), Capture) as server:
        server.captured = []
        r.server = server
        r.env.update(YQ_LLM_API_KEY="synthetic-local-fixture", YQ_LLM_TIMEOUT_SECS="5",
                     YQ_LLM_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(r, previous)
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
