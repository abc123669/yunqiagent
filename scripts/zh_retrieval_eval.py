#!/usr/bin/env python3
# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
"""GAP-16 中文检索召回质量对照评测脚本（关键词 vs 混合向量 RRF + pg_trgm/zhparser 实测）。

用法：
  # 离线自检（CI / 自动化守门使用，零 DB、零网络，耗时 < 0.2s）
  python3 scripts/zh_retrieval_eval.py --self-test

  # 隔离 PostgreSQL 16 + pgvector 真库实测（含 pg_trgm 探针、热窗口、冷窗口与可选本地 Ollama 嵌入对照）
  python3 scripts/zh_retrieval_eval.py \
      --mode live-pg \
      --database-url "postgres://yq_test:...@127.0.0.1:55440/yq_eval_zh" \
      --ollama-url "http://127.0.0.1:11434" \
      --ollama-model "nomic-embed-text" \
      --cold-padding 600 \
      --output-json /tmp/zh_eval.json
"""

from __future__ import annotations

import argparse
import json
import math
import os
import subprocess
import sys
import urllib.parse
from pathlib import Path
from typing import Any


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def recall_at_k(ranked_ids: list[int], relevant_ids: list[int], k: int) -> float:
    if not relevant_ids or k <= 0:
        return 0.0
    rel = set(relevant_ids)
    hits = len({doc_id for doc_id in ranked_ids[:k] if doc_id in rel})
    return hits / len(rel)


def mrr_at_k(ranked_ids: list[int], relevant_ids: list[int], k: int) -> float:
    rel = set(relevant_ids)
    for idx, doc_id in enumerate(ranked_ids[:k]):
        if doc_id in rel:
            return 1.0 / (idx + 1)
    return 0.0


def ndcg_at_k(ranked_ids: list[int], relevant_ids: list[int], k: int) -> float:
    if not relevant_ids or k <= 0:
        return 0.0
    rel = set(relevant_ids)
    seen: set[int] = set()
    dcg = 0.0
    for idx, doc_id in enumerate(ranked_ids[:k]):
        if doc_id in rel and doc_id not in seen:
            seen.add(doc_id)
            dcg += 1.0 / math.log2(idx + 2)
    ideal = min(len(rel), k)
    idcg = sum(1.0 / math.log2(idx + 2) for idx in range(ideal))
    return 0.0 if idcg <= 0.0 else dcg / idcg


def is_cjk(ch: str) -> bool:
    cp = ord(ch)
    return (
        0x3040 <= cp <= 0x30FF
        or 0x3400 <= cp <= 0x4DBF
        or 0x4E00 <= cp <= 0x9FFF
        or 0xF900 <= cp <= 0xFAFF
        or 0x20000 <= cp <= 0x2A6DF
    )


def cjk_bigrams(text: str) -> list[str]:
    """与 crates/yq-memory/src/search.rs::bigrams 一致的纯函数切词。"""
    out: list[str] = []
    ascii_buf: list[str] = []
    cjk_buf: list[str] = []

    def flush_cjk() -> None:
        if len(cjk_buf) == 1:
            out.append(cjk_buf[0])
        else:
            for i in range(len(cjk_buf) - 1):
                out.append(cjk_buf[i] + cjk_buf[i + 1])
        cjk_buf.clear()

    def flush_ascii() -> None:
        if ascii_buf:
            out.append("".join(ascii_buf))
            ascii_buf.clear()

    for ch in text:
        if is_cjk(ch):
            flush_ascii()
            cjk_buf.append(ch)
        elif ch.isascii() and ch.isalnum():
            flush_cjk()
            ascii_buf.append(ch.lower())
        else:
            flush_cjk()
            flush_ascii()
    flush_cjk()
    flush_ascii()
    return out


def pg_simple_tokens(text: str) -> set[str]:
    out: set[str] = set()
    buf: list[str] = []
    for ch in text:
        if ch.isalnum():
            buf.append(ch.lower())
        elif buf:
            out.add("".join(buf))
            buf.clear()
    if buf:
        out.add("".join(buf))
    return out


def rrf_fuse(
    vector_ranks: list[tuple[int, int]],
    fts_ranks: list[tuple[int, int]],
    recency_ranks: list[tuple[int, int]],
    sub_ranks: list[tuple[int, int]],
    k: float = 60.0,
) -> list[int]:
    table: dict[int, list[int | None]] = {}
    for route_idx, items in enumerate((vector_ranks, fts_ranks, recency_ranks, sub_ranks)):
        for doc_id, rank in items:
            slot = table.setdefault(doc_id, [None, None, None, None])
            slot[route_idx] = rank
    weights = (1.0, 1.0, 0.5, 1.0)
    scored: list[tuple[int, float]] = []
    for doc_id, ranks in table.items():
        # 与 Searcher::search 一致：至少命中向量/全文/子串之一，纯时间路不进结果
        if ranks[0] is None and ranks[1] is None and ranks[3] is None:
            continue
        score = sum(w / (k + r) for w, r in zip(weights, ranks) if r is not None)
        scored.append((doc_id, score))
    scored.sort(key=lambda item: (-item[1], item[0]))
    return [doc_id for doc_id, _ in scored]


def validate_disposable_dsn(dsn: str) -> None:
    parsed = urllib.parse.urlparse(dsn)
    if parsed.hostname not in ("127.0.0.1", "localhost", "::1"):
        raise ValueError("安全拦截：仅允许连接本地回环隔离测试库（127.0.0.1/localhost）")
    db_name = parsed.path.lstrip("/")
    if not (
        db_name.startswith("yq_test")
        or db_name.startswith("yq_perf")
        or db_name.startswith("yq_eval")
        or db_name.startswith("eval_")
    ):
        raise ValueError(f"安全拦截：库名 `{db_name}` 必须以 yq_test/yq_perf/yq_eval/eval_ 开头")


def run_self_test() -> dict[str, Any]:
    # 验证 IR 指标边界与精确值
    assert abs(recall_at_k([10, 20, 30], [20, 40], 3) - 0.5) < 1e-9
    assert abs(mrr_at_k([10, 20, 30], [20], 3) - 0.5) < 1e-9
    assert ndcg_at_k([1, 2], [1], 5) == 1.0

    # 用小型真实中文对照集验证 fts_simple < keyword_bigram < hybrid_rrf 排序关系
    docs = [
        (1, "用户每天早晨固定喝一杯不加糖的冰美式咖啡", {"coffee", "drink"}),
        (2, "昨晚凌晨两点紧急排查线上数据库连接池耗尽事故", {"overtime", "incident"}),
        (3, "橘猫年糕下周三要去宠物医院接种狂犬疫苗", {"cat", "vaccine"}),
        (4, "生产数据库运行在 PostgreSQL 16 与 pgvector 容器", {"pg", "vector"}),
        (5, "父亲有慢性血压偏高，家里做饭需严格控盐少油", {"father", "diet"}),
        (6, "例行心跳巡检：节点负载平稳，无告警", {"heartbeat"}),
    ]
    queries = [
        ("冰美式咖啡", [1], {"coffee", "drink"}),
        ("PostgreSQL pgvector 容器", [4], {"pg", "vector"}),
        ("昨晚通宵修故障太累了", [2], {"overtime", "incident"}),
        ("家里的主子什么时候打预防针", [3], {"cat", "vaccine"}),
        ("老爸高血压吃饭有什么忌口", [5], {"father", "diet"}),
    ]
    recency_ranks = [(doc_id, idx + 1) for idx, (doc_id, _, _) in enumerate(docs)]

    def eval_all(mode: str) -> dict[str, float]:
        r1s, r3s, r5s, mrrs, ndcgs = [], [], [], [], []
        for q_text, rel, q_tags in queries:
            q_simple = pg_simple_tokens(q_text)
            fts_ids = [
                doc_id
                for doc_id, content, _ in docs
                if q_simple and q_simple.issubset(pg_simple_tokens(content))
            ]
            fts_ranks = [(d, i + 1) for i, d in enumerate(fts_ids)]

            qb = set(cjk_bigrams(q_text))
            sub_scored: list[tuple[int, float]] = []
            for doc_id, content, _ in docs:
                cb = set(cjk_bigrams(content))
                hits = len(qb & cb)
                if hits > 0:
                    sub_scored.append((doc_id, hits / max(1, len(qb))))
            sub_scored.sort(key=lambda x: (-x[1], x[0]))
            sub_ranks = [(d, i + 1) for i, (d, _) in enumerate(sub_scored)]

            vec_scored: list[tuple[int, float]] = []
            for doc_id, _, d_tags in docs:
                inter = len(q_tags & d_tags)
                if inter > 0:
                    vec_scored.append((doc_id, inter / len(q_tags | d_tags)))
            vec_scored.sort(key=lambda x: (-x[1], x[0]))
            vec_ranks = [(d, i + 1) for i, (d, _) in enumerate(vec_scored)]

            if mode == "fts_simple":
                ranked = fts_ids
            elif mode == "keyword_bigram":
                ranked = rrf_fuse([], fts_ranks, recency_ranks, sub_ranks)
            elif mode == "vector_only":
                ranked = [d for d, _ in vec_ranks]
            else:
                ranked = rrf_fuse(vec_ranks, fts_ranks, recency_ranks, sub_ranks)

            r1s.append(recall_at_k(ranked, rel, 1))
            r3s.append(recall_at_k(ranked, rel, 3))
            r5s.append(recall_at_k(ranked, rel, 5))
            mrrs.append(mrr_at_k(ranked, rel, 5))
            ndcgs.append(ndcg_at_k(ranked, rel, 5))

        n = len(queries)
        return {
            "recall_at_1": round(sum(r1s) / n, 4),
            "recall_at_3": round(sum(r3s) / n, 4),
            "recall_at_5": round(sum(r5s) / n, 4),
            "mrr_at_5": round(sum(mrrs) / n, 4),
            "ndcg_at_5": round(sum(ndcgs) / n, 4),
        }

    strategies = {
        name: eval_all(name)
        for name in ("fts_simple", "keyword_bigram", "vector_only", "hybrid_rrf")
    }
    assert strategies["hybrid_rrf"]["recall_at_5"] > strategies["keyword_bigram"]["recall_at_5"]
    assert strategies["keyword_bigram"]["recall_at_5"] > strategies["fts_simple"]["recall_at_5"]

    return {
        "mode": "self_test",
        "dataset": {"docs": len(docs), "queries": len(queries)},
        "strategies": strategies,
    }


def run_live_pg(
    dsn: str,
    cold_padding: int,
    ollama_url: str | None,
    ollama_model: str | None,
    release: bool,
) -> dict[str, Any]:
    validate_disposable_dsn(dsn)
    cmd = [
        "cargo",
        "run",
        "--locked",
        "-p",
        "yq-memory",
        "--example",
        "zh_retrieval_eval_db",
    ]
    if release:
        cmd.insert(2, "--release")
    cmd.extend(["--", "--cold-padding", str(cold_padding)])
    if ollama_url and ollama_model:
        cmd.extend(["--ollama-url", ollama_url, "--ollama-model", ollama_model])

    env = os.environ.copy()
    env["YQ_TEST_DATABASE_URL"] = dsn
    res = subprocess.run(
        cmd,
        cwd=repo_root(),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return json.loads(res.stdout)


def main() -> int:
    parser = argparse.ArgumentParser(description="GAP-16 中文检索评估脚本")
    parser.add_argument("--self-test", action="store_true", help="离线快速自检")
    parser.add_argument("--mode", choices=["self-test", "live-pg"], default="self-test")
    parser.add_argument("--database-url", type=str, default=None, help="隔离回环 PG 测试库 DSN")
    parser.add_argument("--cold-padding", type=int, default=600, help="冷窗口填充行数")
    parser.add_argument("--ollama-url", type=str, default=None, help="本地 Ollama 地址（可选）")
    parser.add_argument("--ollama-model", type=str, default=None, help="本地 Ollama 嵌入模型名（可选）")
    parser.add_argument("--debug-bench", action="store_true", help="使用 debug 构建运行真库评估")
    parser.add_argument("--output-json", type=Path, default=None, help="写入 JSON 结果路径")
    args = parser.parse_args()

    if args.self_test or args.mode == "self-test":
        out = run_self_test()
    else:
        if not args.database_url:
            raise ValueError("--mode live-pg 需要提供 --database-url")
        out = run_live_pg(
            dsn=args.database_url,
            cold_padding=args.cold_padding,
            ollama_url=args.ollama_url,
            ollama_model=args.ollama_model,
            release=not args.debug_bench,
        )

    if args.output_json:
        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(json.dumps(out, ensure_ascii=False, indent=2), encoding="utf-8")

    print(json.dumps(out, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
