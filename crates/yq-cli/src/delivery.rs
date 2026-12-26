//! 消息投递台账 —— 保证「生成好的回复」不会无痕丢失
//!
//! 参考 Hermes 的 `gateway/delivery_ledger.py`（那边引了 3 个真实 issue）。
//!
//! ## 问题
//!
//! 一条**已生成但未确认送达**的回复，是系统唯一会无痕丢失的产物：
//! tokens 已经烧掉、文本只存在于内存，若在「发送」与「平台确认」之间崩溃，
//! 它就凭空消失了——用户白等，日志也没痕迹。
//!
//! ## 做法
//!
//! 发送前后写检查点（落库），重启时扫「孤儿」记录重投：
//!
//! ```text
//! record_pending()   发送前             state='pending'
//! mark_attempting()  即将 await 发送     state='attempting'
//! mark_delivered()   平台确认成功        state='delivered'
//! mark_failed()      被明确拒绝          state='failed'
//! sweep_orphans()    启动时扫描          owner_boot != 自己 → 孤儿
//! ```
//!
//! ## 语义诚实性（at-least-once，绝不静默重复）
//!
//! · `pending` 重投 → **不带标记**（发送根本没开始，不可能重复）
//! · `attempting` / `failed` 重投 → **带可见标记**（平台可能已收到，
//!   必须让用户知道这条是补发的，而不是悄悄再发一遍）
//!
//! ## 毒记录防自旋
//!
//! 投递次数超过上限 → 转 `abandoned`（保留片刻供排查，之后清理）。
//! 台账本身**尽力而为**：任何台账故障都不得阻塞或延迟真正的发送。

#![allow(clippy::unnecessary_cast)]

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// 投递状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// 发送尚未开始（重投绝对安全）
    Pending,
    /// 崩在 await 中（平台可能已收到 → 重投需标记）
    Attempting,
    /// 已确认送达
    Delivered,
    /// 被明确拒绝一次
    Failed,
    /// 重试耗尽，放弃（保留供排查）
    Abandoned,
}

impl DeliveryState {
    /// 数据库中的字符串表示。
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryState::Pending => "pending",
            DeliveryState::Attempting => "attempting",
            DeliveryState::Delivered => "delivered",
            DeliveryState::Failed => "failed",
            DeliveryState::Abandoned => "abandoned",
        }
    }

    /// 由字符串解析（未知值视为 `Pending`，宁可重投也不丢）。
    pub fn from_str(s: &str) -> Self {
        match s {
            "attempting" => DeliveryState::Attempting,
            "delivered" => DeliveryState::Delivered,
            "failed" => DeliveryState::Failed,
            "abandoned" => DeliveryState::Abandoned,
            _ => DeliveryState::Pending,
        }
    }

    /// 重投时是否需要加「补发」标记。
    ///
    /// `attempting`/`failed` 意味着平台**可能**已经收到过，
    /// 必须让用户看出来这是补发，避免造成"发重了"的困惑。
    pub fn needs_recovery_marker(self) -> bool {
        matches!(self, DeliveryState::Attempting | DeliveryState::Failed)
    }
}

/// 一条投递记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryRecord {
    /// 行 ID
    pub id: i64,
    /// 会话键
    pub chat_key: String,
    /// 场景
    pub scene: String,
    /// 投递目标（群/用户 openid）
    pub target: String,
    /// 被动回复锚定的消息 ID
    pub reply_to_msg_id: Option<String>,
    /// 正文
    pub content: String,
    /// 状态
    pub state: DeliveryState,
    /// 已尝试次数
    pub attempts: i32,
    /// 归属进程标识（R22b：秒级时间戳 << 24 | 进程熵；旧行为裸秒值）
    pub owner_boot: i64,
}

/// 单条记录的投递尝试上限（超过即放弃，防止毒记录无限自旋）。
pub const MAX_DELIVERY_ATTEMPTS: i32 = 3;

/// 台账错误（尽力而为，调用方应忽略而非中断发送）。
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    /// 数据库错误
    #[error("台账数据库错误: {0}")]
    Db(#[from] sqlx::Error),
    #[error("投递归属已经变更或状态不允许")]
    LostClaim,
}

/// 投递台账。
#[derive(Clone)]
pub struct DeliveryLedger {
    pool: PgPool,
    /// 本进程的启动标识（判孤儿的依据，见 [`compute_owner_boot`]）
    owner_boot: i64,
}

// ── R22b：owner_boot 秒级碰撞修复 ──
//
// 原实现 `owner_boot = Utc::now().timestamp()`，同一秒内重启两次
// （崩溃循环 / systemd Restart=always 的典型场景）会得到**相同**的 boot id，
// 新进程把自己的记录误判为「不是自己的孤儿」，或把上一个死进程的孤儿
// 当成自己的而永不补发。
//
// 修复：boot id = `秒 << 24 | 24bit 进程熵`。
//   · 数据库列 `owner_boot` 是 `BIGINT NOT NULL`（yq-db/migrations/002），
//     列与类型均不变，无需迁移。旧行存的是裸秒值（≈1.7e9 < 2^31），
//     新格式值 ≥ 2^55，**数值域天然不相交**，sweep 的等值比较
//     （`owner_boot <> $1`）对旧行照常成立，无需任何数据迁移。
//   · 熵不加新依赖：`RandomState` 的种子来自操作系统随机源，
//     混入纳秒时间戳与本函数调用计数，同秒启动的两个进程相撞概率 ≈ 2⁻²⁴。
//   · 秒左移 24 位（而非 32）：i64 下可安全表示到公元数万亿年，
//     不会重演 2038 类溢出。

/// 进程级唯一 boot id：首次计算后缓存（同一进程内所有台账共享）。
pub fn process_owner_boot() -> i64 {
    static BOOT: OnceLock<i64> = OnceLock::new();
    *BOOT.get_or_init(compute_owner_boot)
}

/// 计算一个 boot id（不含进程级缓存；导出给测试验证跨调用差异性）。
fn compute_owner_boot() -> i64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::AtomicU64;

    // 每次调用新建 RandomState：其种子独立取自 OS 随机源 / 线程种子递增，
    // 再混入纳秒与调用计数，保证同进程内连续计算也几乎不可能相等。
    static CALL_COUNT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let seq = CALL_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(nanos.rotate_left(17) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    hasher.write_u32(std::process::id());
    let entropy = hasher.finish() & 0x00FF_FFFF; // 取 24 bit

    let secs = chrono::Utc::now().timestamp() as u64;
    ((secs << 24) | entropy) as i64
}

impl DeliveryLedger {
    /// 创建台账（`owner_boot` 用进程级启动标识，见 [`process_owner_boot`]）。
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            owner_boot: process_owner_boot(),
        }
    }

    /// 当前归属标识。
    #[allow(dead_code)]
    pub fn owner_boot(&self) -> i64 {
        self.owner_boot
    }

    /// Only a still-live draft in this authenticated session can create a
    /// durable retry. The state lock serializes registration with erasure.
    pub async fn record_draft(
        &self,
        chat_key: &str,
        scene: &str,
        target: &str,
        reply_to: Option<&str>,
        content: &str,
        source: (uuid::Uuid, i64),
    ) -> Result<i64, LedgerError> {
        let mut tx = self.pool.begin().await?;
        let valid = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM conversation_state
            WHERE session_id=$1 AND reminder_key=$2 AND channel='qqofficial' FOR SHARE",
        )
        .bind(source.0)
        .bind(chat_key)
        .fetch_optional(&mut *tx)
        .await?;
        if valid.is_none() {
            return Err(LedgerError::LostClaim);
        }
        let row = sqlx::query_scalar(
            "INSERT INTO delivery_ledger
            (chat_key,scene,target,reply_to_msg_id,content,state,owner_boot)
            SELECT $1,$2,$3,$4,$5,'pending',$6 FROM sessions
            WHERE session_id=$7 AND id=$8 AND role='qq_pending' RETURNING id",
        )
        .bind(chat_key)
        .bind(scene)
        .bind(target)
        .bind(reply_to)
        .bind(content)
        .bind(self.owner_boot)
        .bind(source.0)
        .bind(source.1)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(LedgerError::LostClaim)?;
        tx.commit().await?;
        Ok(row)
    }

    /// Prepare a legacy unlinked row to exercise upgrade and recovery.
    #[cfg(test)]
    pub async fn record_pending(
        &self,
        chat_key: &str,
        scene: &str,
        target: &str,
        reply_to_msg_id: Option<&str>,
        content: &str,
    ) -> Result<i64, LedgerError> {
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO delivery_ledger
               (chat_key, scene, target, reply_to_msg_id, content, state, owner_boot)
             VALUES ($1, $2, $3, $4, $5, 'pending', $6)
             RETURNING id",
        )
        .bind(chat_key)
        .bind(scene)
        .bind(target)
        .bind(reply_to_msg_id)
        .bind(content)
        .bind(self.owner_boot)
        .fetch_one(&self.pool)
        .await?;

        Ok(row.0)
    }

    /// 标记为「正在尝试发送」（即将 await）。
    pub async fn mark_attempting(&self, id: i64) -> Result<(), LedgerError> {
        let result=sqlx::query(
            "UPDATE delivery_ledger
                SET state = 'attempting', attempts = attempts + 1, updated_at = now()
              WHERE id = $1 AND owner_boot=$2 AND state IN ('pending','attempting','failed') AND attempts < 3
              AND NOT EXISTS(SELECT FROM conversation_state c JOIN conversation_epochs e
                ON e.scope='conversation:qqofficial:'||c.session_id::text
                WHERE c.channel='qqofficial' AND c.reminder_key=delivery_ledger.chat_key
                AND e.epoch>0 AND e.changed>=delivery_ledger.created_at)",
        )
        .bind(id).bind(self.owner_boot)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(LedgerError::LostClaim);
        }
        Ok(())
    }

    /// 标记为「已送达」（只在平台确认成功时调用）。
    pub async fn mark_delivered(&self, id: i64) -> Result<(), LedgerError> {
        let result = sqlx::query(
            "UPDATE delivery_ledger
                SET state = 'delivered', updated_at = now()
              WHERE id = $1 AND owner_boot=$2 AND state='attempting'",
        )
        .bind(id)
        .bind(self.owner_boot)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(LedgerError::LostClaim);
        }
        Ok(())
    }

    /// 标记为「被拒绝」。
    pub async fn mark_failed(&self, id: i64) -> Result<(), LedgerError> {
        let result = sqlx::query(
            "UPDATE delivery_ledger
                SET state = 'failed', updated_at = now()
              WHERE id = $1 AND owner_boot=$2 AND state='attempting'",
        )
        .bind(id)
        .bind(self.owner_boot)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(LedgerError::LostClaim);
        }
        Ok(())
    }

    /// 扫描「孤儿」记录：不是本进程写的、且尚未送达的那些。
    ///
    /// 这些是上一个进程没走完的记录，需要在新进程里补救。
    pub async fn sweep_orphans(&self) -> Result<Vec<DeliveryRecord>, LedgerError> {
        let rows = sqlx::query_as::<_, (i64, String, String, String, Option<String>, String, String, i32, i64)>(
            "WITH candidates AS (
                SELECT id FROM delivery_ledger
                WHERE owner_boot <> $1 AND updated_at < now() - interval '120 seconds'
                AND state IN ('pending','attempting','failed')
                AND NOT EXISTS(SELECT FROM conversation_state c JOIN conversation_epochs e
                  ON e.scope='conversation:qqofficial:'||c.session_id::text
                  WHERE c.channel='qqofficial' AND c.reminder_key=delivery_ledger.chat_key
                  AND e.epoch>0 AND e.changed>=delivery_ledger.created_at)
                ORDER BY id LIMIT 50 FOR UPDATE SKIP LOCKED
             ), claimed AS (
                UPDATE delivery_ledger d SET owner_boot=$1, updated_at=now()
                FROM candidates c WHERE d.id=c.id
                RETURNING d.id,d.chat_key,d.scene,d.target,d.reply_to_msg_id,d.content,d.state,d.attempts,d.owner_boot
             ) SELECT * FROM claimed ORDER BY id",
        )
        .bind(self.owner_boot)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| DeliveryRecord {
                id: r.0,
                chat_key: r.1,
                scene: r.2,
                target: r.3,
                reply_to_msg_id: r.4,
                content: r.5,
                state: DeliveryState::from_str(&r.6),
                attempts: r.7,
                owner_boot: r.8,
            })
            .collect())
    }

    /// 放弃一条（重试耗尽）。
    pub async fn mark_abandoned(&self, id: i64) -> Result<(), LedgerError> {
        let result = sqlx::query(
            "UPDATE delivery_ledger
                SET state = 'abandoned', updated_at = now()
              WHERE id = $1 AND owner_boot=$2 AND state IN ('pending','attempting','failed')",
        )
        .bind(id)
        .bind(self.owner_boot)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(LedgerError::LostClaim);
        }
        Ok(())
    }

    /// 清理：已送达的旧记录 + 放弃很久的记录。
    ///
    /// 返回清理条数。
    pub async fn cleanup(&self, retain_hours: i64) -> Result<u64, LedgerError> {
        let res = sqlx::query(
            "DELETE FROM delivery_ledger
              WHERE (state = 'delivered' AND updated_at < now() - make_interval(hours => $1))
                 OR (state = 'abandoned' AND updated_at < now() - make_interval(hours => $1))",
        )
        .bind(retain_hours as i32)
        .execute(&self.pool)
        .await?;

        Ok(res.rows_affected())
    }

    /// 为「补发」的记录生成带可见标记的正文。
    ///
    /// `attempting`/`failed` 的重投必须让用户看出来是补发 ——
    /// 因为平台可能已经收到过，静默重复会造成"为什么发了两遍"的困惑。
    pub fn with_recovery_marker(record: &DeliveryRecord) -> String {
        if record.state.needs_recovery_marker() {
            format!("（补发 · 此前这条可能未送达成功）\n{}", record.content)
        } else {
            // pending：发送根本没开始过，不带标记
            record.content.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn qq_recovery_claim_is_atomic_and_stale_owner_is_fenced()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL")?).await?;
        yq_db::run_migrations(&pool).await?;
        let original = DeliveryLedger::new(pool.clone());
        let a = DeliveryLedger {
            pool: pool.clone(),
            owner_boot: original.owner_boot + 1,
        };
        let b = DeliveryLedger {
            pool: pool.clone(),
            owner_boot: original.owner_boot + 2,
        };
        let id = original
            .record_pending("qqc2c:demo", "c2c", "demo", None, "合成回执")
            .await?;
        assert!(a.sweep_orphans().await?.iter().all(|r| r.id != id));
        sqlx::query("UPDATE delivery_ledger SET updated_at=now()-interval '3 minutes' WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await?;
        let (first, second) = tokio::join!(a.sweep_orphans(), b.sweep_orphans());
        let owned_a = first?.iter().any(|r| r.id == id);
        let owned_b = second?.iter().any(|r| r.id == id);
        assert_ne!(owned_a, owned_b);
        assert!(matches!(
            original.mark_attempting(id).await,
            Err(LedgerError::LostClaim)
        ));
        let winner = if owned_a { a } else { b };
        winner.mark_attempting(id).await?;
        winner.mark_delivered(id).await?;
        assert!(matches!(
            winner.mark_failed(id).await,
            Err(LedgerError::LostClaim)
        ));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn qq_forgetting_retires_only_the_bound_speakers_delivery() -> anyhow::Result<()> {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL")?).await?;
        yq_db::run_migrations(&pool).await?;
        let ledger = DeliveryLedger::new(pool.clone());
        let mut sample = Vec::new();
        for who in ["member_a", "member_b"] {
            let key = crate::qq_turn::principal("qqgroup:room".into(), Some(who));
            let id = uuid::Uuid::new_v4();
            crate::qq_turn::ensure_binding(&pool, id, "qqofficial", &key).await?;
            let draft = sqlx::query_scalar(
                "INSERT INTO sessions(session_id,role,content)
                VALUES($1,'qq_pending','白桦纹样') RETURNING id",
            )
            .bind(id)
            .fetch_one(&pool)
            .await?;
            let row = ledger
                .record_draft(
                    &key,
                    "group",
                    "room",
                    Some("incoming"),
                    "白桦纹样",
                    (id, draft),
                )
                .await?;
            sample.push((id, key, draft, row));
        }
        let (id, key, draft, row) = &sample[0];
        crate::continuity::memory_command(&pool, *id, "qqofficial", "/忘记 白桦纹样").await?;
        assert!(ledger.mark_attempting(*row).await.is_err());
        assert!(
            ledger
                .record_draft(key, "group", "room", None, "白桦纹样", (*id, *draft))
                .await
                .is_err()
        );
        let remaining =
            sqlx::query_scalar::<_, i64>("SELECT id FROM delivery_ledger WHERE id=ANY($1)")
                .bind(vec![*row, sample[1].3])
                .fetch_all(&pool)
                .await?;
        assert_eq!(remaining, vec![sample[1].3]);
        ledger.mark_attempting(sample[1].3).await?;
        ledger.mark_delivered(sample[1].3).await?;
        Ok(())
    }

    #[test]
    fn state_roundtrip() {
        for s in [
            DeliveryState::Pending,
            DeliveryState::Attempting,
            DeliveryState::Delivered,
            DeliveryState::Failed,
            DeliveryState::Abandoned,
        ] {
            assert_eq!(DeliveryState::from_str(s.as_str()), s);
        }
    }

    #[test]
    fn unknown_state_falls_back_to_pending() {
        // 宁可重投，也不当成"已送达"而丢掉
        assert_eq!(DeliveryState::from_str("wat"), DeliveryState::Pending);
        assert_eq!(DeliveryState::from_str(""), DeliveryState::Pending);
    }

    #[test]
    fn pending_needs_no_recovery_marker() {
        assert!(!DeliveryState::Pending.needs_recovery_marker());
    }

    #[test]
    fn attempting_and_failed_need_recovery_marker() {
        // 这两种状态下平台**可能**已收到，必须标记
        assert!(DeliveryState::Attempting.needs_recovery_marker());
        assert!(DeliveryState::Failed.needs_recovery_marker());
    }

    #[test]
    fn delivered_needs_no_marker() {
        assert!(!DeliveryState::Delivered.needs_recovery_marker());
    }

    #[test]
    fn recovery_marker_only_applied_when_needed() {
        let mut rec = DeliveryRecord {
            id: 1,
            chat_key: "c2c:u1".into(),
            scene: "c2c".into(),
            target: "u1".into(),
            reply_to_msg_id: None,
            content: "正文内容".into(),
            state: DeliveryState::Pending,
            attempts: 0,
            owner_boot: 0,
        };

        // pending → 原样
        let out = DeliveryLedger::with_recovery_marker(&rec);
        assert_eq!(out, "正文内容");
        assert!(!out.contains("补发"));

        // attempting → 带标记
        rec.state = DeliveryState::Attempting;
        let out = DeliveryLedger::with_recovery_marker(&rec);
        assert!(out.contains("补发"), "应标明是补发: {}", out);
        assert!(out.contains("正文内容"), "原文必须保留");
    }

    // 这是**故意的常量范围守卫**：断言对象是编译期常量，
    // 目的是常量被改坏时立刻失败。
    // clippy::assertions_on_constants 针对的是恒真/恒假的废断言，
    // 不适用于守卫，故显式放行。
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn max_attempts_is_positive() {
        assert!(MAX_DELIVERY_ATTEMPTS > 0);
    }

    // ---------- R22b：owner_boot 秒级碰撞回归 ----------

    /// 同一秒内两次“进程启动”必须产生不同的 boot id。
    ///
    /// 这是 R22b 的核心回归：原实现 `Utc::now().timestamp()` 在同秒重启
    /// （崩溃循环场景）时新旧进程 boot id 相同，孤儿判定失效。
    /// 新实现混入 24bit 进程熵，连续两次计算即模拟同秒两次启动。
    #[test]
    fn boot_ids_differ_within_the_same_second() {
        let a = compute_owner_boot();
        let b = compute_owner_boot();
        assert_ne!(a, b, "同秒两次计算的 boot id 必须不同（R22b）");
        // 进程级缓存必须稳定（同一进程内一致，跨 task 共享同一 id）
        assert_eq!(process_owner_boot(), process_owner_boot());
    }

    /// boot id 高位仍是秒级时间戳：等值比较之外，人工排查还能读出启动时刻；
    /// 且新格式与旧格式（裸秒值）数值域不相交，旧行不会被误判成自己的。
    #[test]
    fn boot_id_keeps_readable_seconds_and_outranks_legacy_rows() {
        let boot = compute_owner_boot();
        assert!(boot > 0, "boot id 必须为正（BIGINT 列）");
        let secs = (boot >> 24) as i64;
        let now = chrono::Utc::now().timestamp();
        assert!(
            (secs - now).abs() <= 2,
            "高位应还原出当前秒级时间戳：{secs} vs {now}"
        );
        // 旧格式记录 = 裸秒（2020-2038 年约 1.6e9..2.1e9），
        // 新格式最小值 = 秒 << 24 ≈ 2.9e16，两者不可能等值 →
        // sweep 的 `owner_boot <> $1` 对旧行天然成立，无需迁移。
        assert!(
            boot > 4_000_000_000,
            "新格式 boot id 必须严格大于任何旧格式裸秒值，实得 {boot}"
        );
    }
}
