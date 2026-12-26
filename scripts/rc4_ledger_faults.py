"""Inject database faults at the two sides of dispatch in new loopback databases."""
import sys
from rc2_lab import Lab, save
from rc2_edges import tool

def run(binary,out):
    results={}
    for when in ("reserve","commit"):
        def stub(q):
            if q["messages"][-1]["role"]=="tool":return "收到"
            return tool("remind",action="add",when="+30m",content="核对纸样")
        with Lab(binary,stub=stub) as lab:
            lab.db.execute("""CREATE FUNCTION reject_effect() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
              IF NEW.role='pending' AND NEW.tool_calls#>>'{effect,state}'=TG_ARGV[0]
                 AND NEW.tool_calls->'effect' IS DISTINCT FROM OLD.tool_calls->'effect'
              THEN RAISE EXCEPTION 'controlled failure at ledger'; END IF;
              RETURN NEW;
            END $$;""")
            step="review" if when=="reserve" else "done"
            lab.db.execute(f"CREATE TRIGGER injected BEFORE UPDATE ON sessions FOR EACH ROW EXECUTE FUNCTION reject_effect('{step}')")
            a=lab.ask("oc_a","半小时后提醒我核对纸样")
            receipts=lab.db.execute("SELECT tool,state,mutating FROM action_receipts ORDER BY id").fetchall()
            count=lab.one("SELECT count(*) FROM life_reminders WHERE content='核对纸样'")
            lab.db.execute("DROP TRIGGER injected ON sessions")
            lab.boot()
            b=lab.ask("oc_a","半小时后提醒我核对纸样")
            total=lab.one("SELECT count(*) FROM life_reminders WHERE content='核对纸样'")
            results[when]=dict(first_count=count,after_retry=total,receipt=receipts,first=a["sent"],second=b["sent"])
            save(out,results)
            print(when,count,total,receipts,flush=True)
            if when=="reserve":
                assert count==0 and total==1 and receipts==[("remind","error",False)]
            else:
                assert count==1 and total==1 and receipts==[("remind","unknown",True)]
if __name__=="__main__":run(*sys.argv[1:])
