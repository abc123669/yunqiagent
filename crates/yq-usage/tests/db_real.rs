// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! db_real.rs —— 真库集成测试（对齐 yq-hub / yq-master 的 `#[ignore]` +
//! `YQ_TEST_DATABASE_URL` 约定）。
//!
//! 验证目标：
//!   · 内嵌迁移器（sqlx migrate!）确实携带 010（版本 10 落库）；
//!   · usage_records / quota_snapshots / pricing 三表 DDL 真跑通过；
//!   · request_id 双投只存一条（部分唯一索引 + ON CONFLICT DO NOTHING）；
//!   · NUMERIC 原始列 Rust 侧解码链路（写 text::numeric → 读 binary numeric）
//!     与聚合查询（结果列全整型）在真库上无 SIGSEGV/无报错；
//!   · 成本合计在 Rust 侧加（SQL 零 numeric 结果列）。
//!
//! 运行（一次性库，绝不指生产 yunqiagent）：
//!   YQ_TEST_DATABASE_URL=postgres://...@127.0.0.1:15432/yq_usage_test \
//!     cargo test -p yq-usage -- --ignored

use chrono::{Duration, Utc};
use yq_usage::usage::{NewQuotaSnapshot, NewUsageRecord};
use yq_usage::{Confidence, CostBasis, QuotaKind, QuotaSource, UsageSource, UsageStore};

async fn store() -> UsageStore {
    let url = std::env::var("YQ_TEST_DATABASE_URL")
        .expect("设置 YQ_TEST_DATABASE_URL 指向一次性 PostgreSQL 库");
    let pool = yq_usage::UsageStore::new(yq_db::connect(&url).await.expect("连接失败"));
    yq_db::run_migrations(pool.pool()).await.expect("迁移失败");
    // 一次性库语义：清 010 三表（保留其他迁移产物）
    for t in ["usage_records", "quota_snapshots", "pricing"] {
        sqlx::query(&format!("TRUNCATE {t} RESTART IDENTITY"))
            .execute(pool.pool())
            .await
            .expect("清空测试表失败");
    }
    pool
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn migration_010_applies_and_dual_insert_collapses() {
    let store = store().await;

    // 010 落库确认
    let versions: Vec<(i64,)> =
        sqlx::query_as("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(store.pool())
            .await
            .unwrap();
    assert!(
        versions.iter().any(|(v,)| *v == 10),
        "迁移 10 未应用: {versions:?}"
    );

    // 双投同 request_id：第一次 Some(id)，第二次 None（跳过），表里只有一条
    let rec = NewUsageRecord::new(UsageSource::Companion, Some("test-model".into()))
        .with_request_id("dup-req-1")
        .with_cost(0.012345, CostBasis::ActualBill, Confidence::Real);
    let first = store.insert_usage(&rec).await.unwrap();
    assert!(first.is_some(), "首投必须落行");
    let second = store.insert_usage(&rec).await.unwrap();
    assert_eq!(second, None, "双投第二次必须 None（不重复计账）");
    let third = store.insert_usage(&rec).await.unwrap();
    assert_eq!(third, None, "三投同样跳过");

    // 无 request_id 的行不去重（NULL 不参与唯一约束）
    let bare1 = store
        .insert_usage(&NewUsageRecord::new(UsageSource::HubTask, None))
        .await
        .unwrap();
    let bare2 = store
        .insert_usage(&NewUsageRecord::new(UsageSource::HubTask, None))
        .await
        .unwrap();
    assert!(bare1.is_some() && bare2.is_some());

    let rows = store.recent_usage(50).await.unwrap();
    let dup: Vec<_> = rows
        .iter()
        .filter(|r| r.request_id.as_deref() == Some("dup-req-1"))
        .collect();
    assert_eq!(dup.len(), 1, "request_id 双投后库里必须只有一条");
    let stored = &dup[0];
    // NUMERIC 往返：写 0.012345 → 读回一致（wire 解码链路）
    assert_eq!(stored.cost_usd_value(), Some(0.012345));
    assert_eq!(stored.cost_basis, "actual_bill");
    assert_eq!(stored.confidence, "real");
    assert_eq!(stored.source, "companion");

    // 聚合 + 成本（Rust 侧加）+ 分布，全链路真库跑
    let now = Utc::now();
    let totals = store
        .usage_between(now - Duration::days(1), now + Duration::days(1))
        .await
        .unwrap();
    assert_eq!(totals.record_count, Some(3)); // dup 1 + bare 2
    // cost 只有一条真值（bare 行成本未知 = None，绝不折算 0）
    assert_eq!(totals.cost_usd, Some(0.012345));
    assert!(!totals.by_confidence.is_empty());

    // quota_snapshots + pricing 真库往返
    let snap_id = store
        .insert_quota_snapshot(&NewQuotaSnapshot {
            ts: None,
            provider_id: Some("codex".into()),
            kind: QuotaKind::RateWindow,
            used_percent: Some(42.0),
            resets_at: Some(now + Duration::hours(3)),
            remaining: Some(r#"{"usedPercent":42}"#.into()),
            source: QuotaSource::CodexAppServer,
        })
        .await
        .unwrap();
    assert!(snap_id > 0);
    let snaps = store
        .recent_quota_snapshots(Some("codex"), 5)
        .await
        .unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].used_percent, Some(42.0));
    assert!(snaps[0].remaining_json().is_some());

    store
        .upsert_pricing("test-model", Some(3.0), Some(15.0), Some("unit-test"))
        .await
        .unwrap();
    let p = store
        .get_pricing("test-model")
        .await
        .unwrap()
        .expect("pricing 必须在");
    assert_eq!(p.in_per_mtok.and_then(|n| n.0), Some(3.0));
    assert_eq!(p.out_per_mtok.and_then(|n| n.0), Some(15.0));
    // upsert 更新支路
    store
        .upsert_pricing("test-model", Some(2.5), Some(12.5), Some("unit-test-2"))
        .await
        .unwrap();
    let p = store
        .get_pricing("test-model")
        .await
        .unwrap()
        .expect("pricing 必须在");
    assert_eq!(p.in_per_mtok.and_then(|n| n.0), Some(2.5));

    // 今日/本月窗口聚合（真库 + tz 边界）
    let today = store.usage_today().await.unwrap();
    assert_eq!(today.record_count, Some(3));
    let month = store.usage_month().await.unwrap();
    assert_eq!(month.record_count, Some(3));
    let by_model = store
        .usage_by_model(now - Duration::days(1), now + Duration::days(1))
        .await
        .unwrap();
    assert!(!by_model.is_empty());
}
