// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 消息模型 —— 对话上下文的基本单元
//!
//! 重要约束：
//!   · 本模块的类型出现在**动态区**（历史对话 / 工具结果）
//!   · **绝不进入固定区前缀**，因此允许含时间戳等可变字段
//!   · 所有字段名 snake_case

use serde::{Deserialize, Serialize};

/// 消息角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// 系统（仅用于固定区的系统提示，一般不作为动态消息）
    System,
    /// 用户
    User,
    /// 助手
    Assistant,
    /// 工具结果
    Tool,
}

impl Role {
    /// 转为数据库 / 序列化使用的字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一次工具调用请求（助手发出）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// 调用唯一标识（用于与 ToolResult 配对；属动态区，不进前缀）
    pub tool_call_id: String,
    /// 工具名（snake_case，如 "read"、"delegate"）
    pub tool_name: String,
    /// 参数（运行时解析后的 JSON；属动态区）
    pub arguments: serde_json::Value,
}

/// 一次工具执行结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    /// 对应 ToolCall 的 id
    pub tool_call_id: String,
    /// 工具名
    pub tool_name: String,
    /// 结果文本（进动态区，不污染前缀）
    pub content: String,
    /// 是否失败
    pub is_error: bool,
}

/// 一条对话消息附带的图片输入（多模态视觉桥接：支持 URL 或 data:image/...;base64,...）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// 图片 URL（http/https）或内联 data URI（data:image/png;base64,...）
    pub url: String,
    /// OpenAI Vision 细节级别（auto / low / high），缺省由网关决定
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// 可选文字说明（降级给纯文本模型时使用）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

impl ImageAttachment {
    /// 构造网络图片附件（仅接受 http/https 或 data:image/）。
    pub fn from_url(url: impl Into<String>) -> Option<Self> {
        let clean = url.into().trim().to_string();
        if clean.starts_with("http://")
            || clean.starts_with("https://")
            || clean.starts_with("data:image/")
        {
            Some(Self {
                url: clean,
                detail: Some("auto".to_string()),
                caption: None,
            })
        } else {
            None
        }
    }

    /// 从本地图片文件读取并编码为 data URI（上限 8 MiB，支持 png/jpg/jpeg/webp/gif）。
    pub fn from_local_file(path: &std::path::Path) -> Result<Self, String> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let mime = match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            _ => return Err(format!("不支持的图片扩展名: .{ext}")),
        };
        let meta = std::fs::metadata(path).map_err(|e| format!("读取图片失败: {e}"))?;
        if meta.len() == 0 || meta.len() > 8 * 1024 * 1024 {
            return Err("图片大小必须在 1 字节至 8 MiB 之间".into());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("读取图片内容失败: {e}"))?;
        let b64 = encode_base64(&bytes);
        Ok(Self {
            url: format!("data:{mime};base64,{b64}"),
            detail: Some("auto".to_string()),
            caption: path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| format!("本地图片 {n}")),
        })
    }

    /// 供不支持视觉的模型优雅降级使用的简短说明。
    pub fn fallback_description(&self, index: usize) -> String {
        if let Some(cap) = self.caption.as_deref().filter(|s| !s.trim().is_empty()) {
            format!("[附带图片 #{index}: {cap}]")
        } else if self.url.starts_with("data:image/") {
            format!("[附带图片 #{index}: 内联截图/图片]")
        } else {
            let short: String = self.url.chars().take(120).collect();
            format!("[附带图片 #{index}: {short}]")
        }
    }
}

/// 纯 Rust RFC 4648 标准 Base64 编码（零额外依赖）。
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 从用户输入文本中提取内联图片引用（支持 `[image:https://...]`、`[CQ:image,...,url=https://...]`、
/// 以及 `@img:/path/to/file.png`），返回 `(清洗后文本, 图片列表)`。
pub fn extract_inline_image_refs(raw: &str) -> (String, Vec<ImageAttachment>) {
    let mut images = Vec::new();
    let mut cleaned = raw.to_string();

    // 1) [image:URL]
    while let Some(start) = cleaned.find("[image:") {
        let rest = &cleaned[start + 7..];
        let Some(end_rel) = rest.find(']') else {
            break;
        };
        let target = rest[..end_rel].trim().to_string();
        if let Some(att) = ImageAttachment::from_url(&target) {
            images.push(att);
        } else if let Ok(att) = ImageAttachment::from_local_file(std::path::Path::new(&target)) {
            images.push(att);
        }
        cleaned.replace_range(start..start + 7 + end_rel + 1, "");
    }

    // 2) [CQ:image,...,url=https://...]
    while let Some(start) = cleaned.find("[CQ:image,") {
        let rest = &cleaned[start..];
        let Some(end_rel) = rest.find(']') else {
            break;
        };
        let cq = &rest[..=end_rel];
        if let Some(url_pos) = cq.find("url=") {
            let after = &cq[url_pos + 4..];
            let end_u = after.find([',', ']']).unwrap_or(after.len());
            let url = after[..end_u].replace("&amp;", "&");
            if let Some(att) = ImageAttachment::from_url(url) {
                images.push(att);
            }
        }
        cleaned.replace_range(start..start + end_rel + 1, "");
    }

    (cleaned.trim().to_string(), images)
}

impl From<String> for ImageAttachment {
    fn from(url: String) -> Self {
        Self {
            url,
            detail: None,
            caption: None,
        }
    }
}

impl From<&str> for ImageAttachment {
    fn from(url: &str) -> Self {
        Self::from(url.to_string())
    }
}

/// 一条对话消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// 角色
    pub role: Role,
    /// 文本内容
    pub content: String,
    /// 助手发起的工具调用（可选）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// 工具结果（role=Tool 时使用；可选）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<ToolResult>,
    /// 多模态图片附件（支持 `ImageAttachment` 与 `data:` URL；仅动态区，严禁进入固定区）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
}

impl Message {
    /// 构造一条用户消息。
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_result: None,
            images: Vec::new(),
        }
    }

    /// 构造一条附带图片的多模态用户消息（接受 `Vec<ImageAttachment>` 或 `Vec<String>`）。
    pub fn user_with_images<I: Into<ImageAttachment>>(
        content: impl Into<String>,
        images: Vec<I>,
    ) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_result: None,
            images: images.into_iter().map(Into::into).collect(),
        }
    }

    /// 构造一条助手消息。
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_result: None,
            images: Vec::new(),
        }
    }

    /// 构造一条工具结果消息。
    pub fn tool(result: ToolResult) -> Self {
        Self {
            role: Role::Tool,
            content: result.content.clone(),
            tool_calls: Vec::new(),
            tool_result: Some(result),
            images: Vec::new(),
        }
    }

    /// 渲染为动态区文本片段。
    ///
    /// 格式固定：`[role]\ncontent\n`
    pub fn render(&self) -> String {
        let mut s = String::new();
        s.push('[');
        s.push_str(self.role.as_str());
        s.push_str("]\n");
        s.push_str(&self.content);
        if !self.images.is_empty() {
            for (idx, img) in self.images.iter().enumerate() {
                s.push('\n');
                s.push_str(&img.fallback_description(idx + 1));
            }
        }
        s.push('\n');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_and_inline_image_extraction_work() {
        assert_eq!(encode_base64(b"hello"), "aGVsbG8=");
        assert_eq!(encode_base64(b"a"), "YQ==");
        assert_eq!(encode_base64(b"ab"), "YWI=");

        let (text, imgs) = extract_inline_image_refs(
            "帮我看看这个报错 [image:https://example.com/err.png] 还有 [CQ:image,file=a.jpg,url=https://img.qq.com/a.jpg&amp;t=1]",
        );
        assert_eq!(text, "帮我看看这个报错  还有");
        assert_eq!(imgs.len(), 2);
        assert_eq!(imgs[0].url, "https://example.com/err.png");
        assert_eq!(imgs[1].url, "https://img.qq.com/a.jpg&t=1");
    }
}
