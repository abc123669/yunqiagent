// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yunqiagent `persona` —— 声音与称呼的读写入口（能力清单第 4 项）。
//!
//! ## 为什么需要它
//! `Persona` 的六个字段会进固定区（`yq_core::persona::Persona::render`），
//! 但过去想调语气只有一条路：手写 `~/.yunqiagent/persona.toml`，写错了
//! 就静默回退默认值（`load_persona` 解析失败只 warn）。伙伴要能"被调教"，
//! 「看」和「改」得是两条能自己摸到的命令。
//!
//! ## 三条纪律
//!   · **只动点名的那个键**：用 `toml_edit` 保格式改写，文件里的注释、
//!     键顺序、其它段原样留下；不用 `toml::to_string` 整份重排；
//!   · **不合法不落盘**：改完先按 `Persona` 反序列化校验，失败就报错返回，
//!     原文件一个字节都不动；
//!   · **落盘不半截**：写同目录临时文件再 `rename`，权限收紧到 0600。
//!
//! ## 不做的
//! 运行中的会话不会当场换掉固定区 —— 固定区在会话内必须稳定（KV-cache
//! 纪律）；换人格的生效点是下一场会话：REPL 的 `/new` 会重新读文件，
//! 其余入口是下次启动。`set` 的提示里会写明这一点。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use yq_core::persona::{Persona, PersonaPatch, PersonaStore};

/// `yq persona` 的子命令。
#[derive(Subcommand, Debug)]
pub enum PersonaAction {
    /// 显示当前 persona：文件路径、是否落到磁盘、以及模型在固定区里看到的样子
    Show,
    /// 覆盖一个字段（单值字段给值；集合字段用逗号或分号分隔）
    Set {
        /// address / tone / language / name / title / self_claim / greeting / style 或列表字段
        field: String,
        /// 新值；集合字段支持 `,` `，` `;` `；` 分隔
        value: String,
    },
    /// 往集合字段追加一条（已存在则什么都不改）
    Add {
        /// forbidden_words / preferences / extra_rules / traits / speaking_examples / boundaries / ooc_fallbacks
        field: String,
        /// 要追加的一条
        value: String,
    },
    /// 从集合字段删掉一条（不存在则什么都不改）
    Remove {
        /// forbidden_words / preferences / extra_rules / traits / speaking_examples / boundaries / ooc_fallbacks
        field: String,
        /// 要删掉的那一条（按整条精确匹配）
        value: String,
    },
    /// 应用内置人格预设（default / hutao / calm_engineer）
    Preset {
        /// 预设名称：default / hutao / calm_engineer
        name: String,
    },
    /// 查看用户与 AI 自维护人格的变更审计日志
    History {
        /// 最多显示条数
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// 一键回滚人格设定（默认回滚最近一次变更，也可指定目标版本号）
    Rollback {
        /// 可选目标版本号（如 `--version 2`）；省略则回滚到上一版
        #[arg(long)]
        version: Option<u32>,
        /// 回滚原因（记入审计日志）
        #[arg(long, default_value = "CLI 一键回滚")]
        reason: String,
    },
}

/// 字段类型：单值还是列表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    Scalar,
    List,
}

/// 可写字段清单的文本形式，报错时直接展示。
const FIELDS: &str = "address / tone / language / name / title / self_claim / greeting / style / forbidden_words / preferences / extra_rules / traits / speaking_examples / boundaries / ooc_fallbacks";

fn field_kind(field: &str) -> Option<FieldKind> {
    match field {
        "address" | "tone" | "language" | "name" | "title" | "self_claim" | "greeting"
        | "style" => Some(FieldKind::Scalar),
        "forbidden_words" | "preferences" | "extra_rules" | "traits" | "speaking_examples"
        | "boundaries" | "ooc_fallbacks" => Some(FieldKind::List),
        _ => None,
    }
}

/// 集合字段的输入切分：半角/全角逗号、半角/全角分号都算分隔符，去空白、丢空项。
fn split_list(value: &str) -> Vec<String> {
    value
        .split(['，', ',', '；', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `set`：整体覆盖一个字段。
fn set_field(doc: &mut toml_edit::DocumentMut, field: &str, value: &str) -> Result<()> {
    match field_kind(field) {
        Some(FieldKind::Scalar) => {
            let v = value.trim();
            if v.is_empty() {
                bail!("{field} 不能设成空值（单值字段要一个非空字符串）");
            }
            doc[field] = toml_edit::value(v);
        }
        Some(FieldKind::List) => {
            let items = split_list(value);
            if items.is_empty() {
                bail!("{field} 至少要一个值（逗号或分号分隔）");
            }
            let mut arr = toml_edit::Array::new();
            for item in &items {
                arr.push(item.as_str());
            }
            doc[field] = toml_edit::value(arr);
        }
        None => bail!("未知字段 `{field}`；可写的有 {FIELDS}"),
    }
    Ok(())
}

/// 取集合字段的可变数组；字段不存在就先建一个空数组。
fn list_mut<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    field: &str,
) -> Result<&'a mut toml_edit::Array> {
    match field_kind(field) {
        Some(FieldKind::List) => {}
        Some(FieldKind::Scalar) => bail!("{field} 是单值字段，请用 `set` 覆盖"),
        None => bail!("未知字段 `{field}`；集合字段有 forbidden_words / preferences / extra_rules"),
    }
    if doc.get(field).is_none() {
        doc[field] = toml_edit::value(toml_edit::Array::new());
    }
    doc.get_mut(field)
        .and_then(|item| item.as_array_mut())
        .with_context(|| format!("{field} 在文件里不是数组，先手动改回 `{field} = [\"…\"]`"))
}

/// `add`：追一条，已存在则不动。返回 true 表示真的写了。
fn add_item(doc: &mut toml_edit::DocumentMut, field: &str, value: &str) -> Result<bool> {
    let item = value.trim();
    if item.is_empty() {
        bail!("要追加的值不能为空");
    }
    let arr = list_mut(doc, field)?;
    if arr.iter().any(|v| v.as_str() == Some(item)) {
        return Ok(false);
    }
    arr.push(item);
    Ok(true)
}

/// `remove`：删一条（整条精确匹配）。返回 true 表示真的删了。
fn remove_item(doc: &mut toml_edit::DocumentMut, field: &str, value: &str) -> Result<bool> {
    let item = value.trim();
    if item.is_empty() {
        bail!("要删的值不能为空");
    }
    let arr = list_mut(doc, field)?;
    let before = arr.len();
    let mut kept = toml_edit::Array::new();
    for v in arr.iter() {
        if v.as_str() == Some(item) {
            continue;
        }
        kept.push(v.clone());
    }
    if kept.len() == before {
        return Ok(false);
    }
    *arr = kept;
    Ok(true)
}

/// 读文件成可保格式改写的文档；文件不存在就给空文档（下面各字段都有默认值兜底）。
fn load_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .parse::<toml_edit::DocumentMut>()
            .with_context(|| format!("{} 不是合法的 TOML，先修好它再改", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml_edit::DocumentMut::new()),
        Err(e) => Err(e).with_context(|| format!("读不了 {}", path.display())),
    }
}

/// 校验并原子落盘。
fn save_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<()> {
    let text = doc.to_string();
    // 校验：改完必须还能被 Persona 解析。写坏了也别覆盖原文件。
    toml::from_str::<Persona>(&text)
        .context("改完的 persona 过不了类型校验，未写入（原文件未改动）")?;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("建不了目录 {}", parent.display()))?;
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("persona.toml");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text.as_bytes())
        .with_context(|| format!("写不了临时文件 {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("替换 {} 失败", path.display()));
    }
    Ok(())
}

/// persona 文件路径（与 `main::dirs_persona_path` 同一口径）。
fn persona_path() -> PathBuf {
    crate::dirs_persona_path()
}

/// 当前文件里的 persona；文件缺失或解析失败时按 `main::load_persona` 的同一口径回退。
fn effective_persona(path: &Path) -> (Persona, bool) {
    match std::fs::read_to_string(path) {
        Ok(text) => match toml::from_str::<Persona>(&text) {
            Ok(p) => (p, true),
            Err(_) => (Persona::default(), false),
        },
        Err(_) => (Persona::default(), false),
    }
}

fn cmd_show() -> Result<()> {
    let path = persona_path();
    let exists = path.exists();
    let (persona, parsed) = effective_persona(&path);

    println!("persona 文件: {}", path.display());
    if !exists {
        println!("  状态: 不存在 —— 现在用的是默认值");
    } else if !parsed {
        println!("  ⚠️ 状态: 文件存在但解析失败 —— 现在用的是默认值（改之前先修文件）");
    } else {
        println!("  状态: 已生效");
    }
    println!();
    println!("固定区里长这样（模型看到的就是这份）:");
    for line in persona.render().lines() {
        println!("  {line}");
    }
    println!();
    println!("改一个字段: yq persona set tone 戏谑");
    println!("追加偏好:   yq persona add preferences 回答先给结论");
    println!(
        "改完在 REPL 里输 /new（或下次启动 repl / serve）生效，会话内固定区不变，保 KV-cache。"
    );
    Ok(())
}

/// `yq persona …` 的入口。
pub fn cmd_persona(action: PersonaAction) -> Result<()> {
    let path = persona_path();
    let store = PersonaStore::new(&path);
    match action {
        PersonaAction::Show => cmd_show(),
        PersonaAction::Set { field, value } => {
            let mut doc = load_doc(&path)?;
            set_field(&mut doc, &field, &value)?;
            save_doc(&path, &doc)?;
            println!("✅ {field} 已改成: {}", value.trim());
            println!("   文件: {}（REPL 里 /new 或下次启动生效）", path.display());
            Ok(())
        }
        PersonaAction::Add { field, value } => {
            let mut doc = load_doc(&path)?;
            let changed = add_item(&mut doc, &field, &value)?;
            if changed {
                save_doc(&path, &doc)?;
                println!(
                    "✅ {field} 已追加: {}（REPL 里 /new 或下次启动生效）",
                    value.trim()
                );
            } else {
                println!("已存在，未改动: {field} 里已有「{}」", value.trim());
            }
            Ok(())
        }
        PersonaAction::Remove { field, value } => {
            let mut doc = load_doc(&path)?;
            let changed = remove_item(&mut doc, &field, &value)?;
            if changed {
                save_doc(&path, &doc)?;
                println!(
                    "✅ {field} 已删掉: {}（REPL 里 /new 或下次启动生效）",
                    value.trim()
                );
            } else {
                println!("没找到，未改动: {field} 里没有「{}」", value.trim());
            }
            Ok(())
        }
        PersonaAction::Preset { name } => {
            let updated = store
                .apply_patch(
                    "cli",
                    &format!("CLI 切换预设 {name}"),
                    PersonaPatch::ApplyPreset {
                        preset: name.clone(),
                    },
                )
                .map_err(|e| anyhow::anyhow!(e))?;
            println!(
                "✅ 已应用人格预设 `{}`（name={}，version=v{}）",
                name, updated.name, updated.version
            );
            println!("   文件: {}（REPL 里 /new 或下次启动生效）", path.display());
            Ok(())
        }
        PersonaAction::History { limit } => {
            let entries = store.history(limit);
            if entries.is_empty() {
                println!("暂无人格变更审计记录（{}）", store.history_path().display());
            } else {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            }
            Ok(())
        }
        PersonaAction::Rollback { version, reason } => {
            let restored = store
                .rollback("cli", &reason, version)
                .map_err(|e| anyhow::anyhow!(e))?;
            println!(
                "✅ 已回滚人格设定（version=v{}，name={}，tone={}，address={}）",
                restored.version, restored.name, restored.tone, restored.address
            );
            println!("   文件: {}（下次启动生效）", path.display());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> toml_edit::DocumentMut {
        text.parse().expect("测试输入必须是合法 TOML")
    }

    #[test]
    fn set_scalar_keeps_comments_and_other_keys() {
        let mut d = doc("# 我自己写的注释\ntone = \"平实\"\nmood = \"warm\" # 未来的字段\n");
        set_field(&mut d, "tone", " 戏谑 ").unwrap();
        let text = d.to_string();
        assert!(text.contains("# 我自己写的注释"));
        assert!(text.contains("mood = \"warm\""));
        let p: Persona = toml::from_str(&text).unwrap();
        assert_eq!(p.tone, "戏谑");
    }

    #[test]
    fn set_list_splits_both_widths_and_keeps_order() {
        let mut d = doc("");
        set_field(&mut d, "forbidden_words", "废话，套话; 嗯；啊").unwrap();
        let p: Persona = toml::from_str(&d.to_string()).unwrap();
        assert_eq!(p.forbidden_words, vec!["废话", "套话", "嗯", "啊"]);
    }

    #[test]
    fn add_is_idempotent() {
        let mut d = doc("preferences = [\"先给结论\"]\n");
        assert!(!add_item(&mut d, "preferences", "先给结论").unwrap());
        assert!(add_item(&mut d, "preferences", "少用列表").unwrap());
        let p: Persona = toml::from_str(&d.to_string()).unwrap();
        assert_eq!(p.preferences, vec!["先给结论", "少用列表"]);
    }

    #[test]
    fn remove_matches_whole_item_only() {
        let mut d = doc("extra_rules = [\"不要客套\", \"不要客套话\"]\n");
        assert!(remove_item(&mut d, "extra_rules", "不要客套").unwrap());
        let p: Persona = toml::from_str(&d.to_string()).unwrap();
        assert_eq!(p.extra_rules, vec!["不要客套话"]);
        assert!(!remove_item(&mut d, "extra_rules", "不要客套").unwrap());
    }

    #[test]
    fn unknown_field_is_rejected() {
        let mut d = doc("");
        let err = set_field(&mut d, "mood", "warm").unwrap_err().to_string();
        assert!(err.contains("未知字段"));
        let err = add_item(&mut d, "tone", "x").unwrap_err().to_string();
        assert!(err.contains("单值字段"));
    }

    #[test]
    fn empty_scalar_is_rejected() {
        let mut d = doc("");
        assert!(set_field(&mut d, "address", "   ").is_err());
    }

    #[test]
    fn broken_document_is_not_overwritten() {
        // 文件里有非数组的同名字段 → 拒绝改写，而不是把它悄悄换掉
        let mut d = doc("preferences = \"先给结论\"\n");
        assert!(add_item(&mut d, "preferences", "少用列表").is_err());
    }
}
