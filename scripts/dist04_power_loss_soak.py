"""DIST-04 真实断电 / 掉电浸泡（Power-Loss Soak）可复现验收脚本。

与 `scripts/dist04_cross_machine_drill.py` 配套，用于多轮真实掉电/硬重启浸泡：
- 每轮验证：
  1. Worker 主机掉电或硬断后进程不再活跃，且工作区在宽限窗后无新增写入；
  2. Master 在租约到期或 `LeaseFenced` 回执后把未取消任务转为 `recovering`；
  3. 对 `replay_capable = false` 的未证明适配器调用 `reconcile-task --confirmed-safe-to-replay`
     必须返回拒绝（`ReplayNotProven`），不自动重排。
- 本地无双机硬件时，可运行 `--self-test` 验证多轮汇总与判定逻辑。
"""

from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import subprocess
import sys
import time
from typing import Any
import uuid

SHANGHAI_TZ = timezone(timedelta(hours=8))


def shanghai_now_iso() -> str:
    return datetime.now(SHANGHAI_TZ).isoformat(timespec="seconds")


def validate_task_id(task_id: str) -> str:
    return str(uuid.UUID(task_id.strip()))


def snapshot_workspace_mtime(workspace: Path) -> dict[str, float]:
    snap: dict[str, float] = {}
    if not workspace.exists():
        return snap
    for p in workspace.rglob("*"):
        if p.is_file():
            try:
                snap[str(p.relative_to(workspace))] = p.stat().st_mtime
            except OSError:
                continue
    return snap


def detect_workspace_writes(before: dict[str, float], after: dict[str, float]) -> list[str]:
    changed: list[str] = []
    for rel, mtime in after.items():
        if rel not in before or mtime > before[rel] + 1e-6:
            changed.append(rel)
    return sorted(changed)


def check_worker_process_gone(
    *,
    worker_check_cmd: str | None = None,
    worker_pid: int | None = None,
) -> bool:
    if worker_check_cmd:
        proc = subprocess.run(worker_check_cmd, shell=True, capture_output=True, text=True)
        return proc.returncode == 0
    if worker_pid is not None:
        if worker_pid <= 0:
            return False
        if os.name == "nt":
            proc = subprocess.run(
                ["tasklist", "/FI", f"PID eq {worker_pid}", "/NH"],
                capture_output=True,
                text=True,
            )
            return proc.returncode == 0 and str(worker_pid) not in proc.stdout
        try:
            os.kill(worker_pid, 0)
            return False
        except ProcessLookupError:
            return True
        except PermissionError:
            return False
    return False


def evaluate_power_loss_round(
    *,
    round_index: int,
    worker_process_gone: bool,
    workspace_writes_stopped: bool,
    master_status: str,
    unproven_replay_rejected: bool,
) -> dict[str, Any]:
    checks = {
        "worker_process_gone": worker_process_gone,
        "workspace_writes_stopped": workspace_writes_stopped,
        "master_recovering": master_status == "recovering",
        "unproven_replay_rejected": unproven_replay_rejected,
    }
    return {
        "round": round_index,
        "passed": all(checks.values()),
        "checks": checks,
        "master_status": master_status,
        "checked_at": shanghai_now_iso(),
    }


def summarize_soak(rounds: list[dict[str, Any]]) -> dict[str, Any]:
    total = len(rounds)
    passed = sum(1 for r in rounds if r.get("passed"))
    return {
        "drill": "dist04_power_loss_soak",
        "total_rounds": total,
        "passed_rounds": passed,
        "passed": total > 0 and passed == total,
        "rounds": rounds,
        "finished_at": shanghai_now_iso(),
    }


def run_self_test() -> int:
    valid_uuid = "12345678-1234-5678-1234-567812345678"
    assert validate_task_id(valid_uuid) == valid_uuid
    try:
        validate_task_id("invalid' OR '1'='1")
        raise AssertionError("非法 task_id 必须抛出 ValueError")
    except ValueError:
        pass

    assert detect_workspace_writes({"a.txt": 100.0}, {"a.txt": 100.0}) == []
    assert detect_workspace_writes({"a.txt": 100.0}, {"a.txt": 101.0, "b.txt": 102.0}) == [
        "a.txt",
        "b.txt",
    ]
    assert not check_worker_process_gone()
    assert not check_worker_process_gone(worker_pid=os.getpid())

    r1 = evaluate_power_loss_round(
        round_index=1,
        worker_process_gone=True,
        workspace_writes_stopped=True,
        master_status="recovering",
        unproven_replay_rejected=True,
    )
    r2 = evaluate_power_loss_round(
        round_index=2,
        worker_process_gone=True,
        workspace_writes_stopped=False,
        master_status="recovering",
        unproven_replay_rejected=True,
    )
    assert r1["passed"]
    assert not r2["passed"]
    summary_ok = summarize_soak([r1])
    summary_fail = summarize_soak([r1, r2])
    assert summary_ok["passed"]
    assert not summary_fail["passed"]
    print(json.dumps({"self_test": "passed", "checked_at": shanghai_now_iso()}, ensure_ascii=False))
    return 0


def query_task_status(master_db: str, task_id: str) -> str:
    safe_task_id = validate_task_id(task_id)
    proc = subprocess.run(
        [
            "psql",
            master_db,
            "-t",
            "-A",
            "-c",
            f"SELECT status FROM distributed_tasks WHERE task_id = '{safe_task_id}';",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def main() -> int:
    parser = argparse.ArgumentParser(description="DIST-04 真实断电 / 掉电浸泡验收脚本")
    parser.add_argument("--self-test", action="store_true", help="运行本机离线自检")
    parser.add_argument("--master-db", help="Master PostgreSQL 连接串")
    parser.add_argument("--task-id", help="本轮在途任务 UUID")
    parser.add_argument("--power-cut-cmd", help="触发物理掉电/智能插座断电的命令")
    parser.add_argument("--reconcile-cmd", help="执行 reconcile-task --confirmed-safe-to-replay 的命令")
    parser.add_argument("--workspace", help="可观测的工作区路径（用于核查断电后停止写入）")
    parser.add_argument("--worker-check-cmd", help="核查 Worker 进程已停止的命令（退出码 0 表示已停止）")
    parser.add_argument("--worker-pid", type=int, help="本地/受控 Worker PID（用于检查进程是否已停止）")
    parser.add_argument("--wait-seconds", type=int, default=90, help="掉电后等待租约到期秒数")
    parser.add_argument("--observe-window-seconds", type=int, default=10, help="宽限后静默观察窗口秒数")
    parser.add_argument("--report-out", help="输出 JSON 验收报告路径")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()

    missing = [
        k
        for k in ("master_db", "task_id", "power_cut_cmd", "reconcile_cmd", "workspace")
        if not getattr(args, k)
    ]
    if missing:
        parser.error(f"实机模式缺少必需参数: {', '.join(missing)}")
    if not args.worker_check_cmd and args.worker_pid is None:
        parser.error("实机模式必须提供 --worker-check-cmd 或 --worker-pid 以核查 Worker 进程是否已停止")

    try:
        task_id = validate_task_id(args.task_id)
    except ValueError:
        parser.error(f"--task-id 必须是合法 UUID: {args.task_id}")

    subprocess.run(args.power_cut_cmd, shell=True, check=True)
    time.sleep(max(1, args.wait_seconds))

    worker_gone = check_worker_process_gone(
        worker_check_cmd=args.worker_check_cmd,
        worker_pid=args.worker_pid,
    )
    ws = Path(args.workspace)
    snap_before = snapshot_workspace_mtime(ws)
    time.sleep(max(1, args.observe_window_seconds))
    snap_after = snapshot_workspace_mtime(ws)
    writes = detect_workspace_writes(snap_before, snap_after)

    status = query_task_status(args.master_db, task_id)
    reconcile = subprocess.run(args.reconcile_cmd, shell=True, capture_output=True, text=True)
    combined = (reconcile.stdout + "\n" + reconcile.stderr).lower()
    replay_rejected = reconcile.returncode != 0 and "replaynotproven" in combined

    round_res = evaluate_power_loss_round(
        round_index=1,
        worker_process_gone=worker_gone,
        workspace_writes_stopped=len(writes) == 0,
        master_status=status,
        unproven_replay_rejected=replay_rejected,
    )
    round_res["writes_after_grace"] = writes
    report = summarize_soak([round_res])
    text = json.dumps(report, ensure_ascii=False, indent=2)
    if args.report_out:
        Path(args.report_out).write_text(text + "\n", encoding="utf-8")
    print(text)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
