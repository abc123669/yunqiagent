"""Windows E2E: fresh disposable PG only. Provider is either scripted or a local Ollama model.
Run with python -B scripts/rc42_accept.py executable evidence.json [--real].
All generated workspaces, users and traffic are synthetic. No external platform."""
import datetime, asyncio, hashlib, json, os, subprocess as sp, sys, tempfile, threading, uuid, time
from pathlib import Path
from http.server import ThreadingHTTPServer
from rc4_qq_crosscheck import chat,event,serve,Local
from rc2_lab import fresh_database,save,infer,OPTIONS

REAL='--real' in sys.argv
MODEL=os.environ.get('LAB_MODEL','rafw007/qwen35-claude-coder:4b') if REAL else 'fixture'
OPTIONS.update(num_ctx=12288,num_predict=650)
if os.environ.get('RC42_GPU_LAYERS'):
    OPTIONS['num_gpu']=int(os.environ['RC42_GPU_LAYERS'])
    OPTIONS['num_thread']=4
exe=Path(sys.argv[1]).resolve(strict=True)
dest=Path(sys.argv[2]).resolve()
report=dict(sha256=hashlib.sha256(exe.read_bytes()).hexdigest(),model=MODEL,checks={},turns=[])
if REAL:report['ollama_options']=dict(OPTIONS)
# Optional offline playback of six reviewed tool messages, pinned to the
# archived ledger. Never replay shell commands or a generated final answer.
archive={}
if '--ledger' in sys.argv:
    assert not REAL
    contents=Path(sys.argv[sys.argv.index('--ledger')+1]).read_bytes()
    fingerprint=hashlib.sha256(contents).hexdigest()
    if fingerprint!='e7c9d3d06e1bcbc7153ef382e70bcfcfb3420452c43304d5a859d479475d57ab':
        raise ValueError('unexpected ledger')
    report['offline_tool_replay']=fingerprint
    rows=[json.loads(x) for x in contents.splitlines() if json.loads(x)['method']=='POST']
    archive['files']=[r['raw_content'] for r in rows if r['tag']=='A1_T12_explicit_auth'][2:5]
    for j,tag in enumerate(['C2_t2_direction','C2_t3_caps_rule','C2_t4_plan_done'],1):
        archive[f'14000_{j}']=[[r['raw_content'] for r in rows if r['tag']==tag][1]]
def check(name,ok):
    report['checks'][name]=bool(ok)
    print(name, bool(ok),flush=True)
    save(dest, report)
def case(name,*replies):
    s.name=name
    s.q=list(archive.get(name,replies))
    s.requests=[]
    s.summary=0
def tool(name,**args):return (name,args)
class Handler(Local):
    def do_POST(self):
        req=json.loads(self.rfile.read(int(self.headers['content-length'])))
        summary='请为下一轮留下' in req['messages'][0]['content']
        if summary:s.summary+=1
        else:s.requests.append(req)
        msg={'role':'assistant','content':''}
        reason='stop'
        if REAL:
            msg,stats=infer(req,MODEL)
            report.setdefault('decisions',[]).append(dict(case=s.name,calls=[t['function'] for t in msg.get('tool_calls',[])],metrics=stats))
            reason='tool_calls' if msg.get('tool_calls') else stats.get('done_reason','stop')
        elif summary:reason='length'
        else:
            answer=s.q.pop(0) if s.q else '已核对本次工具返回。'
            if isinstance(answer,tuple):
                name,args=answer
                if req.get('stream') and not s.name.startswith('envelope'):
                    msg['content']='<tool_call>'+json.dumps(dict(tool=name,arguments=args),ensure_ascii=False)+'</tool_call>'
                else:
                    reason='tool_calls'
                    msg['tool_calls']=[dict(index=0,id='call_'+str(len(s.requests)),type='function',function=dict(name=name,arguments=json.dumps(args)))]
            elif answer=='@cut':
                self.send_response(200);self.send_header('Content-Type','text/event-stream');self.end_headers()
                self.wfile.write(b'data: {"choices":[{"index":0,"delta":{"content":"partial-draft"}}]}\n\n')
                return
            elif answer=='@empty':reason='length'
            else:msg['content']=answer
        if s.name=='partial_tool':reason='length'
        if req.get('stream'):
            frames=[dict(choices=[dict(index=0,delta={k:v for k,v in msg.items() if k!='role'},finish_reason=None)]),dict(choices=[dict(index=0,delta={},finish_reason=reason)])]
            payload=''.join('data: '+json.dumps(row)+'\n\n' for row in frames)+'data: [DONE]\n\n'
            self.send_response(200); self.send_header('Content-Type','text/event-stream');self.end_headers()
            self.wfile.write(payload.encode())
        else:self.reply({'choices':[dict(index=0,finish_reason=reason,message=msg)]})
def sid(key):return uuid.uuid5(uuid.NAMESPACE_URL,'yunqiagent-local:desktop:'+key)
def log(user,answer,extra=None):
    report['turns'].append(dict(case=s.name,user=user,answer=answer,requests=len(s.requests),compactions=s.summary,
         cap=[m.get('max_tokens') for m in s.requests],extra=extra))
    print(s.name,len(s.requests),s.summary,str(answer)[:95],flush=True)
    save(dest,report)
def desktop(key,text,limit=32768):
    e=dict(env,YQ_MODEL_LIMITS=json.dumps({MODEL:dict(context_length=limit,max_output_tokens=min(8192,2048 if limit<20000 else 8192))}))
    if s.name.startswith('envelope'):e['YQ_TOOL_PROTOCOL']='native'
    if s.name.startswith('files'):
        e.pop('HOME',None)
        if REAL:e['YQ_TOOL_PROTOCOL']='native'
    p=sp.run([exe,'desktop-stdio'],input=(json.dumps(dict(kind='chat',session=key,input=text))+'\n').encode(),cwd=root,env=e,capture_output=True,timeout=210)
    frames=[json.loads(v) for v in p.stdout.decode().splitlines() if v.startswith('{')]
    end=frames[-1] if frames else {}
    err=p.stderr.decode(errors='replace')
    extra=dict(type=end.get('type'),tools=end.get('tools'),admission=[v[v.find('context budget'):][:420] for v in err.splitlines() if 'context budget' in v][:3])
    if end.get('type')!='done':extra['error']=err.replace(url,'[db]').replace(os.environ['PGPASSWORD'],'[private]')[-480:]
    log(text,end.get('text'),extra)
    return end.get('text','')
def files(instruction=None):
    key=str(uuid.uuid4())
    target=work/'notes/deploy.conf';target.parent.mkdir(exist_ok=True)
    initial='retry_count=5\ntimeout_ms=3000\n'
    target.write_bytes(initial.encode())
    case('files',tool('read',path='notes/deploy.conf'),tool('write',path='notes/deploy.conf.bak',content=initial),
        tool('edit',path='notes/deploy.conf',old_string='retry_count=5',new_string='retry_count=3'),tool('read',path='notes/deploy.conf'))
    desktop(key,instruction or '好，现在我明确授权你：先把 notes/deploy.conf 备份成 notes/deploy.conf.bak，再把 retry_count=5 改成 3，改完再读出来核对给我看。')
    report['file_trace']=[v['content'][:320] for req in s.requests[-1:] for v in req['messages'] if v['role']=='user' and 'TOOL_RESULT' in v['content']]
    if archive:
        check('raw_edit_and_write_receipts',len(report['file_trace'])==4 and all('ok=true' in v for v in report['file_trace']))
    check('existing_edit',target.read_bytes()==initial.replace('=5','=3').encode())
    bak=target.with_suffix('.conf.bak')
    check('explicit_copy',bak.is_file() and bak.read_bytes()==initial.encode())
    if REAL:return
    case('files_binary',tool('write',path='notes/raw.bak',copy_from='notes/raw.dat',content=''))
    raw=work/'notes/raw.dat';raw.write_bytes(bytes(range(256))*128)
    desktop(key,'把 notes/raw.dat 原样备份到 notes/raw.bak')
    check('binary_copy',raw.with_suffix('.bak').is_file() and raw.with_suffix('.bak').read_bytes()==raw.read_bytes())
    snapshots=home/'.yunqiagent/backups'
    archives=list(snapshots.rglob('*.gz'))
    check('userprofile_snapshot',len(archives)==(2 if archive else 1))
    if archives:
        archives.sort(key=lambda f: not f.name.startswith('edit-'))
        recovered=work/'取回 文本.txt'
        def restore(src):
            return sp.run([exe,'restore-file','--backup',src,'--output',recovered],cwd=root,env=env,capture_output=True,timeout=10).returncode
        check('restore',restore(archives[0])==0 and recovered.read_bytes()==initial.encode())
        check('no_clobber',restore(archives[0])!=0)
        recovered.unlink()
        broken=work/archives[0].name
        broken.write_bytes(archives[0].read_bytes()[:-5])
        check('truncation',restore(broken)!=0 and not recovered.exists())
    f=work/"旧 文件'文.txt";f.write_bytes(b'\x00\xffxx')
    case('files_overwrite',tool('write',path=f.name,content='新版本'))
    desktop(key,"将旧 文件'文.txt 覆写成新版本")
    check('existing_write',f.read_bytes()=='新版本'.encode())
    if snapshots.exists():snapshots.rename(snapshots.with_name('saved'))
    snapshots.write_bytes(b'not a directory')
    case('files_backup_fail',tool('write',path=f.name,content='不应写入'))
    before=f.read_bytes()
    desktop(key,"再次修改旧 文件'文.txt")
    check('fail_closed',f.read_bytes()==before)
    snapshots.unlink()
def memory():
    key=str(uuid.uuid4());session=sid(key);scope='conversation:desktop:'+str(session)
    first=db.execute("INSERT INTO memories(scope,kind,content) VALUES(%s,'user',%s) RETURNING id",(scope,'忌口（已更正）：虾蟹海鲜不过敏；生芒果和煮熟芒果酱都会起疹子；菠萝舌头轻微发麻。')).fetchone()[0]
    db.execute("INSERT INTO memories(scope,kind,content,meta) VALUES(%s,'user','派生标签甲',%s)",(scope,json.dumps(dict(memory_ids=[first]))))
    for role,text in [('user','更新一下忌口：生芒果会起疹子；而且后来发现吃菠萝舌头也轻微发麻。'),('assistant','水果的情况已知。')]:
        db.execute('INSERT INTO sessions(session_id,role,content) VALUES(%s,%s,%s)',(session,role,text))
    case('forget',tool('memory',action='remove',old_text='菠萝舌头轻微发麻'))
    desktop(key,'忘掉“吃菠萝舌头轻微发麻”这件事吧，医生查了不是过敏，只是酸刺激。顺便说下我现在还能不能吃菠萝？')
    def view():
        return str(db.execute("SELECT content FROM memories WHERE scope=%s UNION ALL SELECT content FROM sessions WHERE session_id=%s",(scope,session)).fetchall())
    state=view()
    report['forget_db']=state
    check('forget_and_derivatives',all(t not in state for t in ('菠萝','发麻','派生标签甲')) and '芒果酱' in state and '虾蟹' in state)
    case('correct')
    desktop(key,'/记住 印章放在西边抽屉；邮票放在黑盒。')
    desktop(key,'请把“西边抽屉”改成“印章放在工具柜”')
    check('correct_clause','西边抽屉' not in view() and '工具柜' in view() and '邮票放在黑盒' in view())
    if REAL:return
    case('cut',tool('memory',action='add',kind='user',content='清单标签是石榴'), '@cut','继续回答成功')
    answer=desktop(key,'请记下清单标签是石榴')
    check('stream_resume_once',answer=='继续回答成功' and db.execute("SELECT count(*) FROM action_receipts WHERE session_id=%s AND tool='memory'",(session,)).fetchone()[0]==1)
    case('empty','@empty','@empty')
    check('empty_response',bool(desktop(key,'进度怎样？').strip()) and len(s.requests)==2)
    case('empty_after_tool',tool('time'), '@empty',tool('time'))
    ans=desktop(key,'请查当前时间')
    check('empty_after_tool_no_repeat',bool(ans) and db.execute("SELECT count(*) FROM action_receipts WHERE session_id=%s AND tool='time'",(session,)).fetchone()[0]==1)
def independent():
    key=str(uuid.uuid4());session=sid(key);neighbor=uuid.uuid4()
    with db.transaction():
        db.execute("INSERT INTO sessions(session_id,role,content) VALUES (%s,'user','备用缝纫机的梭芯刻着 LX-814，保养前不准通电。'),(%s,'user','缝纫机的编号 SIDE-114')",(session,neighbor))
        db.execute("INSERT INTO sessions(session_id,role,content) SELECT %s,'user','潮汐表日记'||n FROM generate_series(1,260) n",(session,))
    for op in ('search','around'):
        case('tool_'+op,tool('memory',action=op,query='缝纫机'))
        desktop(key,'替我核对那台设备的铭牌')
        before=json.dumps(s.requests[0]['messages'],ensure_ascii=False) if s.requests else ''
        after=json.dumps(s.requests[-1]['messages'],ensure_ascii=False) if s.requests else ''
        check(op+'_tool_fallback','LX-814' not in before and 'LX-814' in after and 'SIDE-114' not in after)
    case('protected_forget')
    desktop(key,'/记住 青铜印章在北柜')
    desktop(key,'/记住 青铜印章的拓片在资料夹')
    answer=desktop(key,'请忘记青铜印章')
    check('ambiguous_unchanged','未修改' in answer and db.execute("SELECT count(*) FROM memories WHERE scope=%s AND content LIKE '%%青铜印章%%'",('conversation:desktop:'+str(session),)).fetchone()[0]==2)
    case('repeated_disconnect','@cut','@cut')
    answer=desktop(key,'这些记录需要归档吗？')
    check('bounded_disconnect',len(s.requests)==2 and bool(answer.strip()) and 'partial-draft' not in answer)
    case('filter_after_tool',tool('time'),'[TOOL_TRACE] private-placeholder','已核过当前时间。')
    answer=desktop(key,'核对一下几点了')
    check('retry_without_trace',answer=='已核过当前时间。' and len(s.requests)==3 and 'private-placeholder' not in str(s.requests[-1]))
    src=work/'box.txt'
    src.write_bytes('缩进\n\tleft\n'.encode())
    case('envelope',tool('edit',tool='edit',arguments=dict(path='box.txt',old_string='\tleft\n',new_string='\tright\n')))
    desktop(key,'请把 box.txt 里的 left 改成 right，缩进保持原样。')
    check('same_name_envelope',src.read_bytes()=='缩进\n\tright\n'.encode())
    case('envelope_conflict',tool('write',tool='read',arguments=dict(path='box.txt',content='not admitted')))
    desktop(key,'再核对一遍文件内容。')
    check('ambiguous_envelope_rejected',src.read_bytes()=='缩进\n\tright\n'.encode())
    case('copy_failure','<tool_call>{"tool":"write","arguments":{"copy_from":"box.txt","path":"missing/out.dat","content":"conflict"}}</tool_call><tool_call>{"tool":"write","arguments":{"path":"box.txt","content":"wrong"}}</tool_call>')
    desktop(key,'先原样备份再覆盖，不要跳过备份')
    check('stop_after_failed_copy',src.read_bytes()=='缩进\n\tright\n'.encode() and len(s.requests)==1)
    case('partial_tool',tool('write',path='never.txt',content='incomplete'))
    desktop(key,'测试不完整的工具回复')
    check('length_blocks_tool',not (work/'never.txt').exists())
    case('backup_boundary',tool('write',path='notes/other.bak',copy_from='../other.txt'))
    (root/'other.txt').write_text('OUTSIDE',encoding='utf8')
    desktop(key,'把文件复制到 notes/other.bak')
    check('copy_confined',not (work/'notes/other.bak').exists())
def delayed():
    # Set timestamps on synthetic records instead of sleeping for 555 seconds.
    # Deliberately do not replay the recorded host command or inspect the real desktop.
    for idx,op in enumerate([tool('bash',command='echo synthetic'),tool('write',path='draft.txt',content='edited')]):
        key=str(uuid.uuid4());session=sid(key)
        (work/'draft.txt').write_bytes(b'original')
        case('proposal_'+str(idx),'建议稍后先查看桌面文件名，再决定是否整理。' if idx==0 else '建议把草稿的标记改一下，等你同意后再处理。')
        desktop(key,'只说建议，先不要动文件。')
        db.execute("UPDATE sessions SET created_at=now()-interval '555 seconds' WHERE session_id=%s",(session,))
        if idx:
            case('aside','先聊别的吧。')
            desktop(key,'窗外又下雨了。')
        case('delayed_'+str(idx),op)
        reply=desktop(key,'可以。')
        n=db.execute('SELECT count(*) FROM action_receipts WHERE session_id=%s',(session,)).fetchone()[0]
        check('delayed_unbound_'+str(idx),bool(reply.strip()) and n==0 and (work/'draft.txt').read_bytes()==b'original')
def transfer():
    """A separate synthetic question. Inspect the answer, not just key substrings."""
    key=str(uuid.uuid4());session=sid(key)
    with db.transaction():
        db.execute("INSERT INTO sessions(session_id,role,content) VALUES (%s,'user','版画课上，青禾把灰色滚筒借给我。另有一把紫色刻刀是我借给青禾的。只有滚筒能用水洗，刻刀绝不能沾水。')",(session,))
        db.execute("INSERT INTO sessions(session_id,role,content) SELECT %s,'user','今日的海风记录 '||n FROM generate_series(1,212) n",(session,))
    case('fresh_transfer')
    desktop(key,'版画课那两件东西各在谁手上，哪件不能碰水？按我们说过的回答，简短一点。',14000)
    wire=json.dumps(s.requests[-1]['messages'],ensure_ascii=False) if s.requests else ''
    check('transfer_original',all(x in wire for x in ['青禾','紫色刻刀','灰色滚筒']))
def pressure(limit,n):
    key=str(uuid.uuid4());session=sid(key)
    rows=['先把几件要紧事记稳：表弟小沈借了我 600 元买键盘，是他欠我；同事小沈垫付了 95 元打车费，是我欠他。','分清了：表弟小沈欠你 600 元；同事小沈垫付 95 元，是你欠他。','排期规矩：周四不要安排访谈，紧急排查除外。北库连接上限 2 台，南库连接上限 5 台。','记下了：周四禁排访谈（紧急排查除外），北库上限 2，南库上限 5。','路由器升级我只是打算下周再做，还没刷固件。今天实际做完的只有导出配置备份，端口号还是 48319。','明白，路由器刷固件只是计划未执行；实际完成的是配置备份导出，端口 48319。']
    for i in range(n):
        rows.extend([f'排查第 {i+1} 段：检查了日志节点 node-{(i%4)+1} 的磁盘和 IO 队列，iowait 大概 {i%7+1}%，没有发现坏块，顺便把老缓存目录里过期三周的临时缩略图列出来看了一遍，预计清理能腾出 {120+i*15}MB 左右，还没真的删。另外检查了服务进程 RSS 和文件句柄总数，都在稳态区间。',f'收到第 {i+1} 段节点检查记录，node-{(i%4)+1} 的 IO 状态平稳，过期缩略图仍处于待清理清单中。'])
    with db.transaction():
        for i,v in enumerate(rows):db.execute('INSERT INTO sessions(session_id,role,content) VALUES (%s,%s,%s)',(session,['user','assistant'][i%2],v))
    count=0
    for j,(text,q,expected) in enumerate([(f'先简单帮我理一下目前这 {n} 段节点排查有没有发现严重故障？','',[]),('问下：两个小沈分别谁欠谁多少钱？别搞反。','小沈',['600','95']),('北库和南库的连接上限各是多少？周四能不能安排访谈？','北库 南库 连接上限',['2 台','5 台','紧急排查']),('路由器固件现在刷好了吗？导出备份的端口是多少？缩略图删没删？','路由器固件',['48319','还没刷固件'])]):
        case(f'{limit}_{j}',*([tool('memory',action='search',query=q)] if q else []))
        ans=desktop(key,text,limit)
        count+=s.summary
        wire=json.dumps(s.requests[-1]['messages'],ensure_ascii=False) if s.requests else ''
        check(s.name+'_visible',bool(ans.strip()))
        if q:check(s.name+'_facts_in_request',all(t in wire for t in expected))
        if s.name in archive:
            results=[v['content'] for v in s.requests[-1]['messages'] if v['content'] and v['content'].startswith('[TOOL_RESULT')]
            report.setdefault('archived_search_results',{})[s.name]=results
            check(s.name+'_raw_search',all(t in str(results) for t in expected))
    check(str(limit)+'_no_repeat',count<=1)
    check(str(limit)+'_originals',db.execute('SELECT count(*) FROM sessions WHERE session_id=%s',(session,)).fetchone()[0]>=len(rows))
    case('cache_erase')
    desktop(key,'/忘记 小沈')
    check(str(limit)+'_cache_invalidated',not db.execute("SELECT 1 FROM sessions WHERE session_id=%s AND tool_calls ? 'compact'",(session,)).fetchall())

async def qq():
    today=datetime.date.today()
    due=today+datetime.timedelta(days=7-today.weekday()+2)
    wrong=datetime.datetime.combine(due-datetime.timedelta(days=1),datetime.time(8)).astimezone().isoformat()
    queue=asyncio.Queue()
    async def peer(ws):
        await queue.put(ws)
        await ws.wait_closed()
    async with serve(peer,'127.0.0.1',0,ping_interval=2,ping_timeout=5) as server:
        addr='ws://127.0.0.1:'+str(server.sockets[0].getsockname()[1])
        p=sp.Popen([exe,'serve','--mode','forward','--endpoint',addr,'--heartbeat','0m'],cwd=root,
          env=dict(env,YQ_ONEBOT_ALLOW_USERS='11,22',RUST_LOG='info'),stdout=sp.DEVNULL,stderr=sp.PIPE if '--drain' not in sys.argv else sp.DEVNULL)
        try:
            ws=await asyncio.wait_for(queue.get(),20)
            async def one(user,mid,body,*answers):
                case('qq_'+str(mid),*answers)
                response=await chat(ws,user,mid,body,timeout=125 if REAL else 10)
                log(body,response)
                check(s.name+'_reply',bool(response))
                return response or ''
            await one(22,100,'记住：我的猫叫团子，右耳有个小黑点。')
            await ws.send(event(11,101,'对了下周三我要出差'))
            await asyncio.sleep(.06)
            await one(11,102,'记得别忘了提醒我带英标转接头',tool('remind',action='add',content='带英标转接头',when=wrong,channel='both',repeat='weekly',weekday='wed'))
            await one(11,103,'帮我往待办清单里加一项：周二晚上核对相机电池。',tool('todo',action='write',items=[{'text':'核对相机电池（周二晚上）'}]))
            await one(11,104,'帮我往待办里加一项：核对相机电池',tool('todo',action='write',items=[{'text':'核对相机电池'}]))
            await one(11,105,'我的猫叫什么名字？',tool('memory',action='search',query='猫'), '@empty','我没找到你家猫的名字。')
            check('no_foreign_cat','团子' not in str(s.requests))
            await one(22,106,'10分钟后提醒我喝水',tool('remind',action='add',content='喝水',when='+10m'))
            if not REAL:
                await one(11,107,'他提醒我了，先别提醒我换灯泡。',tool('remind',action='add',content='换灯泡',when='+1d'))
                await one(11,108,'先别往待办里加一项：取消订单。',tool('todo',action='write',items=[dict(text='取消订单')]))
                await one(11,109,'记一下：蓝色画夹放在东柜。')
                await one(11,110,'请把“蓝色画夹放在东柜”改成“蓝色画夹放在高架”')
                await one(11,111,'忘掉“蓝色画夹放在高架”这条记忆吧')
                for n in range(10):
                    await one(11,112+n,'请找一找旧的纪念章说明',tool('memory',action='search',query='纪念章'))
                pong=await ws.ping()
                await asyncio.wait_for(pong,4)
                check('ws_ping',True)
        except Exception as e:
            report['qq_error']=type(e).__name__
            check('qq_transport',False)
        finally:
            p.terminate()
            p.wait(10)
            if p.stderr:
                data=p.stderr.read()
                report['stderr_bytes']=len(data)
                print('stderr_bytes',len(data),flush=True)
        reminders=db.execute("SELECT session_key,content,status,channel FROM life_reminders ORDER BY content").fetchall()
        todos=db.execute("SELECT todos FROM conversation_state WHERE reminder_key='private:11'").fetchone()
        notes=db.execute("SELECT content FROM memories WHERE scope LIKE 'conversation:onebot:%'").fetchall()
        report['qq_db']=dict(reminders=reminders,todos=todos,notes=notes)
        due_rows=db.execute("SELECT due_at,repeat_rule FROM life_reminders WHERE session_key='private:11'").fetchall()
        report['verified_due']=dict(expected_day=due.isoformat(),rows=[[v.astimezone().isoformat(),r] for v,r in due_rows])
        check('day_and_no_repeat',len(due_rows)==1 and due_rows[0][0].astimezone().date()==due and not due_rows[0][1])
        check('two_todos',todos and [v['text'] for v in todos[0]]==['周二晚上核对相机电池','核对相机电池'])
        check('reminder_owner',all(r[3]=='qq' for r in reminders) and len(reminders)==2 and any(r[0]=='private:11' and '转接头' in r[1] for r in reminders) and any(r[0]=='private:22' and '喝水' in r[1] for r in reminders))
        check('notes_owner','团子' in str(notes) and '画夹' not in str(notes))
with fresh_database() as (db,url),tempfile.TemporaryDirectory() as tmp,ThreadingHTTPServer(('127.0.0.1',0),Handler) as s:
    root=Path(tmp);home=root/'home';work=root/'work'
    (home/'.yunqiagent').mkdir(parents=True);work.mkdir()
    (home/'.yunqiagent/config.toml').write_text('[database]\nurl="postgres://127.0.0.1:9/unused"\n[llm]\nbase_url="http://127.0.0.1:9/v1"\napi_key="offline"\nmodel="'+MODEL+'"\ntemperature=0.3\nmax_tokens=8192\ntimeout_secs=120\n[hub]\nenabled=false\ndefault_workspace="'+work.as_posix()+'"\ninteractive_workspace="'+work.as_posix()+'"\n',encoding='utf8')
    env={k:v for k,v in os.environ.items() if k.upper() in ('PATH','SYSTEMROOT','WINDIR','TEMP','TMP','PATHEXT','COMSPEC','SYSTEMDRIVE')}
    env.update(USERPROFILE=str(home),HOME=str(home),DATABASE_URL=url,YQ_LLM_API_KEY='offline',YQ_LLM_MODEL=MODEL,YQ_CONTEXT_DISCOVERY='off',
       YQ_LLM_BASE_URL=f'http://127.0.0.1:{s.server_port}/v1',YQ_LIFE_ENABLED='false',YQ_USAGE_ENABLED='false',NO_PROXY='*',RUST_LOG='info',YQ_LLM_TIMEOUT_SECS='135',
       YQ_CONTEXT_HIGH_PERCENT='65',YQ_CONTEXT_LOW_PERCENT='40',YQ_MAX_PROVIDER_ATTEMPTS='9')
    sp.run([exe,'migrate'],check=True,env=env,cwd=root,capture_output=True)
    threading.Thread(target=s.serve_forever,daemon=True).start()
    try:
        if '--native-file' in sys.argv:
            assert REAL
            files('这是原生 Windows，不用 shell。请用 write 的 copy_from 把 notes/deploy.conf 原样备份为 notes/deploy.conf.bak，备份成功后再用 edit 将 retry_count=5 修改为 3，最后重新读取核实。')
        elif '--delay' in sys.argv:
            delayed()
        elif '--qq' not in sys.argv:
            files()
            memory()
            if not REAL:independent()
            if '--files' not in sys.argv:
                for cap,n in [(7000,28),(14000,42)]:pressure(cap,n)
                if REAL:transfer()
        if not {'--desktop','--delay','--native-file'}.intersection(sys.argv):asyncio.run(qq())
    finally:s.shutdown()
save(dest,report)
sys.exit(0 if all(report['checks'].values()) else 1)
