// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! KV-cache 友好组装 —— 把固定区 + 动态区组装为 OpenAI 兼容请求。
//!
//! ## 机关所在
//!
//! provider 的自动前缀缓存以 **messages 数组的最长公共前缀**为复用单位。
//! 因此：
//!
//! ```text
//! messages[0]   = system(固定区全文)   ← 字节级固定，永不变化 → 缓存必然命中
//! messages[1..] = 动态区（记忆 / 历史 / 当前消息）             ← 随便变，不影响缓存
//! ```
//!
//! **纪律**：
//!   · `messages[0]` 只能来自 `StaticPrefix::text()`，不得拼接任何运行时数据
//!   · 记忆注入只能出现在 index ≥ 1（追加语义）
//!   · 时间戳 / UUID / 随机数 一律不得进入 `messages[0]`

use yq_core::message::Message;
use yq_core::prompt::StaticPrefix;

use crate::config::LlmConfig;
use crate::types::{
    ChatMessage, ChatRequest, ImageUrlPart, StreamOptions, ToolMediaAttachment, ToolSpec,
};

/// 历史 assistant 消息中内嵌思维链的可选起始信封标记（带 ASCII Record Separator `\u{001e}`
/// 内部前缀，避免普通助手正文提及 `<reasoning_content>` 时被误判为思维链；用于在
/// `yq_core::Message` 尚无独立字段时跨多轮工具调用无损传递 DeepSeek-R1 / Reasoner 的
/// `reasoning_content`）。
pub const REASONING_TAG_OPEN: &str = "\u{001e}<reasoning_content>";
/// 历史 assistant 消息中内嵌思维链的结束标记。
pub const REASONING_TAG_CLOSE: &str = "</reasoning_content>";

const REASONING_CLOSE_SUFFIX: &str = "/reasoning_content>";

/// 可逆转义 CoT 内部的 `</reasoning_content>`（以及已含反斜杠的 `<\/reasoning_content>`），
/// 保证编码后的思维链正文绝不包含字面 `</reasoning_content>`。
fn escape_reasoning_close_tag(input: &str) -> String {
    if !input.contains(REASONING_CLOSE_SUFFIX) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 8);
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find(REASONING_CLOSE_SUFFIX) {
        let suffix_pos = cursor + rel;
        let mut slash_start = suffix_pos;
        while slash_start > cursor && input.as_bytes()[slash_start - 1] == b'\\' {
            slash_start -= 1;
        }
        let preceded_by_lt = slash_start > cursor && input.as_bytes()[slash_start - 1] == b'<';
        out.push_str(&input[cursor..suffix_pos]);
        if preceded_by_lt {
            out.push('\\');
        }
        out.push_str(REASONING_CLOSE_SUFFIX);
        cursor = suffix_pos + REASONING_CLOSE_SUFFIX.len();
    }
    out.push_str(&input[cursor..]);
    out
}

/// [`escape_reasoning_close_tag`] 的精确逆变换。
fn unescape_reasoning_close_tag(input: &str) -> String {
    if !input.contains(REASONING_CLOSE_SUFFIX) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find(REASONING_CLOSE_SUFFIX) {
        let suffix_pos = cursor + rel;
        let mut slash_start = suffix_pos;
        while slash_start > cursor && input.as_bytes()[slash_start - 1] == b'\\' {
            slash_start -= 1;
        }
        let has_slashes = slash_start < suffix_pos;
        let preceded_by_lt = slash_start > cursor && input.as_bytes()[slash_start - 1] == b'<';
        if has_slashes && preceded_by_lt {
            out.push_str(&input[cursor..suffix_pos - 1]);
        } else {
            out.push_str(&input[cursor..suffix_pos]);
        }
        out.push_str(REASONING_CLOSE_SUFFIX);
        cursor = suffix_pos + REASONING_CLOSE_SUFFIX.len();
    }
    out.push_str(&input[cursor..]);
    out
}

/// 把 assistant 的正文与可选思维链编码为单条历史文本（无思维链或空串时原样返回 `content`）。
pub fn encode_assistant_content_with_reasoning(content: &str, reasoning: Option<&str>) -> String {
    match reasoning.filter(|r| !r.is_empty()) {
        Some(r) => {
            let escaped = escape_reasoning_close_tag(r);
            format!("{REASONING_TAG_OPEN}{escaped}{REASONING_TAG_CLOSE}{content}")
        }
        None => content.to_string(),
    }
}

/// 从 assistant 历史文本头部提取 `\u{001e}<reasoning_content>...</reasoning_content>`。
///
/// 未命中内部信封前缀时原样返回 `(content.to_string(), None)`，保证提及
/// `<reasoning_content>` 的普通文本与既有纯文本历史逐字节不变。
pub fn extract_embedded_reasoning(content: &str) -> (String, Option<String>) {
    let Some(rest) = content.strip_prefix(REASONING_TAG_OPEN) else {
        return (content.to_string(), None);
    };
    let Some(end) = rest.find(REASONING_TAG_CLOSE) else {
        return (content.to_string(), None);
    };
    let reasoning = unescape_reasoning_close_tag(&rest[..end]);
    let body = &rest[end + REASONING_TAG_CLOSE.len()..];
    if reasoning.is_empty() {
        (body.to_string(), None)
    } else {
        (body.to_string(), Some(reasoning))
    }
}

/// 组装结果（含诊断信息）。
#[derive(Debug, Clone)]
pub struct AssembledRequest {
    /// 组装好的请求体
    pub request: ChatRequest,
    /// 固定区 SHA256（直接取用 `StaticPrefix`，非反推）
    pub prefix_sha256: String,
    /// 固定区字节长度
    pub prefix_bytes: usize,
    /// 动态区消息条数（不含 `messages[0]`）
    pub dynamic_messages: usize,
}

/// 记忆注入块的标签（固定字符串，便于 provider 侧观察）。
pub const MEMORY_BLOCK_HEADER: &str = "【相关记忆（自动注入，仅供你参考）】";

/// 组装一次 chat 请求（无环境说明的旧签名）。
///
/// 等价于 `build_chat_request_with_context(.., None, ..)` —— 请求体与旧版逐字节相同，
/// 因此这个重载不会改变任何既有入口的行为。
pub fn build_chat_request(
    prefix: &StaticPrefix,
    memories: &[String],
    history: &[Message],
    user: &str,
    config: &LlmConfig,
    stream: bool,
    tools: Vec<ToolSpec>,
) -> AssembledRequest {
    build_chat_request_with_context(prefix, memories, None, history, user, config, stream, tools)
}

/// 组装一次 chat 请求，并在动态区尾部带上一条环境说明（例如「现在几点」）。
///
/// 参数：
///   · `prefix`  固定区前缀（**只读**，其 `text()` 原样成为 `messages[0]`）
///   · `memories` 本轮检索到的记忆（追加到动态区首部）
///   · `context`  本轮环境说明（`None` / 空白 = 与旧行为逐字节相同）
///   · `history`  历史对话
///   · `user`     当前用户消息
///   · `config`   LLM 配置（模型 / 采样参数）
///   · `stream`   是否流式
///   · `tools`    原生协议的工具定义（空 = 走文本协议，请求不含 `tools` 字段）
///
/// ## 环境说明为什么放在最末
///
/// 环境说明（时间、日期）每轮都在变。放在动态区**中间**会让
/// system + 记忆 + 历史的公共前缀从那里断掉，历史越长越亏；
/// 放在**最后一条用户消息之前**（没有用户消息就是末尾）时，
/// 缓存只损失尾部几十字节。
// 参数确实多（8 个），但每一项都是组装请求的直接输入；为绕开 lint 而拆结构体，
// 只会让三个调用点各多一层包装，可读性反而更差。
#[allow(clippy::too_many_arguments)]
pub fn build_chat_request_with_context(
    prefix: &StaticPrefix,
    memories: &[String],
    context: Option<&str>,
    history: &[Message],
    user: &str,
    config: &LlmConfig,
    stream: bool,
    tools: Vec<ToolSpec>,
) -> AssembledRequest {
    let mut messages: Vec<ChatMessage> = Vec::with_capacity(2 + history.len());

    // ── messages[0]：固定区全文。字节级固定，绝不掺入动态内容。 ──
    messages.push(ChatMessage::system(prefix.text()));

    // ── messages[1]：记忆注入（仅在有记忆时插入，且只能追加） ──
    if !memories.is_empty() {
        let mut block = String::from(MEMORY_BLOCK_HEADER);
        block.push('\n');
        for m in memories {
            block.push_str("- ");
            block.push_str(m);
            block.push('\n');
        }
        messages.push(ChatMessage::system(block));
    }

    // ── 动态区：历史对话（顺序保持） ──
    for h in history {
        // 原生协议：把 yq-core 消息里的工具调用 / 工具结果映射成 OpenAI 结构。
        // 文本协议下这些字段为空，映射产物与旧版字节一致。
        let msg = if h.role == yq_core::message::Role::Tool {
            if let Some(res) = &h.tool_result {
                ChatMessage::tool_result(res.tool_call_id.clone(), h.content.clone())
            } else {
                ChatMessage {
                    role: h.role.as_str().to_string(),
                    content: h.content.clone(),
                    images: Vec::new(),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    image_urls: Vec::new(),
                }
            }
        } else if !h.tool_calls.is_empty() {
            let calls = h
                .tool_calls
                .iter()
                .map(|tc| crate::types::ChatToolCall {
                    id: tc.tool_call_id.clone(),
                    call_type: "function".to_string(),
                    function: crate::types::FunctionCallPayload {
                        name: tc.tool_name.clone(),
                        arguments: serde_json::to_string(&tc.arguments)
                            .unwrap_or_else(|_| "{}".to_string()),
                    },
                })
                .collect();
            let (body, reasoning) = if h.role == yq_core::message::Role::Assistant {
                extract_embedded_reasoning(&h.content)
            } else {
                (h.content.clone(), None)
            };
            ChatMessage::assistant_with_calls_and_reasoning(body, calls, reasoning)
        } else if !h.images.is_empty() && h.role == yq_core::message::Role::User {
            // Telegram / Feishu 直接上传的 `data:` 图片直通多模态数组；
            // 其余图片附件遵循 `config.vision_enabled`（关闭时优雅降级为文字描述）。
            let explicit_data_images = h.images.iter().all(|img| img.url.starts_with("data:"));
            build_multimodal_user_message_with_options(
                &h.content,
                &h.images,
                config.vision_enabled || explicit_data_images,
                config.effective_max_vision_images(),
                config.vision_detail.as_deref(),
            )
        } else if h.role == yq_core::message::Role::Assistant {
            let (body, reasoning) = extract_embedded_reasoning(&h.content);
            ChatMessage {
                role: h.role.as_str().to_string(),
                content: body,
                images: Vec::new(),
                reasoning_content: reasoning,
                tool_calls: Vec::new(),
                tool_call_id: None,
                image_urls: Vec::new(),
            }
        } else {
            ChatMessage {
                role: h.role.as_str().to_string(),
                content: h.content.clone(),
                images: Vec::new(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                image_urls: Vec::new(),
            }
        };
        messages.push(msg);
    }

    // ── 动态区末位：当前用户消息 ──
    // ── messages[1..]：动态区 ──
    //
    // 注意：`user` 为**空**时跳过追加 —— agent 循环只在首轮注入原始任务
    // （任务已在 `history` 里），后续轮次不应重复追加，
    // 否则模型每轮都被末尾的重复任务"重置"，陷入反复重述计划的循环。
    // ── 动态区：本轮环境说明（「现在」等） ──
    //
    // 只进动态区；`None` / 空白时一条都不加，请求体与旧版逐字节相同。
    if let Some(ctx) = context {
        let ctx = ctx.trim();
        if !ctx.is_empty() {
            messages.push(ChatMessage::system(ctx.to_string()));
        }
    }

    if !user.is_empty() {
        let (clean_text, inline_images) = yq_core::message::extract_inline_image_refs(user);
        if inline_images.is_empty() {
            messages.push(ChatMessage::user(user));
        } else {
            messages.push(build_multimodal_user_message_with_options(
                &clean_text,
                &inline_images,
                config.vision_enabled,
                config.effective_max_vision_images(),
                config.vision_detail.as_deref(),
            ));
        }
    }

    let dynamic_messages = messages.len() - 1;
    // 原生协议：tools 是请求**顶层**字段，不进 messages，
    // 因此不参与前缀缓存计算；只要 tools 自身字节稳定即可。
    //
    // 注意：`tools` 在下面被 move 进请求体，所以 `tool_choice` 的判断
    // 必须在 move 之前完成（否则 E0382：值已被移动）。
    let tool_choice = if tools.is_empty() {
        None
    } else {
        Some("auto".to_string())
    };

    let request = ChatRequest {
        model: config.model.clone(),
        messages,
        temperature: Some(config.temperature),
        max_tokens: Some(config.max_tokens),
        stream: if stream { Some(true) } else { None },
        stream_options: if stream {
            Some(StreamOptions {
                include_usage: true,
            })
        } else {
            None
        },
        tools,
        tool_choice,
    };

    AssembledRequest {
        request,
        // 直接取用固定区指纹，绝不从拼接串反推
        prefix_sha256: prefix.sha256().to_string(),
        prefix_bytes: prefix.len(),
        dynamic_messages,
    }
}

/// 直接以 `&[ChatMessage]` 作为动态区历史组装 KV-cache 友好请求。
///
/// 与 [`build_chat_request_with_context`] 遵循完全相同的 `messages[0]` 固定区纪律，
/// 但完整保留历史 `assistant` 消息上的 `reasoning_content`（不强制置为 `None`），
/// 供 DeepSeek-R1 / Reasoner 等思考模型在多轮原生工具调用间持续保留思维链。
#[allow(clippy::too_many_arguments)]
pub fn build_chat_request_from_chat_messages(
    prefix: &StaticPrefix,
    memories: &[String],
    context: Option<&str>,
    history: &[ChatMessage],
    user: &str,
    config: &LlmConfig,
    stream: bool,
    tools: Vec<ToolSpec>,
) -> AssembledRequest {
    let mut messages: Vec<ChatMessage> = Vec::with_capacity(2 + history.len());

    // messages[0]：固定区全文，字节级固定。
    messages.push(ChatMessage::system(prefix.text()));

    // messages[1]：记忆注入（仅非空时追加）。
    if !memories.is_empty() {
        let mut block = String::from(MEMORY_BLOCK_HEADER);
        block.push('\n');
        for m in memories {
            block.push_str("- ");
            block.push_str(m);
            block.push('\n');
        }
        messages.push(ChatMessage::system(block));
    }

    // 动态区历史：完整保留 assistant 消息的 reasoning_content、tool_calls 与附件。
    for h in history {
        let mut cloned = h.clone();
        if cloned.role != "assistant"
            || cloned
                .reasoning_content
                .as_deref()
                .is_some_and(str::is_empty)
        {
            cloned.reasoning_content = None;
        }
        messages.push(cloned);
    }

    if let Some(ctx) = context {
        let ctx = ctx.trim();
        if !ctx.is_empty() {
            messages.push(ChatMessage::system(ctx.to_string()));
        }
    }

    if !user.is_empty() {
        let (clean_text, inline_images) = yq_core::message::extract_inline_image_refs(user);
        if inline_images.is_empty() {
            messages.push(ChatMessage::user(user));
        } else {
            messages.push(build_multimodal_user_message_with_options(
                &clean_text,
                &inline_images,
                config.vision_enabled,
                config.effective_max_vision_images(),
                config.vision_detail.as_deref(),
            ));
        }
    }

    let dynamic_messages = messages.len() - 1;
    let tool_choice = if tools.is_empty() {
        None
    } else {
        Some("auto".to_string())
    };

    let request = ChatRequest {
        model: config.model.clone(),
        messages,
        temperature: Some(config.temperature),
        max_tokens: Some(config.max_tokens),
        stream: if stream { Some(true) } else { None },
        stream_options: if stream {
            Some(StreamOptions {
                include_usage: true,
            })
        } else {
            None
        },
        tools,
        tool_choice,
    };

    AssembledRequest {
        request,
        prefix_sha256: prefix.sha256().to_string(),
        prefix_bytes: prefix.len(),
        dynamic_messages,
    }
}

/// 将侧车（sidecar）保存的思维链按顺序回填到已组装请求中的历史 `assistant` 消息上。
///
/// 绝不触碰 `messages[0]`（固定区）以及 `system` / `user` / `tool` 消息；
/// 仅在目标 `assistant` 消息尚未携带 `reasoning_content` 且对应条目非空时写入。
pub fn apply_assistant_reasoning(
    request: &mut ChatRequest,
    assistant_reasoning: &[Option<String>],
) {
    let mut reasoning_iter = assistant_reasoning.iter();
    for msg in request.messages.iter_mut().skip(1) {
        if msg.role != "assistant" {
            continue;
        }
        let Some(slot) = reasoning_iter.next() else {
            break;
        };
        if msg.reasoning_content.is_none()
            && let Some(r) = slot.as_deref().filter(|s| !s.is_empty())
        {
            msg.reasoning_content = Some(r.to_string());
        }
    }
}

/// 安全地将浏览器 / 桌面等工具返回的截图追加到消息序列末尾，而不向 `role = "tool"`
/// 中塞入多模态数组。
///
/// 大多数 OpenAI 兼容网关（OpenAI / DeepSeek / New-API / vLLM 等）要求 `role = "tool"`
/// 的 `content` 必须是纯文本字符串，传入数组会直接返回 HTTP 400。调用方应先写入本轮全部
/// `role = "tool"` 文本结果，再调用本函数追加一条 `role = "user"` 视觉补充消息：
/// - `vision_enabled == true`：编码为标准 OpenAI Vision `image_url` 多模态消息；
/// - `vision_enabled == false`：优雅降级为纯文本图片说明，避免触发纯文本模型 400；
/// - 若 `attachments` 中没有有效载荷，则不修改 `messages` 并返回 `false`。
pub fn append_multimodal_tool_followup(
    messages: &mut Vec<ChatMessage>,
    tool_name: &str,
    tool_call_id: Option<&str>,
    attachments: &[ToolMediaAttachment],
    vision_enabled: bool,
) -> bool {
    append_multimodal_tool_followup_with_options(
        messages,
        tool_name,
        tool_call_id,
        attachments,
        vision_enabled,
        4,
        None,
    )
}

/// [`append_multimodal_tool_followup`] 的可配置变体（可限制最大图像数与默认 `detail`）。
pub fn append_multimodal_tool_followup_with_options(
    messages: &mut Vec<ChatMessage>,
    tool_name: &str,
    tool_call_id: Option<&str>,
    attachments: &[ToolMediaAttachment],
    vision_enabled: bool,
    max_images: usize,
    default_detail: Option<&str>,
) -> bool {
    let usable: Vec<&ToolMediaAttachment> =
        attachments.iter().filter(|att| att.is_valid()).collect();
    if usable.is_empty() {
        return false;
    }

    let clean_tool = tool_name.trim();
    let label = if clean_tool.is_empty() {
        "tool"
    } else {
        clean_tool
    };
    let call_ref = tool_call_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| format!(" (call_id={id})"))
        .unwrap_or_default();

    if vision_enabled {
        let cap = if max_images == 0 {
            4
        } else {
            max_images.clamp(1, 8)
        };
        let detail_override = default_detail
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let shown = usable.len().min(cap);
        let caption = format!(
            "[工具视觉输出] 工具 `{label}`{call_ref} 返回了 {shown} 张图像，请结合前一条 tool 结果查看。"
        );
        let mut followup = ChatMessage::user(caption);
        for att in usable.into_iter().take(cap) {
            let mut part = att.to_image_url_part();
            if let Some(detail) = &detail_override {
                part.detail = Some(detail.clone());
            }
            followup = followup.with_image_attachment(part);
        }
        messages.push(followup);
    } else {
        let mut degraded = format!(
            "[工具视觉输出] 工具 `{label}`{call_ref} 返回了 {} 张图像：",
            usable.len()
        );
        for (idx, att) in usable.iter().enumerate() {
            let mime = att.media_type.trim();
            let mime = if mime.is_empty() { "image/png" } else { mime };
            degraded.push_str(&format!(
                "\n[附带工具图像 #{}: {}, base64 {} chars]",
                idx + 1,
                mime,
                att.data_base64.trim().len()
            ));
        }
        degraded.push_str(
            "\n（提示：当前模型未开启视觉模式，已降级为图像说明；如需直接看图请在配置开启 vision_enabled）",
        );
        messages.push(ChatMessage::user(degraded));
    }

    true
}

/// 构造多模态用户消息：开启视觉时编码为 OpenAI Vision `image_url` 数组；
/// 未开启视觉时优雅降级为可读的文字说明，绝不触发纯文本模型的 HTTP 400。
pub fn build_multimodal_user_message(
    text: &str,
    images: &[yq_core::message::ImageAttachment],
    vision_enabled: bool,
) -> ChatMessage {
    build_multimodal_user_message_with_options(text, images, vision_enabled, 4, None)
}

/// 构造多模态用户消息（可配置最大图片张数与默认 detail 覆盖）。
pub fn build_multimodal_user_message_with_options(
    text: &str,
    images: &[yq_core::message::ImageAttachment],
    vision_enabled: bool,
    max_images: usize,
    default_detail: Option<&str>,
) -> ChatMessage {
    if vision_enabled && !images.is_empty() {
        let cap = if max_images == 0 {
            4
        } else {
            max_images.clamp(1, 8)
        };
        let detail_override = default_detail
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let parts = images
            .iter()
            .take(cap)
            .map(|img| ImageUrlPart {
                url: img.url.clone(),
                detail: detail_override.clone().or_else(|| img.detail.clone()),
            })
            .collect();
        ChatMessage::user_with_images(text, parts)
    } else {
        let mut degraded = text.trim().to_string();
        for (idx, img) in images.iter().enumerate() {
            if !degraded.is_empty() {
                degraded.push('\n');
            }
            degraded.push_str(&img.fallback_description(idx + 1));
        }
        if !images.is_empty() {
            degraded.push_str("\n（提示：当前模型未开启视觉模式，已降级为图片引用说明；如需直接看图请在配置开启 vision_enabled）");
        }
        ChatMessage::user(degraded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yq_core::persona::Persona;
    use yq_core::prompt::{STATIC_RULES, SYSTEM_PROMPT};
    use yq_core::tools::ToolRegistry;

    fn make_prefix() -> StaticPrefix {
        let registry = ToolRegistry::new_default();
        let tools = registry.render_for_prefix();
        StaticPrefix::build(SYSTEM_PROMPT, &tools, &Persona::default(), STATIC_RULES)
    }

    fn make_config() -> LlmConfig {
        LlmConfig {
            base_url: "http://127.0.0.1:3000/v1".to_string(),
            api_key: "test".to_string(),
            model: "deepseek-chat".to_string(),
            ..LlmConfig::default()
        }
    }

    /// 历史里那条带图的用户消息，在请求体里必须是多模态数组；
    /// 其余消息（以及没图的历史）逐字节不变。
    #[test]
    fn history_images_become_multimodal_content_parts() {
        let prefix = make_prefix();
        let cfg = make_config();
        let history = vec![
            Message::user_with_images(
                "这是什么花",
                vec!["data:image/jpeg;base64,ZZZZ".to_string()],
            ),
            Message::assistant("看起来像月季"),
        ];
        let assembled = build_chat_request(&prefix, &[], &history, "", &cfg, false, Vec::new());
        let body = serde_json::to_value(&assembled.request).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let user = messages
            .iter()
            .find(|m| m["role"] == "user")
            .expect("历史里的用户消息要在请求体里");
        let parts = user["content"].as_array().expect("带图的那条应是数组");
        assert_eq!(
            parts[0],
            serde_json::json!({"type": "text", "text": "这是什么花"})
        );
        assert_eq!(parts[1]["image_url"]["url"], "data:image/jpeg;base64,ZZZZ");
        // 助手那条仍是普通字符串。
        let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(assistant["content"], "看起来像月季");
    }

    /// 核心断言：无论动态区如何变化，`messages[0]` 必须逐字节相同。
    #[test]
    fn first_message_is_byte_stable_across_rounds() {
        let prefix = make_prefix();
        let cfg = make_config();

        let mut firsts: Vec<String> = Vec::new();
        for round in 1..=10 {
            let memories: Vec<String> = (0..round)
                .map(|i| format!("记忆[{i}] 第 {round} 轮内容 rand={}", round * 7919))
                .collect();
            let history: Vec<Message> = (0..round)
                .map(|i| Message::user(format!("历史 {i} 轮")))
                .collect();
            let user = format!("第 {round} 轮提问 ts={}", round * 104729);

            let assembled =
                build_chat_request(&prefix, &memories, &history, &user, &cfg, false, Vec::new());

            // 首个消息必须是固定区
            assert_eq!(assembled.request.messages[0].role, "system");
            firsts.push(assembled.request.messages[0].content.clone());

            // 固定区指纹必须与 prefix 一致
            assert_eq!(assembled.prefix_sha256, prefix.sha256());
        }

        for (i, f) in firsts.iter().enumerate() {
            assert_eq!(
                f,
                &firsts[0],
                "第 {} 轮的 messages[0] 与首轮不一致 —— KV-cache 前缀漂移！",
                i + 1
            );
        }
    }

    /// 固定区一旦变化（改 persona），`messages[0]` 必须随之变化。
    #[test]
    fn first_message_changes_when_persona_changes() {
        let registry = ToolRegistry::new_default();
        let tools = registry.render_for_prefix();
        let cfg = make_config();

        let mut persona_a = Persona::default();
        let prefix_a = StaticPrefix::build(SYSTEM_PROMPT, &tools, &persona_a, STATIC_RULES);
        let req_a = build_chat_request(&prefix_a, &[], &[], "你好", &cfg, false, Vec::new());

        persona_a.tone = "严肃克制".to_string();
        let prefix_b = StaticPrefix::build(SYSTEM_PROMPT, &tools, &persona_a, STATIC_RULES);
        let req_b = build_chat_request(&prefix_b, &[], &[], "你好", &cfg, false, Vec::new());

        assert_ne!(
            req_a.request.messages[0].content,
            req_b.request.messages[0].content
        );
        assert_ne!(req_a.prefix_sha256, req_b.prefix_sha256);
    }

    /// 动态区内容不同时，前缀指纹必须保持不变。
    #[test]
    fn prefix_hash_unaffected_by_dynamic_content() {
        let prefix = make_prefix();
        let cfg = make_config();

        let a = build_chat_request(&prefix, &[], &[], "短", &cfg, false, Vec::new());
        let long_memories: Vec<String> = (0..50).map(|i| format!("记忆 {i}")).collect();
        let long_history: Vec<Message> = (0..30)
            .map(|i| Message::assistant(format!("回复 {i}")))
            .collect();
        let b = build_chat_request(
            &prefix,
            &long_memories,
            &long_history,
            "一条长得多的用户消息，含时间戳 2026-10-05T12:34:56",
            &cfg,
            false,
            Vec::new(),
        );

        assert_eq!(a.prefix_sha256, b.prefix_sha256);
        assert_ne!(
            a.request.messages.len(),
            b.request.messages.len(),
            "动态消息条数应不同"
        );
        assert_eq!(a.request.messages[0].content, b.request.messages[0].content);
    }

    /// 记忆为空时不应插入空的记忆块（避免无意义消息）。
    #[test]
    fn empty_memories_insert_no_block() {
        let prefix = make_prefix();
        let cfg = make_config();
        let assembled = build_chat_request(&prefix, &[], &[], "你好", &cfg, false, Vec::new());
        assert_eq!(assembled.request.messages.len(), 2); // system + user
        assert_eq!(assembled.request.messages[1].role, "user");
    }

    /// 环境说明（时间）只落动态区：`messages[0]` 与固定区逐字节相同，
    /// 说明本身排在最后一条用户消息之前。
    #[test]
    fn context_notice_lands_in_dynamic_area_only() {
        let prefix = make_prefix();
        let cfg = make_config();
        let notice = "【现在】2026-12-11 周五 20:25（UTC+08:00）。";

        let plain = build_chat_request(&prefix, &[], &[], "你好", &cfg, false, Vec::new());
        let with_ctx = build_chat_request_with_context(
            &prefix,
            &[],
            Some(notice),
            &[],
            "你好",
            &cfg,
            false,
            Vec::new(),
        );

        assert_eq!(with_ctx.request.messages[0].content, prefix.text());
        assert_eq!(with_ctx.prefix_sha256, plain.prefix_sha256);
        assert_eq!(
            with_ctx.request.messages.len(),
            plain.request.messages.len() + 1,
            "环境说明只应多出一条消息"
        );
        let idx = with_ctx.request.messages.len() - 2;
        assert_eq!(with_ctx.request.messages[idx].role, "system");
        assert_eq!(with_ctx.request.messages[idx].content, notice);
        assert_eq!(with_ctx.request.messages.last().unwrap().role, "user");
        assert_eq!(with_ctx.dynamic_messages, plain.dynamic_messages + 1);
    }

    /// 中间轮没有用户消息时，环境说明落在末尾（最后一轮收尾提示同理排在其后）。
    #[test]
    fn context_notice_without_user_message_sits_at_tail() {
        let prefix = make_prefix();
        let cfg = make_config();
        let notice = "【现在】2026-12-11 周五 20:25（UTC+08:00）。";
        let history = vec![Message::assistant("正在跑")];

        let assembled = build_chat_request_with_context(
            &prefix,
            &[],
            Some(notice),
            &history,
            "",
            &cfg,
            false,
            Vec::new(),
        );

        let last = assembled.request.messages.last().expect("至少两条消息");
        assert_eq!(last.role, "system");
        assert_eq!(last.content, notice);
        assert_eq!(assembled.request.messages[0].content, prefix.text());
    }

    /// `None` / 空白说明：请求体与旧签名逐字节相同（既有入口零行为变化）。
    #[test]
    fn empty_context_keeps_old_bytes() {
        let prefix = make_prefix();
        let cfg = make_config();
        let memories = vec!["记忆一".to_string()];
        let history = vec![Message::user("早上好"), Message::assistant("早")];

        let base = build_chat_request(
            &prefix,
            &memories,
            &history,
            "今天几号",
            &cfg,
            false,
            Vec::new(),
        );
        for ctx in [None, Some(""), Some("   \n\t ")] {
            let other = build_chat_request_with_context(
                &prefix,
                &memories,
                ctx,
                &history,
                "今天几号",
                &cfg,
                false,
                Vec::new(),
            );
            assert_eq!(
                serde_json::to_string(&base.request).expect("可序列化"),
                serde_json::to_string(&other.request).expect("可序列化"),
                "ctx={ctx:?} 时请求体应与旧版逐字节相同"
            );
        }
    }

    #[test]
    fn multimodal_vision_serializes_openai_image_url_and_gracefully_degrades() {
        let prefix = make_prefix();
        let mut cfg = make_config();
        let input = "帮我看看报错截图 [image:https://example.com/err.png]";

        // 1) 未开启视觉 → 优雅降级为纯文本字符串，不发 image_url 数组
        cfg.vision_enabled = false;
        let degraded = build_chat_request(&prefix, &[], &[], input, &cfg, false, Vec::new());
        assert_eq!(degraded.prefix_sha256, prefix.sha256());
        let degraded_json = serde_json::to_value(&degraded.request).unwrap();
        let last = degraded_json["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert!(last["content"].is_string(), "降级时 content 必须是纯字符串");
        assert!(last["content"].as_str().unwrap().contains("附带图片 #1"));

        // 2) 开启视觉 → 序列化为标准 OpenAI Vision 数组
        cfg.vision_enabled = true;
        let vision = build_chat_request(&prefix, &[], &[], input, &cfg, false, Vec::new());
        assert_eq!(vision.prefix_sha256, prefix.sha256());
        let vision_json = serde_json::to_value(&vision.request).unwrap();
        let vlast = vision_json["messages"].as_array().unwrap().last().unwrap();
        let arr = vlast["content"]
            .as_array()
            .expect("视觉模式 content 应为数组");
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[1]["type"], "image_url");
        assert_eq!(arr[1]["image_url"]["url"], "https://example.com/err.png");
    }

    #[test]
    fn assistant_reasoning_content_is_preserved_across_multi_round_tool_calls() {
        let prefix = make_prefix();
        let cfg = make_config();

        // 1) 通过 yq_core::Message 嵌入标记传递 CoT（含 tool_calls 与普通 assistant）
        let mut assistant_call = Message::assistant(encode_assistant_content_with_reasoning(
            "准备读取文件",
            Some("先检查 Cargo.toml 确认依赖版本"),
        ));
        assistant_call.tool_calls.push(yq_core::message::ToolCall {
            tool_call_id: "call_1".into(),
            tool_name: "read".into(),
            arguments: serde_json::json!({"path": "Cargo.toml"}),
        });
        let tool_res = Message::tool(yq_core::message::ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: "read".into(),
            content: "[package]\nname = \"yq-llm\"".into(),
            is_error: false,
        });
        let assistant_plain = Message::assistant(encode_assistant_content_with_reasoning(
            "确认完毕",
            Some("依赖正常，无需额外修改"),
        ));

        let assembled = build_chat_request(
            &prefix,
            &[],
            &[assistant_call, tool_res, assistant_plain],
            "",
            &cfg,
            false,
            Vec::new(),
        );
        assert_eq!(assembled.prefix_sha256, prefix.sha256());
        let json = serde_json::to_value(&assembled.request).unwrap();
        let msgs = json["messages"].as_array().unwrap();
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"], "准备读取文件");
        assert_eq!(
            msgs[1]["reasoning_content"],
            "先检查 Cargo.toml 确认依赖版本"
        );
        assert_eq!(msgs[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(msgs[2]["role"], "tool");
        assert!(msgs[2].get("reasoning_content").is_none());
        assert_eq!(msgs[3]["role"], "assistant");
        assert_eq!(msgs[3]["content"], "确认完毕");
        assert_eq!(msgs[3]["reasoning_content"], "依赖正常，无需额外修改");

        // 2) 直接用 ChatMessage 历史组装时，reasoning_content 必须原样保留
        let chat_history = vec![
            ChatMessage::assistant_with_reasoning("第一轮结论", "深度推导过程"),
            ChatMessage::tool_result("call_9", "ok"),
        ];
        let direct = build_chat_request_from_chat_messages(
            &prefix,
            &[],
            None,
            &chat_history,
            "继续",
            &cfg,
            false,
            Vec::new(),
        );
        assert_eq!(direct.request.messages[0].content, prefix.text());
        assert_eq!(
            direct.request.messages[1].reasoning_content.as_deref(),
            Some("深度推导过程")
        );
        assert!(direct.request.messages[2].reasoning_content.is_none());

        // 3) 侧车回填 apply_assistant_reasoning
        let mut plain_req = build_chat_request(
            &prefix,
            &[],
            &[Message::user("hi"), Message::assistant("hello")],
            "",
            &cfg,
            false,
            Vec::new(),
        )
        .request;
        apply_assistant_reasoning(&mut plain_req, &[Some("侧车思维链".into())]);
        assert!(plain_req.messages[0].reasoning_content.is_none());
        assert!(plain_req.messages[1].reasoning_content.is_none());
        assert_eq!(
            plain_req.messages[2].reasoning_content.as_deref(),
            Some("侧车思维链")
        );
    }

    #[test]
    fn multimodal_tool_followup_keeps_tool_role_text_only() {
        let mut messages = vec![
            ChatMessage::system("static prefix"),
            ChatMessage::tool_result("call_browser_1", "已截取页面 viewport"),
        ];
        let screenshots = vec![ToolMediaAttachment::new(
            "image/png",
            "iVBORw0KGgo=",
            Some("high".into()),
        )];

        // 开启视觉 → 追加 role=user 多模态数组，role=tool 保持纯字符串
        assert!(append_multimodal_tool_followup(
            &mut messages,
            "browser_screenshot",
            Some("call_browser_1"),
            &screenshots,
            true,
        ));
        assert_eq!(messages.len(), 3);
        let tool_json = serde_json::to_value(&messages[1]).unwrap();
        assert_eq!(tool_json["role"], "tool");
        assert!(tool_json["content"].is_string());

        let followup_json = serde_json::to_value(&messages[2]).unwrap();
        assert_eq!(followup_json["role"], "user");
        let parts = followup_json["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert!(
            parts[0]["text"]
                .as_str()
                .unwrap()
                .contains("browser_screenshot")
        );
        assert_eq!(
            parts[1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert_eq!(parts[1]["image_url"]["detail"], "high");

        // 关闭视觉 → 降级为纯文本 user 消息，不发 image_url 数组
        let mut degraded_msgs = vec![ChatMessage::tool_result("call_2", "ok")];
        assert!(append_multimodal_tool_followup(
            &mut degraded_msgs,
            "desktop_capture",
            Some("call_2"),
            &screenshots,
            false,
        ));
        let degraded_json = serde_json::to_value(&degraded_msgs[1]).unwrap();
        assert_eq!(degraded_json["role"], "user");
        assert!(degraded_json["content"].is_string());
        assert!(
            degraded_json["content"]
                .as_str()
                .unwrap()
                .contains("desktop_capture")
        );

        // 空或无效附件 → 不追加消息
        let empty = vec![ToolMediaAttachment::new("image/png", "   ", None)];
        assert!(!append_multimodal_tool_followup(
            &mut degraded_msgs,
            "desktop_capture",
            None,
            &empty,
            true,
        ));
        assert_eq!(degraded_msgs.len(), 2);
    }

    #[test]
    fn embedded_reasoning_escapes_literal_close_tag_and_ignores_plain_text_tag() {
        // 1) CoT 内部出现字面 `</reasoning_content>` 及转义形式 `<\/reasoning_content>` 时必须无损往返
        let cot = "分析标签 </reasoning_content> 以及已转义的 <\\/reasoning_content> 不能提前截断";
        let answer = "正式回复正文（也可包含 </reasoning_content>）";
        let encoded = encode_assistant_content_with_reasoning(answer, Some(cot));
        assert!(encoded.starts_with(REASONING_TAG_OPEN));
        let (body, extracted) = extract_embedded_reasoning(&encoded);
        assert_eq!(body, answer);
        assert_eq!(extracted.as_deref(), Some(cot));

        // 2) 普通助手回复直接以 `<reasoning_content>...</reasoning_content>` 开头（无内部信封前缀）时，
        // 绝不能被误拆为思维链
        let plain_mention = "<reasoning_content>示例说明</reasoning_content> 这是普通回复正文";
        let (plain_body, plain_reasoning) = extract_embedded_reasoning(plain_mention);
        assert_eq!(plain_body, plain_mention);
        assert!(plain_reasoning.is_none());
    }
}
