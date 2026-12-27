-- 031_apex_cognitive_evolution.sql —— YunqiAgent v4.0 Apex 认知、记忆图谱、关系动力学与自进化底座
--
-- 纯加法迁移（不 DROP、不 TRUNCATE、不对分区表 memories 做 DDL，完全幂等）：
--   1. memory_bitemporal_facts：双时态事实账本（valid_from/valid_until × recorded_at/invalidated_at）
--      支持历史时点回溯、非破坏性事实更替与来源可追溯（Provenance）；
--   2. memory_graph_entities / memory_graph_edges：HippoRAG-2 实体-记忆二分图 + A-MEM Zettelkasten
--      动态语义关联边（supports / extends / supersedes / contradicts / causal / temporal_next / mentions）；
--   3. memory_access_log：ACT-R 基础激活方程 B_i = ln(Σ t_k^{-d}) 与间隔重巩固历史；
--   4. companion_tom_state：计算心智理论（ToM）轨迹与社会渗透四维关系状态（breadth/depth/trust/shared_history）；
--   5. companion_autobiography：跨模型迭代的终身自传章节、共同里程碑与独立内心反思；
--   6. procedural_playbook：ACE（Agentic Context Engineering）增量演进策略库与 SkillBank（防上下文坍塌）；
--   7. sleep_compute_runs：统一睡眠期计算（Sleep-Time Compute）四阶段执行审计记录。

-- ── 1. 双时态事实账本 ───────────────────────────────────────────
CREATE TABLE IF NOT EXISTS memory_bitemporal_facts (
    id              BIGSERIAL PRIMARY KEY,
    scope           TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    memory_id       BIGINT,
    entity          TEXT NOT NULL CHECK (char_length(entity) BETWEEN 1 AND 120),
    relation        TEXT NOT NULL CHECK (char_length(relation) BETWEEN 1 AND 80),
    value           TEXT NOT NULL CHECK (char_length(value) BETWEEN 1 AND 400),
    polarity        BOOLEAN NOT NULL DEFAULT true,
    epistemic_state TEXT NOT NULL DEFAULT 'confirmed'
        CHECK (epistemic_state IN ('confirmed', 'inferred', 'hypothetical', 'superseded', 'retracted')),
    confidence      REAL NOT NULL DEFAULT 0.85 CHECK (confidence >= 0.0 AND confidence <= 1.0),
    valid_from      TIMESTAMPTZ NOT NULL DEFAULT now(),
    valid_until     TIMESTAMPTZ,
    recorded_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    invalidated_at  TIMESTAMPTZ,
    superseded_by   BIGINT REFERENCES memory_bitemporal_facts(id),
    source_quote    TEXT NOT NULL DEFAULT '' CHECK (char_length(source_quote) <= 500),
    source_kind     TEXT NOT NULL DEFAULT 'auto_chat' CHECK (char_length(source_kind) BETWEEN 1 AND 40)
);
CREATE INDEX IF NOT EXISTS memory_bitemporal_active_idx
    ON memory_bitemporal_facts (scope, lower(entity), lower(relation), valid_from DESC)
    WHERE invalidated_at IS NULL AND valid_until IS NULL;
CREATE INDEX IF NOT EXISTS memory_bitemporal_valid_range_idx
    ON memory_bitemporal_facts (scope, valid_from DESC, valid_until);

-- ── 2. 联想记忆图谱（实体节点 + 有向加权边） ─────────────────────
CREATE TABLE IF NOT EXISTS memory_graph_entities (
    id              BIGSERIAL PRIMARY KEY,
    scope           TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    canonical_name  TEXT NOT NULL CHECK (char_length(canonical_name) BETWEEN 1 AND 120),
    entity_kind     TEXT NOT NULL DEFAULT 'concept'
        CHECK (entity_kind IN ('person', 'project', 'tool', 'place', 'event', 'preference', 'concept')),
    aliases         JSONB NOT NULL DEFAULT '[]'::jsonb,
    salience        REAL NOT NULL DEFAULT 0.5 CHECK (salience >= 0.0 AND salience <= 1.0),
    mention_count   INTEGER NOT NULL DEFAULT 1 CHECK (mention_count >= 0),
    first_seen_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS memory_graph_entities_unique_idx
    ON memory_graph_entities (COALESCE(scope, ''), lower(canonical_name));

CREATE TABLE IF NOT EXISTS memory_graph_edges (
    id              BIGSERIAL PRIMARY KEY,
    scope           TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    src_kind        TEXT NOT NULL CHECK (src_kind IN ('memory', 'entity')),
    src_id          BIGINT NOT NULL,
    dst_kind        TEXT NOT NULL CHECK (dst_kind IN ('memory', 'entity')),
    dst_id          BIGINT NOT NULL,
    edge_kind       TEXT NOT NULL
        CHECK (edge_kind IN ('mentions', 'co_occurs', 'supports', 'extends', 'supersedes', 'contradicts', 'causal', 'temporal_next')),
    weight          REAL NOT NULL DEFAULT 1.0 CHECK (weight >= 0.0 AND weight <= 10.0),
    rationale       TEXT NOT NULL DEFAULT '' CHECK (char_length(rationale) <= 300),
    valid_from      TIMESTAMPTZ NOT NULL DEFAULT now(),
    valid_until     TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS memory_graph_edges_src_idx
    ON memory_graph_edges (scope, src_kind, src_id, edge_kind);
CREATE INDEX IF NOT EXISTS memory_graph_edges_dst_idx
    ON memory_graph_edges (scope, dst_kind, dst_id, edge_kind);

-- ── 3. ACT-R 认知激活访问日志 ───────────────────────────────────
CREATE TABLE IF NOT EXISTS memory_access_log (
    id                  BIGSERIAL PRIMARY KEY,
    memory_id           BIGINT NOT NULL,
    scope               TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    accessed_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    emotional_salience  REAL NOT NULL DEFAULT 0.0 CHECK (emotional_salience >= 0.0 AND emotional_salience <= 1.0),
    context_tag         TEXT NOT NULL DEFAULT '' CHECK (char_length(context_tag) <= 80)
);
CREATE INDEX IF NOT EXISTS memory_access_log_mem_idx
    ON memory_access_log (memory_id, accessed_at DESC);

-- ── 4. 伴侣心智理论与社会渗透四维关系状态 ───────────────────────
CREATE TABLE IF NOT EXISTS companion_tom_state (
    scope                   TEXT PRIMARY KEY CHECK (char_length(scope) BETWEEN 1 AND 200),
    spt_stage               TEXT NOT NULL DEFAULT 'orientation'
        CHECK (spt_stage IN ('orientation', 'exploratory', 'affective', 'stable_intimacy', 'lifelong_confidant')),
    breadth_score           REAL NOT NULL DEFAULT 0.10 CHECK (breadth_score >= 0.0 AND breadth_score <= 1.0),
    depth_score             REAL NOT NULL DEFAULT 0.10 CHECK (depth_score >= 0.0 AND depth_score <= 1.0),
    trust_calibration       REAL NOT NULL DEFAULT 0.50 CHECK (trust_calibration >= 0.0 AND trust_calibration <= 1.0),
    shared_history_weight   REAL NOT NULL DEFAULT 0.0 CHECK (shared_history_weight >= 0.0),
    life_domains            JSONB NOT NULL DEFAULT '[]'::jsonb,
    emotional_momentum      REAL NOT NULL DEFAULT 0.0 CHECK (emotional_momentum >= -1.0 AND emotional_momentum <= 1.0),
    stress_accumulator      REAL NOT NULL DEFAULT 0.0 CHECK (stress_accumulator >= 0.0 AND stress_accumulator <= 1.0),
    boundary_cooldown_until TIMESTAMPTZ,
    active_boundaries       JSONB NOT NULL DEFAULT '[]'::jsonb,
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ── 5. 终身自传章节与独立内心反思 ───────────────────────────────
CREATE TABLE IF NOT EXISTS companion_autobiography (
    id                  UUID PRIMARY KEY,
    scope               TEXT NOT NULL CHECK (char_length(scope) BETWEEN 1 AND 200),
    entry_kind          TEXT NOT NULL
        CHECK (entry_kind IN ('chapter', 'milestone', 'reflection', 'curiosity')),
    title               TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 120),
    narrative           TEXT NOT NULL CHECK (char_length(narrative) BETWEEN 1 AND 1200),
    emotional_salience  REAL NOT NULL DEFAULT 0.6 CHECK (emotional_salience >= 0.0 AND emotional_salience <= 1.0),
    tags                JSONB NOT NULL DEFAULT '[]'::jsonb,
    surfaced_count      INTEGER NOT NULL DEFAULT 0 CHECK (surfaced_count >= 0),
    last_surfaced_at    TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS companion_autobiography_scope_idx
    ON companion_autobiography (scope, entry_kind, emotional_salience DESC, created_at DESC);

-- ── 6. ACE 自进化程序性策略库（Procedural Playbook / SkillBank） ─
CREATE TABLE IF NOT EXISTS procedural_playbook (
    id                  UUID PRIMARY KEY,
    scope               TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    domain              TEXT NOT NULL CHECK (char_length(domain) BETWEEN 1 AND 48),
    category            TEXT NOT NULL
        CHECK (category IN ('strategy', 'pitfall', 'verification', 'user_workflow')),
    trigger_keywords    JSONB NOT NULL DEFAULT '[]'::jsonb,
    content             TEXT NOT NULL CHECK (char_length(content) BETWEEN 4 AND 600),
    helpful_count       INTEGER NOT NULL DEFAULT 0 CHECK (helpful_count >= 0),
    harmful_count       INTEGER NOT NULL DEFAULT 0 CHECK (harmful_count >= 0),
    verified_runs       INTEGER NOT NULL DEFAULT 0 CHECK (verified_runs >= 0),
    status              TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'quarantined', 'deprecated')),
    source_trajectory   TEXT NOT NULL DEFAULT '' CHECK (char_length(source_trajectory) <= 120),
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at        TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS procedural_playbook_active_idx
    ON procedural_playbook (scope, status, domain, updated_at DESC)
    WHERE status = 'active';

-- ── 7. 统一睡眠期计算（Sleep-Time Compute）执行记录 ─────────────
CREATE TABLE IF NOT EXISTS sleep_compute_runs (
    id                      UUID PRIMARY KEY,
    scope                   TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    started_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at             TIMESTAMPTZ,
    memories_consolidated   INTEGER NOT NULL DEFAULT 0,
    graph_edges_created     INTEGER NOT NULL DEFAULT 0,
    facts_superseded        INTEGER NOT NULL DEFAULT 0,
    playbook_deltas_applied INTEGER NOT NULL DEFAULT 0,
    reflections_synthesized INTEGER NOT NULL DEFAULT 0,
    proactive_cues_prepared INTEGER NOT NULL DEFAULT 0,
    regression_gate_passed  BOOLEAN NOT NULL DEFAULT true,
    summary                 TEXT NOT NULL DEFAULT '' CHECK (char_length(summary) <= 1200)
);
CREATE INDEX IF NOT EXISTS sleep_compute_runs_recent_idx
    ON sleep_compute_runs (started_at DESC);
