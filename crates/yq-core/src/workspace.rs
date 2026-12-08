//! 工作区硬边界（SEC-05 第一片）。
//!
//! # 问题
//!
//! 改造前 `read` / `write` / `edit` 拿到的路径原样交给文件系统：模型写
//! `/etc/hosts`、`../../.ssh/id_rsa`、`~/.aws/credentials` 都能读到、写到。
//! 远端会话（QQ、OneBot）默认只注册 memory/todo，但**授权私聊**和本机 CLI
//! 是拿得到主机工具的，那时唯一的限制就是 OS 帐号权限——而本程序通常以
//! 用户本人身份运行，等于没有限制。
//!
//! # 做法
//!
//! 允许的根目录来自 `YQ_WORKSPACE_ROOTS`（按平台路径分隔符，Unix `:`、
//! Windows `;`）。没配置时根是**进程当前目录**——也就是你在哪个项目里启动，
//! 就只能动哪个项目。
//!
//! 判定分两类：
//!   · 读（必须已存在）：`canonicalize` 之后再比，符号链接指向根外一样拒绝；
//!   · 写（可能新建）：找到最近的已存在祖先做 `canonicalize`，再把剩余组件
//!     按字面拼回去——这样「父目录是符号链接指向根外」也会被挡住。
//!
//! 任何 `..` 组件一律直接拒绝，不做字符串层面的归一化猜测：`a/../b` 这种
//! 写法在真实的模型调用里没有正当用途，拒绝比「猜你想要 b」更可审计。
//!
//! # 诚实边界（勿夸大）
//!
//! 这不是内核级沙箱，也不能防住 `bash`：shell 里 `cd /` 之后照样能读，
//! 真正的隔离需要受限执行身份（另一片）。这里解决的是「文件工具被诱导去动
//! 工作区外的文件」，以及把越界从「静默成功」变成「明确报错」。
//! 另外 `resolve_target` 与随后的写入之间存在 TOCTOU 窗口（检查后被换成
//! 符号链接）；关闭它需要 `openat2(RESOLVE_BENEATH)` 这类能力，当前不在本片。

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::error::ToolError;

/// 环境变量：允许的工作区根目录列表。
pub const ENV_ROOTS: &str = "YQ_WORKSPACE_ROOTS";

/// 允许模型文件工具触碰的根目录集合。
#[derive(Debug, Clone)]
pub struct WorkspaceBoundary {
    roots: Vec<PathBuf>,
}

impl WorkspaceBoundary {
    /// 从 `YQ_WORKSPACE_ROOTS` 读取；未配置时用当前工作目录。
    ///
    /// 配置了但一个都不存在时**不**回退到当前目录：静默放宽边界比报错更危险，
    /// 此时保留原始字面路径，越界判定自然全部失败（等于关闭文件工具）。
    pub fn from_env() -> Self {
        match std::env::var_os(ENV_ROOTS) {
            Some(raw) if !raw.is_empty() => {
                let roots: Vec<PathBuf> = std::env::split_paths(&raw).collect();
                Self::with_roots(roots)
            }
            _ => Self::with_roots(vec![
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            ]),
        }
    }

    /// 用显式根目录构造：逐个 `canonicalize`，去重，丢掉解析失败的项。
    pub fn with_roots<I, P>(roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        let mut resolved: Vec<PathBuf> = Vec::new();
        for root in roots {
            let root = root.into();
            let candidate = std::fs::canonicalize(&root).unwrap_or(root);
            if !resolved.iter().any(|existing| *existing == candidate) {
                resolved.push(candidate);
            }
        }
        if resolved.is_empty() {
            resolved.push(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        }
        Self { roots: resolved }
    }

    /// 允许的根目录（已 canonicalize）。
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// 主根：相对路径以它为基准，也是 `bash` 的工作目录。
    pub fn primary_root(&self) -> &Path {
        self.roots
            .first()
            .map(PathBuf::as_path)
            .unwrap_or_else(|| Path::new("."))
    }

    /// 解析一个**必须已存在**的路径（read / edit 的源文件）。
    pub fn resolve_existing(&self, requested: &str) -> Result<PathBuf, ToolError> {
        let absolute = self.absolute(requested);
        reject_parent_dir(&absolute, requested)?;
        let canonical = std::fs::canonicalize(&absolute).map_err(ToolError::Io)?;
        self.ensure_inside(canonical, requested)
    }

    /// 解析一个**可能需要新建**的路径（write 的目标文件）。
    pub fn resolve_target(&self, requested: &str) -> Result<PathBuf, ToolError> {
        let absolute = self.absolute(requested);
        reject_parent_dir(&absolute, requested)?;

        let mut existing = absolute;
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if std::fs::symlink_metadata(&existing).is_ok() {
                break;
            }
            let Some(name) = existing.file_name().map(|name| name.to_os_string()) else {
                return Err(ToolError::PathOutOfBounds(format!(
                    "{}（路径无效，允许的工作区：{}）",
                    requested.trim(),
                    self.roots_display()
                )));
            };
            tail.push(name);
            match existing.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => {
                    existing = parent.to_path_buf();
                }
                _ => {
                    return Err(ToolError::PathOutOfBounds(format!(
                        "{}（路径无效，允许的工作区：{}）",
                        requested.trim(),
                        self.roots_display()
                    )));
                }
            }
        }

        let mut path = std::fs::canonicalize(&existing).map_err(ToolError::Io)?;
        for name in tail.iter().rev() {
            path.push(name);
        }
        self.ensure_inside(path, requested)
    }

    /// 把所有根拼成一行，用于错误信息（让模型知道该往哪儿写）。
    pub fn roots_display(&self) -> String {
        self.roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join("、")
    }

    fn absolute(&self, requested: &str) -> PathBuf {
        let expanded = crate::tools::expand_tilde(requested);
        if expanded.is_absolute() {
            expanded
        } else {
            self.primary_root().join(expanded)
        }
    }

    fn ensure_inside(&self, canonical: PathBuf, requested: &str) -> Result<PathBuf, ToolError> {
        if self.roots.iter().any(|root| canonical.starts_with(root)) {
            Ok(canonical)
        } else {
            Err(ToolError::PathOutOfBounds(format!(
                "{}（允许的工作区：{}）",
                requested.trim(),
                self.roots_display()
            )))
        }
    }
}

impl Default for WorkspaceBoundary {
    fn default() -> Self {
        Self::from_env()
    }
}

/// 共享句柄：一个注册表里的四个文件工具共用同一份边界。
pub type SharedBoundary = Arc<WorkspaceBoundary>;

/// 拒绝任何 `..` 组件。
fn reject_parent_dir(path: &Path, requested: &str) -> Result<(), ToolError> {
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(ToolError::PathOutOfBounds(format!(
            "{}（路径里不允许出现 `..`，请写工作区内的相对路径或绝对路径）",
            requested.trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yq-workspace-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn write_file(path: &Path, body: &str) {
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
    }

    #[test]
    fn relative_path_lands_inside_the_root() {
        let root = scratch("ok");
        write_file(&root.join("note.txt"), "hi");
        let boundary = WorkspaceBoundary::with_roots(vec![root.clone()]);
        let resolved = boundary.resolve_existing("note.txt").unwrap();
        assert_eq!(resolved, root.join("note.txt"));
    }

    #[test]
    fn parent_dir_component_is_rejected_outright() {
        let root = scratch("dotdot");
        write_file(&root.join("note.txt"), "hi");
        let boundary = WorkspaceBoundary::with_roots(vec![root.clone()]);
        let err = boundary.resolve_existing("sub/../note.txt").unwrap_err();
        assert!(matches!(err, ToolError::PathOutOfBounds(_)));
        assert!(err.to_string().contains("`..`"));
    }

    #[test]
    fn absolute_path_outside_every_root_is_rejected() {
        let root = scratch("root-a");
        let outside = scratch("outside-a");
        write_file(&outside.join("secret.txt"), "secret");
        let boundary = WorkspaceBoundary::with_roots(vec![root]);
        let err = boundary
            .resolve_existing(outside.join("secret.txt").to_str().unwrap())
            .unwrap_err();
        assert!(matches!(err, ToolError::PathOutOfBounds(_)));
        assert!(err.to_string().contains("允许的工作区"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escaping_the_root_is_rejected() {
        let root = scratch("root-link");
        let outside = scratch("outside-link");
        write_file(&outside.join("secret.txt"), "secret");
        let link = root.join("escape.txt");
        std::os::unix::fs::symlink(outside.join("secret.txt"), &link).unwrap();
        let boundary = WorkspaceBoundary::with_roots(vec![root]);
        let err = boundary.resolve_existing("escape.txt").unwrap_err();
        assert!(matches!(err, ToolError::PathOutOfBounds(_)));
    }

    #[cfg(unix)]
    #[test]
    fn new_file_under_a_symlinked_parent_cannot_escape() {
        let root = scratch("root-link-dir");
        let outside = scratch("outside-link-dir");
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
        let boundary = WorkspaceBoundary::with_roots(vec![root]);
        let err = boundary.resolve_target("out/new.txt").unwrap_err();
        assert!(matches!(err, ToolError::PathOutOfBounds(_)));
    }

    #[test]
    fn new_nested_target_is_allowed_and_stays_inside() {
        let root = scratch("nested");
        let boundary = WorkspaceBoundary::with_roots(vec![root.clone()]);
        let resolved = boundary.resolve_target("deep/dir/file.txt").unwrap();
        assert_eq!(resolved, root.join("deep/dir/file.txt"));
    }

    #[test]
    fn multiple_roots_are_all_accepted() {
        let first = scratch("multi-1");
        let second = scratch("multi-2");
        write_file(&second.join("b.txt"), "b");
        let boundary = WorkspaceBoundary::with_roots(vec![first, second.clone()]);
        let resolved = boundary
            .resolve_existing(second.join("b.txt").to_str().unwrap())
            .unwrap();
        assert_eq!(resolved, second.join("b.txt"));
    }

    #[test]
    fn with_roots_never_returns_an_empty_set() {
        let boundary = WorkspaceBoundary::with_roots(Vec::<PathBuf>::new());
        assert_eq!(boundary.roots().len(), 1);
    }
}
