// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `yq doctor` —— 只读自检：一条命令说清这台机器还差什么。
//!
//! ## 为什么需要它
//!
//! 朋友第一次从源码跑起来，最常卡在三处：没生成配置文件、库没起、迁移落后。
//! 现在这三处都表现成一句底层报错，而且配置解析失败是**静默回退**环境变量
//! （`AppConfig::load_from` 只留一条 `tracing::warn`，默认日志级别看不到）——
//! 人以为自己写对了，程序却按另一份配置在跑。
//!
//! `yq config` 只打印生效项，不判断「能不能用」。这里补一条只读的检查线：
//! 每项一行结论 + 一句「下一步」，末尾一句总结，有硬阻塞时退出码非零。
//!
//! ## 纪律
//!
//! · **只读**：不建表、不迁移、不写配置。要修就让人自己敲 `migrate` / `config --init`。
//! · **不打印凭据**：连接串与密钥一律不输出，错误文本先过 `yq_redact`。
//! · **连不上就说连不上**：结论是 `fail`，不是「跳过」也不是「通过」——跳过只用于
//!   前置条件本身还没满足（连接串还是模板占位符）的情况。

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use crate::config::AppConfig;

/// 连库自检的上限：连不上要在 10 秒内说清楚，不能像业务命令那样等池子。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

/// 单条检查的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 这项没问题。
    Ok,
    /// 能用，但会掉进降级路径或某些命令跑不了。
    Warn,
    /// 不修就跑不动。
    Fail,
    /// 前置条件没满足，这项本次没法判断（不是通过）。
    Skip,
}

impl Status {
    fn mark(self) -> &'static str {
        match self {
            Self::Ok => "✅",
            Self::Warn => "⚠️",
            Self::Fail => "❌",
            Self::Skip => "⏭️",
        }
    }

    /// 是否算「必须先修」。
    fn blocks(self) -> bool {
        matches!(self, Self::Fail)
    }
}

/// 一条检查：结论 + 细节 + 可选的「下一步」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
    pub hint: Option<String>,
}

impl Check {
    pub fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: Status::Ok,
            detail: detail.into(),
            hint: None,
        }
    }

    pub fn warn(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: Status::Warn,
            detail: detail.into(),
            hint: None,
        }
    }

    pub fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: Status::Fail,
            detail: detail.into(),
            hint: None,
        }
    }

    pub fn skip(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: Status::Skip,
            detail: detail.into(),
            hint: None,
        }
    }

    /// 附一句「下一步」。
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// 渲染成终端文本（每项一行，`下一步` 缩进一行）。
pub fn render(checks: &[Check]) -> String {
    let mut out = String::from("yunqiagent 自检（只读，不建表、不迁移、不改配置）\n");
    let width = checks
        .iter()
        .map(|c| display_width(c.name))
        .max()
        .unwrap_or(0);
    for c in checks {
        let pad = " ".repeat(width.saturating_sub(display_width(c.name)) + 1);
        let _ = writeln!(out, "{} {}{}{}", c.status.mark(), c.name, pad, c.detail);
        if let Some(hint) = &c.hint {
            let _ = writeln!(out, "   → 下一步：{hint}");
        }
    }
    let _ = writeln!(out, "{}", summary_line(checks));
    out
}

/// 终端显示宽度：中日韩字符占两格，其余一格。
///
/// 检查名中英混排（`pgvector` 与「数据库连接」），按字符数对齐会让明细列歪掉。
fn display_width(text: &str) -> usize {
    text.chars()
        .map(|c| {
            if matches!(c as u32,
                0x1100..=0x115F          // 谚文字母
                | 0x2E80..=0xA4CF        // CJK 部首、假名、注音、汉字
                | 0xAC00..=0xD7A3        // 谚文音节
                | 0xF900..=0xFAFF        // CJK 兼容表意
                | 0xFE30..=0xFE6F        // CJK 兼容形式
                | 0xFF00..=0xFF60        // 全角
                | 0xFFE0..=0xFFE6)
            {
                2
            } else {
                1
            }
        })
        .sum()
}

/// 一句总结：几项通过、几项提醒、几项失败、几项跳过。
pub fn summary_line(checks: &[Check]) -> String {
    let count = |want: Status| checks.iter().filter(|c| c.status == want).count();
    format!(
        "{} 项检查：{} 项通过、{} 项提醒、{} 项失败、{} 项跳过",
        checks.len(),
        count(Status::Ok),
        count(Status::Warn),
        count(Status::Fail),
        count(Status::Skip)
    )
}

/// 退出码：有 `fail` 就是 1（脚本里 `yq doctor && …` 才管用）。
pub fn exit_code(checks: &[Check]) -> i32 {
    if checks.iter().any(|c| c.status.blocks()) {
        1
    } else {
        0
    }
}

/// 读并解析一份配置文件。
///
/// 与 `AppConfig::load_from` 不同，这里**不静默回退**：解析失败就把 TOML 的错误
/// 原文交出来（doctor 的职责就是让问题看得见）。错误文本可能带出配置里的行内容，
/// 一律先过 `yq_redact`。
pub fn read_config(path: &Path) -> Result<AppConfig, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("读不到 {}：{e}", path.display()))?;
    toml::from_str::<AppConfig>(&text).map_err(|e| {
        format!(
            "TOML 解析失败：{}",
            yq_redact::redact_secrets(&e.to_string())
        )
    })
}

/// 配置文件这一项：缺失只算提醒（环境变量也能跑），解析失败算硬阻塞。
pub fn check_config_file(path: &Path) -> Check {
    if !path.exists() {
        return Check::warn(
            "配置文件",
            format!("没找到 {}（会退回环境变量）", path.display()),
        )
        .hint("yunqiagent config --init 生成模板，再改 [database].url 与 [llm].api_key");
    }
    match read_config(path) {
        Ok(_) => Check::ok("配置文件", format!("{} 可解析", path.display())),
        Err(e) => Check::fail("配置文件", format!("{} 有问题：{e}", path.display()))
            .hint("修掉 TOML 语法；改好之前程序会按环境变量跑，你写的内容不会生效"),
    }
}

/// 判断连接串是不是还没填的模板值（`postgres://<用户名>:<密码>@…`）。
pub fn looks_like_placeholder(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.is_empty() || trimmed.contains('<') || trimmed.contains('>')
}

/// 数据库地址这一项：空、模板、协议不对都算硬阻塞。
pub fn check_database_url(url: &str) -> Check {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Check::fail("数据库地址", "连接串为空")
            .hint("yunqiagent config --init 生成模板后填 [database].url，或导出 DATABASE_URL");
    }
    if looks_like_placeholder(trimmed) {
        return Check::fail(
            "数据库地址",
            "还是模板占位符（<用户名>/<密码>），不是可用口令",
        )
        .hint("改成你自己的本机库连接串；口令不要贴进 issue 或聊天");
    }
    if !(trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://")) {
        return Check::fail("数据库地址", "协议不是 postgres:// 或 postgresql://")
            .hint("连接串形如 postgres://用户:口令@127.0.0.1:5432/yunqiagent");
    }
    Check::ok("数据库地址", "已填（doctor 不打印连接串）")
}

/// 模型配置这一项：没密钥只算提醒——迁移、`hub scan`、`mem list` 都不需要它。
pub fn check_llm(cfg: &AppConfig) -> Check {
    let model = cfg.llm.model.trim();
    let model = if model.is_empty() {
        "（未填）"
    } else {
        model
    };
    if cfg.llm.api_key.trim().is_empty() {
        return Check::warn(
            "模型配置",
            format!("没配 api_key（模型 {model}）：repl 与真实模型用不了"),
        )
        .hint("要聊天就填 [llm].api_key（或 YQ_LLM_API_KEY）；只跑迁移与 Hub 冒烟可以不填");
    }
    let base = yq_redact::redact_secrets(cfg.llm.base_url.trim());
    Check::ok("模型配置", format!("已配密钥（模型 {model}，网关 {base}）"))
}

/// 人格文件这一项：没配不算问题（用内置默认），写坏了要提醒——那条路径是静默回退。
pub fn check_persona(path: &Path) -> Check {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => {
            return Check::ok("人格文件", "没有 persona.toml，用内置默认人格")
                .hint("想让它有自己的称呼与语气：yunqiagent persona set address 小云");
        }
    };
    match toml::from_str::<yq_core::persona::Persona>(&text) {
        Ok(persona) => Check::ok(
            "人格文件",
            format!(
                "{} 可解析（称呼 {}，v{}）",
                path.display(),
                persona.address,
                persona.version
            ),
        ),
        Err(e) => Check::warn(
            "人格文件",
            format!(
                "{} 解析失败：{}",
                path.display(),
                yq_redact::redact_secrets(&e.to_string())
            ),
        )
        .hint("改好 TOML；改好之前会静默用默认人格，你以为改了的地方其实没生效"),
    }
}

/// 连库并读出三项（连接 / pgvector / 迁移版本）。
///
/// 连接串还是模板值时三项一起 `skip`——那是「还没到判断的时候」，不是通过。
pub async fn database_checks(url: &str) -> Vec<Check> {
    if looks_like_placeholder(url) || url.trim().is_empty() {
        return vec![
            Check::skip("数据库连接", "连接串还没填，先跳过"),
            Check::skip("pgvector", "连接串还没填，先跳过"),
            Check::skip("迁移版本", "连接串还没填，先跳过"),
        ];
    }

    let pool = match tokio::time::timeout(CONNECT_TIMEOUT, yq_db::connect(url)).await {
        Ok(Ok(pool)) => pool,
        Ok(Err(e)) => {
            let detail = yq_redact::redact_secrets(&e.to_string());
            return vec![
                Check::fail("数据库连接", format!("连不上：{detail}")).hint(
                    "本机库：docker compose -f docker-compose.yml up -d；再核对 [database].url",
                ),
                Check::skip("pgvector", "库连不上，查不了"),
                Check::skip("迁移版本", "库连不上，查不了"),
            ];
        }
        Err(_) => {
            return vec![
                Check::fail(
                    "数据库连接",
                    format!("{} 秒内没有连上", CONNECT_TIMEOUT.as_secs()),
                )
                .hint("库没起或地址不通：docker compose -f docker-compose.yml up -d"),
                Check::skip("pgvector", "库连不上，查不了"),
                Check::skip("迁移版本", "库连不上，查不了"),
            ];
        }
    };

    vec![
        Check::ok("数据库连接", "连上了"),
        check_vector(&pool).await,
        check_migrations(&pool).await,
    ]
}

/// pgvector 扩展：记忆的向量检索这一路靠它，缺了 `001` 迁移就过不去。
async fn check_vector(pool: &sqlx::PgPool) -> Check {
    let row: Result<Option<(String,)>, _> =
        sqlx::query_as("SELECT extname FROM pg_extension WHERE extname = 'vector'")
            .fetch_optional(pool)
            .await;
    match row {
        Ok(Some(_)) => Check::ok("pgvector", "已安装 vector 扩展"),
        Ok(None) => Check::fail(
            "pgvector",
            "库里没有 vector 扩展（迁移 001 会建，说明它没跑过）",
        )
        .hint("镜像用 pgvector/pgvector:pg17，然后 yunqiagent migrate"),
        Err(e) => Check::warn(
            "pgvector",
            format!("查不到扩展：{}", yq_redact::redact_secrets(&e.to_string())),
        ),
    }
}

/// 迁移版本：库落后就提醒 `migrate`；库比二进制新则提醒「跑的是旧二进制」。
async fn check_migrations(pool: &sqlx::PgPool) -> Check {
    let embedded_max = yq_db::MIGRATOR.iter().map(|m| m.version).max();
    let row: Result<Option<(Option<i64>,)>, _> =
        sqlx::query_as("SELECT MAX(version)::bigint FROM _sqlx_migrations WHERE success")
            .fetch_optional(pool)
            .await;
    let db_max = match row {
        Ok(Some((max,))) => max,
        Ok(None) => None,
        Err(e) => {
            return Check::warn(
                "迁移版本",
                format!(
                    "读不到 _sqlx_migrations：{}",
                    yq_redact::redact_secrets(&e.to_string())
                ),
            )
            .hint("空库先跑一次 yunqiagent migrate");
        }
    };
    match (db_max, embedded_max) {
        (None, _) => {
            Check::warn("迁移版本", "库里还没有迁移记录（空库）").hint("yunqiagent migrate")
        }
        (Some(db), Some(top)) if db == top => {
            Check::ok("迁移版本", format!("{db} / {top}（已是最新）"))
        }
        (Some(db), Some(top)) if db < top => {
            Check::warn("迁移版本", format!("{db} / {top}（落后）")).hint("yunqiagent migrate")
        }
        (Some(db), Some(top)) => Check::warn(
            "迁移版本",
            format!("{db} / {top}（库比二进制新：这台机器跑的是旧二进制）"),
        )
        .hint("换上同一份二进制，别让旧程序去连新库"),
        (Some(db), None) => Check::warn("迁移版本", format!("{db}（二进制里没有内嵌迁移，异常）")),
    }
}

/// `yq doctor` 的完整清单。
///
/// `config_path` / `persona_path` / `home_dir` 由调用方传入，测试才好逐个换掉。
pub async fn run(config_path: &Path, persona_path: &Path, home_dir: Option<&Path>) -> Vec<Check> {
    let mut checks = Vec::new();

    checks.push(match home_dir {
        Some(dir) if dir.exists() => Check::ok("配置目录", dir.display().to_string()),
        Some(dir) => Check::warn("配置目录", format!("{} 还不存在", dir.display()))
            .hint("yunqiagent config --init 会建目录并写出模板"),
        None => Check::warn(
            "配置目录",
            "没有 HOME（Windows 上 CLI 会写到当前目录的 .yunqiagent，Worker 看 USERPROFILE，两边可能不一致）",
        )
        .hint("先设 HOME，CLI 与 Worker 才会看同一份配置"),
    });

    checks.push(check_config_file(config_path));

    let cfg = match read_config(config_path) {
        // 配置文件能解析时，程序仍会让环境变量覆盖个别项（`AppConfig::load_from`）。
        // 这里同样覆盖，doctor 检查的才是实际生效的配置。
        Ok(mut cfg) => {
            cfg.apply_env_overrides();
            cfg
        }
        // 解析失败时按程序真实行为回退环境变量，后面的检查才和实际跑起来一致。
        Err(_) => AppConfig::from_env(),
    };
    checks.push(check_database_url(&cfg.database.url));
    checks.push(check_llm(&cfg));
    checks.push(check_persona(persona_path));

    checks.extend(database_checks(&cfg.database.url).await);
    checks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yq-doctor-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn render_lists_each_check_with_its_hint() {
        let checks = vec![
            Check::ok("配置文件", "/tmp/x/config.toml 可解析"),
            Check::fail("数据库连接", "连不上").hint("docker compose up -d"),
        ];
        let text = render(&checks);
        assert!(text.contains("✅ 配置文件"), "{text}");
        assert!(text.contains("❌ 数据库连接"), "{text}");
        assert!(text.contains("→ 下一步：docker compose up -d"), "{text}");
    }

    #[test]
    fn exit_code_is_one_only_when_something_fails() {
        assert_eq!(exit_code(&[Check::ok("a", "x"), Check::warn("b", "y")]), 0);
        assert_eq!(exit_code(&[Check::skip("a", "x")]), 0);
        assert_eq!(
            exit_code(&[Check::warn("a", "x"), Check::fail("b", "y")]),
            1
        );
    }

    #[test]
    fn render_aligns_detail_column_across_cjk_and_ascii_names() {
        let checks = vec![
            Check::ok("数据库连接", "连上了"),
            Check::ok("pgvector", "已安装 vector 扩展"),
        ];
        let text = render(&checks);
        let detail_starts: Vec<usize> = text
            .lines()
            .filter(|line| line.starts_with('✅'))
            .filter_map(|line| {
                let at = line.find("连上了").or_else(|| line.find("已安装"))?;
                Some(display_width(&line[..at]))
            })
            .collect();
        assert_eq!(detail_starts.len(), 2, "{text}");
        assert_eq!(detail_starts[0], detail_starts[1], "{text}");
    }

    #[test]
    fn summary_counts_every_status() {
        let line = summary_line(&[
            Check::ok("a", "x"),
            Check::ok("b", "y"),
            Check::warn("c", "z"),
            Check::fail("d", "w"),
            Check::skip("e", "v"),
        ]);
        assert_eq!(line, "5 项检查：2 项通过、1 项提醒、1 项失败、1 项跳过");
    }

    #[test]
    fn placeholder_urls_are_recognised() {
        assert!(looks_like_placeholder(
            "postgres://<用户名>:<密码>@127.0.0.1:5432/yunqiagent"
        ));
        assert!(looks_like_placeholder("   "));
        assert!(!looks_like_placeholder(
            "postgres://yunqi:s3cret@127.0.0.1:5432/yunqiagent"
        ));
    }

    #[test]
    fn database_url_check_rejects_empty_placeholder_and_wrong_scheme() {
        assert_eq!(check_database_url("").status, Status::Fail);
        assert_eq!(
            check_database_url("postgres://<用户名>:<密码>@127.0.0.1:5432/yunqiagent").status,
            Status::Fail
        );
        assert_eq!(
            check_database_url("mysql://u:p@127.0.0.1:3306/yq").status,
            Status::Fail
        );
        let ok = check_database_url("postgres://yunqi:s3cret@127.0.0.1:5432/yunqiagent");
        assert_eq!(ok.status, Status::Ok);
        // 结论里不能出现口令。
        assert!(!ok.detail.contains("s3cret"), "{}", ok.detail);
    }

    #[test]
    fn missing_config_is_a_warning_not_a_blocker() {
        let dir = temp_dir("missing-config");
        let check = check_config_file(&dir.join("config.toml"));
        assert_eq!(check.status, Status::Warn);
        assert!(check.hint.unwrap_or_default().contains("config --init"));
    }

    #[test]
    fn broken_config_is_a_blocker_and_does_not_leak_values() {
        let dir = temp_dir("broken-config");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "[database]\nurl = \"postgres://u:p@127.0.0.1/db\"\n[llm]\napi_key = \"sk-very-secret-key\"\nbad = = broken\n",
        )
        .expect("写坏配置");
        let check = check_config_file(&path);
        assert_eq!(check.status, Status::Fail);
        assert!(
            !check.detail.contains("sk-very-secret-key"),
            "解析错误文本里可能带出配置行：{}",
            check.detail
        );
    }

    #[test]
    fn good_config_is_read_without_fallback() {
        let dir = temp_dir("good-config");
        let path = dir.join("config.toml");
        // 用模板本身当样本：`AppConfig` 的字段是必填的，手写半截 TOML 解析不过。
        let mut written = AppConfig::default();
        written.database.url = "postgres://yunqi:pw@127.0.0.1:5432/yunqiagent".to_string();
        written.llm.api_key = "k".to_string();
        std::fs::write(&path, written.to_toml_string()).expect("写配置");

        let cfg = read_config(&path).expect("应能解析");
        assert_eq!(
            cfg.database.url,
            "postgres://yunqi:pw@127.0.0.1:5432/yunqiagent"
        );
        assert_eq!(check_config_file(&path).status, Status::Ok);
    }

    #[test]
    fn llm_without_key_only_warns() {
        let mut cfg = AppConfig::default();
        cfg.llm.api_key = String::new();
        cfg.llm.model = "deepseek-chat".to_string();
        assert_eq!(check_llm(&cfg).status, Status::Warn);

        cfg.llm.api_key = "sk-x".to_string();
        let ok = check_llm(&cfg);
        assert_eq!(ok.status, Status::Ok);
        assert!(
            !ok.detail.contains("sk-x"),
            "密钥不能出现在输出里：{}",
            ok.detail
        );
    }

    #[test]
    fn missing_persona_is_fine_but_broken_persona_warns() {
        let dir = temp_dir("persona");
        let missing = dir.join("persona.toml");
        assert_eq!(check_persona(&missing).status, Status::Ok);

        std::fs::write(&missing, "address = [broken\n").expect("写坏 persona");
        let check = check_persona(&missing);
        assert_eq!(check.status, Status::Warn);
        assert!(check.detail.contains("解析失败"), "{}", check.detail);
    }

    #[tokio::test]
    async fn unreachable_database_fails_fast_and_skips_the_rest() {
        let checks = database_checks("postgres://u:p@127.0.0.1:1/yq_test").await;
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0].status, Status::Fail, "{:?}", checks[0]);
        assert_eq!(checks[1].status, Status::Skip);
        assert_eq!(checks[2].status, Status::Skip);
        // 「连不上」不是「跳过」——脚本里要能靠退出码发现。
        assert_eq!(exit_code(&checks), 1);
    }

    /// 真库用例（CI 的「PostgreSQL 真库用例」跑它，`--ignored`）。
    ///
    /// 三句 SQL 本身简单，但「自检说没问题」这句话必须由真库背书：连上、扩展在、
    /// 迁移是最新，三项都该是 `ok`，而不是因为查询写错而永远 `skip`/`warn`。
    #[tokio::test]
    #[ignore = "需要真库：YQ_TEST_DATABASE_URL 指向带 pgvector 的一次性库"]
    async fn doctor_reports_green_on_a_real_migrated_database() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("连真库");
        yq_db::run_migrations(&pool).await.expect("迁移真库");

        let checks = database_checks(&url).await;
        assert_eq!(checks.len(), 3);
        for check in &checks {
            assert_eq!(check.status, Status::Ok, "{check:?}");
        }
        assert!(checks[1].detail.contains("vector"), "{:?}", checks[1]);
        assert!(checks[2].detail.contains("已是最新"), "{:?}", checks[2]);
    }

    #[tokio::test]
    async fn placeholder_database_url_skips_instead_of_failing_twice() {
        let checks = database_checks("postgres://<用户名>:<密码>@127.0.0.1:5432/yunqiagent").await;
        assert_eq!(checks.len(), 3);
        assert!(checks.iter().all(|c| c.status == Status::Skip));
    }
}
