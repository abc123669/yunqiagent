#!/usr/bin/env python3
"""Measure a fresh CLI process + migration check + query, not just SQL.

Only the three known inputs go through the conversational entry point. Extra
rows are synthetic index pressure, inserted directly in a disposable database.
"""
import argparse
import json
import math
from pathlib import Path
import statistics
import time

from continuity_replay import fixture


def decoys(run, count):
    # Deliberately hot index keys: half the rows share the target's leading
    # bigram, half share one episodic term. Neither is sufficient evidence.
    run.sql(f"""
        WITH seeded AS (
            INSERT INTO sessions (session_id,role,companion_origin,content)
              SELECT gen_random_uuid(),'user','desktop',
                 CASE WHEN i % 2 = 0 THEN '海崖档案'||i||'采用素纸'
                      ELSE '我第一次走过礼堂，座位编号'||i END
              FROM generate_series(1,{count}) i
            RETURNING *
        ), events AS (
            INSERT INTO companion_events(turn_no,noticed_at,origin,source_id,source_hash,
                                          char_start,char_count,topic,facet,lane,state,terms)
              SELECT nextval('companion_turn_order'),created_at,'desktop',id,
                     md5(session_id::text||':'||content),1,char_length(content),
                     CASE WHEN content LIKE '海崖%' THEN split_part(content,'采用',1) ELSE '' END,'',
                     CASE WHEN content LIKE '海崖%' THEN 'choice' ELSE 'episode' END,
                     CASE WHEN content LIKE '海崖%' THEN 'decided' ELSE 'recalled' END,
                     CASE WHEN content LIKE '海崖%' THEN ARRAY[]::text[]
                          ELSE ARRAY['走过','过礼','礼堂','座位','位编','编号'] END
              FROM seeded
            RETURNING *
        )
        INSERT INTO companion_heads(topic,lane,facet,turn_no,cues)
          SELECT topic,lane,facet,turn_no,ARRAY[left(topic,2)] FROM events WHERE lane='choice';
        VACUUM ANALYZE sessions;
        VACUUM ANALYZE companion_events;
        VACUUM ANALYZE companion_heads;
    """)


def benchmark(run, repeats):
    probes = [
        ("common prefix", "海崖画册怎么定的？", "云母纸"),
        ("rare prefix", "鹤影堂选哪种装帧？", "穿线装"),
        ("shared episodic term", "还记得我第一次去海崖礼堂带了什么吗？", "松纹书签"),
        ("near miss", "还记得我第一次走进山谷礼堂吗？", None),
    ]
    durations = {name: [] for name, *_ in probes}
    for _ in range(repeats):
        for name, query, answer in probes:
            start = time.perf_counter_ns()
            matches = json.loads(run.command("continuity","recall",query))
            durations[name].append(round((time.perf_counter_ns()-start)/1e6,2))
            if answer is None:
                assert not matches, (name, matches)
            else:
                assert len(matches)==1 and answer in matches[0]["quote"], (name, matches)
    result = {}
    for name, ms in durations.items():
        result[name] = dict(correct=len(ms), p50_ms=round(statistics.median(ms),2),
                            p95_ms=sorted(ms)[math.ceil(.95*len(ms))-1], samples_ms=ms)
    return result


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary",type=Path,default=Path("target/debug/yunqiagent"))
    p.add_argument("--output",type=Path,required=True)
    p.add_argument("--noise",type=int,default=100_000)
    p.add_argument("--repeats",type=int,default=20)
    args=p.parse_args()
    assert 2 <= args.noise <= 1_000_000 and 1 <= args.repeats <= 100
    with fixture(args.binary) as run:
        run.chat("海崖画册选用云母纸。")
        run.chat("关于鹤影堂，我决定用穿线装。")
        run.chat("我第一次去海崖礼堂，带了一张松纹书签。")
        assert run.sql("SELECT count(*) FROM companion_events;") == "3"
        requests = len(run.server.captured)
        small = benchmark(run,args.repeats)
        decoys(run,args.noise)
        n = int(run.sql("SELECT count(*) FROM companion_sources;"))
        assert n == args.noise+3
        large = benchmark(run,args.repeats)
        assert len(run.server.captured)==requests
        report=dict(scope="New process, migration check, and query; local synthetic PostgreSQL, warm caches",
                    metric="exactly one correct quote or no rows on near miss; no inference",
                    decoys_inserted_by_sql=args.noise, valid_sources=n, queries_per_case=args.repeats,
                    model_calls_during_reads=0, before_load=small, after_load=large)
        args.output.write_text(json.dumps(report,ensure_ascii=False,indent=2)+"\n",encoding="utf-8")
        for key in small:
            print(key,"p50/p95 ms",small[key]["p50_ms"],small[key]["p95_ms"],
                  "->",large[key]["p50_ms"],large[key]["p95_ms"])


if __name__=="__main__":
    main()
