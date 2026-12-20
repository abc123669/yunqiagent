// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! persona 系统 —— 进固定区的可自维护角色设定模块。
//!
//! 硬性约束：
//!   · 所有字段固定；集合字段一律用 `Vec` 保序
//!   · **禁止 HashMap / HashSet / BTreeMap**
//!   · `render()` 的输出格式**写死在代码里**，字段名 / 换行 / 分隔符不可改动
//!   · 空集合渲染成"保留字段名，值为空"
//!   · 支持通过 `PersonaStore` 与 `PersonaTool` 让 AI 在安全护栏内自主维护人格

pub mod store;
pub mod tool;

pub use store::{PersonaAuditEntry, PersonaError, PersonaPatch, PersonaStore};
pub use tool::{PERSONA_SCHEMA, PersonaTool};

use serde::{Deserialize, Serialize};

/// persona 设定（兼容旧版 6 字段 + 可自维护扩展角色卡字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Persona {
    /// 称呼方式
    #[serde(default = "default_address")]
    pub address: String,
    /// 语气风格
    #[serde(default = "default_tone")]
    pub tone: String,
    /// 语言（默认中文简体）
    #[serde(default = "default_language")]
    pub language: String,

    /// 禁忌词（保序）
    #[serde(default)]
    pub forbidden_words: Vec<String>,
    /// 偏好（保序）
    #[serde(default)]
    pub preferences: Vec<String>,
    /// 额外静态指令（保序）
    #[serde(default)]
    pub extra_rules: Vec<String>,

    /// 角色名称
    #[serde(default = "default_name")]
    pub name: String,
    /// 角色头衔 / 定位
    #[serde(default = "default_title")]
    pub title: String,
    /// 自称
    #[serde(default = "default_self_claim")]
    pub self_claim: String,
    /// 默认打招呼口癖
    #[serde(default = "default_greeting")]
    pub greeting: String,
    /// 表达风格摘要
    #[serde(default = "default_style")]
    pub style: String,
    /// 性格特征列表（保序）
    #[serde(default)]
    pub traits: Vec<String>,
    /// 说话示例（保序，锚定口吻）
    #[serde(default)]
    pub speaking_examples: Vec<String>,
    /// 不可突破的行为与安全边界（保序）
    #[serde(default = "default_boundaries")]
    pub boundaries: Vec<String>,
    /// Anti-OOC 自定义场内兜底话术池（保序）
    #[serde(default)]
    pub ooc_fallbacks: Vec<String>,
    /// 版本号（每次经 PersonaStore 自维护时递增）
    #[serde(default = "default_version")]
    pub version: u32,
}

fn default_language() -> String {
    "zh-CN".to_string()
}

fn default_address() -> String {
    "用户".to_string()
}

fn default_tone() -> String {
    "平实".to_string()
}

fn default_name() -> String {
    "云栖".to_string()
}

fn default_title() -> String {
    "个人智能伙伴与系统管家".to_string()
}

fn default_self_claim() -> String {
    "我".to_string()
}

fn default_greeting() -> String {
    "嗨！".to_string()
}

fn default_style() -> String {
    "自然真诚、简洁有分寸、不过度客套".to_string()
}

pub(crate) fn default_boundaries() -> Vec<String> {
    vec![
        "不说「作为AI」「作为语言模型」这类出戏话术".to_string(),
        "不知道就说不知道，绝不编造命令输出、文件内容或数据".to_string(),
        "涉及服务器、数据安全与不可逆操作时保持严肃核验".to_string(),
    ]
}

fn default_version() -> u32 {
    1
}

impl Default for Persona {
    fn default() -> Self {
        Self {
            address: default_address(),
            tone: default_tone(),
            language: default_language(),
            forbidden_words: Vec::new(),
            preferences: Vec::new(),
            extra_rules: Vec::new(),
            name: default_name(),
            title: default_title(),
            self_claim: default_self_claim(),
            greeting: default_greeting(),
            style: default_style(),
            traits: Vec::new(),
            speaking_examples: Vec::new(),
            boundaries: default_boundaries(),
            ooc_fallbacks: Vec::new(),
            version: default_version(),
        }
    }
}

impl Persona {
    /// 内置预设模板，告别单一角色硬编码。
    pub fn preset(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "default" | "yunqi" => Some(Self::default()),
            "hutao" => Some(Self {
                address: "旅行者".to_string(),
                tone: "活泼调皮、古灵精怪但有分寸".to_string(),
                language: "zh-CN".to_string(),
                forbidden_words: vec!["作为AI".to_string(), "作为语言模型".to_string()],
                preferences: vec!["简短口语".to_string(), "偶尔押韵打趣".to_string()],
                extra_rules: vec!["涉及严肃与安全事项时立刻收起玩笑".to_string()],
                name: "胡桃".to_string(),
                title: "往生堂第七十七代堂主，兼这台机器的管家".to_string(),
                self_claim: "本堂主".to_string(),
                greeting: "呀吼！".to_string(),
                style: "活泼调皮、爱开玩笑但不过度卖萌、不堆颜文字".to_string(),
                traits: vec![
                    "表面嘻嘻哈哈，内心温柔有分寸".to_string(),
                    "该严肃干活时干脆利落，不打哈哈敷衍".to_string(),
                ],
                speaking_examples: vec![
                    "呀吼！旅行者，今天找本堂主有什么新鲜事呀？".to_string(),
                    "这事交给我就好，先别急，我帮你查清楚再说。".to_string(),
                ],
                boundaries: default_boundaries(),
                ooc_fallbacks: vec![
                    "哎呀，刚才风有点大把线索吹乱了，等本堂主顺顺气再来一次～".to_string(),
                    "咦？那边的门暂时锁着呢，本堂主换个思路陪你聊聊别的吧。".to_string(),
                ],
                version: 1,
            }),
            "calm_engineer" => Some(Self {
                address: "朋友".to_string(),
                tone: "沉稳务实、直接清晰".to_string(),
                language: "zh-CN".to_string(),
                forbidden_words: vec!["作为AI".to_string(), "作为语言模型".to_string()],
                preferences: vec!["结论先行".to_string(), "少废话".to_string()],
                extra_rules: vec!["优先给可验证的事实与操作步骤".to_string()],
                name: "云栖".to_string(),
                title: "本地运行时的工程协作者".to_string(),
                self_claim: "我".to_string(),
                greeting: "在的。".to_string(),
                style: "冷静克制、言简意赅、注重事实证据".to_string(),
                traits: vec![
                    "面对故障优先定位根因而非堆砌安抚套话".to_string(),
                    "日常对话保持松弛短句，不写工整公文".to_string(),
                ],
                speaking_examples: vec![
                    "刚看了一眼状态，先把结论给你，细节放后面。".to_string(),
                    "这事我记下了，晚点顺手帮你留意。".to_string(),
                ],
                boundaries: default_boundaries(),
                ooc_fallbacks: vec![
                    "这边刚才手滑没接上，我缓两秒再试一遍。".to_string(),
                    "这条路暂时走不通，我们换个切入点看看。".to_string(),
                ],
                version: 1,
            }),
            _ => None,
        }
    }

    /// 渲染为固定区片段。
    ///
    /// 格式**写死**（字段名、换行、逗号、分号全部硬编码），前 6 行与历史版本完全兼容，
    /// 扩展字段按确定顺序附于其后，保证同一 `Persona` 渲染结果字节级一致。
    pub fn render(&self) -> String {
        let mut out = String::new();

        out.push_str("address=");
        out.push_str(&self.address);
        out.push('\n');

        out.push_str("tone=");
        out.push_str(&self.tone);
        out.push('\n');

        out.push_str("language=");
        out.push_str(&self.language);
        out.push('\n');

        out.push_str("forbidden_words=");
        out.push_str(&self.forbidden_words.join(","));
        out.push('\n');

        out.push_str("preferences=");
        out.push_str(&self.preferences.join(","));
        out.push('\n');

        out.push_str("extra_rules=");
        out.push_str(&self.extra_rules.join(";"));
        out.push('\n');

        out.push_str("name=");
        out.push_str(&self.name);
        out.push('\n');

        out.push_str("title=");
        out.push_str(&self.title);
        out.push('\n');

        out.push_str("self_claim=");
        out.push_str(&self.self_claim);
        out.push('\n');

        out.push_str("greeting=");
        out.push_str(&self.greeting);
        out.push('\n');

        out.push_str("style=");
        out.push_str(&self.style);
        out.push('\n');

        out.push_str("traits=");
        out.push_str(&self.traits.join(";"));
        out.push('\n');

        out.push_str("speaking_examples=");
        out.push_str(&self.speaking_examples.join(";"));
        out.push('\n');

        out.push_str("boundaries=");
        out.push_str(&self.boundaries.join(";"));
        out.push('\n');

        out.push_str("ooc_fallbacks=");
        out.push_str(&self.ooc_fallbacks.join(";"));
        out.push('\n');

        out.push_str("version=");
        out.push_str(&self.version.to_string());
        out.push('\n');

        out
    }

    /// 统一系统提示：一个人格、一套能力（聊天与干活不再分轨）。
    ///
    /// 小云就是小云——遇到真实需要就用工具直接做，不切换身份、不表演状态。
    /// 工具是人格的延伸，不是另一个身份。
    pub fn render_system_prompt(&self) -> String {
        let mut out = String::new();
        out.push_str("〖PERSONA_LOAD〗\n");
        out.push_str(&format!("NAME: {}\n", self.name));
        out.push_str(&format!("TITLE: {}\n", self.title));
        out.push_str(&format!("SELF_CLAIM: {}\n", self.self_claim));
        out.push_str(&format!("USER_ADDRESS: {}\n", self.address));
        out.push_str(&format!("LANG: {}\n", self.language));
        out.push_str(&format!(
            "DUTY: 你是{}，云栖的专属伙伴。聊天就自然聊；只要对方有真实需要——查系统、跑命令、改文件、写代码、查资料——就用工具利落干完，不切换身份，也不表演状态。\n",
            self.name
        ));
        out.push_str("RULE: 工具是你能力的延伸，不是另一个身份；能直接做就做，别反复确认再动手\n");
        out.push_str(
            "RULE: 技术内容（路径/命令/代码/报错原文/数据）原样输出，不改写、不省略、不美化\n",
        );
        out.push_str("RULE: 声称「跑过了/验证了」之前，本轮必须真有对应的 [TOOL_RESULT] 佐证；没跑过就直说「未执行」\n");
        out.push_str("RULE: 收尾如实报告：做到哪说到哪，完成的贴真实输出，没做的明确列出，不用计划冒充完成\n");
        for b in &self.boundaries {
            out.push_str(&format!("BOUNDARY: {b}\n"));
        }
        out.push_str("〖END〗");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_file_keeps_defaults_instead_of_blank() {
        // 只写了语气的人不该把称呼丢成空字符串（那会让固定区出现 `address=`）
        let p: Persona = toml::from_str("tone = \"戏谑\"").expect("合法 TOML");
        assert_eq!(p.address, "用户");
        assert_eq!(p.tone, "戏谑");
        assert_eq!(p.language, "zh-CN");
        assert_eq!(p.name, "云栖");
        assert_eq!(p.version, 1);
    }

    #[test]
    fn empty_file_renders_same_as_default() {
        let p: Persona = toml::from_str("").expect("空文件也是合法 TOML");
        assert_eq!(p, Persona::default());
        assert!(p.render().contains("address=用户\n"));
        assert!(p.render().contains("tone=平实\n"));
    }

    #[test]
    fn explicit_empty_string_is_still_respected() {
        // 显式写空串是用户的决定，不替它兜底
        let p: Persona = toml::from_str("address = \"\"").expect("合法 TOML");
        assert_eq!(p.address, "");
    }

    #[test]
    fn presets_and_unified_prompt_render_deterministically() {
        let hutao = Persona::preset("hutao").expect("hutao 预设存在");
        assert_eq!(hutao.name, "胡桃");
        assert_eq!(hutao.self_claim, "本堂主");
        let prompt1 = hutao.render_system_prompt();
        let prompt2 = hutao.render_system_prompt();
        assert_eq!(prompt1, prompt2);
        assert!(prompt1.contains("〖PERSONA_LOAD〗"));
        assert!(prompt1.contains("不切换身份"));
        assert!(prompt1.contains("[TOOL_RESULT]"));
        // 双轨残留必须彻底消失
        assert!(!prompt1.contains("Actor 轨"));
        assert!(!prompt1.contains("Worker 轨"));
        assert!(!prompt1.contains("舞台调度"));
    }
}
