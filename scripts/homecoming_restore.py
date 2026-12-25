"""Destructive operations apply only to random databases created by this script."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
from urllib.parse import urlsplit
from uuid import uuid4

old, new = (str(Path(p).resolve(strict=True)) for p in sys.argv[1:3])
url = urlsplit(os.environ["YQ_TEST_DATABASE_URL"])
if url.hostname != "127.0.0.1" or os.environ.get("HC_DISPOSABLE")!="yes":
    raise SystemExit("Only permitted for a disposable local PostgreSQL cluster")
env = dict(os.environ,PGHOST=url.hostname,PGUSER=url.username,PGPASSWORD=url.password,
           PGPORT=str(url.port or 5432),PGCLIENTENCODING="UTF8")
created=[]


def database():
    name="hc_restore_"+uuid4().hex
    sp.run(["createdb",name],env=env,check=True)
    created.append(name)
    return name


def migrate(exe,db):
    cmd_env=dict(env,DATABASE_URL=url._replace(path="/"+db).geturl())
    sp.run([exe,"migrate"],env=cmd_env,cwd=env["HOME"],check=True,stdout=sp.DEVNULL,stderr=sp.DEVNULL)


def sql(db,command):
    return sp.check_output(["psql","-X","-At","-v","ON_ERROR_STOP=1","-d",db],env=env,
                           input=command.encode()).decode().strip()


def dump(db,file):
    sp.run(["pg_dump","-Fc","-f",str(file),db],check=True,env=env)


def restore(file):
    db=database()
    sp.run(["pg_restore","--exit-on-error","-d",db,str(file)],check=True,env=env)
    return db


def snapshot(db,extra=False):
    tables=["memories","sessions","life_reminders"]
    if extra:
        tables+=["conversation_state","companion_consent","companion_contacts"]
        if sql(db,"SELECT to_regclass('context_edges') IS NOT NULL")=="t":
            tables+=["context_images","context_links","context_edges","context_versions"]
    projection=" UNION ALL ".join(f"SELECT '{table}',row_to_json(r)::text FROM {table} r" for table in tables)
    return hashlib.sha256(sql(db,projection+" ORDER BY 1,2").encode()).hexdigest()


with tempfile.TemporaryDirectory() as temp:
    env["HOME"]=temp
    base=Path(temp)
    profile=base/".yunqiagent"/"persona.toml"
    profile.parent.mkdir()
    profile.write_text('address = "测试员"\n',encoding="utf-8")
    shutil.copy2(profile,base/"persona.save")
    try:
        db=database()
        migrate(old,db)
        key=uuid4()
        sql(db,f"""
        INSERT INTO memories(kind,scope,content) VALUES('user','conversation:feishu:{key}','松木书架');
        INSERT INTO sessions(session_id,role,content) VALUES('{key}','user','讨论收纳'),('{key}','assistant','已记下');
        INSERT INTO life_reminders(channel,session_key,content,due_at,repeat_rule)
        VALUES('qq','feishu:oc_1','复核',now()+interval '2 hours','weekly:4'),
        ('local',NULL,'备忘',now()+interval '3 hours','daily');""")
        before=snapshot(db)
        dump(db,base/"before.dump")
        migrate(new,db)
        migrate(new,db)
        assert before==snapshot(db)
        sql(db,f"""INSERT INTO conversation_state(session_id,channel,todos) VALUES
        ('{key}','feishu','[{{"text":"上漆","status":"done"}},{{"text":"打孔","status":"pending"}}]');
        INSERT INTO companion_consent(session_id,enabled) VALUES ('{key}',false);
        INSERT INTO companion_contacts(local_day,event_id,session_id,outcome) VALUES(current_date,gen_random_uuid(),'{key}','review');""")
        if sql(db,"SELECT to_regclass('context_edges') IS NOT NULL")=="t":
            sql(db,f"""INSERT INTO context_images(session_id,note) VALUES ('{key}','仅说明的测试资料');
                INSERT INTO context_links(code,owner,owner_channel,kind) VALUES(gen_random_uuid(),'{key}','feishu','记忆');
                INSERT INTO context_edges(session_id,source_id,subject,predicate,object,state,observed)
                  SELECT session_id,id,'收纳','讨论','收纳','发生',created_at FROM sessions WHERE role='user';
                INSERT INTO memories(kind,scope,content) VALUES('user','conversation:feishu:{key}','测试搬运记录');""")
        after=snapshot(db,True)
        dump(db,base/"after.dump")
        resumed=restore(base/"after.dump")
        migrate(new,resumed)
        assert after==snapshot(resumed,True)
        rollback=restore(base/"before.dump")
        migrate(old,rollback)
        assert before==snapshot(rollback)
        profile.write_text('address = "modified"\n',encoding="utf-8")
        shutil.copy2(base/"persona.save",profile)
        assert profile.read_bytes()==(base/"persona.save").read_bytes()
        print(json.dumps(dict(before=int(sql(rollback,"select max(version) from _sqlx_migrations")),
            after=int(sql(resumed,"select max(version) from _sqlx_migrations")),upgrade=True,
            restore=True,rollback=True,persona_file=True,before_digest=before,after_digest=after)))
    finally:
        for name in created:
            sp.run(["dropdb","--force",name],env=env,check=True)
