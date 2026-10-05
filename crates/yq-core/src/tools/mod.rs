//! 工具系统 —— 五工具抽象与固定顺序注册表
//!
//! 硬性约束：
//!   · 五工具定义**顺序固定**（read → write → edit → bash → delegate），
//!     不得因运行时状态、配置或调用时机重排
//!   · `input_schema` 是 `&'static str`（编译期字面量），
//!     前缀组装时**直接拼接字符串**，全程不经过 `serde_json::Value`
//!   · 工具**结果**只能进入动态区，绝不出现在固定区
//!   · 所有标识符 snake_case

pub mod bash;
pub mod delegate;
pub mod edit;
pub mod read;
pub mod write;

use async_trait::async_trait;
use serde_json::Value;

use crate::error::ToolError;

/// 工具定义的元数据。
///
/// 所有字段均为编译期常量，天然保证固定区字节级稳定。
#[derive(Debug, Clone, Copy)]
pub struct ToolDefinition {
    /// 工具名（snake_case）
    pub name: &'static str,
    /// 用途描述（进固定区）
    pub description: &'static str,
    /// 参数 JSON Schema 的**字面量字符串**（原始 raw string）。
    ///
    /// 直接拼接进前缀，不经 `serde_json` 序列化 —— 杜绝 Map 顺序漂移。
    pub input_schema: &'static str,
}

/// 工具统一接口。
#[async_trait]
pub trait Tool: Send + Sync {
    /// 返回工具定义（name / description / input_schema）。
    fn definition(&self) -> ToolDefinition;

    /// 执行工具，返回结果文本。
    ///
    /// 返回值只会被写入**动态区**。
    async fn execute(&self, args: Value) -> Result<String, ToolError>;

    /// 便利方法：返回工具名。
    fn name(&self) -> &'static str {
        self.definition().name
    }
}

/// 五工具注册表。
///
/// 内部 `Vec` 的顺序即固定区中的定义顺序 —— **注册顺序写死，永不重排**。
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    /// 按 SPEC 规定的固定顺序注册全部五工具：
    ///
    /// 1. read
    /// 2. write
    /// 3. edit
    /// 4. bash
    /// 5. delegate
    ///
    /// 顺序写死在函数体内，不接受任何参数调整。
    pub fn new_default() -> Self {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(read::ReadTool),
            Box::new(write::WriteTool),
            Box::new(edit::EditTool),
            Box::new(bash::BashTool),
            Box::new(delegate::DelegateTool),
        ];
        Self { tools }
    }

    /// 工具定义列表，顺序即注册顺序。
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(|t| t.definition()).collect()
    }

    /// 按名查找工具。
    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.definition().name == name)
            .map(|b| b.as_ref())
    }

    /// 工具数量。
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// 渲染"工具定义"前缀片段（进固定区）。
    ///
    /// 实现要点：
    ///   · 顺序严格按 `Vec` 顺序
    ///   · `input_schema` **直接 push_str 字面量**，不解析、不序列化
    ///   · 输出格式写死，保证字节级稳定
    pub fn render_for_prefix(&self) -> String {
        let mut out = String::new();
        for (idx, def) in self.definitions().iter().enumerate() {
            out.push_str("[tool ");
            out.push_str(&idx.to_string());
            out.push_str("] name=");
            out.push_str(def.name);
            out.push('\n');
            out.push_str("description=");
            out.push_str(def.description);
            out.push('\n');
            out.push_str("input_schema=");
            // 直接拼接编译期字面量，绝不经过 serde_json::Value
            out.push_str(def.input_schema);
            out.push('\n');
        }
        out
    }
}
