//! 斜杠命令 —— 会话控制指令
//!
//! 支持的命令（在群/私聊里以 `/` 开头发送）：
//!
//! | 命令 | 作用 |
//! |---|---|
//! | `/new` | 开启新对话（重置会话与历史） |
//! | `/model` | 查看当前模型 |
//! | `/model <名称>` | 切换模型（运行时生效） |
//! | `/usage` | 查看本会话 token 使用量 |
//! | `/compress` | 压缩当前会话历史（保留摘要） |
//! | `/help` | 命令帮助 |
//!
//! 解析与执行分离：`parse()` 是纯函数（可单测），执行由上层（yq-cli）完成。

/// 一条命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// 开启新对话
    New,
    /// 查看当前模型
    ShowModel,
    /// 切换模型
    SetModel(String),
    /// 查看用量
    Usage,
    /// 压缩会话
    Compress,
    /// 帮助
    Help,
    /// 无法识别的命令（保留原文，便于回提示）
    Unknown(String),
}

/// 命令解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseResult {
    /// 是一条命令
    Command(Command),
    /// 不是命令（普通消息，应交给 Agent）
    NotACommand,
}

/// 是否为潜在的斜杠命令（以 `/` 开头且长度 > 1）。
///
/// 注意：单独的 `/` 不算命令（可能只是用户打了个斜杠）。
pub fn looks_like_command(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('/') && t.chars().count() > 1
}

/// 解析一条消息为命令。
///
/// **纯函数**：不碰任何状态，便于测试与复用。
pub fn parse(text: &str) -> ParseResult {
    let t = text.trim();
    if !looks_like_command(t) {
        return ParseResult::NotACommand;
    }

    // 去掉开头的 `/`，按空白切分
    let body = t.trim_start_matches('/');
    let mut parts = body.split_whitespace();
    let name = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();

    let cmd = match name.as_str() {
        "new" | "reset" | "clear" => Command::New,
        "model" | "models" | "m" => {
            if rest.is_empty() {
                Command::ShowModel
            } else {
                Command::SetModel(rest.join(" "))
            }
        }
        "usage" | "u" => Command::Usage,
        "compress" | "compact" => Command::Compress,
        "help" | "h" | "" => Command::Help,
        other => Command::Unknown(other.to_string()),
    };

    ParseResult::Command(cmd)
}

/// 命令帮助文本（纯文本，可直接发到 QQ）。
pub fn help_text() -> String {
    [
        "可用命令：",
        "· /new —— 开启新对话（清空上下文）",
        "· /model —— 查看当前模型",
        "· /model <名称> —— 切换模型",
        "· /usage —— 查看本会话 token 用量",
        "· /compress —— 压缩会话历史（保留摘要）",
        "· /help —— 显示这份帮助",
    ]
    .join("\n")
}

/// 格式化 token 用量（纯文本）。
pub fn format_usage(
    model: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
    rounds: u64,
) -> String {
    let total = prompt_tokens + completion_tokens;
    let avg = if rounds > 0 { total / rounds } else { 0 };
    format!(
        "本会话用量（模型 {model}）：\n\
         · 输入 token：{prompt_tokens}\n\
         · 输出 token：{completion_tokens}\n\
         · 合计：{total}\n\
         · 对话轮数：{rounds}\n\
         · 平均每轮：{avg}",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_slash_command() {
        assert!(looks_like_command("/new"));
        assert!(looks_like_command("  /model gpt"));
        assert!(!looks_like_command("你好"));
        assert!(!looks_like_command("/"), "单个斜杠不算命令");
    }

    #[test]
    fn parses_new_command() {
        assert_eq!(parse("/new"), ParseResult::Command(Command::New));
        assert_eq!(parse("/reset"), ParseResult::Command(Command::New));
        assert_eq!(parse("/clear"), ParseResult::Command(Command::New));
    }

    #[test]
    fn parses_model_without_argument() {
        assert_eq!(parse("/model"), ParseResult::Command(Command::ShowModel));
    }

    #[test]
    fn parses_model_with_argument() {
        assert_eq!(
            parse("/model deepseek-v4-pro"),
            ParseResult::Command(Command::SetModel("deepseek-v4-pro".to_string()))
        );
    }

    #[test]
    fn model_argument_is_trimmed_and_normalized() {
        // 多余空白被规范化为单空格（模型名不会含连续空格，压缩更稳）
        assert_eq!(
            parse("/model  my  model "),
            ParseResult::Command(Command::SetModel("my model".to_string()))
        );
        // 单个参数照常
        assert_eq!(
            parse("/model deepseek-chat"),
            ParseResult::Command(Command::SetModel("deepseek-chat".to_string()))
        );
    }

    #[test]
    fn parses_usage_and_compress() {
        assert_eq!(parse("/usage"), ParseResult::Command(Command::Usage));
        assert_eq!(parse("/compress"), ParseResult::Command(Command::Compress));
        assert_eq!(parse("/compact"), ParseResult::Command(Command::Compress));
    }

    #[test]
    fn parses_help_and_empty_slash() {
        assert_eq!(parse("/help"), ParseResult::Command(Command::Help));
        // `/` 后面跟空格：不算命令
        assert_eq!(parse("/ "), ParseResult::NotACommand);
    }

    #[test]
    fn unknown_command_keeps_name() {
        assert_eq!(
            parse("/foobar abc"),
            ParseResult::Command(Command::Unknown("foobar".to_string()))
        );
    }

    #[test]
    fn plain_message_is_not_a_command() {
        assert_eq!(parse("你好啊"), ParseResult::NotACommand);
        assert_eq!(parse("帮我看看 /tmp 目录"), ParseResult::NotACommand);
    }

    #[test]
    fn command_is_case_insensitive() {
        assert_eq!(parse("/NEW"), ParseResult::Command(Command::New));
        assert_eq!(parse("/Model"), ParseResult::Command(Command::ShowModel));
    }

    #[test]
    fn help_text_is_plain_no_markdown() {
        let h = help_text();
        assert!(!h.contains("**"), "帮助文本不应含 Markdown 粗体");
        assert!(!h.contains('|'), "帮助文本不应含表格竖杠");
        assert!(h.contains("/new"));
        assert!(h.contains("/compress"));
    }

    #[test]
    fn format_usage_computes_totals() {
        let s = format_usage("deepseek-chat", 1000, 500, 5);
        assert!(s.contains("1500"), "应含合计");
        assert!(s.contains("300"), "应含平均每轮 300");
        assert!(!s.contains('|'), "不应含表格竖杠");
    }

    #[test]
    fn format_usage_handles_zero_rounds() {
        let s = format_usage("m", 0, 0, 0);
        assert!(s.contains("平均每轮：0"));
    }
}
