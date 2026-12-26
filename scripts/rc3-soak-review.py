"""Audit the completed or live rc3-soak directory without modifying it."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
from math import ceil
from pathlib import Path
from statistics import mean, median


def review(root, binary):
    status = json.loads((root / "status.json").read_text(encoding="utf8"))
    report = {k: status.get(k) for k in ("status", "duration", "observing_since", "updated",
              "elapsed_seconds", "samples", "turns", "gaps", "max_clock_skew_s", "connect_errors",
              "binary_sha256", "script_sha256", "host_mib", "requested_cores", "memory_readback")}
    age = (datetime.now(timezone.utc) - datetime.fromisoformat(status["updated"])).total_seconds()
    limit = max(180, status["interval"] * 4) if report["status"] != "starting" else 600
    report.update(update_age_seconds=round(age), stale=report["status"] in ("starting", "observing") and age > limit,
                  hash_matches=hashlib.sha256(binary.read_bytes()).hexdigest() == status["binary_sha256"],
                  completed_24h_without_gaps=False)
    if not report["samples"]:
        return report
    with (root / "samples.jsonl").open(encoding="utf8") as f:
        rows = [json.loads(next(f)) for _ in range(report["samples"])]
    times = [r["elapsed_s"] for r in rows]
    gaps = [b - a for a, b in zip(times, times[1:])]
    report["max_gap_s"] = round(max(gaps, default=0), 3)
    report["peak_combined_mib"] = round(max(r["app"]["rss_mib"] + r["pg"]["rss_mib"] for r in rows), 3)
    idle = [r["cpu_one_core_pct"] for r in rows if r["latency_ms"] is None and r["elapsed_s"] < status["duration"]]
    report["idle_cpu_pct"] = round(mean(idle), 3) if idle else None
    lats = sorted(r["latency_ms"] for r in rows if r["latency_ms"] is not None)
    report["latency_p95_ms"] = lats[ceil(.95 * len(lats)) - 1] if lats else None
    report["model_connections"] = rows[-1]["model_connections"]
    report["model_requests"] = rows[-1]["model_requests"]
    report["model_probes"] = rows[-1].get("model_probes")
    report["model_discovery"] = status.get("model_discovery")
    report["first_40_turns"] = next(
        ({key: row.get(key) for key in ("model_requests", "model_probes", "model_connections")}
         for row in rows if row["turns"] == 40), None)
    report["range_min_max"] = {}
    for group in ("app", "pg", "driver"):
        for key in ("rss_mib", "private_mib", "handles", "threads"):
            values = [r[group][key] for r in rows if r[group][key] is not None]
            if values:
                report["range_min_max"][group + "_" + key] = [min(values), max(values)]
    for key in ("system_tcp", "system_time_wait", "system_local_ports", "test_time_wait", "app_tcp",
                "driver_tcp", "pg_established", "app_log_bytes", "pg_log_bytes", "pg_disk_bytes"):
        values = [r[key] for r in rows if key in r]
        if values:
            report["range_min_max"][key] = [min(values), max(values)]
    if times[-1] >= 7200:
        for key in ("private_mib", "rss_mib", "threads", "handles"):
            if rows[0]["app"][key] is not None:
                report["first_last_hour_app_" + key] = [
                    median(r["app"][key] for r in rows if r["elapsed_s"] < 3600),
                    median(r["app"][key] for r in rows if r["elapsed_s"] >= times[-1] - 3600)]
    wall = (datetime.fromisoformat(status["updated"]) - datetime.fromisoformat(status["observing_since"])).total_seconds()
    report["completed_24h_without_gaps"] = bool(
        report["status"] == "completed" and report["hash_matches"] and report["memory_readback"]
        and report["gaps"] == 0 and report["max_clock_skew_s"] <= 5 and report["connect_errors"] == 0
        and min(times[-1], wall) >= status["duration"] >= 86400 and times[0] < status["interval"]
        and report["turns"] == len(lats) == rows[-1]["turns"] and report["turns"] >= status["duration"] // status["period"] - 1
        and report["model_requests"] >= report["turns"] and all(0 < d <= status["interval"] * 2.5 for d in gaps)
        and not any(r.get("tcp_unavailable") for r in rows))
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    result = review(args.directory, args.binary)
    print(json.dumps(result, indent=2))
    pending = result["status"] in ("starting", "observing") and not result["stale"] and result["hash_matches"]
    raise SystemExit(0 if result["completed_24h_without_gaps"] else (2 if pending else 1))
