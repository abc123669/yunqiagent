// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 工作区路径边界。
//!
//! Life Loop、Hub 无人值守委派和 Worker 任务目录共用这一处判断，避免各写一套
//! `..` / 绝对路径 / 符号链接检查。它只回答「解析之后还在不在这棵目录里」。
//! 备份、进程组和 OS 帐号都不是沙箱。这里只回答路径解析结果；shell 命令文本里
//! 能静态看见的字面路径由 `yq-core` 的 `tools::shell_guard` 另行检查（同样不是沙箱）。

use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfineError {
    #[error("{0}")]
    Root(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Escape(String),
}

impl crate::diagnostic::ClassifyError for ConfineError {
    fn error_category(&self) -> crate::diagnostic::ErrorCategory {
        crate::diagnostic::ErrorCategory::PolicyDenied
    }
}

/// 已规范化的工作区根。`open` 拒绝文件系统根，因为那不再是边界。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceBoundary {
    root: PathBuf,
}

impl WorkspaceBoundary {
    /// 把 `root` 收成真实目录。相对路径按进程当前目录解析。
    pub fn open(root: &Path) -> Result<Self, ConfineError> {
        let root = canonical_dir(root)?;
        if is_filesystem_root(&root) {
            return Err(ConfineError::Root(
                "无人值守工作区不能是文件系统根目录".into(),
            ));
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `requested` 为相对路径时拼在工作区根上；绝对路径也必须落在根内。
    /// 尚不存在的尾部可以返回（供 write 创建），但任何一步走出根都拒绝。
    pub fn confine(&self, requested: &Path) -> Result<PathBuf, ConfineError> {
        confine_under(&self.root, requested)
    }
}

/// 把 `requested` 收进 `root`。`root` 必须是已存在的目录，可以是相对路径。
pub fn confine_path(root: &Path, requested: &Path) -> Result<PathBuf, ConfineError> {
    let root = canonical_dir(root)?;
    confine_under(&root, requested)
}

/// 无人值守 Hub 任务的来源。操作员 `hub submit`（`cli`）和测试用的 `hub` 不在此列。
pub fn unattended_hub_source(source: &str) -> bool {
    matches!(source, "life" | "companion_delegate")
}

/// Life / companion_delegate 实际使用的工作目录。
///
/// 空 `requested` 表示用根本身。结果是已存在的真实目录，供适配器 `-C` / `current_dir`。
pub fn unattended_workspace(root: &Path, requested: &Path) -> Result<PathBuf, ConfineError> {
    let boundary = WorkspaceBoundary::open(root)?;
    if requested.as_os_str().is_empty() {
        return Ok(boundary.root().to_path_buf());
    }
    let confined = boundary.confine(requested)?;
    if !confined.is_dir() {
        return Err(ConfineError::Root(format!(
            "无人值守工作目录不存在或不是目录: {}",
            confined.display()
        )));
    }
    canonical_dir(&confined)
}

/// 启动无人值守适配器前再钉一次。
///
/// 只接受绝对、且与自身规范化结果相同的真实目录，从而拒绝 `.`、`..` 和
/// 启动前被换成符号链接的路径。允许根由提交方用 [`unattended_workspace`] 决定。
pub fn pin_unattended_workdir(workspace: &str) -> Result<PathBuf, ConfineError> {
    let trimmed = workspace.trim();
    let path = Path::new(trimmed);
    if trimmed.is_empty() || !path.is_absolute() {
        return Err(ConfineError::Invalid(
            "无人值守工作目录必须是绝对路径".into(),
        ));
    }
    let boundary = WorkspaceBoundary::open(path)?;
    if boundary.root() != path {
        return Err(ConfineError::Escape(format!(
            "无人值守工作目录必须是规范化后的真实目录，拒绝 {trimmed}"
        )));
    }
    Ok(boundary.root().to_path_buf())
}

fn canonical_dir(path: &Path) -> Result<PathBuf, ConfineError> {
    if path.as_os_str().is_empty() {
        return Err(ConfineError::Root("工作区根目录为空".into()));
    }
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        ConfineError::Root(format!("工作区根目录不可用 {}: {error}", path.display()))
    })?;
    let canonical = strip_verbatim(&canonical);
    if !canonical.is_dir() {
        return Err(ConfineError::Root(format!(
            "工作区根目录不是目录: {}",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// 词法路径在根内就直接用；否则若它真实存在且解析后仍在根内，用解析结果。
///
/// `root` 恒为规范化后的真实路径，而调用方给的路径可能经由符号链接指向同一个
/// 目录（典型：`$TMPDIR` 本身就是符号链接）。那种情况下词法比较必然失败，
/// 但解析后的真实路径确实在边界内 —— 应当放行，否则边界永远进不去。
fn resolve_within_root(root: &Path, lexical: &Path, candidate: &Path) -> Option<PathBuf> {
    if within(root, lexical) {
        return Some(lexical.to_path_buf());
    }
    let canonical = std::fs::canonicalize(candidate).ok()?;
    let canonical = strip_verbatim(&canonical);
    within(root, &canonical).then_some(canonical)
}

fn confine_under(root: &Path, requested: &Path) -> Result<PathBuf, ConfineError> {
    if requested.to_str().is_none() {
        return Err(ConfineError::Invalid("路径包含非 UTF-8".into()));
    }
    if requested.as_os_str().is_empty() {
        return Ok(root.to_path_buf());
    }
    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        root.join(requested)
    };
    let lexical = lexical_normalize(&candidate);
    let lexical = resolve_within_root(root, &lexical, &candidate)
        .ok_or_else(|| ConfineError::Escape(format!("路径越出工作区: {}", requested.display())))?;
    let suffix = lexical
        .strip_prefix(root)
        .map_err(|_| ConfineError::Escape(format!("路径越出工作区: {}", requested.display())))?;
    let mut resolved = root.to_path_buf();
    for component in suffix.components() {
        let Component::Normal(name) = component else {
            return Err(ConfineError::Escape(format!(
                "路径越出工作区: {}",
                requested.display()
            )));
        };
        let next = resolved.join(name);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::canonicalize(&next).map_err(|error| {
                    ConfineError::Escape(format!(
                        "无法确认符号链接仍在工作区内 {}: {error}",
                        next.display()
                    ))
                })?;
                resolved = strip_verbatim(&target);
                if !within(root, &resolved) {
                    return Err(ConfineError::Escape(format!(
                        "路径经符号链接越出工作区: {}",
                        requested.display()
                    )));
                }
            }
            Ok(_) => {
                resolved = next;
                if !within(root, &resolved) {
                    return Err(ConfineError::Escape(format!(
                        "路径越出工作区: {}",
                        requested.display()
                    )));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                resolved = next;
                if !within(root, &resolved) {
                    return Err(ConfineError::Escape(format!(
                        "路径越出工作区: {}",
                        requested.display()
                    )));
                }
            }
            Err(error) => {
                return Err(ConfineError::Invalid(format!(
                    "无法读取 {}: {error}",
                    next.display()
                )));
            }
        }
    }
    if !within(root, &resolved) {
        return Err(ConfineError::Escape(format!(
            "路径越出工作区: {}",
            requested.display()
        )));
    }
    Ok(resolved)
}

fn within(root: &Path, path: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn is_filesystem_root(path: &Path) -> bool {
    path.parent().is_none()
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::ParentDir) | None => out.push(".."),
                Some(Component::RootDir) | Some(Component::Prefix(_)) | Some(Component::CurDir) => {
                }
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `canonicalize` 在 Windows 上会加 `\\?\` 前缀，和调用方持有的路径对不上。
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let Some(rest) = text.strip_prefix(r"\\?\") else {
        return path.to_path_buf();
    };
    if let Some(unc) = rest.strip_prefix(r"UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    PathBuf::from(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "yq-confine-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn canonical(path: &Path) -> PathBuf {
        strip_verbatim(&std::fs::canonicalize(path).unwrap())
    }

    #[test]
    fn relative_and_absolute_paths_stay_inside() {
        let parent = TempDir::new();
        let root = parent.path().join("ws");
        let evil = parent.path().join("ws-evil");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&evil).unwrap();
        std::fs::write(root.join("ok.txt"), "yes").unwrap();
        std::fs::write(evil.join("secret"), "no").unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let root_real = canonical(&root);

        assert_eq!(
            confine_path(&root, Path::new("ok.txt")).unwrap(),
            root_real.join("ok.txt")
        );
        assert_eq!(
            confine_path(&root, &root_real.join("ok.txt")).unwrap(),
            root_real.join("ok.txt")
        );
        assert_eq!(
            confine_path(&root, Path::new("sub/../ok.txt")).unwrap(),
            root_real.join("ok.txt")
        );
        assert_eq!(confine_path(&root, Path::new("")).unwrap(), root_real);
        assert_eq!(
            confine_path(&root, Path::new("new/dir/file.txt")).unwrap(),
            root_real.join("new/dir/file.txt")
        );
        assert!(confine_path(&root, Path::new("../ws-evil/secret")).is_err());
        assert!(confine_path(&root, &evil.join("secret")).is_err());
        assert!(confine_path(&root, Path::new("/etc/hostname")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_leave_and_internal_aliases_resolve_inside() {
        let parent = TempDir::new();
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("ok.txt"), "yes").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", root.join("leak")).unwrap();
        std::os::unix::fs::symlink("ok.txt", root.join("alias")).unwrap();
        let root_real = canonical(&root);

        assert!(confine_path(&root, Path::new("leak")).is_err());
        assert_eq!(
            confine_path(&root, Path::new("alias")).unwrap(),
            root_real.join("ok.txt")
        );
        std::os::unix::fs::symlink(&root_real, parent.path().join("link")).unwrap();
        assert!(pin_unattended_workdir(&parent.path().join("link").to_string_lossy()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_prefix_into_root_is_accepted() {
        // `$TMPDIR` 这类路径本身可能是符号链接：根被规范化成真实路径后，
        // 经由链接拼出的候选路径词法上必然「越界」，但解析后确实在根内。
        let parent = TempDir::new();
        let real = parent.path().join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let root_real = canonical(&real);

        assert_eq!(
            unattended_workspace(&real, &link.join("sub")).unwrap(),
            root_real.join("sub")
        );
        // 经由链接也休想走出去
        assert!(unattended_workspace(&real, &link.join("..").join("outside")).is_err());
    }

    #[test]
    fn unattended_workspace_uses_root_and_rejects_escape_and_filesystem_root() {
        let parent = TempDir::new();
        let root = parent.path().join("ws");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let root_real = canonical(&root);

        assert_eq!(
            unattended_workspace(&root, Path::new("")).unwrap(),
            root_real
        );
        assert_eq!(
            unattended_workspace(&root, Path::new("sub")).unwrap(),
            root_real.join("sub")
        );
        assert!(unattended_workspace(&root, Path::new("../outside")).is_err());
        assert!(unattended_workspace(Path::new("/"), Path::new("")).is_err());
        assert!(WorkspaceBoundary::open(Path::new("/")).is_err());
    }

    #[test]
    fn pin_requires_a_canonical_absolute_directory() {
        let parent = TempDir::new();
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        let root_real = canonical(&root);

        assert!(pin_unattended_workdir(".").is_err());
        assert!(pin_unattended_workdir("").is_err());
        assert!(pin_unattended_workdir("/no/such/yq-confine-dir").is_err());
        assert_eq!(
            pin_unattended_workdir(&root_real.to_string_lossy()).unwrap(),
            root_real
        );
        assert!(unattended_hub_source("life"));
        assert!(unattended_hub_source("companion_delegate"));
        assert!(!unattended_hub_source("cli"));
        assert!(!unattended_hub_source("hub"));
        assert!(!unattended_hub_source(""));
    }
}
