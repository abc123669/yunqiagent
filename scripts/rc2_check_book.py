"""Audit a completed anonymous booklet against raw synthetic transport output. No ratings or positions are printed."""
import json,sys,hashlib
from pathlib import Path
def check(folder):
    base=Path(folder)
    read=lambda rel:json.loads((base/rel).read_text(encoding="utf8"))
    book,key,run=read("blind/anonymous.json"),read("answer-key/map.json"),read("raw.json")
    assert len(book["groups"])==len(run["cases"])==len(run["rows"])==20
    assert set(key["RC2"])==set(map(str,range(1,21)))
    assert book["book"]==key["book"] and key["revisions"]==run["revisions"]
    assert set(key["RC2"].values())=={"left","right"}
    assert run["controls"]["clock"]
    checked=quiet=0
    for i,g in enumerate(book["groups"]):
        assert g["history"]==run["cases"][i]["history"] and g["title"]==run["cases"][i]["title"]
        assert len(g["left"])==len(g["right"])==len(run["cases"][i]["turns"])
        for col in ["left","right"]:
            tag="RC2" if key["RC2"][str(i+1)]==col else "RC1"
            for true,blind in zip(run["rows"][i][tag],g[col],strict=True):
                assert true["offset_ms"]==blind["offset_ms"]
                for actor,field in [("我","inputs"),("小云","sent")]:
                    assert [(m["ms"],m["text"]) for m in true[field] if m.get("ack",True)]==[(m["ms"],m["text"]) for m in blind["events"] if m["speaker"]==actor]
                events=blind["events"]
                assert all(m["ms"]>=0 for m in events) and [m["ms"] for m in events]==sorted(m["ms"] for m in events)
                silent=not any(v["ack"] for v in true["sent"])
                assert any(m["speaker"]=="记录" for m in events)==silent
                quiet+=int(silent)
                checked+=len(events)
    for file in (base/"blind").iterdir():
        s=file.read_text(encoding="utf8")
        assert all(k not in s for k in ("RC1","RC2_","cli_fixture","oc_book","[SYSTEM]","[PERSONA]","[TOOL_TRACE]","provider_id","answer-key",*run["revisions"].values()))
    page=(base/"blind/打开盲评.html").read_text(encoding="utf8")
    embedded=page.split('<script id="book" type="application/json">',1)[1].split("</script>",1)[0]
    assert json.loads(embedded)==book
    return dict(book=key["book"],pairs=20,verified_events=checked,no_bubble_turns=quiet,human_scores=None,
        html_sha256=hashlib.sha256((base/"blind/打开盲评.html").read_bytes()).hexdigest())
if __name__=="__main__":print(json.dumps(check(sys.argv[1]),indent=2))
