// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-core 统一错误类型、统一错误分类与请求级 Correlation ID 透传。

use std::future::Future;
use std::io::ErrorKind;

use thiserror::Error;

pub use yq_distributed::diagnostic::{
    CORRELATION_ID_ENV, CORRELATION_ID_HEADER, ClassifyError, CorrelationId, ErrorCategory,
    ErrorReceipt, ErrorSeverity, Recovery, classify_error_text,
};

tokio::task_local! {
    static CURRENT_CORRELATION_ID: CorrelationId;
}

/// 在当前异步任务作用域内绑定请求级 `correlation_id`，供下游 Agent / LLM / Tool / Hub 自动透传。
pub async fn with_correlation_id<F>(correlation_id: CorrelationId, fut: F) -> F::Output
where
    F: Future,
{
    CURRENT_CORRELATION_ID.scope(correlation_id, fut).await
}

/// 读取当前异步任务作用域内的 `correlation_id`（若调用方尚未进入作用域则返回 `None`）。
pub fn current_correlation_id() -> Option<CorrelationId> {
    CURRENT_CORRELATION_ID.try_with(Clone::clone).ok()
}

/// 读取当前作用域的 `correlation_id`；若缺失则自动生成一个新的 UUIDv4 关联 ID。
pub fn current_or_new_correlation_id() -> CorrelationId {
    current_correlation_id().unwrap_or_else(CorrelationId::generate)
}

/// 将 `std::io::Error` 归类到统一错误类别。
pub fn classify_io_error(err: &std::io::Error) -> ErrorCategory {
    match err.kind() {
        ErrorKind::PermissionDenied => ErrorCategory::PolicyDenied,
        ErrorKind::TimedOut
        | ErrorKind::Interrupted
        | ErrorKind::WouldBlock
        | ErrorKind::ConnectionRefused
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::BrokenPipe
        | ErrorKind::UnexpectedEof => ErrorCategory::Transient,
        _ => ErrorCategory::Permanent,
    }
}

/// 工具执行错误。
#[derive(Debug, Error)]
pub enum ToolError {
    /// 参数 JSON 不合法
    #[error("工具参数不合法: {0}")]
    InvalidArguments(String),

    /// 缺少必需参数
    #[error("缺少必需参数: {0}")]
    MissingArgument(&'static str),

    /// 文件系统错误
    #[error("文件操作失败: {0}")]
    Io(#[from] std::io::Error),

    /// 目标路径越界（超出允许工作目录）
    #[error("路径越界，拒绝访问: {0}")]
    PathOutOfBounds(String),

    /// 子代理执行失败
    #[error("子代理执行失败: {0}")]
    SubagentFailed(String),

    /// 其他工具错误
    #[error("工具执行错误: {0}")]
    Other(String),
}

impl ClassifyError for ToolError {
    fn error_category(&self) -> ErrorCategory {
        match self {
            Self::InvalidArguments(_) | Self::MissingArgument(_) => ErrorCategory::Permanent,
            Self::Io(err) => classify_io_error(err),
            Self::PathOutOfBounds(_) => ErrorCategory::PolicyDenied,
            Self::SubagentFailed(msg) | Self::Other(msg) => classify_error_text(msg),
        }
    }
}

/// yq-core 核心错误。
#[derive(Debug, Error)]
pub enum CoreError {
    /// 工具错误
    #[error(transparent)]
    Tool(#[from] ToolError),

    /// persona 配置文件读取失败
    #[error("读取 persona 配置失败: {0}")]
    PersonaIo(#[from] std::io::Error),

    /// persona 配置解析失败
    #[error("解析 persona 配置失败: {0}")]
    PersonaParse(#[from] toml::de::Error),

    /// 消息构造错误
    #[error("消息错误: {0}")]
    Message(String),

    /// 其他核心错误
    #[error("核心错误: {0}")]
    Other(String),
}

impl ClassifyError for CoreError {
    fn error_category(&self) -> ErrorCategory {
        match self {
            Self::Tool(err) => err.error_category(),
            Self::PersonaIo(err) => classify_io_error(err),
            Self::PersonaParse(_) | Self::Message(_) => ErrorCategory::Permanent,
            Self::Other(msg) => classify_error_text(msg),
        }
    }
}

impl ClassifyError for crate::persona::PersonaError {
    fn error_category(&self) -> ErrorCategory {
        use crate::persona::PersonaError;
        match self {
            PersonaError::BoundaryProtected => ErrorCategory::PolicyDenied,
            PersonaError::Io(err) => classify_io_error(err),
            PersonaError::UnknownField(_)
            | PersonaError::InvalidFieldKind(_)
            | PersonaError::InvalidValue(_)
            | PersonaError::UnknownPreset(_)
            | PersonaError::NoRollbackSnapshot(_)
            | PersonaError::Toml(_) => ErrorCategory::Permanent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_and_tool_errors_map_to_unified_categories() {
        assert_eq!(
            ToolError::PathOutOfBounds("/etc/passwd".into()).error_category(),
            ErrorCategory::PolicyDenied
        );
        assert_eq!(
            ToolError::MissingArgument("path").error_category(),
            ErrorCategory::Permanent
        );
        assert_eq!(
            ToolError::Io(std::io::Error::new(ErrorKind::TimedOut, "timeout")).error_category(),
            ErrorCategory::Transient
        );
        assert_eq!(
            ToolError::Io(std::io::Error::new(ErrorKind::PermissionDenied, "eacces"))
                .error_category(),
            ErrorCategory::PolicyDenied
        );
        assert_eq!(
            CoreError::Tool(ToolError::PathOutOfBounds("/root".into())).error_category(),
            ErrorCategory::PolicyDenied
        );
        assert_eq!(
            crate::persona::PersonaError::BoundaryProtected.error_category(),
            ErrorCategory::PolicyDenied
        );
    }

    #[tokio::test]
    async fn task_local_correlation_id_propagates_across_nested_awaits() {
        assert!(current_correlation_id().is_none());
        let cid = CorrelationId::parse("cid-core-scope-01").unwrap();
        let observed = with_correlation_id(cid.clone(), async {
            tokio::task::yield_now().await;
            current_correlation_id()
        })
        .await;
        assert_eq!(observed, Some(cid));
        assert!(current_correlation_id().is_none());
    }
}
