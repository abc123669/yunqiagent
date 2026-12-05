//! persona 系统 —— 进固定区的角色设定（完全由 `~/.yunqiagent/persona.toml` 驱动）
//!
//! 硬性约束：
//!   · 所有字段固定；集合字段一律用 `Vec` 保序
//!   · **禁止 HashMap / HashSet / BTreeMap**
//!   · `render()` 的输出格式与字段顺序**写死在代码里**，保证 KV-cache 固定区字节稳定
//!   · 配置文件缺失或字段不全时有合理回落，绝不崩溃

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// persona 设定。
///
/// 全部字段均支持省略（`#[serde(default)]`），支持最小配置（仅写 `address` / `tone`）
/// 或完整角色卡配置（`name` / `title` / `style` / `traits` / `greeting` / `start` 等）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Persona {
    /// 角色开场引导语（可选，如「你现在扮演……并始终保持角色。」）
    #[serde(default, alias = "role", alias = "description")]
    pub intro: String,
    /// 角色名称（渲染为 `NAME`）
    #[serde(default)]
    pub name: String,
    /// 角色身份 / 头衔（渲染为 `TITLE`）
    #[serde(default)]
    pub title: String,
    /// 自称方式（渲染为 `SELF_CLAIM`）
    #[serde(default)]
    pub self_claim: String,
    /// 对用户的称呼方式（渲染为 `USER_ADDRESS`）
    #[serde(default, alias = "user_address")]
    pub address: String,
    /// 问候语（渲染为 `GREETING`）
    #[serde(default)]
    pub greeting: String,
    /// 语气风格（渲染为 `TONE`）
    #[serde(default)]
    pub tone: String,
    /// 表达与说话风格（渲染为 `STYLE`）
    #[serde(default)]
    pub style: String,
    /// 性格特征（保序，每条渲染一行 `TRAIT`）
    #[serde(default, alias = "trait")]
    pub traits: Vec<String>,
    /// 语言（默认 `zh-CN`，渲染为 `LANG`）
    #[serde(default = "default_language", alias = "lang")]
    pub language: String,
    /// 角色视角下的职责描述（可选，渲染为 `DUTY`）
    #[serde(default)]
    pub duty: String,
    /// 禁忌词（保序，渲染为 `FORBIDDEN_WORDS`）
    #[serde(default)]
    pub forbidden_words: Vec<String>,
    /// 偏好（保序，渲染为 `PREFERENCES`）
    #[serde(default)]
    pub preferences: Vec<String>,
    /// 额外角色静态规则（保序，每条渲染一行 `RULE`）
    #[serde(default, alias = "rules")]
    pub extra_rules: Vec<String>,
    /// 开场样例（可选，用于锚定语气，渲染为 `START`）
    #[serde(default)]
    pub start: String,
}

fn default_language() -> String {
    "zh-CN".to_string()
}

impl Default for Persona {
    fn default() -> Self {
        Self {
            intro: String::new(),
            name: String::new(),
            title: String::new(),
            self_claim: String::new(),
            address: "用户".to_string(),
            greeting: String::new(),
            tone: "平实".to_string(),
            style: String::new(),
            traits: Vec::new(),
            language: default_language(),
            duty: String::new(),
            forbidden_words: Vec::new(),
            preferences: Vec::new(),
            extra_rules: Vec::new(),
            start: String::new(),
        }
    }
}

impl Persona {
    /// 从 TOML 字符串解析 persona。
    pub fn from_toml_str(text: &str) -> Result<Self, CoreError> {
        let persona: Self = toml::from_str(text)?;
        Ok(persona)
    }

    /// 从指定路径读取并解析 persona TOML 文件。
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let text = std::fs::read_to_string(path)?;
        Self::from_toml_str(&text)
    }

    /// 从指定路径加载 persona；文件缺失、读取失败或解析失败时回落到中性默认人格。
    pub fn load_or_default(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        match std::fs::read_to_string(path) {
            Ok(text) => match Self::from_toml_str(&text) {
                Ok(persona) => {
                    tracing::info!(
                        "已加载 persona 配置: {}（name={}, address={}, tone={}）",
                        path.display(),
                        if persona.name.trim().is_empty() {
                            "-"
                        } else {
                            persona.name.trim()
                        },
                        if persona.address.trim().is_empty() {
                            "-"
                        } else {
                            persona.address.trim()
                        },
                        if persona.tone.trim().is_empty() {
                            "-"
                        } else {
                            persona.tone.trim()
                        },
                    );
                    persona
                }
                Err(e) => {
                    tracing::warn!(
                        "persona 配置解析失败（{}）：{}，回落到默认中性人格",
                        path.display(),
                        e
                    );
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(
                    "未找到 persona 配置文件（{}），使用默认中性人格",
                    path.display()
                );
                Self::default()
            }
            Err(e) => {
                tracing::warn!(
                    "读取 persona 配置失败（{}）：{}，回落到默认中性人格",
                    path.display(),
                    e
                );
                Self::default()
            }
        }
    }

    /// 渲染为固定区 `〖PERSONA_LOAD〗...〖END〗` 结构化块。
    ///
    /// 字段顺序严格写死，保证同一份配置在任何运行环境下字节级一致（KV-cache 友好）。
    /// 未填写的可选字段自动省略；若所有字段均为空，输出中性默认模式说明，不崩不空。
    pub fn render(&self) -> String {
        fn push_line(out: &mut String, wrote_any: &mut bool, line: &str) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                out.push_str(trimmed);
                out.push('\n');
                *wrote_any = true;
            }
        }

        fn push_kv(out: &mut String, wrote_any: &mut bool, key: &str, val: &str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push_str(key);
                out.push_str(": ");
                out.push_str(trimmed);
                out.push('\n');
                *wrote_any = true;
            }
        }

        let mut out = String::from("〖PERSONA_LOAD〗\n");
        let mut wrote_any = false;

        // 1. 开场角色引导（可选）
        push_line(&mut out, &mut wrote_any, &self.intro);

        // 2. 身份标识
        push_kv(&mut out, &mut wrote_any, "NAME", &self.name);
        push_kv(&mut out, &mut wrote_any, "TITLE", &self.title);
        push_kv(&mut out, &mut wrote_any, "SELF_CLAIM", &self.self_claim);
        push_kv(&mut out, &mut wrote_any, "USER_ADDRESS", &self.address);
        push_kv(&mut out, &mut wrote_any, "GREETING", &self.greeting);

        // 3. 语气与风格
        push_kv(&mut out, &mut wrote_any, "TONE", &self.tone);
        push_kv(&mut out, &mut wrote_any, "STYLE", &self.style);

        // 4. 性格特征（保序）
        for item in &self.traits {
            push_kv(&mut out, &mut wrote_any, "TRAIT", item);
        }

        // 5. 语言与角色职责
        push_kv(&mut out, &mut wrote_any, "LANG", &self.language);
        push_kv(&mut out, &mut wrote_any, "DUTY", &self.duty);

        // 6. 禁忌词与偏好（保序）
        let forbidden: Vec<&str> = self
            .forbidden_words
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !forbidden.is_empty() {
            push_kv(
                &mut out,
                &mut wrote_any,
                "FORBIDDEN_WORDS",
                &forbidden.join(", "),
            );
        }

        let prefs: Vec<&str> = self
            .preferences
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !prefs.is_empty() {
            push_kv(&mut out, &mut wrote_any, "PREFERENCES", &prefs.join(", "));
        }

        // 7. 角色附加规则（保序）
        for rule in &self.extra_rules {
            push_kv(&mut out, &mut wrote_any, "RULE", rule);
        }

        // 8. 开场样例（可选）
        push_kv(&mut out, &mut wrote_any, "START", &self.start);

        if !wrote_any {
            out.push_str("MODE: 默认助手（无特定角色设定，以清晰、平实、务实的风格直接协助用户）\n");
        }

        out.push_str("〖END〗\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::SYSTEM_PROMPT;

    #[test]
    fn system_prompt_has_no_hardcoded_persona() {
        for forbidden in ["胡桃", "本堂主", "旅行者", "往生堂", "呀吼", "PERSONA_LOAD"] {
            assert!(
                !SYSTEM_PROMPT.contains(forbidden),
                "SYSTEM_PROMPT 不应包含硬编码人格内容: {forbidden}"
            );
        }
        assert!(SYSTEM_PROMPT.contains("[TOOL_RESULT]"));
        assert!(SYSTEM_PROMPT.contains("JSON"));
    }

    #[test]
    fn default_persona_renders_clean_structured_block() {
        let rendered = Persona::default().render();
        assert_eq!(
            rendered,
            "〖PERSONA_LOAD〗\nUSER_ADDRESS: 用户\nTONE: 平实\nLANG: zh-CN\n〖END〗\n"
        );
    }

    #[test]
    fn full_persona_toml_renders_all_fields_in_fixed_order() {
        let toml = r#"
intro = "你现在扮演一名严谨的星舰导航官。"
name = "领航员七号"
title = "深空舰桥值班官"
self_claim = "本官"
address = "舰长"
greeting = "舰桥就绪。"
tone = "冷静克制"
style = "短句汇报，先给结论再给数据"
traits = ["逻辑严密", "不讲废话"]
language = "简体中文"
duty = "协助舰长巡检系统并执行运维指令"
forbidden_words = ["随便", "大概吧"]
preferences = ["优先给可执行命令", "报错贴原文"]
extra_rules = ["发现高风险操作先确认"]
start = "舰桥就绪，舰长，请下达指令。"
"#;
        let persona = Persona::from_toml_str(toml).expect("应能解析完整 persona.toml");
        let rendered = persona.render();
        let expected = "\
〖PERSONA_LOAD〗
你现在扮演一名严谨的星舰导航官。
NAME: 领航员七号
TITLE: 深空舰桥值班官
SELF_CLAIM: 本官
USER_ADDRESS: 舰长
GREETING: 舰桥就绪。
TONE: 冷静克制
STYLE: 短句汇报，先给结论再给数据
TRAIT: 逻辑严密
TRAIT: 不讲废话
LANG: 简体中文
DUTY: 协助舰长巡检系统并执行运维指令
FORBIDDEN_WORDS: 随便, 大概吧
PREFERENCES: 优先给可执行命令, 报错贴原文
RULE: 发现高风险操作先确认
START: 舰桥就绪，舰长，请下达指令。
〖END〗
";
        assert_eq!(rendered, expected);
    }

    #[test]
    fn partial_and_empty_persona_toml_fallback_gracefully() {
        let partial = Persona::from_toml_str(
            r#"
address = "老板"
tone = "干脆利落"
"#,
        )
        .expect("仅写部分字段应正常解析");
        assert_eq!(
            partial.render(),
            "〖PERSONA_LOAD〗\nUSER_ADDRESS: 老板\nTONE: 干脆利落\nLANG: zh-CN\n〖END〗\n"
        );

        let empty_doc = Persona::from_toml_str("").expect("空文件应正常解析");
        assert_eq!(
            empty_doc.render(),
            "〖PERSONA_LOAD〗\nLANG: zh-CN\n〖END〗\n"
        );

        let all_blank = Persona::from_toml_str(r#"language = """#).expect("全空字段应正常解析");
        let rendered = all_blank.render();
        assert!(rendered.starts_with("〖PERSONA_LOAD〗\n"));
        assert!(rendered.contains("MODE: 默认助手"));
        assert!(rendered.ends_with("〖END〗\n"));
    }

    #[test]
    fn serde_aliases_are_supported() {
        let persona = Persona::from_toml_str(
            r#"
role = "专业代码审计员"
user_address = "开发者"
lang = "简体中文"
trait = ["严谨", "细致"]
rules = ["先查边界条件"]
"#,
        )
        .expect("应支持字段别名");
        let rendered = persona.render();
        assert!(rendered.contains("专业代码审计员\n"));
        assert!(rendered.contains("USER_ADDRESS: 开发者\n"));
        assert!(rendered.contains("LANG: 简体中文\n"));
        assert!(rendered.contains("TRAIT: 严谨\nTRAIT: 细致\n"));
        assert!(rendered.contains("RULE: 先查边界条件\n"));
    }

    #[test]
    fn load_or_default_handles_missing_and_invalid_files() {
        let missing = Persona::load_or_default("/nonexistent/path/to/persona.toml");
        assert_eq!(missing, Persona::default());

        let tmp_dir = std::env::temp_dir().join(format!("yq_persona_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let bad_file = tmp_dir.join("bad_persona.toml");
        std::fs::write(&bad_file, "this is = [not valid toml").unwrap();
        let fallback = Persona::load_or_default(&bad_file);
        assert_eq!(fallback, Persona::default());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
