#!/usr/bin/env python3
"""Replay contradictory decisions through real local clients and a loopback recorder.

Run from the repository root with a built CLI and local PostgreSQL/pgvector.
A disposable cluster is created by isolated_pg. No QQ or external model is used.
The scores describe outgoing context, not the quality of generated answers.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import uuid

from continuity_replay import fixture
from isolated_pg import isolated_pg


def session():
    return str(uuid.uuid4())


def context(request):
    # Exclude only the immutable prefix and the current user's input.
    messages = request["messages"][1:]
    current = next(m for m in reversed(messages) if m["role"] == "user")
    return "\n".join(m["content"] for m in messages if m is not current)


def ask(r, sid, prompt, *, reply="收到。", repl=False):
    n = len(r.server.captured)
    r.server.reply = reply
    if repl:
        r.command("repl", "--session", sid, data=prompt + "\n\nquit\n")
    else:
        req = dict(session=sid, input=prompt, kind="chat")
        result = r.command("desktop-stdio", model="recorder-B", data=json.dumps(req) + "\n")
        assert '"type":"done"' in result, result[-200:]
    assert len(r.server.captured) == n + 1, prompt
    request = r.server.captured[-1]
    assert next(m["content"] for m in reversed(request["messages"]) if m["role"] == "user") == prompt
    assert "companion_v1" not in json.dumps(request)
    return context(request)


def conflicts(r):
    a, b, c, d = (session() for _ in range(4))
    ask(r, a, "关于海岸手记，我决定选远舟灰。", reply="好的，使用远舟灰。")
    assert "远舟灰" in ask(r, b, "海岸手记配色怎么决定的？", reply="我记得你选了远舟灰。")
    ask(r, c, "关于海岸手记，改成银杏黄。", repl=True)
    revised = [ask(r, sid, "海岸手记目前如何？", repl=sid == b) for sid in (a, b)]
    assert all("银杏黄" in x for x in revised)
    ask(r, d, "关于海岸手记，我撤回之前的决定。")
    revoked = [ask(r, sid, "海岸手记现在呢？", repl=sid == a) for sid in (a, b, c)]
    assert all("已撤回" in x for x in revoked)
    # The projection must not rewrite or remove the original conversation.
    assert r.sql("SELECT count(*) FROM sessions WHERE content LIKE '%远舟灰%'") == "3"
    assert len(json.loads(r.command("continuity", "history", "海岸手记"))) == 3
    return [("远舟灰" in x) for x in revised] + [
        ("远舟灰" in x or "银杏黄" in x) for x in revoked
    ]


def controls(r):
    # Overlapping histories are not equivalent to clearing every conversation.
    s = session()
    ask(r, s, "请给这段音乐写一句介绍。", reply="这是独立的开场白。")
    assert "独立的开场白" in ask(r, s, "关于城南画集，我决定用清泉蓝。", repl=True)
    ask(r, session(), "关于城北画集，我决定用松枝绿。")
    before = ask(r, s, "再说说吧。", reply="保留旧配色。")
    assert "独立的开场白" in before and "清泉蓝" in before
    pending = ask(r, s, "关于城南画集，改成星辰紫。", reply="已经改好。")
    assert "独立的开场白" in pending and "清泉蓝" not in pending and "保留旧配色" not in pending
    now = ask(r, s, "那就继续吧。", repl=True)
    assert "已经改好" in now and "星辰紫" in now and "清泉蓝" not in now
    old = ask(r, s, "城南画集最初怎么定的？", reply="早期使用水色。")
    assert "仅作历史" in old and "清泉蓝" in old
    assert "早期使用水色" not in ask(r, s, "城南画集如今呢？")

    # Generated paraphrases, not just literal keyword echoes, must be retired.
    s = session()
    assert "星辰紫" in ask(r, s, "城南画集怎么定的？", reply="沿用那种夜空色。")
    assert "夜空色" in ask(r, s, "再简短些。", reply="仍按前案。", repl=True)
    ask(r, session(), "关于城南画集，原决定作废。")
    after = ask(r, s, "继续。")
    assert "夜空色" not in after and "前案" not in after

    ask(r, session(), "以后我说小屿，指的是城北画集。")
    s = session()
    assert "松枝绿" in ask(r, s, "小屿配色是什么？", reply="前案在林子里。")
    ask(r, session(), "以后我说小屿，指的是城南画集。")
    changed = ask(r, s, "小屿配色是什么？")
    assert "已撤回" in changed and "林子里" not in changed and "松枝绿" not in changed

    # A declaration made through a nickname has two sources: the choice and
    # the binding that established which topic the user's wording referred to.
    ask(r, session(), "以后我说小舟，指的是南岸手记。")
    s = session()
    ask(r, s, "关于小舟，我决定用黄玉色。", reply="保留旧方案。")
    assert "黄玉色" in ask(r, s, "再说一句。")
    ask(r, session(), "关于北岸手记，我决定用碧蓝色。")
    ask(r, session(), "以后我说小舟，指的是北岸手记。")
    changed = ask(r, s, "小舟用什么颜色？", repl=True)
    assert "碧蓝色" in changed and "黄玉色" not in changed and "旧方案" not in changed
    assert "黄玉色" in ask(r, session(), "南岸手记用什么颜色？")

    # Editing a different session's evidence away is also disqualifying.
    s = session()
    assert "松枝绿" in ask(r, s, "城北画集怎么定的？", reply="林中见过。")
    r.sql("UPDATE sessions SET content=content||'！' WHERE role='user' AND content LIKE '%松枝绿%'")
    assert "林中见过" not in ask(r, s, "接着说吧。")

    ask(r, session(), "关于潮汐目录，我还要排版。")
    s = session()
    assert "排版" in ask(r, s, "还有哪些事没做完？", reply="这项仍在等着。")
    ask(r, session(), "关于潮汐目录，已完成。")
    assert "仍在等着" not in ask(r, s, "项目呢？", repl=True)

    ask(r, session(), "以后叫我海星。")
    s = session()
    assert "海星" in ask(r, s, "今天心情很好。", reply="你好呀小星。")
    ask(r, session(), "以后叫我山雀。")
    changed = ask(r, s, "明天继续吧。")
    assert "海星" not in changed and "小星" not in changed and "山雀" in changed
    print("PASS preserved fresh history, pending correction, explicit retrospective, "
          "indirect echoes, alias rebind, edited source, completed loop and nickname")


def live_repl(r):
    # Another desktop changes the decision *during* the recorder call. The
    # answer may already be in flight, but must not taint the following turn.
    for compress in (False, True):
        ask(r, session(), "关于折页，我决定用玛瑙红。")
        sid = session()
        start = len(r.server.captured)
        change_at = start + 1 + int(compress)

        def fresh():
            r.server.on_request = None
            r.server.reply = "已按新决定调整。"

        def change():
            if len(r.server.captured) == change_at:
                r.server.on_request = None
                ask(r, session(), "关于折页，改成霜白。")
                r.server.reply = "按旧色处理。"
                r.server.on_request = fresh

        r.server.reply = "按旧色处理。"
        r.server.on_request = change
        inputs = ["折页配色如何？"] + (["/compress"] if compress else []) + ["折页现在呢？"]
        r.command("repl", "--session", sid, data="\n\n".join(inputs) + "\n\nquit\n")
        reqs = r.server.captured[start:]
        assert len(reqs) == 3 + int(compress)
        assert "玛瑙红" in context(reqs[0])
        if compress:
            assert any("按旧色处理" in m["content"] for m in reqs[1]["messages"] if m["role"] == "user")
        final = context(reqs[-1])
        assert "霜白" in final and "玛瑙红" not in final and "按旧色处理" not in final
        resumed = ask(r, sid, "接着说吧。")
        assert "按旧色处理" not in resumed and "已按新决定调整" in resumed
    print("PASS open REPL with a live interleaved desktop revision, with and without /compress")


def live_tui(r):
    import fcntl
    import pty
    import re
    import select
    import struct
    import subprocess
    import termios
    import time

    # Keep the TUI running while a desktop process edits a decision.
    ask(r, session(), "关于航线，我决定去白礁岛。")
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 132, 0, 0))
    env = dict(r.env, TERM="xterm-256color", LANG="C.UTF-8")
    process = subprocess.Popen([r.binary, "tui"], stdin=slave, stdout=slave,
                               stderr=slave, cwd=r.tmp, env=env)

    def wait_for(target):
        deadline = time.monotonic() + 8
        data = b""
        while time.monotonic() < deadline and process.poll() is None:
            if select.select([master], [], [], .1)[0]:
                data += os.read(master, 131072)
            clean = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z~]", b"", data)
            if target.encode() in clean:
                return
        raise AssertionError((target, data[-680:]))

    def submit(text, reply):
        n = len(r.server.captured)
        r.server.reply = reply
        os.write(master, b"\x1b[200~" + text.encode() + b"\x1b[201~\r")
        wait_for(reply)
        assert len(r.server.captured) == n + 1
        return context(r.server.captured[-1])

    try:
        wait_for("输入")
        assert "白礁岛" in submit("航线如何？", "这是原先的港口。")
        assert "原先的港口" in submit("还有什么？", "收到海图。")
        ask(r, session(), "关于航线，改成青桐湾。")
        new = submit("航线改了吗？", "看到了新方向。")
        assert "青桐湾" in new and "原先的港口" not in new and "收到海图" not in new
        os.write(master, b"\x11")
        assert process.wait(timeout=3) == 0
        print("PASS TUI live reassessment")
    finally:
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=2)
        os.close(master)
        os.close(slave)


def local_review(r):
    sid = session()
    other = session()

    def review(command="/本场原话"):
        n = len(r.server.captured)
        count = r.sql("SELECT count(*) FROM sessions")
        out = r.command("repl", "--session", sid, data=command + "\n\nquit\n")
        assert len(r.server.captured) == n
        assert count == r.sql("SELECT count(*) FROM sessions")
        return out

    ask(r, other, "其他场次的私密标记。")
    ask(r, sid, "关于本场目录，我决定用长尾松。", reply="不展示助手猜测。")
    ask(r, other, "关于本场目录，原决定作废。")
    saved = review()
    assert "可能已更正或撤回" in saved and "长尾松" in saved
    assert "其他场次" not in saved and "助手猜测" not in saved
    assert "长尾松" not in review("/本场原话 " + other)
    assert "长尾松" not in review("/new\n\n/本场原话")
    payload = {"session": sid, "kind": "chat", "input": "/本场原话"}
    count = len(r.server.captured)
    unsupported = r.command("desktop-stdio", data=json.dumps(payload) + "\n")
    assert "只能在本机 REPL" in unsupported and "长尾松" not in unsupported
    assert len(r.server.captured) == count
    r.env["YQ_CONTINUITY"] = "off"
    assert "长尾松" not in review()
    del r.env["YQ_CONTINUITY"]

    r.command("continuity", "mute", "本场目录")
    assert "长尾松" not in review()
    r.command("continuity", "unmute", "本场目录")
    r.sql(f"UPDATE sessions SET content=content||'修订' WHERE role='user' AND session_id='{sid}'")
    assert "长尾松" not in review()

    ask(r, sid, "我第一次去芒草湖，带了油纸伞。")
    assert "油纸伞" in review()
    r.sql(f"""INSERT INTO companion_veiled(turn_no)
        SELECT e.turn_no FROM companion_events e JOIN sessions s ON s.id=e.source_id
        WHERE s.session_id='{sid}' AND e.lane='episode'""")
    assert "油纸伞" not in review()

    r.sql(f"""INSERT INTO sessions(session_id, role, companion_origin, content) VALUES
        ('{sid}','user',NULL,'未归属资料'),
        ('{sid}','user','official','私聊通道'),
        ('{sid}','user','repl','虚拟密码不展示'),
        ('{sid}','user','desktop','本机可用行'),
        ('{sid}','assistant',NULL,'来历不明的应答')""")
    out = review()
    for marker in ("私聊通道", "未归属资料", "虚拟密码不展示", "来历不明的应答"):
        assert marker not in out
    assert "本机可用行" in out
    r.sql(f"""WITH copy AS (
        INSERT INTO companion_imports(id,digest,format,recorded_at)
        VALUES(gen_random_uuid(),repeat('d',64),'fixture',now()) RETURNING id)
        UPDATE sessions SET companion_import=copy.id FROM copy
        WHERE sessions.session_id='{sid}' AND sessions.content='本机可用行'""")
    assert "本机可用行" not in review()
    print("PASS explicit review: session, reset, mute, edit, veil, private channel, legacy, "
          "sensitive input, import and disabled boundaries; no model request or session append")


def legacy(r, before):
    s = session()
    candidate = r.binary
    r.binary = str(before)
    try:
        ask(r, session(), "关于白帆计划，我决定用海盐色。")
        assert "海盐色" in ask(r, s, "白帆计划用什么？", reply="旧版转述答案。")
    finally:
        r.binary = candidate
    n = len(r.server.captured)
    out = r.command("repl", "--session", s, data="/本场原话\n\nquit\n")
    assert len(r.server.captured) == n and "部分旧对话缺少来源标记" in out
    assert "白帆计划用什么" in out and "旧版转述答案" not in out
    ask(r, session(), "关于白帆计划，原决定作废。")
    after = ask(r, s, "白帆计划最后呢？", reply="新版第一轮。")
    assert "已撤回" in after and "旧版转述答案" not in after
    assert "新版第一轮" in ask(r, s, "接着说吧。")
    assert r.sql("SELECT count(*) FROM sessions WHERE content='旧版转述答案。'") == "1"
    print("PASS untagged legacy answer not replayed; old original kept, new turn resumed")


def main():
    if not __debug__:
        raise RuntimeError("Run without -O; this test uses assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pty", action="store_true", help="Also exercise a Linux PTY running tui")
    parser.add_argument("--before", type=Path, help="Optional matching-schema 87a81f5 binary")
    parser.add_argument("--after", type=Path, default=Path("target/debug/yunqiagent"))
    args = parser.parse_args()
    binary = args.after.resolve(strict=True)
    before = args.before.resolve(strict=True) if args.before else None
    with isolated_pg(binary) as pg:
        os.environ.update({k: v for k, v in pg.env.items() if k.startswith("PG")})
        for label, path in (("before", before), ("after", binary)):
            if path:
                with fixture(path) as r:
                    bad = conflicts(r)
                    print(label, hashlib.sha256(path.read_bytes()).hexdigest(),
                          "conflicting prompts", sum(bad), "/", len(bad))
                    if label == "after":
                        assert not any(bad)
        with fixture(binary) as r:
            controls(r)
            live_repl(r)
            local_review(r)
            if before:
                legacy(r, before)
            if args.pty:
                live_tui(r)


if __name__ == "__main__":
    main()
