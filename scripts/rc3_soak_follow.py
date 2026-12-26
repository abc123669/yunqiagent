"""Audit a live run and write an independent sidecar, including on early exit."""
import importlib.util,json,sys,time
from pathlib import Path

def follow(directory,binary,output):
    spec=importlib.util.spec_from_file_location("reviewer",Path(__file__).with_name("rc3-soak-review.py"))
    module=importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    while True:
        result=module.review(directory,binary)
        tmp=output.with_suffix(".tmp")
        tmp.write_text(json.dumps(result,ensure_ascii=False,indent=2),encoding="utf-8")
        tmp.replace(output)
        if result["status"] not in ("starting","observing") or result["stale"] or not result["hash_matches"]:
            return 0 if result["completed_24h_without_gaps"] else 1
        time.sleep(60)

if __name__=="__main__":
    sys.exit(follow(*(Path(p) for p in sys.argv[1:])))
