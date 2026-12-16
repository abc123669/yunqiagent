// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yunqiagent `usage` —— Usage Center（任务书 P4 采集）在 CLI 侧的接线层。
//!
//! ## 职责边界
//! 数据层全部住在 `yq-usage`（`UsageStore` / `NewUsageRecord` / 渲染函数），
//! 本模块只做三件事：
//!   1. `yunqiagent usage today|month|by-agent|by-model|quota` 子命令
//!      （查询 + 用 yq-usage 的渲染函数打印中文报表，绝不自己拼数字）；
//!   2. companion 采集接线：给 `Agent` 装一个"每回合结算回调"
//!      （[`CompanionTurnUsage`] → [`NewUsageRecord`]），落库走
//!      **fire-and-forget**（`tokio::spawn` + 失败只 warn 一次），
//!      绝不让用量记录失败弄断用户对话，也绝不 await 阻塞消息路径；
//!   3. request_id 构造规则（纯函数，单测锁死）：
//!      `companion:<scope>:<seq>` —— scope 是会话天然唯一键
//!      （serve 会话键 / repl&tui&desktop 的 session UUID），seq 是该
//!      Agent 实例内单调递增的回合序号。重复投递命中 yq-usage 的
//!      部分唯一索引 `ON CONFLICT DO NOTHING`，天然幂等。
//!
//! ## 红线（对齐项目既有纪律与 yq-usage 铁律）
//!   · **unknown 绝不显示为 0**：token 没有真实回执就落 NULL，
//!     渲染交给 `render_usage_report` / `num_or_unknown`（"未知"）；
//!     `quota` 探针失败打印"不可用（原因）"，绝不落假快照、绝不渲染 0%；
//!   · 采集失败（连不上库、表没迁移）只 `warn`，与 `spawn_hub_boot`
//!     同一章法；关闭态（`[usage].enabled=false`）零 DB IO；
//!   · hub_task 路：Hub 的 `ExecutorEvent` 协议里**没有任何 token/成本字段**
//!     （TextDelta/Progress/Tool*/Failed/Completed），真实数据无从取得，
//!     按任务书如实不硬造 —— 留待执行器 adapter 上报后再补接线。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::Subcommand;

use yq_usage::{
    Confidence, CostBasis, NewUsageRecord, UsageSource, UsageStore, render_codex_quota,
    render_group_report, render_usage_report,
};

// ───────────────────────────── 子命令定义（全中文帮助） ─────────────────────────────

/// `yunqiagent usage <子命令>`。
#[derive(Subcommand, Debug)]
pub enum UsageAction {
    /// 今日用量（本地自然日 [00:00, 明日 00:00)）
    Today,

    /// 本月用量（本地自然月）
    Month,

    /// 按 agent 分组的用量
    ByAgent {
        /// 统计窗口天数（从现在往前推）
        #[arg(long, default_value_t = 30)]
        days: i64,
    },

    /// 按模型分组的用量
    ByModel {
        /// 统计窗口天数（从现在往前推）
        #[arg(long, default_value_t = 30)]
        days: i64,
    },

    /// Codex 配额探测（起 `codex app-server` 真探针，成功即落快照）
    Quota,
}

// ───────────────────────────── 子命令实现 ─────────────────────────────

/// `usage` 分发入口（照 `cmd_life` 的写法）。
///
/// 连不上库 / 查询失败一律带原因上抛（`pool()` 的报错已含
/// "请检查 config.toml 的 [database].url" 指引），不静默吞错。
pub async fn cmd_usage(action: UsageAction) -> Result<()> {
    let store = usage_store().await?;
    match action {
        UsageAction::Today => {
            let totals = store.usage_today().await.map_err(|e| {
                anyhow::anyhow!(
                    "查询今日用量失败（若数据库尚未迁移请先跑 `yunqiagent migrate`）: {e}"
                )
            })?;
            print!("{}", render_usage_report("今日（本地自然日）", &totals));
        }
        UsageAction::Month => {
            let totals = store.usage_month().await.map_err(|e| {
                anyhow::anyhow!(
                    "查询本月用量失败（若数据库尚未迁移请先跑 `yunqiagent migrate`）: {e}"
                )
            })?;
            print!("{}", render_usage_report("本月（本地自然月）", &totals));
        }
        UsageAction::ByAgent { days } => {
            let (from, to) = window(days)?;
            let rows = store.usage_by_agent(from, to).await.map_err(|e| {
                anyhow::anyhow!(
                    "按 agent 查询用量失败（若数据库尚未迁移请先跑 `yunqiagent migrate`）: {e}"
                )
            })?;
            print!(
                "{}",
                render_group_report(&format!("近 {days} 天·按 agent"), &rows)
            );
        }
        UsageAction::ByModel { days } => {
            let (from, to) = window(days)?;
            let rows = store.usage_by_model(from, to).await.map_err(|e| {
                anyhow::anyhow!(
                    "按模型查询用量失败（若数据库尚未迁移请先跑 `yunqiagent migrate`）: {e}"
                )
            })?;
            print!(
                "{}",
                render_group_report(&format!("近 {days} 天·按模型"), &rows)
            );
        }
        UsageAction::Quota => {
            // 真探针（起 codex app-server，默认 20s 超时；支持 [usage] 配置与 YQ_CODEX_* 覆盖）。
            // 成功才落快照并渲染；失败打印"不可用（原因）"—— 绝不落假快照、绝不渲染 0%。
            let app_cfg = crate::config::AppConfig::load();
            let (env_bin, env_timeout) =
                yq_usage::codex_quota::resolve_probe_settings_with(|k| std::env::var(k).ok());
            let bin = if std::env::var("YQ_CODEX_BIN")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                env_bin
            } else {
                app_cfg
                    .usage
                    .codex_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or(env_bin)
            };
            let timeout = if std::env::var("YQ_CODEX_PROBE_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .is_some_and(|s| s > 0)
            {
                env_timeout
            } else {
                std::time::Duration::from_secs(app_cfg.usage.codex_probe_timeout_secs.max(1))
            };
            match store
                .probe_and_persist_codex_quota_with(&bin, timeout)
                .await
            {
                Ok((quota, ids)) => {
                    print!("{}", render_codex_quota(&quota));
                    println!("（本次探测已落 quota_snapshots {} 条）", ids.len());
                }
                Err(e) => {
                    println!("Codex 配额：不可用（原因：{e}）");
                    println!("（探针失败不落任何快照，也不会显示 0%。）");
                }
            }
        }
    }
    Ok(())
}

/// 连接池 + UsageStore（与 life_cli 同一口径走 `crate::pool()`）。
async fn usage_store() -> Result<UsageStore> {
    let pool = crate::pool().await?;
    Ok(UsageStore::new(pool))
}

/// by-agent / by-model 的 [from, to) 窗口：从现在往前推 `days` 天。
fn window(days: i64) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
    anyhow::ensure!(days >= 1, "--days 必须 ≥ 1（当前 {days}）");
    let to = Utc::now();
    let from = to - chrono::Duration::days(days);
    Ok((from, to))
}

// ───────────────────────────── companion 采集（每回合结算） ─────────────────────────────

/// 一次用户回合（`Agent::respond` 全程，含内部多轮工具循环）的用量结算载荷。
///
/// 纪律：各分量只有**拿到上游真实回执**才是 `Some`；没有就是 `None`
/// （落库 NULL = "未知"），绝不把缺数据伪造成 0。
/// `estimated_output` 标记输出分量里混有"输出预算字符估算"的部分，
/// 整条记录置信度随之降级为 `estimated`。
#[derive(Debug, Clone)]
pub struct CompanionTurnUsage {
    /// Provider 标识；缺失时为 None，绝不从 endpoint 猜测。
    pub provider_id: Option<String>,
    /// 实际使用的模型名（可能随 `/model` 切换，取回合结束时的现值）
    pub model: String,
    /// 输入 token（上游 usage.prompt_tokens 逐轮累加；全程无回执 → None）
    pub input_tokens: Option<i64>,
    /// 输出 token（真实回执 + 估算部分；两者都没有 → None）
    pub output_tokens: Option<i64>,
    /// 缓存命中读 token（上游 prompt_tokens_details.cached_tokens；
    /// provider 不给这个字段就是 None，绝不猜）
    pub cache_read_tokens: Option<i64>,
    /// 输出分量是否含预算估算（true → 置信度 estimated）
    pub estimated_output: bool,
}

impl CompanionTurnUsage {
    /// 该回合有没有任何真实/估算数据（全无 → 置信度 Unknown）。
    pub fn has_data(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
    }
}

/// 采集回调类型：`Agent` 每回合结束时调用一次；实现必须**立即返回**
/// （内部自行 spawn），绝不做阻塞 IO。
pub type UsageRecordFn = Arc<dyn Fn(CompanionTurnUsage) + Send + Sync>;

/// request_id 构造（纯函数）：`companion:<scope>:<seq>`。
///
/// scope 是会话的天然唯一键：
///   · serve（OneBot / 官方）→ `serve:<会话键>`（SessionStore 的会话粒度键）
///   · repl / tui → `repl:<session UUID>` / `tui:<session UUID>`
///   · desktop SSH → `desktop:<session UUID>`
/// seq 是该 Agent 实例内从 1 开始的回合计数。
/// 同一 (scope, seq) 重复投递命中 010 的部分唯一索引被跳过（幂等）。
pub fn companion_request_id(scope: &str, seq: u64) -> String {
    format!("companion:{scope}:{seq}")
}

/// 回合结算 → 落库载体（纯函数；None 保持 None，绝不补 0）。
pub fn build_companion_record(scope: &str, seq: u64, turn: &CompanionTurnUsage) -> NewUsageRecord {
    let confidence = if !turn.has_data() {
        Confidence::Unknown
    } else if turn.estimated_output {
        Confidence::Estimated
    } else {
        Confidence::Real
    };
    NewUsageRecord {
        ts: None, // 落库走 now()
        source: UsageSource::Companion,
        source_ref: None,
        agent: Some("companion".to_string()),
        executor_instance: None,
        provider_id: turn.provider_id.clone(),
        model: Some(turn.model.clone()),
        request_id: Some(companion_request_id(scope, seq)),
        input_tokens: turn.input_tokens,
        output_tokens: turn.output_tokens,
        cache_read_tokens: turn.cache_read_tokens,
        cache_write_tokens: None, // 上游没有这个口径，留未知（OpenAI 兼容层无 cache 写）
        cost_usd: None,           //  companion 路径没有官方成本回执，也没有本地价表注入：
        cost_basis: CostBasis::None, //  留"未知"，绝不假装 $0
        confidence,
    }
}

/// 构造 companion 采集回调（`Agent::set_usage_recorder` 接线用）。
///
/// 语义：每调用一次取一个回合号并 `tokio::spawn` 一条 INSERT，
/// **立即返回**。落库失败（连不上库 / 表未迁移 / 重复被跳过）只在
/// 后台 task 里 `warn` 一次，消息路径零等待、零中断。
pub fn make_companion_recorder(pool: sqlx::PgPool, scope: String) -> UsageRecordFn {
    let seq = Arc::new(AtomicU64::new(0));
    Arc::new(move |turn: CompanionTurnUsage| {
        let pool = pool.clone();
        let scope = scope.clone();
        let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
        let rec = build_companion_record(&scope, n, &turn);
        tokio::spawn(async move {
            let store = UsageStore::new(pool);
            match store.insert_usage(&rec).await {
                Ok(Some(_id)) => {}
                // 重复投递被跳过：属正常幂等，不刷屏
                Ok(None) => tracing::debug!("用量记录重复被跳过: {:?}", rec.request_id),
                Err(e) => tracing::warn!("用量流水落库失败（不影响对话）: {e}"),
            }
        });
    })
}

// ───────────────────────────── 测试 ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- CLI 参数解析矩阵（照 life_cli.rs 的 probe 写法） ----------

    mod usage_cli_probe {
        use crate::Command;
        use crate::usage_cli::UsageAction;

        /// 解析结果的可断言形态（把 Command 折叠成稳定小枚举）。
        #[derive(Debug, PartialEq, Eq)]
        pub enum UsageActionSample {
            Today,
            Month,
            ByAgent(i64),
            ByModel(i64),
            Quota,
        }

        pub fn sample_from_command(cmd: Command) -> Result<UsageActionSample, String> {
            match cmd {
                Command::Usage { action } => Ok(match action {
                    UsageAction::Today => UsageActionSample::Today,
                    UsageAction::Month => UsageActionSample::Month,
                    UsageAction::ByAgent { days } => UsageActionSample::ByAgent(days),
                    UsageAction::ByModel { days } => UsageActionSample::ByModel(days),
                    UsageAction::Quota => UsageActionSample::Quota,
                }),
                _ => Err("不是 usage 子命令".to_string()),
            }
        }
    }

    fn parse_usage(args: &[&str]) -> Result<usage_cli_probe::UsageActionSample, String> {
        use clap::Parser;
        let full: Vec<&str> = std::iter::once("yunqiagent")
            .chain(args.iter().copied())
            .collect();
        let cli = crate::Cli::try_parse_from(full).map_err(|e| e.to_string())?;
        usage_cli_probe::sample_from_command(cli.command)
    }

    #[test]
    fn cli_parses_all_usage_subcommands() {
        assert_eq!(
            parse_usage(&["usage", "today"]).unwrap(),
            usage_cli_probe::UsageActionSample::Today
        );
        assert_eq!(
            parse_usage(&["usage", "month"]).unwrap(),
            usage_cli_probe::UsageActionSample::Month
        );
        assert_eq!(
            parse_usage(&["usage", "quota"]).unwrap(),
            usage_cli_probe::UsageActionSample::Quota
        );
    }

    #[test]
    fn cli_usage_group_commands_take_days_with_default() {
        // 缺省窗口 30 天，与帮助文本一致
        assert_eq!(
            parse_usage(&["usage", "by-agent"]).unwrap(),
            usage_cli_probe::UsageActionSample::ByAgent(30)
        );
        assert_eq!(
            parse_usage(&["usage", "by-agent", "--days", "7"]).unwrap(),
            usage_cli_probe::UsageActionSample::ByAgent(7)
        );
        assert_eq!(
            parse_usage(&["usage", "by-model"]).unwrap(),
            usage_cli_probe::UsageActionSample::ByModel(30)
        );
        assert_eq!(
            parse_usage(&["usage", "by-model", "--days", "90"]).unwrap(),
            usage_cli_probe::UsageActionSample::ByModel(90)
        );
    }

    #[test]
    fn cli_rejects_unknown_usage_subcommand() {
        // 拼错的子命令必须报错，而不是悄悄落到别的动作上
        assert!(parse_usage(&["usage", "week"]).is_err());
        assert!(parse_usage(&["usage", "delete-all"]).is_err());
    }

    #[test]
    fn cli_usage_help_text_is_chinese() {
        let mut cmd = <crate::Cli as clap::CommandFactory>::command();
        let help = cmd
            .find_subcommand_mut("usage")
            .expect("必须有 usage 子命令")
            .render_help()
            .to_string();
        for kw in ["today", "month", "by-agent", "by-model", "quota"] {
            assert!(help.contains(kw), "帮助缺少 `{kw}`：{help}");
        }
        assert!(
            help.contains("用量") || help.contains("配额"),
            "帮助必须是中文说明：{help}"
        );
    }

    // ---------- request_id 构造（纯函数） ----------

    #[test]
    fn companion_request_id_shape_and_uniqueness() {
        assert_eq!(
            companion_request_id("serve:12345", 1),
            "companion:serve:12345:1"
        );
        assert_eq!(
            companion_request_id("tui:uuid-abc", 42),
            "companion:tui:uuid-abc:42"
        );
        // 同 scope 不同 seq 必须不同（seq 单调 → 天然不撞）
        assert_ne!(companion_request_id("s", 1), companion_request_id("s", 2));
        // 不同 scope 同 seq 也必须不同（scope 含会话唯一键）
        assert_ne!(
            companion_request_id("serve:u1", 1),
            companion_request_id("serve:u2", 1)
        );
    }

    #[tokio::test]
    async fn recorder_seq_is_monotonic_from_one() {
        // 用惰性池构造 recorder：不真落库，只验证"连发不炸、回合号自洽推进"。
        // （tokio::spawn 需要运行器上下文，故本测试是 tokio 态。）
        let pool = lazy_pool();
        let rec = make_companion_recorder(pool, "test:scope".to_string());
        let turn = CompanionTurnUsage {
            provider_id: Some("test-provider".to_string()),
            model: "m".to_string(),
            input_tokens: Some(10),
            output_tokens: Some(20),
            cache_read_tokens: None,
            estimated_output: false,
        };
        // 连发三次：内部 seq 应为 1/2/3 → request_id 互不相同
        //（幂等键唯一性防线；seq 本身是原子计数，行为由 request_id
        // 纯函数测试锁定，这里保证调用路径不炸且后台落库只 warn）。
        rec(turn.clone());
        rec(turn.clone());
        rec(turn);
        // 给后台 task 充分执行机会：对死池（端口 1）只 warn，不 panic
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    #[tokio::test]
    async fn recorder_against_unreachable_db_spawns_and_never_panics() {
        // 红线：落库失败绝不弄断对话 —— 后台 task 对死池（端口 1）
        // 只 warn，主调用点立即返回。
        let pool = lazy_pool();
        let rec = make_companion_recorder(pool, "test:dead".to_string());
        let t0 = std::time::Instant::now();
        rec(CompanionTurnUsage {
            provider_id: None,
            model: "m".to_string(),
            input_tokens: Some(1),
            output_tokens: Some(1),
            cache_read_tokens: None,
            estimated_output: false,
        });
        // 立即返回（spawn 语义：不等落库结果）
        assert!(t0.elapsed() < std::time::Duration::from_millis(200));
        // 给后台 task 充分执行机会：它失败也只 warn
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    // ---------- 记录构造：None 保持未知，绝不补 0 ----------

    fn turn(
        input: Option<i64>,
        output: Option<i64>,
        cache: Option<i64>,
        est: bool,
    ) -> CompanionTurnUsage {
        CompanionTurnUsage {
            provider_id: None,
            model: "test-model".to_string(),
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache,
            estimated_output: est,
        }
    }

    #[test]
    fn record_keeps_missing_tokens_null_not_zero() {
        let rec = build_companion_record("s", 1, &turn(None, None, None, false));
        assert_eq!(rec.input_tokens, None, "无回执必须 None（落 NULL），不是 0");
        assert_eq!(rec.output_tokens, None);
        assert_eq!(rec.cache_read_tokens, None);
        assert_eq!(rec.cache_write_tokens, None);
        assert_eq!(rec.cost_usd, None);
        assert_eq!(rec.cost_basis, CostBasis::None);
        assert_eq!(rec.confidence, Confidence::Unknown, "全无数据 → Unknown");
        assert_eq!(rec.request_id.as_deref(), Some("companion:s:1"));
        assert_eq!(rec.provider_id, None);
        assert_eq!(rec.source, UsageSource::Companion);
    }

    #[test]
    fn record_preserves_provider_identity_without_credentials() {
        let mut value = turn(Some(4), Some(2), None, false);
        value.provider_id = Some("yunqiapi".to_string());
        let rec = build_companion_record("s", 2, &value);
        assert_eq!(rec.provider_id.as_deref(), Some("yunqiapi"));
    }

    #[test]
    fn record_confidence_follows_real_and_estimated() {
        let real = build_companion_record("s", 2, &turn(Some(100), Some(50), Some(10), false));
        assert_eq!(real.confidence, Confidence::Real, "官方 usage 回来 → Real");
        assert_eq!(real.input_tokens, Some(100));
        assert_eq!(real.cache_read_tokens, Some(10));

        let est = build_companion_record("s", 3, &turn(None, Some(50), None, true));
        assert_eq!(
            est.confidence,
            Confidence::Estimated,
            "输出走预算估算 → Estimated"
        );
        // 估算回合里输入没回执：保持 None，不因输出有值而"凑"出输入
        assert_eq!(est.input_tokens, None);
    }

    #[test]
    fn real_zero_tokens_stay_zero_not_dropped() {
        // 0 是上游真值时必须照记 0（"未知才显示未知"是另一回事）
        let rec = build_companion_record("s", 4, &turn(Some(0), Some(0), Some(0), false));
        assert_eq!(rec.input_tokens, Some(0));
        assert_eq!(rec.total_tokens(), Some(0));
        assert_eq!(rec.confidence, Confidence::Real);
    }

    // ---------- 渲染层接线：None → "未知" ----------

    #[test]
    fn wiring_renders_unknown_never_zero() {
        // 用 yq-usage 的渲染器走一遍空聚合（今日无记录的真实形态：
        // COUNT 出 Some(0)，各 SUM 出 None），断言 token 位显示"未知"。
        let totals = yq_usage::usage::UsageTotals {
            record_count: Some(0),
            ..Default::default()
        };
        let text = render_usage_report("今日（本地自然日）", &totals);
        assert!(text.contains("输入 token: 未知"), "{text}");
        assert!(text.contains("总 token  : 未知"), "{text}");
        assert!(text.contains("成本合计  : 未知"), "{text}");
        // 只有 record_count 是真 0
        assert!(text.contains("记录数    : 0"), "{text}");

        // 全 None 聚合：一条 0 都不许出现
        let empty = yq_usage::usage::UsageTotals::default();
        let t2 = render_usage_report("本月（本地自然月）", &empty);
        assert!(!t2.contains(": 0\n"), "None 不得渲染成 0: {t2}");

        // 分组空窗口：渲染器给出中文"无记录"提示
        let g = render_group_report("近 30 天·按模型", &[]);
        assert!(g.contains("窗口内无记录"), "{g}");

        // 配额全未知：绝不出现 0%
        let q = render_codex_quota(&yq_usage::CodexQuota::default());
        assert!(q.contains("主窗口: 未知"), "{q}");
        assert!(!q.contains("0%"), "探针无数据不得渲染 0%: {q}");
    }

    // ---------- 窗口参数 ----------

    #[test]
    fn window_rejects_non_positive_days() {
        assert!(window(0).is_err());
        assert!(window(-3).is_err());
        let (from, to) = window(1).expect("1 天窗口合法");
        assert!(from < to, "窗口必须正向");
        assert_eq!((to - from).num_days(), 1, "days=1 → 精确 24 小时窗口");
        let (f7, t7) = window(7).unwrap();
        assert_eq!((t7 - f7).num_days(), 7, "days=7 → 从现在往前 7 天");
    }

    fn lazy_pool() -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池构造不应失败")
    }
}
