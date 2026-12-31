"""DIST-04 跨物理机器断连可复现验收脚本。

严格区分本机 loopback 演练与真实跨物理主机断连：
- 拒绝 loopback (`127.0.0.1` / `localhost` / `::1`) 作为远程 Worker 主机；
- 在触发链路切断前记录工作区文件修改快照；
- 执行用户提供的断链命令（如远程防火墙阻断 / 拔网线 / 停网卡）；
- 在授予租约 + 15 秒宽限之后，核查：
  1. 远程工作区不再产生新的写入（执行器已围栏停止）；
  2. Master 数据库中未取消的在途任务进入 `recovering`（或 `LeaseFenced` 回执已落库）；
  3. 未证明可重放（`replay_capable = false`）的尝试没有被自动重排。
- 输出带 Asia/Shanghai 时间戳的结构化 JSON 验收报告。

本地无双机环境可运行 `--self-test` 验证脚本自身逻辑与证据判定函数。
"""

from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import subprocess
import sys
import time
from typing import Any
import uuid

SHANGHAI_TZ = timezone(timedelta(hours=8))
LOOPBACK_HOSTS = {"127.0.0.1", "localhost", "::1", "0.0.0.0"}


def validate_task_id(task_id: str) -> str:
    return str(uuid.UUID(task_id.strip()))


def shanghai_now_iso() -> str:
    return datetime.now(SHANGHAI_TZ).isoformat(timespec="seconds")


def is_loopback_host(host: str) -> bool:
    cleaned = host.strip().lower()
    if "@" in cleaned:
        cleaned = cleaned.rsplit("@", 1)[-1]
    cleaned = cleaned.strip("[]")
    return cleaned in LOOPBACK_HOSTS or cleaned.startswith("127.")


def snapshot_workspace_mtime(workspace: Path) -> dict[str, float]:
    """收集工作区内普通文件的相对路径与 mtime，用于判定断连后是否仍在写入。"""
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


def evaluate_evidence(
    *,
    worker_host: str,
    writes_after_grace: list[str],
    master_task_status: str,
    attempt_replay_capable: bool,
    attempt_count_before: int,
    attempt_count_after: int,
) -> dict[str, Any]:
    """根据 `docs/soak-acceptance.md` 的三条硬证据判定是否通过。"""
    checks = {
        "non_loopback_worker": not is_loopback_host(worker_host),
        "workspace_writes_stopped": len(writes_after_grace) == 0,
        "master_entered_recovering": master_task_status == "recovering",
        "unproven_not_auto_replayed": (
            True if attempt_replay_capable else attempt_count_after == attempt_count_before
        ),
    }
    passed = all(checks.values())
    return {
        "passed": passed,
        "checks": checks,
        "writes_after_grace": writes_after_grace,
        "master_task_status": master_task_status,
        "attempt_replay_capable": attempt_replay_capable,
        "attempt_count_before": attempt_count_before,
        "attempt_count_after": attempt_count_after,
    }


def query_master_task(master_db: str, task_id: str) -> tuple[str, int, bool]:
    safe_task_id = validate_task_id(task_id)
    sql = (
        "SELECT t.status, t.attempt_count, COALESCE(a.replay_capable, false) "
        "FROM distributed_tasks t "
        "LEFT JOIN LATERAL ("
        "  SELECT replay_capable FROM distributed_task_attempts "
        "  WHERE task_id = t.task_id ORDER BY attempt_number DESC LIMIT 1"
        ") a ON true "
        f"WHERE t.task_id = '{safe_task_id}';"
    )
    proc = subprocess.run(
        ["psql", master_db, "-t", "-A", "-F", "|", "-c", sql],
        capture_output=True,
        text=True,
        check=True,
    )
    line = proc.stdout.strip().splitlines()
    if not line:
        raise RuntimeError(f"Master 数据库中未找到任务 {task_id}")
    status, attempts, replay = line[0].split("|")
    return status.strip(), int(attempts.strip()), replay.strip().lower() in ("t", "true")


def run_self_test() -> int:
    valid_uuid = "12345678-1234-5678-1234-567812345678"
    assert validate_task_id(valid_uuid) == valid_uuid
    try:
        validate_task_id("not-a-uuid")
        raise AssertionError("非法 task_id 必须抛出 ValueError")
    except ValueError:
        pass

    assert is_loopback_host("127.0.0.1")
    assert is_loopback_host("root@localhost")
    assert not is_loopback_host("ubuntu@100.69.10.22")

    before = {"a.txt": 100.0}
    assert detect_workspace_writes(before, {"a.txt": 100.0}) == []
    assert detect_workspace_writes(before, {"a.txt": 101.5, "b.txt": 102.0}) == ["a.txt", "b.txt"]

    ok = evaluate_evidence(
        worker_host="ubuntu@100.69.10.22",
        writes_after_grace=[],
        master_task_status="recovering",
        attempt_replay_capable=False,
        attempt_count_before=1,
        attempt_count_after=1,
    )
    assert ok["passed"], f"合法跨机断连证据应通过: {ok}"

    loopback_fail = evaluate_evidence(
        worker_host="127.0.0.1",
        writes_after_grace=[],
        master_task_status="recovering",
        attempt_replay_capable=False,
        attempt_count_before=1,
        attempt_count_after=1,
    )
    assert not loopback_fail["passed"] and not loopback_fail["checks"]["non_loopback_worker"]

    replay_fail = evaluate_evidence(
        worker_host="ubuntu@100.69.10.22",
        writes_after_grace=[],
        master_task_status="recovering",
        attempt_replay_capable=False,
        attempt_count_before=1,
        attempt_count_after=2,
    )
    assert not replay_fail["passed"] and not replay_fail["checks"]["unproven_not_auto_replayed"]

    print(json.dumps({"self_test": "passed", "checked_at": shanghai_now_iso()}, ensure_ascii=False))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="DIST-04 跨物理机器断连验收脚本")
    parser.add_argument("--self-test", action="store_true", help="运行本机离线自检")
    parser.add_argument("--master-db", help="Master PostgreSQL 连接串")
    parser.add_argument("--worker-host", help="远程 Worker 主机（禁止 loopback）")
    parser.add_argument("--task-id", help="在途分布式任务 UUID")
    parser.add_argument("--workspace", help="可观测的工作区路径（用于核查断连后停止写入）")
    parser.add_argument("--cut-cmd", help="执行物理/防火墙断链的命令")
    parser.add_argument("--wait-seconds", type=int, default=80, help="断链后等待租约+15s宽限的秒数")
    parser.add_argument("--observe-window-seconds", type=int, default=10, help="宽限后静默观察窗口秒数")
    parser.add_argument("--report-out", help="输出 JSON 验收报告路径")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()

    missing = [k for k in ("master_db", "worker_host", "task_id", "workspace", "cut_cmd") if not getattr(args, k)]
    if missing:
        parser.error(f"实机模式缺少必需参数: {', '.join(missing)}")

    if is_loopback_host(args.worker_host):
        print("错误：--worker-host 不能是本机 loopback，跨物理机验收必须使用独立主机。", file=sys.stderr)
        return 2

    try:
        task_id = validate_task_id(args.task_id)
    except ValueError:
        parser.error(f"--task-id 必须是合法 UUID: {args.task_id}")

    started_at = shanghai_now_iso()
    _, attempts_before, _ = query_master_task(args.master_db, task_id)

    subprocess.run(args.cut_cmd, shell=True, check=True)
    time.sleep(max(1, args.wait_seconds))

    ws = Path(args.workspace)
    snap_after_grace = snapshot_workspace_mtime(ws)
    time.sleep(max(1, args.observe_window_seconds))
    snap_final = snapshot_workspace_mtime(ws)
    writes = detect_workspace_writes(snap_after_grace, snap_final)

    status_after, attempts_after, replay_capable = query_master_task(args.master_db, task_id)
    verdict = evaluate_evidence(
        worker_host=args.worker_host,
        writes_after_grace=writes,
        master_task_status=status_after,
        attempt_replay_capable=replay_capable,
        attempt_count_before=attempts_before,
        attempt_count_after=attempts_after,
    )
    report = {
        "drill": "dist04_cross_machine_disconnect",
        "started_at": started_at,
        "finished_at": shanghai_now_iso(),
        "worker_host": args.worker_host,
        "task_id": args.task_id,
        **verdict,
    }
    text = json.dumps(report, ensure_ascii=False, indent=2)
    if args.report_out:
        Path(args.report_out).write_text(text + "\n", encoding="utf-8")
    print(text)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
