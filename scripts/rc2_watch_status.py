"""Read-only snapshot for the final RC2 run. Never starts a task and never modifies an observation."""
from pathlib import Path
import sys
from rc2_verify_observation import verify
def main():
    home=Path(__file__).resolve().parent
    if len(sys.argv)>1:home=Path(sys.argv[1]).resolve()
    if home.name=="scripts":home=home.parents[1]/"delivery"
    binary=home/"Windows-x64"
    live=home.parent/"evidence"
    saved=home/"证据"/"记录"
    for key,folder,exe in [("两小时空闲","sealed-idle","local/yunqiagent-lab.exe"),
                           ("两小时故障恢复","sealed-fault-c","yunqiagent.exe"),
                           ("二十四小时驻留","sealed-residence-c","yunqiagent.exe")]:
        active=(live/folder/"status.json").exists()
        path=(live if active else saved)/folder
        if not (path/"status.json").exists():
            print(key,"尚未找到状态文件。");continue
        d=verify(path,binary/exe if (binary/exe).exists() else None)
        if d["revision"]!="a747dbbddd65ace3211e030cc11f9882b87a5997":
            raise SystemExit("发现其他版本，不混合显示。")
        status={"completed":"已完成","observing":"观察中","failed":"失败","starting":"启动中","stopped":"已中断"}.get(d["status"],d["status"])
        if active and d["status"]=="observing" and d["age_since_update_s"]>120:status="更新中断，请核对"
        print("\n"+key+"　"+status+("（工作区）" if active else "（静态快照）"))
        print("已测",int(d.get("elapsed_seconds") or 0),"秒 /",d["planned_seconds"],"秒，最近写入",d["updated"])
        print("程序校验",d.get("hash_matches","未附程序"),"失败",d["failures"],"采样缺口",d["gaps"],"生成请求",d.get("generation_requests"),"已恢复",d["recoveries"])
        print("应用与 PG 合计 RSS P95",d.get("rss_p95_mib"),"MiB，空闲单核 CPU",d.get("idle_cpu_single_core_pct"),"%")
        if d.get("growth_pct") is not None:print("首末小时 RSS 中位数差",d["growth_pct"],"%")
        if d["status"]=="completed":print("完成及阈值复核",d["qualified"],"退出码",d.get("exit"))
        if d["status"]!="completed":print("未计通过。")
    print("\n合成观察不能代替手机显示、真实主动联系和七日使用。")
if __name__=="__main__":main()
