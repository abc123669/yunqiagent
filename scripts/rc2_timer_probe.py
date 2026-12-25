"""Windows timer control for the original RC1 serve-api fixture. No system-wide timer changes.
A short dedicated waitable timer contrasts with Python's normal time.sleep.
"""
import ctypes as ct
from ctypes import wintypes as wt
import sys,time,json,os
from pathlib import Path
from types import SimpleNamespace
import homecoming_loopback as loop
from rc2_lab import fresh_database,save
from rc2_perf import quant

class Clock:
    perf_counter=staticmethod(time.perf_counter)
    def __init__(self):
        k=ct.WinDLL("kernel32",use_last_error=True)
        self.create=k.CreateWaitableTimerExW
        self.create.argtypes=[wt.LPVOID,wt.LPCWSTR,wt.DWORD,wt.DWORD]
        self.create.restype=wt.HANDLE
        self.arm=k.SetWaitableTimer
        self.arm.argtypes=[wt.HANDLE,ct.POINTER(ct.c_longlong),wt.LONG,wt.LPVOID,wt.LPVOID,wt.BOOL]
        self.arm.restype=wt.BOOL
        self.wait=k.WaitForSingleObject
        self.wait.argtypes=[wt.HANDLE,wt.DWORD]
        self.wait.restype=wt.DWORD
        self.close=k.CloseHandle
        self.close.argtypes=[wt.HANDLE]
        self.close.restype=wt.BOOL
        self.timer=self.create(None,None,2,0x00100002)
        if not self.timer:raise ct.WinError(ct.get_last_error())
        self.mode=None
        self.durations=[]
    def sleep(self,n):
        if n!=.012:return time.sleep(n)
        start=time.perf_counter()
        if self.mode=="sleep":time.sleep(n)
        else:
            due=ct.c_longlong(-120000)
            if not self.arm(self.timer,ct.byref(due),0,None,None,False):raise ct.WinError(ct.get_last_error())
            if self.wait(self.timer,1000)!=0:raise RuntimeError("waitable timer missed")
        self.durations.append((time.perf_counter()-start)*1000)

def run(old,out):
    path=Path(out);path.mkdir(parents=True,exist_ok=False)
    original=loop.time
    timer=Clock();loop.time=timer
    runs=[]
    try:
        for b,mode in enumerate(["sleep","high-res","high-res","sleep"],1):
            timer.durations.clear();loop.calls.clear()
            timer.mode=mode
            dst=path/("block-"+str(b)+".json")
            loop.args=SimpleNamespace(binary=Path(old),rounds=100,memory=False,output=dst)
            with fresh_database() as (_,url):
                os.environ["YQ_TEST_DATABASE_URL"]=url;loop.run()
            rows=json.loads(dst.read_text(encoding="utf8"))["rows"]
            assert len(timer.durations)==105 and all(r["calls"]==1 and r["valid"] for r in rows)
            for r,actual in zip(rows,timer.durations[5:],strict=True):
                r.update(actual_ms=round(actual,3),before_ms=round(r["fixture_first_ms"]-actual,3),post_ms=round(r["ms"]-r["fixture_first_ms"],3))
            stages={k:quant(r[k] for r in rows) for k in ["ms","before_ms","actual_ms","post_ms"]}
            runs.append(dict(block=b,mode=mode,target_ms=12,n=len(rows),**stages))
            save(dst,dict(method=mode,rows=rows));save(path/"results.json",runs)
    finally:
        timer.close(timer.timer);loop.time=original
if __name__=="__main__":run(*sys.argv[1:])
