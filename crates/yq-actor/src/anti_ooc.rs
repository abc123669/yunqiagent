// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 七、Anti-OOC 异常拦截与场内兜底。
//!
//! 防止工具失败、模型超时、限流、预算耗尽或路径越界直接把冰冷的系统错误
//! 裸露给聊天用户；统一归类为 `FaultKind` 并包装成符合人设的场内回应。

use serde::{Deserialize, Serialize};
use yq_core::Persona;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    Timeout,
    RateLimit,
    ToolFailed,
    BoundaryDenied,
    BudgetExhausted,
    ProviderDown,
    Interrupted,
    Unknown,
}

impl FaultKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Timeout => "YQ_FAULT_TIMEOUT",
            Self::RateLimit => "YQ_FAULT_RATE_LIMIT",
            Self::ToolFailed => "YQ_FAULT_TOOL",
            Self::BoundaryDenied => "YQ_FAULT_BOUNDARY",
            Self::BudgetExhausted => "YQ_FAULT_BUDGET",
            Self::ProviderDown => "YQ_FAULT_PROVIDER",
            Self::Interrupted => "YQ_FAULT_INTERRUPTED",
            Self::Unknown => "YQ_FAULT_UNKNOWN",
        }
    }
}

/// 将底层错误信息归一化为封闭的 `FaultKind`。
pub fn classify_error_message(raw: &str) -> FaultKind {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") || lower.contains("超时") {
        FaultKind::Timeout
    } else if lower.contains("429") || lower.contains("rate limit") || lower.contains("限流") {
        FaultKind::RateLimit
    } else if lower.contains("budget")
        || lower.contains("quota")
        || lower.contains("配额")
        || lower.contains("上限")
    {
        FaultKind::BudgetExhausted
    } else if lower.contains("越界")
        || lower.contains("permission")
        || lower.contains("denied")
        || lower.contains("拒绝")
    {
        FaultKind::BoundaryDenied
    } else if lower.contains("interrupt")
        || lower.contains("stop")
        || lower.contains("中断")
        || lower.contains("取消")
    {
        FaultKind::Interrupted
    } else if lower.contains("tool") || lower.contains("工具") {
        FaultKind::ToolFailed
    } else if lower.contains("connect")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("500")
        || lower.contains("模型")
        || lower.contains("provider")
    {
        FaultKind::ProviderDown
    } else {
        FaultKind::Unknown
    }
}

/// 将系统故障转为符合当前 `Persona` 与情绪状态的场内兜底台词，禁止透传原始堆栈或密钥。
pub fn render_in_character(
    fault: FaultKind,
    persona: &Persona,
    mood_valence: f32,
    include_diagnostic_code: bool,
) -> String {
    let custom = if !persona.ooc_fallbacks.is_empty() {
        let idx = (fault as usize) % persona.ooc_fallbacks.len();
        persona.ooc_fallbacks[idx].trim().to_string()
    } else {
        let me = if persona.self_claim.trim().is_empty() {
            "我"
        } else {
            persona.self_claim.trim()
        };
        let you = if persona.address.trim().is_empty() {
            "你"
        } else {
            persona.address.trim()
        };
        let gentle = mood_valence < 0.0;
        match fault {
            FaultKind::Timeout => {
                if gentle {
                    format!("刚才这边思绪卡了一下没接住，{you}等{me}两秒重新顺一遍。")
                } else {
                    format!("哎呀，刚才信号跑慢了半拍，{me}缓口气再帮{you}看一次！")
                }
            }
            FaultKind::RateLimit => {
                format!("这边消息挤一块儿了，先喘口气，稍等一会儿{me}再接上{you}的话。")
            }
            FaultKind::ToolFailed => {
                format!("{me}刚才顺手去翻工具箱结果卡壳了，{you}要不再换个说法试一下？")
            }
            FaultKind::BoundaryDenied => {
                format!("那块地方门锁着呢，{me}不能越界进去碰，不过咱们可以在外面换个方式处理。")
            }
            FaultKind::BudgetExhausted => {
                format!("今天折腾得差不多到上限啦，{me}先收手省点力气，剩下的明天或改天再继续～")
            }
            FaultKind::ProviderDown => {
                format!("对面脑子临时掉线了，{me}先记下这茬，等链路稳了再陪{you}接着说。")
            }
            FaultKind::Interrupted => {
                format!("好，{me}先停手不往下跑了，听{you}接下来怎么安排。")
            }
            FaultKind::Unknown => {
                format!("刚才出了点小岔子没衔接上，{you}再和{me}说一遍看看？")
            }
        }
    };

    if include_diagnostic_code {
        format!("{custom} [{}]", fault.code())
    } else {
        custom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_classification_and_in_character_rendering_never_leak_raw_stack() {
        assert_eq!(
            classify_error_message("HTTP 429 rate limit exceeded"),
            FaultKind::RateLimit
        );
        assert_eq!(
            classify_error_message("路径越界，拒绝访问 /etc/shadow"),
            FaultKind::BoundaryDenied
        );
        let p = Persona::preset("hutao").unwrap();
        let line = render_in_character(FaultKind::BoundaryDenied, &p, 0.2, false);
        assert!(!line.contains("429"));
        assert!(!line.contains("/etc/shadow"));
        assert!(!line.is_empty());

        let with_code = render_in_character(FaultKind::Timeout, &Persona::default(), 0.2, true);
        assert!(with_code.contains("[YQ_FAULT_TIMEOUT]"));
    }
}
