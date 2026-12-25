"""RC1 (034) -> candidate -> fresh restore and rollback to a separate original snapshot.
Only operates on disposable local PostgreSQL databases created by the test.
"""
import os,sys,hashlib,json,uuid,shutil,tempfile,contextlib,subprocess as sp
from pathlib import Path
from rc2_lab import fresh_database,save,sid
import psycopg
from psycopg import sql
from urllib.parse import urlsplit

def digest(db,extended=False):
    tables=["memories","sessions","life_reminders","conversation_state","companion_consent","companion_contacts","feishu_inbox"]
    if extended:tables+=["conversation_epochs","companion_watches","companion_threads","companion_peers","world_facts",
                         "world_fact_history","memory_revisions"]
    result={}
    for table in tables:
        expression="to_jsonb(t)-'session_id'" if table=="feishu_inbox" and not extended else "to_jsonb(t)"
        rows=db.execute(sql.SQL(f"SELECT ({expression})::text FROM {{}} t ORDER BY 1").format(sql.Identifier(table))).fetchall()
        result[table]=[len(rows),hashlib.sha256(json.dumps(rows,ensure_ascii=False).encode()).hexdigest()]
    return result

def run(old,new,dst):
    old,new=[Path(f).resolve(strict=True) for f in [old,new]]
    data=dict(binary_sha256=[hashlib.sha256(p.read_bytes()).hexdigest() for p in [old,new]],checks={})
    def check(key,value):
        data["checks"][key]=bool(value)
        save(dst,data)
        print(key,bool(value),flush=True)
        if not value:raise AssertionError(key)
    with tempfile.TemporaryDirectory() as td,contextlib.ExitStack() as stack:
        home=Path(td)
        profile=home/".yunqiagent"/"persona.toml"
        profile.parent.mkdir()
        profile.write_text('address = "访客"\nname = "小云"\n',encoding="utf8")
        shutil.copy2(profile,home/"save.toml")
        def fresh():return stack.enter_context(fresh_database())
        def command(argv,url):
            env={k:v for k,v in os.environ.items() if k in ("PATH","SystemRoot","WINDIR","SYSTEMROOT","TMP","TEMP","SystemDrive","SYSTEMDRIVE","COMSPEC","PGUSER","PGHOST","PGPORT","PGPASSWORD","PGCLIENTENCODING")}
            env.update(HOME=td,USERPROFILE=td,DATABASE_URL=url)
            sp.run(list(map(str,argv)),cwd=home,env=env,check=True,stdin=sp.DEVNULL,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
        def version(c):return c.execute("select max(version) from _sqlx_migrations where success").fetchone()[0]
        def checksums(c):
            return c.execute("select version,encode(checksum,'hex') from _sqlx_migrations where version<=34 order by version").fetchall()
        def backup(url,name):command(["pg_dump","--no-owner","--no-privileges","-Fc","-f",home/name,urlsplit(url).path[1:]],url)
        def restore(name):
            c,u=fresh()
            command(["pg_restore","--no-owner","--exit-on-error","--no-privileges","-d",urlsplit(u).path[1:],home/name],u)
            return c,u
        empty,base=fresh()
        command([new,"migrate"],base)
        check("fresh_036",version(empty)==36)
        db,url=fresh()
        command([old,"migrate"],url)
        check("old_034",version(db)==34)
        original_sql=checksums(db)
        who=sid("oc_amber")
        addr="conversation:feishu:"+str(who)
        db.execute("insert into sessions(session_id,role,content) values(%s,'user','纸盒怎么做？'),(%s,'assistant','先折两角。')",(who,who))
        db.execute("insert into memories(kind,scope,content) values('user',%s,'细线装订')",(addr,))
        db.execute("insert into conversation_state(session_id,channel,revision,todos) values(%s,'feishu',9,%s::jsonb)",(who,json.dumps([dict(text="送样",status="pending")])))
        db.execute("insert into life_reminders(channel,session_key,content,due_at,repeat_rule,status) values('qq','feishu:oc_amber','带样本',now()+interval '1 day','weekly:3','pending'),('qq','feishu:oc_navy','带笔',now(),null,'review')")
        db.execute("insert into feishu_inbox(app_id,message_id,payload,outcome) values('fixture','m1',null,'accepted'),('fixture','m2',null,'processing'),('fixture','m3','{}','queued')")
        db.execute("insert into companion_consent(session_id,enabled) values(%s,false)",(who,))
        db.execute("insert into companion_contacts(local_day,event_id,session_id,outcome) values(current_date,gen_random_uuid(),%s,'review')",(who,))
        before=digest(db)
        data["original_fingerprints"]=before
        backup(url,"before.dump")
        command([new,"migrate"],url);command([new,"migrate"],url)
        check("upgrade_twice",version(db)==36 and before==digest(db))
        check("unchanged_history",original_sql==checksums(db)==checksums(empty))
        db.execute("insert into companion_peers(session_id,app_id,sender,private,chat_id) values(%s,'fixture','ou_amber',true,'oc_amber')",(who,))
        watch=db.execute("insert into companion_watches(session_id,subject,predicate,topic,unit,min_change) values(%s,'book','ping','排版延迟','ms',40) returning id",(who,)).fetchone()[0]
        db.execute("insert into companion_threads(watch_id,source_id,baseline,ready,status) select %s,id,1,2,'withdrawn' from sessions where session_id=%s and role='user'",(watch,who))
        db.execute("insert into conversation_epochs(scope,epoch) values(%s,2)",(addr,))
        after=digest(db,True)
        data["upgraded_fingerprints"]=after
        backup(url,"after.dump")
        rebuilt,rebuilt_url=restore("after.dump")
        command([new,"migrate"],rebuilt_url)
        check("restore_current",after==digest(rebuilt,True) and version(rebuilt)==36)
        try:rebuilt.execute("insert into memories(kind,scope,content) values('user',%s,'未标明来源的旧记录')",(addr,))
        except psycopg.Error as e:check("fence_after_restore",e.sqlstate=="40001")
        else:check("fence_after_restore",False)
        rollback,rollback_url=restore("before.dump")
        command([old,"migrate"],rollback_url)
        check("isolated_rollback",version(rollback)==34 and before==digest(rollback))
        check("new_db_untouched",digest(db,True)==after)
        profile.write_text('address = "new"\n',encoding="utf8")
        shutil.copy2(home/"save.toml",profile)
        check("persona_file_roundtrip",profile.read_bytes()==(home/"save.toml").read_bytes())
if __name__=="__main__":run(*sys.argv[1:])
