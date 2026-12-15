// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 首次启动引导（空配置 / 空库检测 + 模板生成 + `[life]` 默认策略与隐私边界说明）。
//!
//! 设计目标（对应 `docs/PRODUCT-GAPS.md` P-2 与 `docs/release-criteria.md`）：
//! 1. 检测到**空配置**（缺 `~/.yunqiagent/config.toml` 且未通过环境变量提供有效库/模型凭据，
//!    或数据库仍是占位 `<用户名>:<密码>`）时，快速给出清晰中文引导，不再拿占位用户名撞库报晦涩错误；
//! 2. 检测到**空库**（尚未迁移 `UnmigratedEmpty` 或刚迁移完成、零会话零记忆 `MigratedEmpty`）时，
//!    给出对应的迁移步骤或首次欢迎引导；已有数据的老库零噪音；
//! 3. 所有首次引导均完整包含三要素：
//!    - 配置模板生成（`yunqiagent config --init` / `config --init --enable-life`）
//!    - 如何开启生活系统（出厂默认 `[life].enabled = false`，一键 `yunqiagent life enable`）
//!    - 隐私边界与随时可关闭/清空声明（本地存储无遥测、白名单只读抓取、日预算与勿扰窗、
//!      `yunqiagent life disable` / `YQ_LIFE_ENABLED=false` / `yunqiagent life clear all --yes`）。

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::config::{AppConfig, DEFAULT_PLACEHOLDER_DB_URL};

/// 配置文件与关键凭据的启动就绪状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigStartupState {
    pub config_path: PathBuf,
    pub config_file_exists: bool,
    pub db_unconfigured: bool,
    pub llm_key_missing: bool,
    pub life_enabled: bool,
    pub life_section_present: bool,
}

impl ConfigStartupState {
    /// 是否属于「空配置」首次启动（配置文件不存在，且数据库或 LLM 凭据尚未配置）。
    pub fn is_empty_config(&self) -> bool {
        !self.config_file_exists && (self.db_unconfigured || self.llm_key_missing)
    }

    /// 是否缺少必填启动项（用于决定启动前是否拦截并输出引导）。
    pub fn missing_required(&self, require_llm_key: bool) -> bool {
        self.db_unconfigured || (require_llm_key && self.llm_key_missing)
    }
}

/// 数据库在启动时刻的空库状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbStartupState {
    /// 空库或尚未运行 `yunqiagent migrate`（`_sqlx_migrations` 不存在、成功记录为 0 或核心表缺失）。
    UnmigratedEmpty,
    /// 已完成迁移，但尚未产生任何会话或记忆的新建空库。
    MigratedEmpty { applied_migrations: i64 },
    /// 已有历史会话或记忆的在用库（静默，不打扰老用户）。
    Populated {
        applied_migrations: i64,
        session_count: i64,
        memory_count: i64,
    },
}

/// 判断数据库连接串是否仍为空值或默认占位模板。
pub fn is_placeholder_db_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.is_empty()
        || trimmed == DEFAULT_PLACEHOLDER_DB_URL
        || trimmed.contains("<用户名>")
        || trimmed.contains("<密码>")
}

/// 检查当前配置状态（纯只读，绝不创建或修改任何文件）。
pub fn inspect_config_state(config_path: &Path, cfg: &AppConfig) -> ConfigStartupState {
    ConfigStartupState {
        config_path: config_path.to_path_buf(),
        config_file_exists: config_path.is_file(),
        db_unconfigured: is_placeholder_db_url(&cfg.database.url),
        llm_key_missing: cfg.llm.api_key.trim().is_empty(),
        life_enabled: cfg.life_enabled(),
        life_section_present: cfg.life.is_some(),
    }
}

/// 纯函数：依据迁移数、会话数与记忆数归类数据库空库状态（便于无库单元测试）。
pub fn classify_db_state(
    applied_migrations: Option<i64>,
    session_count: i64,
    memory_count: i64,
) -> DbStartupState {
    match applied_migrations {
        None | Some(0) => DbStartupState::UnmigratedEmpty,
        Some(applied) if applied < 0 => DbStartupState::UnmigratedEmpty,
        Some(applied) if session_count <= 0 && memory_count <= 0 => DbStartupState::MigratedEmpty {
            applied_migrations: applied,
        },
        Some(applied) => DbStartupState::Populated {
            applied_migrations: applied,
            session_count,
            memory_count,
        },
    }
}

/// 探测数据库在迁移前是否为空库（未创建 `_sqlx_migrations` 或成功迁移数为 0）。
pub async fn is_unmigrated_db(pool: &sqlx::PgPool) -> bool {
    match sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*)::bigint FROM _sqlx_migrations WHERE success",
    )
    .fetch_one(pool)
    .await
    {
        Ok(count) => count <= 0,
        Err(_) => true,
    }
}

/// 探测已连接数据库的空库状态（只读查询）。
pub async fn detect_db_state(pool: &sqlx::PgPool) -> DbStartupState {
    let applied = match sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*)::bigint FROM _sqlx_migrations WHERE success",
    )
    .fetch_one(pool)
    .await
    {
        Ok(count) if count > 0 => count,
        _ => return DbStartupState::UnmigratedEmpty,
    };

    let counts: Result<(i64, i64), _> = sqlx::query_as(
        "SELECT (SELECT COUNT(*)::bigint FROM sessions), (SELECT COUNT(*)::bigint FROM memories)",
    )
    .fetch_one(pool)
    .await;

    match counts {
        Ok((session_count, memory_count)) => {
            classify_db_state(Some(applied), session_count, memory_count)
        }
        Err(_) => DbStartupState::UnmigratedEmpty,
    }
}

/// 生成 `yunqiagent config --init [--enable-life]` 落盘的配置模板文本。
///
/// 在 `AppConfig::to_toml_string()` 之后追加带注释的 `[life]` 段（避免触发 `LifeConfig`
/// 标量/子表顺序限制，同时让用户一眼看清 `[life]` 默认策略、开关命令与隐私边界）。
pub fn render_config_template(cfg: &AppConfig, enable_life: bool) -> String {
    let life_flag = if enable_life { "true" } else { "false" };
    format!(
        "# yunqiagent 配置（照 Hermes 章法：配置与代码分离）\n\
         # 权限应为 0600。密钥只住此文件，绝不进项目目录与仓库。\n\
         # 生成后请把 [database].url 与 [llm].api_key 填成你的实际配置，然后运行 `yunqiagent migrate`。\n\n\
         {}\n\
         # ── 生活系统 / 心迹（Life Loop）──\n\
         # 默认策略：出厂默认关闭（enabled = false），零后台唤醒、零意外外发与费用。\n\
         # 一键开启：yunqiagent life enable（或改为 enabled = true 后重启 serve）\n\
         # 随时关闭：yunqiagent life disable 或设置环境变量 YQ_LIFE_ENABLED=false\n\
         # 隐私边界：数据仅存你自己的 PostgreSQL 与本机 ~/.yunqiagent/，无遥测；开启后仅只读抓取\n\
         #          [life].whitelist 公开域名，受日预算与勿扰窗约束；清空记录：yunqiagent life clear all --yes\n\
         [life]\n\
         enabled = {}\n",
        cfg.to_toml_string(),
        life_flag
    )
}

/// 统一的「生活系统默认策略 + 隐私边界与可关闭声明」段落。
fn life_and_privacy_section(life_enabled: bool) -> String {
    let status_line = if life_enabled {
        "  • 当前状态：已开启（[life].enabled = true）；重启 `yunqiagent serve` / `serve-official` 后生效。"
    } else {
        "  • 默认策略：出厂默认关闭（[life].enabled = false）—— 未经你允许不会后台唤醒、联网或主动发消息，零后台费用。"
    };
    format!(
        "2) 生活系统（心迹 / [life]）开启方式：\n\
         {status_line}\n\
         \x20 • 一键开启：`yunqiagent life enable`（或初始化模板时一步开启：`yunqiagent config --init --enable-life`）。\n\
         \x20 • 受控试跑：开启后可先运行 `yunqiagent life run-once` 验证单轮效果，用 `yunqiagent life status` 查看今日预算。\n\
         \n\
         3) 隐私边界与随时可关闭声明：\n\
         \x20 • 本地可控、无遥测：记忆、会话、心迹与密钥仅存放在你自己的 PostgreSQL 与本机 ~/.yunqiagent/（权限 0600），绝不上报第三方遥测，密钥绝不进项目目录。\n\
         \x20 • 联网与外发边界：开启 [life] 后仅以只读 GET 访问 [life].whitelist 白名单公开页面，受日预算（[life.caps]）与勿扰窗（[life.quiet_hours]）硬约束；对外主动分享需显式配置收件人。\n\
         \x20 • 随时可关闭与清空：随时执行 `yunqiagent life disable`（或设置环境变量 `YQ_LIFE_ENABLED=false`）立即停用（关闭态零唤醒、零 DB IO、零模型调用）；如需清除历史心迹记录，执行 `yunqiagent life clear all --yes`。"
    )
}

/// 渲染「空配置 / 缺失必填项」的首次启动引导文案。
pub fn render_empty_config_guide(state: &ConfigStartupState, entry_name: &str) -> String {
    let mut missing = Vec::new();
    if !state.config_file_exists {
        missing.push(format!("未找到配置文件 {}", state.config_path.display()));
    }
    if state.db_unconfigured {
        missing.push("数据库 [database].url 仍为占位值（或未设置 DATABASE_URL）".to_string());
    }
    if state.llm_key_missing {
        missing.push("模型密钥 [llm].api_key 为空（或未设置 YQ_LLM_API_KEY）".to_string());
    }
    let reason = if missing.is_empty() {
        "尚未完成初始化配置".to_string()
    } else {
        missing.join("；")
    };

    format!(
        "═══════════════════════════════════════════\n\
         \x20 yunqiagent 首次启动引导（{entry_name}）\n\
         ═══════════════════════════════════════════\n\
         检测到空配置 / 未就绪项：{reason}\n\
         \n\
         1) 生成配置模板并初始化数据库：\n\
         \x20 • 生成模板：`yunqiagent config --init`（写入 {}，权限 0600，已存在不覆盖）\n\
         \x20 • 填写模板中的 `[database].url` 与 `[llm].api_key`（或通过 `DATABASE_URL`、`YQ_LLM_BASE_URL`、`YQ_LLM_MODEL`、`YQ_LLM_API_KEY` 传入）\n\
         \x20 • 初始化库：`yunqiagent migrate`（或用 `bash scripts/quickstart.sh` 一键起 Docker 库、迁移并进 REPL）\n\
         \n\
         {}\n\
         ═══════════════════════════════════════════",
        state.config_path.display(),
        life_and_privacy_section(state.life_enabled)
    )
}

/// 渲染 `yunqiagent config --init [--enable-life]` 成功后的引导提示。
pub fn render_config_init_guide(config_path: &Path, life_enabled: bool) -> String {
    format!(
        "✅ 已生成配置模板: {}\n\
         \x20  请按以下三步完成首次启动：\n\
         1) 编辑 `[database].url` 与 `[llm].api_key`（或用环境变量覆盖），然后运行 `yunqiagent migrate` 初始化数据库，即可进入 `yunqiagent repl` / `gateway` / `serve`。\n\
         {}\n",
        config_path.display(),
        life_and_privacy_section(life_enabled)
    )
}

/// 渲染空库状态对应的首次启动引导（未迁移空库或新建空库）；已有数据老库返回 `None`。
pub fn render_empty_db_guide(
    db_state: &DbStartupState,
    cfg_state: &ConfigStartupState,
) -> Option<String> {
    match db_state {
        DbStartupState::UnmigratedEmpty => {
            let tpl_tip = if cfg_state.config_file_exists {
                format!(
                    "配置文件已存在：{}（可用 `yunqiagent config` 查看当前生效值）",
                    cfg_state.config_path.display()
                )
            } else {
                format!(
                    "如需固定本机配置，请运行 `yunqiagent config --init` 生成模板（{}）",
                    cfg_state.config_path.display()
                )
            };
            Some(format!(
                "═══════════════════════════════════════════\n\
                 \x20 yunqiagent 首次启动引导（检测到未初始化空库）\n\
                 ═══════════════════════════════════════════\n\
                 数据库连接已通，但尚未检测到迁移记录（空库）。\n\
                 \n\
                 1) 初始化数据库与配置模板：\n\
                 \x20 • 先运行 `yunqiagent migrate` 应用内嵌迁移（001–029），再重新启动本命令。\n\
                 \x20 • {tpl_tip}\n\
                 \n\
                 {}\n\
                 ═══════════════════════════════════════════",
                life_and_privacy_section(cfg_state.life_enabled)
            ))
        }
        DbStartupState::MigratedEmpty { applied_migrations } => {
            let tpl_tip = if cfg_state.config_file_exists {
                format!("配置文件：{}", cfg_state.config_path.display())
            } else {
                "当前通过环境变量运行；如需固定配置，可随时运行 `yunqiagent config --init` 生成模板。".to_string()
            };
            Some(format!(
                "── 首次启动引导（新建空库 · 已应用 {applied_migrations} 项迁移，0 条会话 / 0 条记忆）──\n\
                 1) 配置与持久化：{tpl_tip}\n\
                 {}",
                life_and_privacy_section(cfg_state.life_enabled)
            ))
        }
        DbStartupState::Populated { .. } => None,
    }
}

/// 渲染「空库首次执行 `yunqiagent migrate` 完成后」的引导提示。
pub fn render_first_migrate_guide(cfg_state: &ConfigStartupState) -> String {
    let tpl_tip = if cfg_state.config_file_exists {
        format!(
            "配置文件：{}（可运行 `yunqiagent config` 核对当前生效配置）",
            cfg_state.config_path.display()
        )
    } else {
        "当前尚未生成本地配置文件；如需固定配置，请运行 `yunqiagent config --init` 生成模板。"
            .to_string()
    };
    format!(
        "\n── 首次启动引导（新库初始化完成）──\n\
         1) 配置与开始对话：\n\
         \x20 • {tpl_tip}\n\
         \x20 • 现在可运行 `yunqiagent repl`（或 `tui` / `gateway` / `serve`）开始对话。\n\
         {}\n",
        life_and_privacy_section(cfg_state.life_enabled)
    )
}

/// 启动前守门：空配置/缺失必填凭据时立即返回可读的首次启动引导，避免拿占位连接串撞库。
pub fn ensure_startup_config_ready(
    cfg: &AppConfig,
    require_llm_key: bool,
    entry_name: &str,
) -> Result<()> {
    let state = inspect_config_state(&AppConfig::default_path(), cfg);
    if state.missing_required(require_llm_key) {
        anyhow::bail!("{}", render_empty_config_guide(&state, entry_name));
    }
    Ok(())
}

/// 连库后检查空库状态：未迁移空库直接报错引导运行 `migrate`，新建空库返回欢迎引导文案，老库返回 `None`。
pub async fn check_db_onboarding(pool: &sqlx::PgPool, cfg: &AppConfig) -> Result<Option<String>> {
    let cfg_state = inspect_config_state(&AppConfig::default_path(), cfg);
    let db_state = detect_db_state(pool).await;
    match db_state {
        DbStartupState::UnmigratedEmpty => {
            let msg = render_empty_db_guide(&db_state, &cfg_state)
                .unwrap_or_else(|| "数据库尚未迁移，请先运行 `yunqiagent migrate`".to_string());
            anyhow::bail!("{msg}");
        }
        DbStartupState::MigratedEmpty { .. } => Ok(render_empty_db_guide(&db_state, &cfg_state)),
        DbStartupState::Populated { .. } => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_db_url_detection_covers_default_empty_and_real_urls() {
        assert!(is_placeholder_db_url(""));
        assert!(is_placeholder_db_url("   "));
        assert!(is_placeholder_db_url(DEFAULT_PLACEHOLDER_DB_URL));
        assert!(is_placeholder_db_url(
            "postgres://<用户名>:secret@127.0.0.1:5432/yunqiagent"
        ));
        assert!(is_placeholder_db_url(
            "postgres://yunqi:<密码>@127.0.0.1:5432/yunqiagent"
        ));
        assert!(!is_placeholder_db_url(
            "postgres://yunqi:realpass@127.0.0.1:5432/yunqiagent"
        ));
    }

    #[test]
    fn config_state_identifies_empty_and_ready_configurations() {
        let missing_path = Path::new("/nonexistent/yq-b13-test/config.toml");
        let default_cfg = AppConfig::default();
        let st = inspect_config_state(missing_path, &default_cfg);
        assert!(st.is_empty_config());
        assert!(st.db_unconfigured);
        assert!(st.llm_key_missing);
        assert!(!st.life_enabled);
        assert!(st.missing_required(false));
        assert!(st.missing_required(true));

        let mut env_ready = AppConfig::default();
        env_ready.database.url = "postgres://u:p@127.0.0.1:5432/db".into();
        env_ready.llm.api_key = "sk-test-token".into();
        let st_ready = inspect_config_state(missing_path, &env_ready);
        assert!(!st_ready.is_empty_config());
        assert!(!st_ready.missing_required(false));
        assert!(!st_ready.missing_required(true));
    }

    #[test]
    fn db_state_classification_handles_unmigrated_migrated_empty_and_populated() {
        assert_eq!(
            classify_db_state(None, 0, 0),
            DbStartupState::UnmigratedEmpty
        );
        assert_eq!(
            classify_db_state(Some(0), 0, 0),
            DbStartupState::UnmigratedEmpty
        );
        assert_eq!(
            classify_db_state(Some(29), 0, 0),
            DbStartupState::MigratedEmpty {
                applied_migrations: 29
            }
        );
        assert_eq!(
            classify_db_state(Some(29), 2, 0),
            DbStartupState::Populated {
                applied_migrations: 29,
                session_count: 2,
                memory_count: 0
            }
        );
        assert_eq!(
            classify_db_state(Some(29), 0, 5),
            DbStartupState::Populated {
                applied_migrations: 29,
                session_count: 0,
                memory_count: 5
            }
        );
    }

    #[test]
    fn empty_db_guides_include_migrate_template_life_and_privacy_while_populated_is_silent() {
        let cfg_state = inspect_config_state(
            Path::new("/tmp/nonexistent/config.toml"),
            &AppConfig::default(),
        );

        let unmigrated =
            render_empty_db_guide(&DbStartupState::UnmigratedEmpty, &cfg_state).expect("应有引导");
        for kw in [
            "未初始化空库",
            "yunqiagent migrate",
            "yunqiagent config --init",
            "yunqiagent life enable",
            "yunqiagent life disable",
            "YQ_LIFE_ENABLED=false",
            "隐私",
            "无遥测",
        ] {
            assert!(
                unmigrated.contains(kw),
                "未迁移空库引导缺少 `{kw}`:\n{unmigrated}"
            );
        }

        let migrated_empty = render_empty_db_guide(
            &DbStartupState::MigratedEmpty {
                applied_migrations: 29,
            },
            &cfg_state,
        )
        .expect("新建空库应给出欢迎引导");
        for kw in [
            "新建空库",
            "29",
            "yunqiagent config --init",
            "yunqiagent life enable",
            "yunqiagent life disable",
            "隐私",
        ] {
            assert!(
                migrated_empty.contains(kw),
                "新建空库引导缺少 `{kw}`:\n{migrated_empty}"
            );
        }

        let populated = render_empty_db_guide(
            &DbStartupState::Populated {
                applied_migrations: 29,
                session_count: 3,
                memory_count: 10,
            },
            &cfg_state,
        );
        assert!(populated.is_none(), "已有数据的老库不应打印首启引导噪音");
    }

    #[test]
    fn render_config_template_roundtrips_for_both_life_default_off_and_enable_life() {
        let cfg = AppConfig::default();

        let off_text = render_config_template(&cfg, false);
        let parsed_off: AppConfig =
            toml::from_str(&off_text).expect("默认模板必须能无损反序列化为 AppConfig");
        assert!(
            !parsed_off.life_enabled(),
            "默认模板 [life].enabled 必须为 false"
        );
        assert!(off_text.contains("enabled = false"));
        assert!(!off_text.contains("[mcp]") && !off_text.contains("mcp_servers.toml"));

        let on_text = render_config_template(&cfg, true);
        let parsed_on: AppConfig =
            toml::from_str(&on_text).expect("开启生活系统模板必须能无损反序列化为 AppConfig");
        assert!(
            parsed_on.life_enabled(),
            "--enable-life 模板 [life].enabled 必须为 true"
        );
        assert!(on_text.contains("enabled = true"));

        // `life enable` / `life disable` 文本改写与模板无缝兼容并保留注释
        let toggled_on = crate::life_cli::set_life_enabled_text(&off_text, true);
        let parsed_toggled_on: AppConfig = toml::from_str(&toggled_on).unwrap();
        assert!(parsed_toggled_on.life_enabled());
        assert!(toggled_on.contains("隐私边界"));

        let toggled_off = crate::life_cli::set_life_enabled_text(&toggled_on, false);
        let parsed_toggled_off: AppConfig = toml::from_str(&toggled_off).unwrap();
        assert!(!parsed_toggled_off.life_enabled());
        assert!(toggled_off.contains("隐私边界"));
    }
}
