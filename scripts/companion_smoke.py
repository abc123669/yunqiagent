#!/usr/bin/env python3
"""Small local companion scenarios, not a live-model or delivery benchmark.

Use an isolated loopback PostgreSQL + pgvector cluster with permission to
create temporary databases. As in continuity_replay, each scenario has a fresh
HOME, database and recorder; no deployment config or model account is needed.
"""
import argparse
from contextlib import contextmanager
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import uuid

from continuity_replay import fixture


def journey(r, c):
    a = c('start', '山野摄影', '拍到第一张晨雾中的山谷')
    i = a['id']
    s1 = c('add', i, '确认日出时间')
    s2 = c('add', i, '带好三脚架', '--after', s1['id'], '--due', '2025-12-01T08:00:00Z')
    assert c('today')[0]['next_id'] == s1['id']
    for cmd in [('finish', s2['id']), ('add', i, '旧客户端意图', '--if-version', 1), ('complete', i)]:
        try:
            c(*cmd)
        except RuntimeError:
            pass
        else:
            raise AssertionError(cmd)
    c('finish', s1['id'])
    assert c('today')[0]['next_id'] == s2['id']
    r.inspect('desktop', '/今日', ['带好三脚架'])
    c('pause', i)
    assert c('today') == []
    c('resume', i)
    c('finish', s2['id'])
    assert c('complete', i)['status'] == 'done'
    assert c('show', i)['path']['version'] == 8
    print('PASS path dependency, stale client, user closure, desktop, pause/resume, audit')


def attention(r, c):
    a = c('start', '山野摄影', '拍到第一张雾中的山谷')
    i = a['id']
    assert c('pulse')['created'] == 1
    card = c('inbox')[0]
    assert card['kind'] == 'first_step'
    assert c('pulse')['created'] == 0
    assert c('useful', card['id'])['effective_hours'] == 36
    s = c('add', i, '检查三脚架')
    assert c('pulse')['created'] == 1
    a1 = c('inbox')[0]
    r.chat('关于山野摄影，我决定采用长焦镜头。')
    assert not c('inbox')
    assert c('pulse')['created'] == 1
    r.chat('关于山野摄影，原决定作废。')
    assert not c('inbox')
    assert c('pulse')['created'] == 1
    a2 = c('inbox')[0]
    assert a2['kind'] == 'withdrawal' and '作废' in a2['choice_quote']
    try:
        c('useful', a1['id'])
    except RuntimeError:
        pass
    else:
        raise AssertionError('stale feedback accepted')
    r.inspect('desktop', '/跟进', ['上次的决定已经撤回'])
    assert c('later', a2['id'], 12)['rest_until']
    assert not c('inbox')
    r.sql("UPDATE companion_paths SET rest_until=now()-interval '1 day',next_review=now()")
    assert c('inbox')[0]['id'] == a2['id']
    assert c('dismiss', a2['id'])['effective_hours'] == 72
    r.sql('UPDATE companion_paths SET next_review=now()')
    assert c('pulse')['created'] == 0 and (not c('inbox'))
    print('PASS new owner evidence, retraction, stale feedback, cadence, snooze and dedupe')


def handoff(r, c):
    a = c('start', '山野摄影', '在晨雾里拍下山谷')
    i = a['id']
    s = c('add', i, '确定日出时间')
    c('start', '山野', '写一本地理小说')
    r.probe('scope', '山野摄影下一步呢？', ['确定日出时间'], ['地理小说'])
    r.probe('distraction', '我们聊别的吧', [], ['确定日出时间', '地理小说'])
    r.probe('no-pinned-path', '接着上次', [], ['确定日出时间'])
    c('handoff', i, '--hours', '12')
    assert c('pickup')['changed'] is False
    r.inspect('desktop', '/接着', ['确定日出时间'])
    c('finish', s['id'])
    r.chat('关于山野摄影，我决定采用长焦镜头。', 'repl')
    c('add', i, '根据预报确定出发日')
    assert c('pickup')['changed']
    r.probe('live-handoff', '接着上次。', ['根据预报确定出发日', '接力后有变化', '长焦镜头'], ['确定日出时间', '地理小说'])
    r.probe('non-command', '接着上次写个故事', [], ['根据预报确定出发日', '长焦镜头'])
    r.command('continuity', 'mute', '山野摄影')
    assert c('pickup') is None
    r.command('continuity', 'unmute', '山野摄影')
    assert c('pickup') is None
    c('handoff', i)
    c('pause', i)
    c('resume', i)
    assert c('pickup') is None
    c('handoff', i)
    r.sql("UPDATE companion_handoff SET marked_at=now()-interval '2 days', expires_at=now()-interval '1 hour'")
    assert c('pickup') is None
    assert all((x['passed'] for x in r.checks)), r.checks
    print('PASS scoped matching, no last-chat guess, current pickup across surfaces, mute, pause and expiry')


def changes(r, c):
    g = str(uuid.uuid4())
    r.sql("INSERT INTO agent_goals(id,title,completion_condition,priority,status) VALUES ('" + g + "','印刷样张','检查墨色',25,'active')")
    i = c('start', '北窗计划', '设计一张跨年明信片', '--goal', g)['id']
    s = c('add', i, '用日文排版')['id']
    c('handoff', i)
    c('pulse')
    r.chat('关于北窗计划，我决定采用韩文。')
    assert c('pickup')['step_title'] is None
    assert not c('inbox')
    assert c('today')[0]['next_title'] is None
    r.inspect('desktop', '/今日', ['先复核'], ['用日文排版'])
    assert c('pulse')['created'] == 1
    r.inspect('desktop', '/跟进', ['情况有变'], ['用日文排版'])
    r.probe('correction stops stale plan', '北窗计划下一步呢？', ['韩文', '先复核'], ['用日文排版'])
    assert all((x['passed'] for x in r.checks)), r.checks
    due = r.sql('SELECT to_char((now() at time zone \'UTC\') + interval \'2 hours\',\'YYYY-MM-DD"T"HH24:MI:SS"Z"\')')
    c('revise', s, '--due', due)
    assert c('today')[0]['next_title'] is None
    c('revise', s, '--title', '用韩文排版')
    assert c('pickup')['step_title'] == '用韩文排版'
    assert c('pulse')['created'] == 1
    c('useful', c('inbox')[0]['id'])
    assert r.sql('SELECT next_review=(SELECT due_at FROM companion_steps LIMIT 1) FROM companion_paths') == 't'
    r.sql("UPDATE agent_goals SET status='completed',updated_at=now()")
    assert c('pulse')['created'] == 1
    assert c('inbox')[0]['kind'] == 'goal_complete'
    assert c('show', i)['path']['status'] == 'active'
    c('reframe', i, '试做一份双语说明')
    assert c('today')[0]['next_title'] is None
    c('revise', s, '--confirm', '--clear-due')
    c('finish', s)
    c('reopen', s)
    assert c('today')[0]['next_id'] == s
    print('PASS outdated step suppressed, date-only revision safe, earlier deadline, linked goal wake, user reframe & undo')


def controls(r, c):
    r.inspect('repl', '/同行 开始 海岸手记｜记录一次傍晚潮汐', ['同行 #1'])
    r.inspect('desktop', '/同行 下一步 1 看潮汐表', ['步骤 #1'])
    r.inspect('repl', '/同行 接力 #1', ['海岸手记'])
    r.inspect('desktop', '/接着', ['看潮汐表'])
    r.inspect('desktop', '/同行 暂停 1\n/同行 继续 1', ['必须是单行'])
    assert c('pulse')['created'] == 1
    r.inspect('repl', '/为什么 1', ['步骤 #1', '没有对外发信'])
    r.inspect('desktop', '/跟进 有用 #1', ['36 小时'])
    r.inspect('desktop', '/为什么 #1', ['失效'], ['看潮汐表'])
    r.inspect('repl', '/同行 完成 #1', ['已完成'])
    r.inspect('desktop', '/同行 收官 1', ['已收官'])
    assert not c('pickup')
    assert not r.server.captured
    print('PASS owner controls, explanation and feedback across two surfaces, rejected multiline, zero model calls')


def notes(r, c):
    """Model-free from the first statement through the last check-in."""
    def note(body):
        return json.loads(r.command('companion', '--json', 'note', data=body + '\n'))

    settings = {k: r.env.pop(k) for k in list(r.env) if k.startswith('YQ_LLM_')}
    statement = '关于潮汐手记，我还要核对蓝色票根。'
    r.inspect('desktop', '/记下 ' + statement, ['已记下原话 #1', '没有调用模型'])
    assert note(statement) == dict(turn_no=1, state='open', unchanged=True)
    assert r.sql('SELECT count(*) FROM companion_notes') == '1'
    first = note('查 潮汐手记')
    assert first['origin'] == '手记/desktop' and first['quote'] == statement
    row, = c('checkin', 'candidates')
    assert row['turn_no'] == 1 and row['quote'] == statement
    book = c('checkin', 'plan', 1, '2h')
    assert r.sql("SELECT count(*) FROM sessions") == '0'
    assert c('home')['recorded_days'] == 0
    assert not r.sql("SELECT turn_no FROM companion_sources UNION SELECT turn_no FROM companion_heads")
    assert not r.sql("SELECT id::text FROM life_reminders UNION SELECT id::text FROM companion_tickets")
    assert not r.server.captured
    r.inspect('desktop', '/记下 关于潮汐手记，我还得核对绿色票根。', ['没有匹配'])
    r.inspect('desktop', '/记下 #1 关于潮汐手记，我还得核对绿色票根。', ['已记下原话 #2'])
    assert not c('checkin', 'list', '--all')
    r.inspect('desktop', f"/回访 收起 {book['ticket']}", ['已失效'])
    r.inspect('desktop', '/记下 #1 关于潮汐手记，已完成。', ['没有匹配'])
    second = c('checkin', 'plan', 2, '1d')
    assert note('#2 关于潮汐手记，已完成。')['state'] == 'done'
    assert not c('checkin', 'list', '--all') and not c('checkin','candidates')
    assert not r.server.captured
    r.inspect('desktop', '/记下 ' + statement, ['没有匹配'])
    r.inspect('desktop', '/记下 查 潮汐手记', ['已完成', '手记/cli'], ['蓝色票根'])
    assert not r.sql('SELECT id FROM sessions')
    assert second['ticket'] != book['ticket']
    r.env.update(settings)
    r.inspect('repl', '/记下 关于银杏手记，我还要看紫色明信片。', ['已记下原话'])
    assert note('查 银杏手记')['origin'] == '手记/repl'
    r.inspect('desktop', '/回忆 待办', ['没有可核对'], ['紫色明信片', '蓝色票根'])
    r.probe('offline notes are not model evidence', '银杏手记还有什么待办？', [], ['紫色明信片', '蓝色票根'])
    assert r.checks[-1]['passed'], r.checks
    r.command('repl', '--continue', data='今天好啊。\n\nquit\n')
    assert all('紫色明信片' not in repr(req) and '蓝色票根' not in repr(req)
               for req in r.server.captured)
    r.env['YQ_NEXUS_DATABASE_URL'] = r.env['DATABASE_URL']
    for scope in ('home', 'today', 'inbox', 'pickup', 'manner'):
        request = json.dumps(dict(kind='read', scope=scope)) + '\n'
        frame = json.loads(r.command('nexus-stdio', data=request))
        assert frame['kind'] == 'read' and '银杏手记' not in frame['reply'] and '紫色明信片' not in frame['reply']
    assert c('vault', 'key', 'notes.yqvault-key')['key_created']
    receipt = c('vault', 'seal', 'copy.yqvault', '--key', 'notes.yqvault-key')
    assert receipt['records'] == 0, receipt
    print('PASS offline note, exact origin, replay, CAS correction and closure, no relationship, model, Nexus, LIFE or vault carry-over')


def note_guards(r, c):
    def note(body):
        return json.loads(r.command('companion', '--json', 'note', data=body + '\n'))

    def reject(body):
        try:
            note(body)
        except RuntimeError as e:
            assert body not in str(e)
            return
        raise AssertionError('expected a rejected note')
    for bad in ['今天随便聊聊。', '关于小船，我决定用红色。', '关于小船，已完成。',
                '关于小船，我还要核对密码。', '关于小船，我还要检查木板。\n关于大船，我还要写字。']:
        reject(bad)
    r.inspect('desktop', '/记下关于小船，我还要核对。', ['空格'])
    r.inspect('desktop', '/记下 关于小船，我还要核对。\n/同行 暂停 1', ['必须是单行'])
    r.env['YQ_CONTINUITY'] = 'off'
    reject('关于小船，我还要核对木板。')
    del r.env['YQ_CONTINUITY']
    r.command('continuity', 'mute', '小船')
    reject('关于小船，我还要核对木板。')
    reject('关于海港，我还要核对小船。')
    r.command('continuity', 'unmute', '小船')
    path = c('start', '灯塔', '画一张地图')
    reject('关于灯塔，我还要核对木板。')
    assert c('show', path['id'])['path']['version'] == 1
    assert not r.sql('SELECT id FROM companion_notes')
    assert not r.server.captured
    r.chat('关于老相册，我还要整理封面。')
    reject('关于老相册，我还要补一张插画。')
    assert not r.sql('SELECT id FROM companion_notes')
    i = note('关于小船，我还要核对木板。')['turn_no']
    c('checkin','plan',i,'2h')
    r.command('continuity', 'mute', '小船')
    assert note('查 小船') is None
    r.command('continuity', 'unmute', '小船')
    assert not c('checkin','list','--all')
    assert note(f'#{i} 关于小船，取消跟进。')['state'] == 'cancelled'
    i = note('关于小屋，我还要核对房顶。')['turn_no']
    c('checkin','plan',i,'2h')
    r.sql(f'DELETE FROM companion_notes WHERE id=(SELECT note_id FROM companion_events WHERE turn_no={i})')
    assert not c('checkin','list','--all') and not note('查 小屋')
    j = note('关于新画册，我还要整理封面。')['turn_no']
    c('checkin', 'plan', j, '2h')
    r.chat('关于新画册，我决定采用小开本。')
    assert not c('checkin', 'list', '--all') and not note('查 新画册')
    print('PASS invalid syntax and mixed statements, off switch, mute, journey and chat isolation, deleted source, changed evidence')


def note_concurrency(r, c):
    def submit(body):
        try:
            return json.loads(r.command('companion','--json','note', data=body+'\n'))
        except RuntimeError as e:
            assert '没有匹配' in str(e), e
            return None
    with ThreadPoolExecutor(max_workers=4) as workers:
        booked = list(filter(None, workers.map(submit, [
            f'关于江南手记，我还要核对第{i}张照片。' for i in range(4)
        ])))
        assert len(booked)==1, booked
        turn = booked[0]['turn_no']
        c('checkin','plan',turn,'2h')
        closed = list(filter(None, workers.map(submit, [
            f'#{turn} 关于江南手记，已完成。', f'#{turn} 关于江南手记，取消跟进。'
        ])))
        assert len(closed)==1, closed
    assert r.sql('SELECT count(*) FROM companion_notes') == '2'
    assert r.sql('SELECT count(*) FROM companion_events WHERE note_id IS NOT NULL') == '2'
    assert not c('checkin','list','--all') and not r.server.captured
    print('PASS simultaneous authors and competing dispositions: one winner each, rollback leaves no orphan notes')


def checkins(r, c):
    def k(*a):
        return c('checkin', *a)

    r.sql("INSERT INTO life_reminders(content,channel,due_at) VALUES('独立提醒','local',now()+interval '1 day')")
    r.chat('关于潮汐手记，我还要核对蓝色票根。')
    candidate, = k('candidates')
    assert candidate['origin'] == 'desktop' and candidate['turn_no'] == 1
    r.inspect('repl', '/回访 候选', ['原话 #1', '蓝色票根', 'desktop #1'])
    r.inspect('desktop', '/回访 约 1 2h\n/回访 约 1 3h', ['必须是单行'])
    r.inspect('repl', '/回访 约 #1 2小时后', ['回访 #1', '不会向外发消息'])
    r.inspect('desktop', '/回访', ['目前没有'], ['蓝色票根'])
    assert k('candidates') == [] and k('list') == []
    assert c('home')['due_checkins'] == 0
    initial, = k('list', '--all')
    assert not initial['due'] and initial['source'] == candidate
    assert len(r.server.captured) == 1
    r.probe('reserved check-in stays off the model', '聊聊潮汐手记吧。', [], ['蓝色票根'])
    assert r.checks[-1]['passed'], r.checks
    # Simulate an absence. No watcher, tick, model call or notification.
    r.sql("""UPDATE companion_checkins SET planned_at=now()-interval '3 days',
             due_at=now()-interval '1 day'""")
    r.command('migrate')
    assert c('home')['due_checkins'] == 1
    r.inspect('desktop', '/我们', ['1 条本地回访到期'], ['蓝色票根'])
    r.inspect('repl', '/回访', ['回访 #1', '已到期', '蓝色票根'])
    assert k('list') == k('list') and k('list')[0]['due']
    # Nexus home is intentionally narrower than the local owner desk.
    r.env['YQ_NEXUS_DATABASE_URL'] = r.env['DATABASE_URL']
    remote = json.loads(r.command('nexus-stdio', data='{"kind":"read","scope":"home"}\n'))
    assert remote['kind'] == 'read' and '回访' not in remote['reply'] and '蓝色票根' not in remote['reply']
    r.env['YQ_CONTINUITY'] = 'off'
    r.inspect('desktop', '/回访 全部', ['未启用'], ['蓝色票根'])
    assert 'due_checkins' not in c('home')
    del r.env['YQ_CONTINUITY']
    r.inspect('desktop', '/回访 稍后 #1 +4h', ['回访 #2'])
    r.inspect('repl', '/回访 收起 1', ['已失效'])
    assert not k('list') and k('list', '--all')[0]['ticket'] == 2
    r.inspect('repl', '/回访 稍后 #2 1h', ['不晚于'])
    r.inspect('desktop', '/回访 收起 2', ['没有标为完成'])
    r.inspect('repl', '/回访 约 1 2h', ['已失效'])
    r.inspect('desktop', '/回忆 待办', ['蓝色票根', '有待跟进'])
    assert not k('list', '--all') and not k('candidates')
    assert len(r.server.captured) == 2
    assert r.sql("SELECT channel,content,status FROM life_reminders") == 'local|独立提醒|pending'
    assert not r.sql('SELECT id FROM companion_paths UNION SELECT id FROM companion_tickets')
    print('PASS owner-only source, cross-process booking, due without polling, no unsolicited chat, stale ticket, LIFE untouched')


def checkin_guards(r, c):
    def k(*a):
        return c('checkin', *a)

    def book(topic):
        r.chat(f'关于{topic}，我还要核对海边旧照片。', 'repl')
        row = k('candidates')[0]
        assert row['topic'] == topic
        return k('plan', row['turn_no'], '1d')['ticket'], row['source_id']

    def retired(ticket):
        assert all(row['ticket'] != ticket for row in k('list', '--all'))
        r.inspect('desktop', f'/回访 收起 {ticket}', ['已失效'], ['海边旧照片'])

    ticket, _ = book('春灯小册')
    r.command('continuity', 'mute', '春灯小册')
    retired(ticket)
    r.command('continuity', 'unmute', '春灯小册')
    retired(ticket)
    ticket, sid = book('夏至小册')
    r.sql(f"UPDATE sessions SET content=content || '！' WHERE id={sid}")
    retired(ticket)
    r.sql(f"UPDATE sessions SET content=left(content,-1) WHERE id={sid}")
    retired(ticket)
    ticket, sid = book('秋云小册')
    r.sql(f'DELETE FROM sessions WHERE id={sid}')
    retired(ticket)
    ticket, _ = book('冬雪小册')
    r.chat('关于冬雪小册，已完成。')
    retired(ticket)
    ticket, _ = book('桃花日记')
    r.chat('关于桃花日记，我决定改用插画。')
    retired(ticket)
    ticket, _ = book('雪松日记')
    r.chat('关于雪松日记，取消跟进。')
    retired(ticket)
    ticket, _ = book('北海日记')
    r.chat('关于北海日记，我还要写入新的文字。')
    retired(ticket)
    assert k('candidates')[0]['quote'].endswith('新的文字')
    c('start', '北海日记', '把此事纳入旅程')
    assert not k('candidates')
    r.chat('以后我说小屿，指的是北岛画册。')
    r.chat('关于小屿，我还得再写一篇。')
    alias, = k('candidates')
    assert alias['topic'] == '北岛画册'
    ticket = k('plan', alias['turn_no'], '1d')['ticket']
    r.chat('以后我说小屿，指的是南岛画册。')
    retired(ticket)
    r.chat('以后我说小屿，指的是北岛画册。')
    retired(ticket)
    r.chat('关于小屿，我还得挑一张照片。')
    fresh, = k('candidates')
    ticket = k('plan', fresh['turn_no'], '1d')['ticket']
    r.sql("DELETE FROM sessions WHERE id=(SELECT s.source_id FROM companion_sources s JOIN companion_heads h USING(turn_no) WHERE h.lane='alias' AND h.topic='小屿')")
    retired(ticket)
    # A restored copy cannot silently create a second schedule.
    r.chat('关于南海日记，我还得再写一篇。')
    row = k('candidates')[0]
    r.sql(f"""WITH copy AS (
        INSERT INTO companion_imports(id,digest,format,recorded_at)
        VALUES(gen_random_uuid(),repeat('a',64),'fixture',now()) RETURNING id)
        UPDATE sessions SET companion_import=copy.id FROM copy WHERE sessions.id={row['source_id']}""")
    assert not k('candidates')
    r.inspect('desktop', f"/回访 约 {row['turn_no']} 1d", ['已失效'])
    assert not k('list', '--all')
    print('PASS mute, edit and restoration, erase, close, change, cancel, replace, journey, alias provenance, import')


def receipt_recovery(r, c):
    # A real file in place of the directory prevents any byte from being
    # accepted. Only a no-effect failure may be retried by a later tick.
    folder = Path(r.tmp) / '.yunqiagent' / 'notices'
    folder.parent.mkdir(parents=True, exist_ok=True)
    folder.write_text('temporary fixture', encoding='utf-8')
    r.sql("""INSERT INTO life_reminders(content,due_at)
        VALUES ('这次完整提醒',now()-interval '2 minutes')""")
    assert json.loads(r.command('life','remind','flush'))['delivered'] == 0
    assert r.sql('SELECT local_state FROM life_reminders') == 'failed'
    folder.rename(folder.with_name('old-fixture'))
    folder.mkdir()
    # Preserve an interrupted UTF-8 line without joining new content to it.
    day = r.sql("SELECT to_char(now() AT TIME ZONE 'UTC','YYYY-MM-DD')")
    original = folder / f'reminders-{day}.md'
    complete = '- [提醒] 之前正常事项\n'.encode()
    broken = complete + '- [提醒] 上次残片'.encode() + b'\xe5\x9c'
    original.write_bytes(broken)
    r.sql("""UPDATE life_reminders SET local_attempted_at=now()-interval '6 minutes';
        INSERT INTO life_reminders(content,due_at,local_state,local_attempt,local_attempted_at)
        VALUES ('上次残片',now()-interval '1 day','attempting',gen_random_uuid(),
            now()-interval '5 minutes')""")
    assert json.loads(r.command('life','remind','flush'))['delivered'] == 1
    assert json.loads(r.command('life','remind','flush'))['delivered'] == 0
    out = r.command('notices')
    assert out.count('之前正常事项') == out.count('这次完整提醒') == 1
    assert '上次残片' not in out and '这次完整提醒' not in r.command('notices')
    assert original.read_bytes() == broken
    cursor = json.loads((folder/'.seen.json').read_text(encoding='utf-8'))
    assert cursor['files'][original.name] == len(complete)
    assert c('return')['current']['life_local_unknown'] == 1
    assert r.sql("SELECT local_state FROM life_reminders WHERE content='上次残片'") == 'attempting'
    assert r.sql("SELECT local_state FROM life_reminders WHERE content='这次完整提醒'") == 'delivered'
    assert not r.server.captured
    print('PASS retry only before any write, torn UTF-8 line preserved, fresh reminder read once and old receipt still unknown')


def receipt_lock(r, c):
    import subprocess
    import sys
    if sys.platform != "linux":
        print("SKIP Linux advisory lock contention")
        return
    import fcntl
    folder = Path(r.tmp) / ".yunqiagent" / "notices"
    folder.mkdir(parents=True, exist_ok=True)
    day = r.sql("SELECT to_char(now() AT TIME ZONE 'UTC','YYYY-MM-DD')")
    file = folder / f"reminders-{day}.md"
    original = "- [提醒] 收件箱里原有的一条\n"
    file.write_text(original, encoding="utf-8")
    r.sql("""INSERT INTO life_reminders(content,due_at)
        SELECT '暂时没能写入的提醒' || n, now()-interval '2 minutes'
        FROM generate_series(1,20) n""")
    # Hold a different process's lock throughout the foreground command,
    # including its runtime shutdown. A detached blocking writer would hang.
    with file.open("a") as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        proc = subprocess.run([r.binary, "notices"], cwd=r.tmp, env=r.env,
                              text=True, capture_output=True, check=True, timeout=5)
        assert "收件箱里原有的一条" in proc.stdout and "暂时没能" not in proc.stdout
        assert r.sql("SELECT count(*) FROM life_reminders WHERE local_state='failed'") == "20"
    assert file.read_text(encoding="utf-8") == original
    assert c("return")["current"]["life_local_unknown"] == 0
    assert json.loads(r.command("life", "remind", "flush"))["delivered"] == 0
    r.sql("UPDATE life_reminders SET local_attempted_at=now()-interval '6 minutes'")
    assert json.loads(r.command("life", "remind", "flush"))["delivered"] == 20
    lines = file.read_text(encoding="utf-8").splitlines()
    assert len(lines) == 21 and len(set(lines)) == 21
    assert r.command("notices", "--limit", "20").count("暂时没能") == 20
    assert "暂时没能" not in r.command("notices")
    assert not r.server.captured
    print("PASS held inbox writer lock did not stall foreground exit, no late append, all 20 retry once")


def returning(r, c):
    def note(topic):
        raw = r.command('companion', '--json', 'note', data=f'关于{topic}，我还要检查未公开细节。\n')
        c('checkin', 'plan', json.loads(raw)['turn_no'], '2h')

    def fingerprint():
        tables = ['sessions', 'companion_paths', 'companion_path_log', 'companion_reviews',
                  'companion_notes', 'companion_checkins', 'companion_drafts', 'life_reminders']
        return [r.sql(f"SELECT md5(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text)::text) FROM {t} t")
                for t in tables]

    # One year-independent window; old open work must not be called new work.
    since = r.sql("""SELECT to_char((now()-interval '1 day') AT TIME ZONE 'UTC',
                     'YYYY-MM-DD"T"HH24:MI:SS"Z"')""")
    note('旧船票')
    note('新船票')
    r.sql("""UPDATE companion_checkins SET planned_at=now()-interval '5 days',
        due_at=now()-CASE ticket WHEN 1 THEN interval '3 days' ELSE interval '2 hours' END""")
    old = c('start','旧地图','保留这段记录')['id']
    c('add',old,'不要复述旧路线','--due','2000-01-01T03:00:00Z')
    r.sql("UPDATE companion_path_log SET occurred_at=now()-interval '1 week'")
    closed = c('start','蓝色港湾','已收官不再提醒')['id']
    c('complete',closed)
    draft = c('start','灯塔画册','草稿不是发布')['id']
    r.sql(f"""INSERT INTO companion_drafts(path_id,version,basis,route,state,origin,payload)
        SELECT path_id,version,basis,repeat('1',64),'ready','manual',
               jsonb_build_object('title','不要复述草稿')
        FROM companion_brief WHERE path_id={draft}""")
    r.sql("""INSERT INTO life_reminders(channel,content,due_at,local_state,local_attempt,
                   local_attempted_at,qq_state,qq_attempted_at)
        SELECT dest,'不要复述投递正文',now()-interval '1 day',state,
            CASE WHEN state='attempting' THEN gen_random_uuid() END,
            CASE WHEN state IS NOT NULL THEN now()-age END,
            CASE WHEN dest='qq' THEN 'unconfirmed' END,CASE WHEN dest='qq' THEN now() END
        FROM (VALUES ('local','unconfirmed',interval '1 hour'),
                     ('both','attempting',interval '3 minutes'),
                     ('local','attempting',interval '1 second'),
                     ('local','failed',interval '20 seconds'),
                     ('qq',NULL,NULL)) AS v(dest,state,age)""")
    before = fingerprint()
    recent = c('return','--since',since)
    curr, hist = recent['current'], recent['changes']
    assert curr['life_local_unknown'] == 2
    assert curr['checkins'] == 2 and hist['still_due'] == 1
    assert curr['paths'] == 1 and curr['path_examples'][0]['reason'] == 'overdue'
    assert hist['paths'] == 2 and {e['topic']:e['current_status'] for e in hist['examples']} == {
        '蓝色港湾':'done','灯塔画册':'active'}
    assert curr['drafts'] == hist['still_reviewable_started'] == 1
    assert c('return')['changes'] is None and c('return')['current'] == curr
    omitted = ['未公开细节','不要复述','已收官不再提醒','草稿不是发布']
    assert not any(x in json.dumps(recent,ensure_ascii=False) for x in omitted)
    r.inspect('desktop',f'/回来 {since}',['你指定的','蓝色港湾','当前已收官',
        '本地投递结果未知 2 条','回访到期 2 条','下一步已到期','待审作品 1 份'],omitted)
    r.inspect('repl','/回来',['未指定离开时间','旧地图','灯塔画册'],omitted+['蓝色港湾'])
    assert fingerprint() == before and not r.server.captured
    c('checkin','dismiss',2)
    c('finish',1)
    r.sql("UPDATE companion_drafts SET expires_at=now()-interval '5 minutes'")
    newer = c('return','--since',since)
    assert newer['current']['drafts'] == newer['current']['paths'] == newer['changes']['still_due'] == 0
    assert newer['current']['checkins'] == 1
    # A pure read works without migrating, even with new sessions read-only.
    r.sql(f'ALTER DATABASE {r.db} SET default_transaction_read_only = on')
    assert r.sql('SHOW transaction_read_only') == 'on'
    assert c('return','--since',since)['current'] == newer['current']
    print('PASS explicit return window vs backlog, current and historical state, unknown local LIFE only, read-only resumption')


def return_guards(r, c):
    def denied(*args):
        try:
            c('return', *args)
        except RuntimeError:
            return
        raise AssertionError(args)

    since = '2000-01-01T08:00:00+08:00'
    r.chat('以后我说小屿，指的是北岛画册。')
    c('start','小屿','画几幅图')
    c('start','灯塔照片','这里也有北岛画册')
    r.command('continuity','mute','北岛画册')
    c('pause', c('start','暂停内容','未恢复')['id'])
    paused = c('start','稍后查看','还在休息')['id']
    r.sql(f"UPDATE companion_paths SET rest_until=now()+interval '1 day' WHERE id={paused}")
    goal = str(uuid.uuid4())
    r.sql(f"""INSERT INTO agent_goals(id,title,completion_condition,priority,status)
        VALUES ('{goal}','不要复述目标','机内状态不等于外部结果',15,'active')""")
    i = c('start','夏日画展','再核对一次','--goal',goal)['id']
    c('add',i,'已经失效的方向','--due','2000-02-01T03:00:00Z')
    c('pulse')
    r.chat('关于夏日画展，我决定改用蓝色。')
    seen = len(r.server.captured)
    one = c('return','--since',since)
    row, = one['current']['path_examples']
    record, = one['changes']['examples']
    assert row['reason']=='verify' and row['due_at'] is None and row['review_id'] is None
    assert record['owner_edit'] and record['goal_record'] and record['current_evidence']
    assert one['changes']['owner_since']=='2000-01-01T00:00:00Z'
    hidden = ['小屿','灯塔照片','北岛画册','暂停内容','稍后查看','已经失效的方向','蓝色','不要复述目标']
    assert not any(x in json.dumps(one,ensure_ascii=False) for x in hidden)
    r.inspect('desktop',f'/回来 {since}',['先复核','关联目标记录更新'],hidden)
    r.sql("DELETE FROM sessions WHERE content LIKE '%夏日画展%'")
    assert not c('return','--since',since)['changes']['examples'][0]['current_evidence']
    for bad in ['72h','2026-01-01','2099-01-01T00:00:00Z']:
        denied('--since',bad)
    r.inspect('desktop','/回来昨天',['请在 /回来'],hidden)
    r.inspect('desktop','/回来\n/同行',['必须是单行'],hidden)
    r.inspect('desktop','/回来 2099-01-01T00:00:00Z',['起点不能晚于'],hidden)
    r.env['YQ_CONTINUITY']='off'
    r.inspect('repl','/回来',['未启用'],hidden+['夏日画展'])
    denied()
    del r.env['YQ_CONTINUITY']
    r.env['YQ_NEXUS_DATABASE_URL']=r.env['DATABASE_URL']
    remote = json.loads(r.command('nexus-stdio', data='{"kind":"read","scope":"return"}\n'))
    assert remote['kind']=='error'
    r.sql('ALTER VIEW companion_pending_checkins RENAME TO unavailable_for_fixture')
    denied()
    r.inspect('desktop','/回来',['无法完整核实','结果未知'],hidden+['回访到期 0 条','夏日画展'])
    assert len(r.server.captured)==seen
    print('PASS muted alias, snooze, pause, obsolete step, revoked evidence, bad timestamps, disabled, remote and incomplete schema')


def return_scale(r, c):
    # A full inbox used to repeat the entire visibility check per live path.
    # Exercise the actual foreground route; wall-clock budgets vary by machine.
    r.sql("""
        INSERT INTO companion_paths(topic,purpose)
        SELECT '画册' || i, CASE WHEN i%8=0 THEN '画一幅小屿的海岸' ELSE '记录山河' END
        FROM generate_series(1,256) i;
        INSERT INTO companion_steps(path_id,title)
        SELECT id, '等待核对' || i FROM companion_paths CROSS JOIN generate_series(1,8) i;
        INSERT INTO companion_reviews(path_id,basis,kind) SELECT path_id,basis,kind FROM companion_frontier;
        ANALYZE companion_paths;
        ANALYZE companion_steps;
        ANALYZE companion_reviews;
    """)
    r.chat('以后我说小屿，指的是北岛画册。')
    c('handoff', 8)
    assert c('return')['current']['paths'] == 256
    r.command('continuity', 'mute', '北岛画册')
    snapshot = c('return')['current']
    assert snapshot['paths'] == 224
    assert [row['path_id'] for row in snapshot['path_examples']] == [1, 2, 3]
    assert all(row['review_id'] is not None for row in snapshot['path_examples'])
    assert c('return', '--since', '2000-01-01T00:00:00Z')['current'] == snapshot
    r.inspect('desktop', '/回来', ['旅程待看 224 段'], ['小屿', '等待核对'])
    assert r.sql('SELECT count(*) FROM companion_reviews') == '256'
    print('PASS 256 paths, 2048 steps, 256 cards: 224 visible in desktop and both return windows')


def checkin_concurrency(r, c):
    r.chat('关于长河摄影，我还要去核对明信片原稿。')
    turn = c('checkin', 'candidates')[0]['turn_no']

    def attempt(args):
        try:
            return c('checkin', *args)
        except RuntimeError as e:
            assert '已失效' in str(e) or '回访不可用' in str(e), e
            return None
    with ThreadPoolExecutor(max_workers=4) as workers:
        booked = list(filter(None, workers.map(attempt, [('plan', turn, '2h')] * 4)))
        assert len(booked) == 1, booked
        first = booked[0]['ticket']
        later = list(filter(None, workers.map(attempt, [('later', first, '4h')] * 4)))
        assert len(later) == 1 and later[0]['ticket'] != first, later
        ticket = later[0]['ticket']
        final = list(filter(None, workers.map(attempt, [('later', ticket, '6h'), ('dismiss', ticket)])))
        assert len(final) == 1, final
    assert r.sql('SELECT count(*) FROM companion_checkins') == '1'
    assert len(c('checkin', 'list', '--all')) == int('ticket' in final[0])
    assert not r.sql('SELECT id FROM life_reminders')
    print('PASS concurrent plan, deferral and competing close yield one winner per revision')


def concurrency(r, c):
    i = c('start', '潮汐周报', '每周分享一张照片')['id']
    with ThreadPoolExecutor(max_workers=4) as workers:
        first = list(workers.map(lambda _: c('pulse'), range(4)))
    assert sum((x['created'] for x in first)) == 1 and len(c('inbox')) == 1

    def attempt(title):
        try:
            c('add', i, title, '--if-version', 1)
            return True
        except RuntimeError as err:
            assert '旅程已经变化' in str(err), err
            return False
    with ThreadPoolExecutor(max_workers=2) as workers:
        assert sum(workers.map(attempt, ['看海图', '看日落'])) == 1
    assert c('show', i)['path']['version'] == 2 and len(c('show', i)['steps']) == 1
    print('PASS parallel pulses and stale concurrent owner edits')


def tuning(r, c):
    r.chat('这次请回答简洁一点。')
    r.chat('有人说以后回答简洁一点。')
    assert c('manner') == []
    r.chat('回答太长了。')
    assert c('manner') == []
    r.sql("UPDATE companion_tuning SET noticed_at=now()-interval '2 days'")
    r.chat('回答太长了。')
    p = c('manner')
    assert len(p) == 1 and (not p[0]['explicit']) and (len(p[0]['sources']) == 2), p
    r.probe('learned across sessions', '讲讲地平线。', ['先给结论，保留必要理由'])
    r.inspect('desktop', '/习惯', ['多日反馈'])
    r.chat('回答太简略了。')
    assert c('manner') == []
    r.chat('以后请回答简洁一点。', 'repl')
    r.chat('以后聊到线性代数时，回答详细一点。')
    r.probe('topic-specific override', '线性代数从什么地方开始学？', ['适当展开'], ['先给结论，保留必要理由'])
    r.probe('general setting', '下一本书看什么？', ['先给结论，保留必要理由'], ['适当展开'])
    r.probe('one-off override', '这次把所有细节讲清楚。', [], ['先给结论，保留必要理由'])
    r.chat('以后请回答详细一点。')
    r.sql('DELETE FROM sessions WHERE id=(SELECT source_id FROM companion_tuning ORDER BY turn_no DESC LIMIT 1)')
    assert not any((x for x in c('manner') if not x['scope']))
    r.chat('聊到线性代数时，恢复默认回答长度。')
    assert c('manner') == []
    assert all((x['passed'] for x in r.checks)), r.checks
    print('PASS multi-day tendencies, conflicting feedback, explicit and topic choices, reset and deleted-source tombstone')


def studio(r, c):
    i = c('start', '潮汐放映室', '写一段适合小朋友的观潮说明')['id']
    sample = {'title': '小小观潮员', 'paragraphs': ['海边的石阶像一把尺子。站在安全位置，你数数有几级露在水面上？', '比较两张照片时，找同一块石头当作记号。'], 'based_on': ['purpose'], 'question': '有一对在同一地点拍的照片吗？', 'steps': [{'title': '选两张照片', 'done_when': '两张照片看得到同一处记号', 'after': None}, {'title': '圈出相同记号', 'done_when': '两张图的圆圈都指向同一块石头', 'after': 1}]}

    def studio(*args):
        return c('studio', *args)

    def denied(*args):
        try:
            studio(*args)
        except RuntimeError:
            return
        raise AssertionError(args)
    r.chat('关于纸船计划，我决定采用银灰色。')
    before = len(r.server.captured)
    v = studio('preview', i)
    assert len(r.server.captured) == before
    denied('prepare', i, '--confirm', 'wrong')
    r.env['YQ_LLM_MAX_TOKENS'] = '750'
    denied('prepare', i, '--confirm', v['confirm'])
    assert studio('preview', i)['confirm'] != v['confirm']
    del r.env['YQ_LLM_MAX_TOKENS']
    assert len(r.server.captured) == before
    r.server.reply = json.dumps(sample, ensure_ascii=False)
    d = studio('prepare', i, '--confirm', v['confirm'])['id']
    assert len(r.server.captured) == before + 1
    req = r.server.captured[-1]
    assert not req.get('tools') and len(req['messages']) == 2
    assert json.loads(req['messages'][1]['content']) == v['sends_only'] == {'topic': '潮汐放映室', 'purpose': '写一段适合小朋友的观潮说明'}
    assert '银灰色' not in json.dumps(req, ensure_ascii=False)
    a = studio('show', d)
    assert a['payload'] == sample and a['purpose'] == v['sends_only']['purpose'] and ('未核实' in a['notice'])
    assert c('today')[0]['waiting'] == 0
    denied('adopt', d, '--review', 'wrong')
    denied('prepare', i, '--confirm', v['confirm'])
    assert len(r.server.captured) == before + 1
    s = studio('adopt', d, '--review', a['review'])
    assert s[0]['id'] == s[1]['after_id'] and s[1]['draft_id'] == d and (s[1]['done_when'] == sample['steps'][1]['done_when'])
    denied('adopt', d, '--review', a['review'])
    assert c('today')[0]['waiting'] == 2 and (not studio('list'))
    assert r.sql('SELECT count(*) FROM agent_goals') == '0'
    c('finish', s[0]['id'])
    v = studio('preview', i)
    r.server.usage = {'prompt_tokens': 12, 'completion_tokens': 17, 'total_tokens': 29}
    r.server.reply = json.dumps(dict(sample, based_on=['purpose', 'unseen_source']))
    denied('prepare', i, '--confirm', v['confirm'])
    r.server.reply = json.dumps(dict(sample, steps=[dict(sample['steps'][0], after=1)]))
    denied('prepare', i, '--confirm', v['confirm'])
    assert not studio('list')
    assert r.sql("SELECT count(*) FROM companion_drafts WHERE state='failed' AND payload IS NULL AND tokens=29") == '2'
    r.server.reply = json.dumps(sample)
    d = studio('prepare', i, '--confirm', v['confirm'])['id']
    a = studio('show', d)
    r.chat('关于潮汐放映室，我决定采用双语说明。')
    denied('show', d)
    denied('adopt', d, '--review', a['review'])
    denied('prepare', i, '--confirm', v['confirm'])
    assert c('today')[0]['waiting'] == 1
    print('PASS exact projection, no tools, proof-bound DAG, duplicate/stale refusal, invalid evidence and forward edge')


def tickets(r, c):
    i = c('start', '潮汐放映室', '写一段适合小朋友的观潮说明')['id']
    sample = {'title': '小小观潮员', 'paragraphs': ['海边的石阶像一把尺子。站在安全位置，你数数有几级露在水面上？', '比较两张照片时，找同一块石头当作记号。'], 'based_on': ['purpose'], 'question': '有一对在同一地点拍的照片吗？', 'steps': [{'title': '选两张照片', 'done_when': '两张照片看得到同一处记号', 'after': None}, {'title': '圈出相同记号', 'done_when': '两张图的圆圈都指向同一块石头', 'after': 1}]}

    def studio(*args):
        return c('studio', *args)

    def denied(*args):
        try:
            studio(*args)
        except RuntimeError:
            return
        raise AssertionError(args)
    r.server.reply = json.dumps(sample, ensure_ascii=False)
    a = c('add', i, '写小朋友可读的第一段')['id']
    b = c('add', i, '准备一道观察题', '--after', a)['id']
    assert studio('tick')['status'] == 'idle'
    s = studio('series', i)['series']
    assert len(s['items']) == 2 and (not r.server.captured)
    denied('grant', i, '--hours', 72, '--confirm', s['confirm'])
    assert studio('grant', i, '--confirm', s['confirm'])['max_attempts'] == 2
    assert not r.server.captured
    assert 'idle' in r.command('companion', '--json', 'studio', 'tick', model='another-model')
    assert not r.server.captured
    with ThreadPoolExecutor(max_workers=3) as workers:
        ticks = list(workers.map(lambda _: studio('tick'), range(3)))
    assert sorted((t['status'] for t in ticks)) == ['idle', 'idle', 'ready']
    assert len(r.server.captured) == 1
    assert json.loads(r.server.captured[0]['messages'][1]['content']) == s['items'][0]['input']
    assert studio('tick')['status'] == 'idle'
    c('finish', a)
    assert studio('tick')['status'] == 'ready'
    assert len(r.server.captured) == 2
    assert json.loads(r.server.captured[1]['messages'][1]['content']) == s['items'][1]['input']
    assert all((x['status'] == 'spent' for x in studio('status', i)))
    c('finish', b)
    step = c('add', i, '新增未批准材料，不应对外提供')['id']
    assert studio('tick')['status'] == 'idle' and len(r.server.captured) == 2
    s = studio('series', i)['series']
    studio('grant', i, '--confirm', s['confirm'])
    c('revise', step, '--title', '调整后的新要求')
    assert studio('tick')['status'] == 'idle' and len(r.server.captured) == 2
    assert studio('status', i)[0]['status'] == 'revoked'
    s = studio('series', i)['series']
    studio('grant', i, '--confirm', s['confirm'])
    r.server.on_request = lambda: studio('revoke', i)
    denied('tick')
    assert len(r.server.captured) == 3
    assert studio('status', i)[0]['draft_state'] == 'obsolete'
    assert not studio('list')
    assert studio('tick')['status'] == 'idle' and len(r.server.captured) == 3
    print('PASS one ticket per previewed step, parallel claim, route/expiry binding, edited/new material blocked, inflight revocation')


def ticket_race(r, c):
    from threading import Barrier

    def studio(*args):
        return c("studio", *args)

    r.server.reply = json.dumps({
        "title": "观潮手帐", "paragraphs": ["找出照片中同一块石头，标出两次的水线。"],
        "based_on": ["purpose"], "steps": [{"title": "选择两张照片", "done_when": "都能看到同一处记号"}],
    }, ensure_ascii=False)
    r.server.usage = {"prompt_tokens": 12, "completion_tokens": 17, "total_tokens": 29}

    for n in range(6):
        path = c("start", f"潮汐手帐{n}号", "写一段观潮说明")["id"]
        c("add", path, "标出水线")
        series = studio("series", path)["series"]
        studio("grant", path, "--confirm", series["confirm"])
        seal = studio("preview", path)["confirm"]
        gate = Barrier(4)

        def race(client):
            gate.wait(timeout=10)
            if n < 3 or client != 0:
                return studio("tick")["status"]
            try:
                return studio("prepare", path, "--confirm", seal)["status"]
            except RuntimeError as err:
                # Only the explicit manual request should report a duplicate.
                assert "这份依据已有草稿或正在准备" in str(err), str(err)[:180]
                return "duplicate"

        with ThreadPoolExecutor(max_workers=4) as clients:
            states = list(clients.map(race, range(4)))
        manual = n >= 3 and states[0] == "ready"
        assert states.count("ready") == 1, states
        assert states.count("idle") == (3 if manual or n < 3 else 2), states
        ticket, = studio("status", path)
        assert ticket["status"] == ("open" if manual else "spent")
        record, = studio("list")
        assert record["origin"] == ("manual" if manual else "standing")
        assert r.sql(f"SELECT count(*),sum(tokens) FROM companion_drafts WHERE path_id={path}") == "1|29"
        assert json.loads(r.server.captured[-1]["messages"][1]["content"]) == series["items"][0]["input"]
        studio("dismiss", record["id"])
        assert studio("tick")["status"] == "idle" and len(r.server.captured) == n + 1
    print("PASS six four-client races, including manual vs scheduled, one request and charge per brief, dismissal held")

    def expire(path):
        r.sql(f"""UPDATE companion_tickets SET issued_at=now()-interval '2 hours',
                expires_at=now()-interval '1 hour' WHERE path_id={path}""")

    for inflight in (False, True):
        path = c("start", "起草途中到期" if inflight else "检查前已到期", "写一段观潮说明")["id"]
        series = studio("series", path)["series"]
        studio("grant", path, "--confirm", series["confirm"])
        if inflight:
            r.server.on_request = lambda: expire(path)
            try:
                studio("tick")
            except RuntimeError as err:
                assert "生成期间依据发生变化" in str(err)
            else:
                raise AssertionError("accepted a response after expiry")
            finally:
                r.server.on_request = None
            assert r.sql(f"""SELECT state,tokens,payload IS NULL FROM companion_drafts
                             WHERE path_id={path}""") == "obsolete|29|t"
        else:
            expire(path)
            assert studio("status", path)[0]["status"] == "expired"
            assert r.sql(f"SELECT count(*) FROM companion_drafts WHERE path_id={path}") == "0"
        assert studio("tick")["status"] == "idle" and not studio("list")
        assert len(r.server.captured) == 6 + int(inflight)
    print("PASS pre-expired ticket never sent, inflight expiry retained usage without content or retry")



def home(r, c):
    assert c('home')['recorded_days'] == 0
    r.chat('以后叫我南风。', 'repl')
    r.chat('我以后叫你云岚。')
    board = c('home')
    assert board['identity']['human']['name'] == '南风' and board['identity']['partner']['name'] == '云岚', board
    r.inspect('desktop', '/我们', ['对用户的称呼：南风', '给 AI 伙伴取的昵称：云岚'])
    r.inspect('repl', '/回忆 你叫什么', ['云岚'], ['南风'])
    r.chat('我以后叫你山月。')
    req = r.chat('周末好。')
    assert not any(('山月' in m['content'] for m in req['messages'] if m['role'] == 'system'))
    assert any(('山月' in m['content'] and '南风' in m['content'] for m in req['messages'] if m['role'] == 'user'))
    r.chat('她说你以后就叫花衣。')
    r.inspect('repl', '/我们', ['山月'], ['花衣', '云岚'])
    r.chat('恢复你的默认名字。')
    assert not c('home')['identity']['partner']
    r.command('continuity', 'mute', '称呼')
    r.inspect('desktop', '/我们', ['同行手帐'], ['南风', '山月', '云岚'])
    print('PASS participant labels, dynamic input only, reset, third-party and mute boundaries')


def almanac(r, c):
    r.chat('我第一次去了雾港天文台，带着一枚木船票。', 'repl')
    assert len(c('moments')) == 1
    r.sql("UPDATE companion_events SET noticed_at='2004-11-02T11:00:00Z' WHERE lane='episode'")
    r.chat('我和姐姐回到雾港天文台，在屋顶看到了银河。')
    assert len(c('moments', '--year', 2004)) == 1
    assert c('pulse')['connections'] == 1
    assert c('pulse')['connections'] == 0
    edge = c('links')[0]
    r.inspect('desktop', '/年轮 联系', ['目前只是线索', '木船票', '银河'])
    r.probe('suggestion-is-not-proof', '还记得那次木船票的事情吗？', ['木船票'], ['银河'])
    r.inspect('repl', '/年轮 关联 ' + str(edge['id']), ['带回相关经历'])
    r.probe('kept-has-one-hop', '还记得那次木船票的事情吗？', ['木船票', '银河', '不要推断因果'])
    r.probe('present-not-biography', '木船票值多少钱？', [], ['银河', '天文台'])
    c('hide', edge['later'])
    assert c('links', '--kept') == []
    r.probe('hidden-stays-out', '还记得那次木船票的事情吗？', ['木船票'], ['银河'])
    c('reveal', edge['later'])
    assert len(c('links', '--kept')) == 1
    r.command('continuity', 'mute', '银河')
    assert c('links', '--kept') == []
    r.command('continuity', 'unmute', '银河')
    c('separate', edge['id'])
    assert not c('links', '--kept') and (not c('links'))
    assert all((x['passed'] for x in r.checks)), r.checks
    print('PASS decades-apart synthetic dates, unconfirmed/confirmed one-hop recall, no present inference, hide and unlink')


def vault(r, c):

    def vault(*args):
        return c('vault', *args)

    def rejected(*args):
        try:
            vault(*args)
        except RuntimeError:
            return
        raise AssertionError(args)
    r.chat('关于海图，我决定用淡粉色。')
    r.chat('关于海图，改成靛蓝色。')
    r.chat('我第一次去雪地露营，见到了星云。')
    r.chat('以后聊到海图时，回答简洁一点。')
    r.chat('我以后叫你星河。')
    r.chat('关于北港，我决定用墨色。')
    r.chat('关于北港，改成湖蓝。')
    r.sql("DELETE FROM sessions WHERE id=(SELECT source_id FROM companion_events WHERE topic='北港' ORDER BY turn_no DESC LIMIT 1)")
    r.chat('关于西港，我决定用奶白色。')
    r.command('continuity', 'mute', '西港')
    a = c('start', '海图', '完成一张水彩画')['id']
    s = c('add', a, '先看潮汐记录')['id']
    c('add', a, '描一遍路线', '--after', s)
    c('handoff', a)
    c('pulse')
    r.sql("INSERT INTO sessions(session_id,role,content) VALUES(gen_random_uuid(),'user','其他入口的私聊')")
    assert vault('key', 'test.yqvault-key')['key_created']
    path = Path(r.tmp) / 'test.yqvault'
    key = ['--key', 'test.yqvault-key']
    before = len(r.server.captured)
    receipt = vault('seal', path, *key)
    assert receipt['records'] == 4 and receipt['paths'] == 1 and (receipt['steps'] == 2) and (receipt['preferences'] == 1), receipt
    assert vault('inspect', path, *key)['records'] == 4
    assert len(r.server.captured) == before
    raw = path.read_bytes()
    assert '水彩画'.encode() not in raw and '雪地'.encode() not in raw
    rejected('key', 'test.yqvault-key')
    rejected('seal', path, *key)
    vault('key', 'wrong.yqvault-key')
    rejected('inspect', path, '--key', 'wrong.yqvault-key')
    path.write_bytes(raw[:-1] + bytes([raw[-1] ^ 1]))
    rejected('inspect', path, *key)
    print('PASS minimum encrypted capsule, missing-head tombstone, no overwrite, wrong key and modified ciphertext rejected')


def restore(r, c):

    def vault(*args):
        return c('vault', *args)

    def rejected(*args):
        try:
            vault(*args)
        except RuntimeError:
            return
        raise AssertionError(args)
    r.chat('关于海图，我决定用淡粉色。')
    r.chat('关于海图，改成靛蓝色。')
    r.chat('我第一次去雪地露营，见到了星云。')
    r.chat('以后聊到海图时，回答简洁一点。')
    r.chat('我以后叫你星河。')
    r.chat('关于北港，我决定用墨色。')
    r.chat('关于北港，改成湖蓝。')
    r.sql("DELETE FROM sessions WHERE id=(SELECT source_id FROM companion_events WHERE topic='北港' ORDER BY turn_no DESC LIMIT 1)")
    r.chat('关于西港，我决定用奶白色。')
    r.command('continuity', 'mute', '西港')
    a = c('start', '海图', '完成一张水彩画')['id']
    s = c('add', a, '先看潮汐记录')['id']
    c('add', a, '描一遍路线', '--after', s)
    c('handoff', a)
    c('pulse')
    r.sql("INSERT INTO sessions(session_id,role,content) VALUES(gen_random_uuid(),'user','其他入口的私聊')")
    assert vault('key', 'test.yqvault-key')['key_created']
    path = Path(r.tmp) / 'test.yqvault'
    key = ['--key', 'test.yqvault-key']
    before = len(r.server.captured)
    receipt = vault('seal', path, *key)
    assert receipt['records'] == 4 and receipt['paths'] == 1 and (receipt['steps'] == 2) and (receipt['preferences'] == 1), receipt
    assert vault('inspect', path, *key)['records'] == 4
    assert len(r.server.captured) == before
    seal = vault('inspect', path, *key)['confirm']
    rejected('restore', path, *key, '--confirm', seal)
    assert not r.sql('SELECT id FROM companion_imports')
    with fixture(r.binary) as destination:

        def d(*args):
            return json.loads(destination.command('companion', '--json', *map(str, args)))
        args = ['vault', 'restore', path, '--key', Path(r.tmp) / 'test.yqvault-key', '--confirm', seal]
        try:
            d(*args[:-1], 'wrong')
        except RuntimeError:
            pass
        else:
            raise AssertionError('accepted wrong import fingerprint')
        assert d(*args)['restored']
        board = d('home')
        assert not board['today'] and (not board['inbox']) and (not board['pickup'])
        assert board['identity']['partner']['name'] == '星河'
        assert d('manner')[0]['scope'] == '海图'
        destination.inspect('desktop', '/回忆 海图', ['靛蓝色'], ['淡粉色'])
        destination.inspect('desktop', '/回忆 海图最初怎么定的', ['淡粉色', '靛蓝色'])
        destination.inspect('desktop', '/回忆 西港', ['没有可核对'], ['奶白色'])
        destination.inspect('desktop', '/回忆 北港', ['没有可核对'], ['墨色', '湖蓝'])
        destination.inspect('desktop', '/年轮', ['雪地露营'])
        assert not destination.sql("SELECT id FROM sessions WHERE companion_import IS NULL OR role<>'user' OR content LIKE '%其他入口%'")
        assert not destination.sql('SELECT id FROM companion_tickets UNION SELECT id FROM companion_reviews')
        assert not destination.server.captured
        assert d('pulse')['created'] == 0
        m = d('list')[0]['id']
        steps = d('show', m)['steps']
        assert steps[0]['id'] == steps[1]['after_id']
        d('resume', m)
        assert d('today')[0]['next_title'] == '先看潮汐记录'
        try:
            d(*args)
        except RuntimeError:
            pass
        else:
            raise AssertionError('duplicate restore accepted')
        assert d('list')[0]['status'] == 'active'
    print('PASS fresh second DB, chronological corrections, no jobs/grants/unattributed chats, paused DAG, no overwrite')


@contextmanager
def moved(r, c):
    """Round trip through the encrypted file, not a dump or a second direct writer."""
    key = Path(r.tmp) / 'moving.yqvault-key'
    path = Path(r.tmp) / 'moving.yqvault'
    before = len(r.server.captured)
    c('vault', 'key', key)
    receipt = c('vault', 'seal', path, '--key', key)
    confirm = c('vault', 'inspect', path, '--key', key)['confirm']
    with fixture(r.binary) as dest:
        def d(*args):
            return json.loads(dest.command('companion', '--json', *map(str, args)))
        result = d('vault', 'restore', path, '--key', key, '--confirm', confirm)
        assert result['restored'] and not result['execution_authority']
        assert all(result[k] == v for k, v in receipt.items())
        assert len(r.server.captured) == before and not dest.server.captured
        yield dest, d, receipt


def vault_quiet(r, c):
    r.chat('以后我说小屿，指的是北岛画册。')
    r.chat('我第一次去小屿露营，见到了白羽。', 'repl')
    r.chat('关于画册配色，我决定用松石绿。')
    r.chat('关于画册配色，改成小屿的靛青。')
    r.chat('以后聊到小屿时，先给提示。')
    r.chat('以后聊到代数时，讲详细点。')
    r.chat('我第一次学会骑车，看见了山谷。')
    i = c('start', '海岸游记', '把小屿随笔编成相册')['id']
    c('add', i, '挑选相片')
    j = c('start', '星空摄影', '拍一张银河')['id']
    c('add', j, '选好机位')
    k = c('start', '演出节目', '制作一首曲子')['id']
    first = c('add', k, '准备乐器')['id']
    c('add', k, '加入小屿的白羽旋律', '--after', first)
    r.inspect('desktop', '/年轮', ['白羽', '山谷'])
    r.command('continuity', 'mute', '北岛画册')
    r.inspect('desktop', '/年轮', ['山谷'], ['白羽'])
    with moved(r, c) as (dest, d, receipt):
        assert [receipt[k] for k in ('records', 'preferences', 'paths', 'steps')] == [1] * 4, receipt
        dest.inspect('repl', '/年轮', ['山谷'], ['白羽', '小屿'])
        dest.inspect('desktop', '/习惯', ['代数'], ['小屿'])
        # Omitting a muted correction must not make an older choice current.
        dest.inspect('desktop', '/回忆 画册配色', ['没有可核对'], ['松石绿', '靛青'])
        assert not dest.sql("SELECT id FROM sessions WHERE content ~ '小屿|北岛画册|松石绿'")
        path, = d('list')
        assert path['topic'] == '星空摄影' and path['status'] == 'paused'
        d('resume', path['id'])
        dest.inspect('desktop', '/今日', ['选好机位'], ['海岸游记', '演出节目'])
    r.command('continuity', 'unmute', '北岛画册')
    r.inspect('desktop', '/年轮', ['白羽', '山谷'])
    r.inspect('desktop', '/回忆 画册配色', ['靛青'], ['松石绿'])
    print('PASS verified alias mute survives export filtering without reverting a correction or splitting a plan')


def vault_votes(r, c):
    # Two synthetic UTC dates. The latest same-day correction has lost its
    # source, so it must still suppress the earlier vote from that day.
    for scope in ('简报', '随笔', '散文'):
        r.chat(f'聊到{scope}时，回答太长了。')
        r.chat(f'聊到{scope}时，回答太长了。', 'repl')
        if scope != '散文':
            r.chat(f'聊到{scope}时，回答太简略了。')
    r.sql("""
        WITH numbered AS (SELECT turn_no,row_number() OVER (PARTITION BY scope ORDER BY turn_no) AS n
                          FROM companion_tuning)
        UPDATE companion_tuning t SET noticed_at=date_trunc('day',now(),'UTC') - interval '3 days'
            + CASE WHEN n=1 THEN interval '0 hours' ELSE interval '24 hours' END + n*interval '1 hour'
        FROM numbered WHERE t.turn_no=numbered.turn_no;
        DELETE FROM sessions WHERE id=(SELECT max(source_id) FROM companion_tuning WHERE scope='简报');
        UPDATE sessions SET content='已改口' WHERE id=(
            SELECT max(source_id) FROM companion_tuning WHERE scope='随笔');
    """)
    r.inspect('desktop', '/习惯', ['散文', '多日反馈'], ['简报', '随笔'])
    with moved(r, c) as (dest, d, receipt):
        assert receipt['preferences'] == 4, receipt
        dest.inspect('repl', '/习惯', ['散文', '多日反馈'], ['简报', '随笔'])
        (vote,) = d('manner')
        assert vote['scope'] == '散文' and len(vote['sources']) == 2 and not vote['explicit']
    print('PASS no older daily vote reappears on restore after a deletion or edit; independent agreement survives')


def quiet_studio(r, c):
    def s(*args):
        return c('studio', *args)

    def refused(*args):
        try:
            s(*args)
        except RuntimeError:
            return
        raise AssertionError(args[0])

    r.chat('以后我说小屿，指的是北岛画册。')
    r.server.reply = json.dumps({
        'title': '云影', 'paragraphs': ['把远处的一排松树放在画面下方。'],
        'based_on': ['purpose'], 'question': None,
        'steps': [{'title': '整理草稿', 'done_when': '草稿有三句话', 'after': None}],
    }, ensure_ascii=False)
    r.server.usage = {'prompt_tokens': 12, 'completion_tokens': 17, 'total_tokens': 29}
    muted = c('start', '雾山摄影', '拍一本小屿的纪念册')['id']
    control = c('start', '松林摄影', '记录山里的月光')['id']
    preview = s('preview', muted)
    for path in (muted, control):
        ticket = s('series', path)['series']
        s('grant', path, '--confirm', ticket['confirm'])
    before = len(r.server.captured)
    r.command('continuity', 'mute', '北岛画册')
    # Do not spend the first, now-hidden ticket or starve the independent one.
    assert s('tick')['status'] == 'ready' and s('tick')['status'] == 'idle'
    assert s('status', muted)[0]['status'] == 'open'
    assert s('status', control)[0]['status'] == 'spent'
    assert json.loads(r.server.captured[-1]['messages'][-1]['content'])['topic'] == '松林摄影'
    refused('preview', muted)
    refused('series', muted)
    refused('prepare', muted, '--confirm', preview['confirm'])
    assert len(r.server.captured) == before + 1
    assert s('revoke', muted)['revoked'] == 1
    r.command('continuity', 'unmute', '北岛画册')
    assert s('tick')['status'] == 'idle'
    # A mute after the request cannot unsend the prompt. Keep the accounting,
    # not the reply. No second attempt, and no plan change on the owner's behalf.
    r.server.on_request = lambda: r.command('continuity', 'mute', '北岛画册')
    refused('prepare', muted, '--confirm', s('preview', muted)['confirm'])
    r.server.on_request = None
    assert len(r.server.captured) == before + 2
    assert r.sql(f"""SELECT state,tokens,payload IS NULL FROM companion_drafts
                     WHERE path_id={muted}""") == 'obsolete|29|t'
    assert not c('show', muted)['steps']
    print('PASS muted alias blocks studio and skips to an independent ticket; in-flight mute keeps usage but no draft')


def quiet_agenda(r, c):
    r.chat('以后我说小屿，指的是北岛画册。')
    r.chat('关于随身物品，我还要带上小屿的船票。')
    pin = c('start', '海岸游记', '把小屿随笔编成相册')['id']
    c('add', pin, '挑选相片')
    regular = c('start', '星空摄影', '拍一张银河')['id']
    c('add', regular, '选好机位')
    other = c('start', '演出节目', '制作一首曲子')['id']
    first = c('add', other, '准备乐器')['id']
    c('add', other, '加入小屿的白羽旋律', '--after', first)
    promise = c('start', '随身物品', '带齐物品')['id']
    hold = c('start', '暂休手记', '慢慢游泳')['id']
    c('add', hold, '记录游泳配速')
    c('handoff', pin)
    c('pulse')
    r.sql(f"""INSERT INTO companion_drafts(path_id,version,basis,route,state,origin,payload)
        SELECT path_id,version,basis,repeat('a',64),'ready','manual',
               jsonb_build_object('title',CASE WHEN path_id={pin} THEN '沿途剪影' ELSE '小屿星图' END)
        FROM companion_brief WHERE path_id IN ({pin},{regular})""")
    cards = {card['path_id']: card['id'] for card in c('inbox')}
    r.inspect('desktop', '/接着', ['小屿', '挑选相片'])
    assert len(c('studio', 'list')) == 2 and len(cards) == 5
    c('later', cards[hold], 12)
    r.command('continuity', 'mute', '北岛画册')
    hidden = ['小屿', '海岸游记', '演出节目', '船票', '暂休手记', '沿途剪影']
    r.inspect('desktop', '/接着', ['没有可用的接力点'], hidden)
    r.inspect('repl', '/今日', ['选好机位'], hidden)
    r.inspect('desktop', '/跟进', ['选好机位'], hidden)
    r.inspect('desktop', '/我们', ['选好机位'], hidden)
    r.inspect('desktop', '/回来', ['旅程待看 1 段', '待审作品 0 份'], hidden)
    r.inspect('desktop', f'/为什么 {cards[promise]}', ['已失效'], hidden)
    assert c('pickup') is None and c('studio', 'list') == []
    assert [card['path_id'] for card in c('inbox')] == [regular]
    for args in [('useful', cards[promise]), ('handoff', pin)]:
        try:
            c(*args)
        except RuntimeError as error:
            assert '静音' in str(error), error
        else:
            raise AssertionError(args)
    assert '小屿' in c('show', pin)['path']['purpose']
    r.probe('quiet handoff', '接着上次。', [], hidden + ['挑选相片'])
    r.probe('quiet named journey', '海岸游记现在有没有进展？', [], ['小屿', '挑选相片'])
    r.probe('unrelated journey', '星空摄影下一步呢？', ['选好机位'], hidden)
    assert all(x['passed'] for x in r.checks), r.checks
    c('start', '小屿', '这个名称也在静音中')
    assert c('pulse')['created'] == 0
    r.command('continuity', 'unmute', '北岛画册')
    r.inspect('desktop', '/今日', ['海岸游记', '演出节目'], ['暂休手记'])
    assert len(c('studio', 'list')) == 2
    print('PASS muted purpose, dependent step, card quote, draft title and snooze across desk, inbox, digest and chat')


def quiet_recall(r, c):
    r.chat('以后我说小屿，指的是北岛画册。')
    r.chat('关于封面配色，我决定用松石绿。')
    r.chat('关于封面配色，改成小屿的靛青。', 'repl')
    r.chat('关于插画主题，我决定用小屿的白羽。')
    r.chat('关于插画主题，改成银河。')
    r.chat('关于随身物品，我还要带上小屿的船票。')
    r.chat('关于登山物品，我还要检查背包。')
    r.chat('以后聊到小屿时，先给提示。')
    r.chat('以后叫我小屿。')
    r.inspect('desktop', '/回忆 封面配色', ['靛青'], ['松石绿'])
    r.inspect('repl', '/习惯', ['小屿', '讲题时先给提示'])
    assert c('home')['identity']['human']['name'] == '小屿'
    r.command('continuity', 'mute', '北岛画册')
    r.inspect('desktop', '/回忆 封面配色', ['没有可核对'], ['松石绿', '靛青'])
    r.inspect('desktop', '/回忆 插画主题最初怎么定的', ['银河'], ['白羽', '小屿'])
    r.inspect('repl', '/回忆 待办', ['背包'], ['船票', '小屿'])
    r.inspect('desktop', '/习惯', ['还没有足够依据'], ['小屿', '讲题时先给提示'])
    assert not c('home')['identity']['human']
    assert [row['topic'] for row in json.loads(r.command('continuity', 'open'))] == ['登山物品']
    assert '靛青' in r.command('continuity', 'history', '封面配色')
    r.probe('other topic mentions a quiet alias', '封面配色现在什么样？', [], ['靛青', '松石绿', '小屿'])
    r.probe('no quiet promise', '我们来聊随身物品。', [], ['船票', '小屿'], 'repl')
    r.probe('quiet preference', '小屿怎么安排呢？', [], ['讲题时先给提示', '对用户的称呼：小屿'])
    assert r.sql("SELECT offered_at IS NULL FROM companion_heads WHERE topic='随身物品'") == 't'
    r.command('continuity', 'unmute', '北岛画册')
    r.inspect('desktop', '/回忆 封面配色', ['靛青'], ['松石绿'])
    r.probe('still has its prompt opportunity', '我们来聊随身物品。', ['船票'])
    assert all(x['passed'] for x in r.checks), r.checks
    print('PASS quiet nickname across decisions, history hints, open items, identity, style and fresh chat; owner audit preserved')


def privacy(r, c):
    r.chat('以后我说小屿，指的是北岛画册。')
    r.sql("INSERT INTO memories(kind,content,importance) VALUES('user','北岛画册的图案是白羽标记',1),('user','小屿的设计是双叶标记',1)")
    r.probe('control-before-mute', '北岛画册和小屿的图案是什么？', ['白羽标记', '双叶标记'])
    r.command('continuity', 'mute', '北岛画册')
    r.probe('muted-copy-and-alias', '北岛画册和小屿的图案是什么？', [], ['白羽标记', '双叶标记'])
    assert all((x['passed'] for x in r.checks)), r.checks
    sid = str(uuid.uuid4())
    r.sql("INSERT INTO sessions(session_id,role,content) VALUES ('" + sid + "','user','未归属会话标记')")
    r.command('repl', '--continue', data='今天好啊。\n\nquit\n')
    assert not any(('未归属会话标记' in m['content'] for m in r.server.captured[-1]['messages']))
    print('PASS muted legacy copies and aliases excluded, no implicit continuation of unidentified sessions')

    def desktop(sid, text):
        payload = {'kind': 'chat', 'input': text, 'session': sid}
        n = len(r.server.captured)
        response = r.command('desktop-stdio', data=json.dumps(payload) + '\n')
        assert '"type":"done"' in response and len(r.server.captured) == n + 1
        return '\n'.join((m['content'] for m in r.server.captured[-1]['messages'][:-1]))
    assert '未归属会话标记' not in desktop(sid, '没有归属就别猜。')
    owner = str(uuid.uuid4())
    r.server.reply = '不应回放这条旧回复'
    desktop(owner, '小屿的早晨是安静的。')
    r.server.reply = '新的可见回答'
    masked = desktop(owner, '换个话题，一起读诗。')
    assert '小屿的早晨' not in masked and '不应回放这条旧回复' not in masked
    resumed = desktop(owner, '接着聊。')
    assert '新的可见回答' in resumed and '小屿的早晨' not in resumed and ('旧回复' not in resumed)
    r.sql('ALTER TABLE sessions RENAME COLUMN companion_import TO withheld_import')
    assert '可见回答' not in desktop(owner, '迁移尚未就绪，允许新问题。')
    print('PASS exact-session private cutoff, no orphan replies, next safe exchange resumes, missing-column fallback')


CASES = {case.__name__:case for case in (journey, attention, handoff, changes, controls, receipt_recovery, receipt_lock, returning, return_guards, return_scale, notes, note_guards, note_concurrency, checkins, checkin_guards, checkin_concurrency, concurrency, tuning, studio, tickets, ticket_race, home, almanac, vault, restore, vault_quiet, vault_votes, quiet_recall, quiet_agenda, quiet_studio, privacy,)}


def main():
    if not __debug__:
        raise RuntimeError("Run without -O: the smoke scenarios need assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/yunqiagent"))
    parser.add_argument("--case", action="append", choices=sorted(CASES))
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    for name in args.case or CASES:
        with fixture(binary) as run:
            def companion(*args):
                return json.loads(run.command("companion", "--json", *map(str, args)))

            CASES[name](run, companion)


if __name__ == "__main__":
    main()
