//! 能力校验 —— 插件权限声明的**唯一**执行点
//!
//! 设计原则（SPEC 第十一节）：**宿主端做能力校验，超出声明范围拒绝**。
//!
//! 校验三个维度：
//!   1. **文件路径**：请求路径必须落在声明的路径前缀白名单内（防目录穿越）
//!   2. **网络域名**：请求域名必须在白名单内（也支持通配子域 `*.example.com`）
//!   3. **命令**：命令首词必须在白名单内
//!
//! 所有校验都是**纯函数式**的 —— 不碰文件系统、不发网络请求，因此完全可单测。

use std::path::{Component, Path, PathBuf};

use crate::manifest::PermissionDecl;

/// 一次能力请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capability {
    /// 访问文件路径
    FilePath(String),
    /// 访问网络域名
    NetworkDomain(String),
    /// 执行命令
    Command(String),
}

/// 能力声明集合（由清单编译而来，校验用）。
#[derive(Debug, Clone, Default)]
pub struct CapabilitySet {
    /// 允许的文件路径前缀（已规范化）
    file_paths: Vec<PathBuf>,
    /// 允许的网络域名
    network_domains: Vec<String>,
    /// 允许的命令
    commands: Vec<String>,
}

impl CapabilitySet {
    /// 由清单权限声明构建。
    pub fn from_decl(decl: &PermissionDecl) -> Self {
        Self {
            file_paths: decl
                .file_paths
                .iter()
                .filter_map(|p| normalize_allowed_root(p))
                .collect(),
            network_domains: decl.network_domains.clone(),
            commands: decl.commands.clone(),
        }
    }

    /// 是否声明了任何能力。
    pub fn is_empty(&self) -> bool {
        self.file_paths.is_empty() && self.network_domains.is_empty() && self.commands.is_empty()
    }

    /// 校验一个能力请求。
    ///
    /// 返回 `Ok(())` 表示**在声明范围内**；否则给出具体拒绝原因。
    pub fn check(&self, cap: &Capability) -> Result<(), CapabilityError> {
        match cap {
            Capability::FilePath(p) => self.check_path(p),
            Capability::NetworkDomain(d) => self.check_domain(d),
            Capability::Command(c) => self.check_command(c),
        }
    }

    /// 路径校验：必须落在某个声明前缀之下。
    ///
    /// 同时防御目录穿越：`/allowed/../../etc/passwd` 规范化后为 `/etc/passwd`，
    /// 不再落在 `/allowed` 之下 → 拒绝。
    /// 拒绝空路径、`.`、相对路径与文件系统根，避免 `Path::starts_with("") == true` 绕过。
    fn check_path(&self, requested: &str) -> Result<(), CapabilityError> {
        let Some(req) = normalize_requested_path(requested) else {
            return Err(CapabilityError::Denied {
                capability: format!("文件路径 {}", requested),
                reason: "路径为空、相对路径或包含非法前缀".to_string(),
            });
        };

        for allowed in &self.file_paths {
            if !is_valid_allowed_root(allowed) {
                continue;
            }
            if req.starts_with(allowed) {
                return Ok(());
            }
        }

        Err(CapabilityError::Denied {
            capability: format!("文件路径 {}", requested),
            reason: "不在声明的 file_paths 白名单内（或含目录穿越）".to_string(),
        })
    }

    /// 域名校验：精确匹配或通配子域匹配。
    fn check_domain(&self, requested: &str) -> Result<(), CapabilityError> {
        let req = requested.trim().to_ascii_lowercase();

        for pattern in &self.network_domains {
            let pat = pattern.trim().to_ascii_lowercase();
            if let Some(suffix) = pat.strip_prefix("*.") {
                // 通配：要求以 .suffix 结尾，且不是 suffix 裸域本身
                if req.ends_with(&format!(".{}", suffix)) {
                    return Ok(());
                }
            } else if req == pat {
                return Ok(());
            }
        }

        Err(CapabilityError::Denied {
            capability: format!("网络域名 {}", requested),
            reason: "不在声明的 network_domains 白名单内".to_string(),
        })
    }

    /// 命令校验：首词（可执行名）必须命中白名单。
    fn check_command(&self, requested: &str) -> Result<(), CapabilityError> {
        // split_whitespace 本身就会跳过首尾空白并按任意空白串切分，
        // 前置 trim() 是多余的中间遍历。
        let first = requested
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();

        // 允许"仅可执行名"或"含路径的完整名"两种写法命中
        let base = Path::new(&first)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| first.clone());

        if self.commands.iter().any(|c| c == &first || c == &base) {
            return Ok(());
        }

        Err(CapabilityError::Denied {
            capability: format!("命令 {}", requested),
            reason: format!("可执行文件 `{}` 不在声明的 commands 白名单内", base),
        })
    }
}

/// 能力校验错误。
#[derive(Debug, Clone, thiserror::Error)]
pub enum CapabilityError {
    /// 越权：声明外请求
    #[error("越权拒绝：{capability} —— {reason}")]
    Denied {
        /// 被拒的能力描述
        capability: String,
        /// 拒绝原因
        reason: String,
    },
}

fn is_valid_allowed_root(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path != Path::new(".")
        && path.is_absolute()
        && path.parent().is_some()
        && !matches!(path.components().next(), Some(Component::ParentDir))
}

fn normalize_allowed_root(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return None;
    }
    let normalized = normalize_path(Path::new(trimmed));
    is_valid_allowed_root(&normalized).then_some(normalized)
}

fn normalize_requested_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return None;
    }
    let normalized = normalize_path(Path::new(trimmed));
    if normalized.as_os_str().is_empty()
        || normalized == Path::new(".")
        || !normalized.is_absolute()
        || matches!(normalized.components().next(), Some(Component::ParentDir))
    {
        return None;
    }
    Some(normalized)
}

/// 规范化路径：解析 `.` / `..`，去掉多余分隔符（不访问文件系统）。
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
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

/// 剥离 Windows `\\?\` 逐字前缀，保证规范化比较一致。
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

fn canonical_base_dir(base: &Path) -> Result<PathBuf, CapabilityError> {
    if base.as_os_str().is_empty() {
        return Err(CapabilityError::Denied {
            capability: "路径边界".to_string(),
            reason: "根目录不能为空".to_string(),
        });
    }
    let canonical = std::fs::canonicalize(base).map_err(|e| CapabilityError::Denied {
        capability: format!("根目录 {}", base.display()),
        reason: format!("无法解析根目录: {}", e),
    })?;
    let canonical = strip_verbatim(&canonical);
    if !canonical.is_dir() {
        return Err(CapabilityError::Denied {
            capability: format!("根目录 {}", canonical.display()),
            reason: "根目录不是有效目录".to_string(),
        });
    }
    if canonical.parent().is_none() {
        return Err(CapabilityError::Denied {
            capability: format!("根目录 {}", canonical.display()),
            reason: "拒绝将文件系统根目录作为插件边界".to_string(),
        });
    }
    Ok(canonical)
}

/// 将相对路径 `rel` 约束在 `base` 目录之内（拒绝绝对路径、`..` 越界与符号链接逃逸）。
pub fn confine_path(base: &Path, rel: &Path) -> Result<PathBuf, CapabilityError> {
    if rel.to_str().is_none() {
        return Err(CapabilityError::Denied {
            capability: "相对路径".to_string(),
            reason: "路径包含非 UTF-8 字符".to_string(),
        });
    }
    if rel.as_os_str().is_empty() || rel.is_absolute() || rel.has_root() {
        return Err(CapabilityError::Denied {
            capability: format!("路径 {}", rel.display()),
            reason: "只允许非空相对路径，拒绝绝对路径".to_string(),
        });
    }

    let mut clean_parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean_parts.push(part),
            Component::ParentDir => {
                if clean_parts.pop().is_none() {
                    return Err(CapabilityError::Denied {
                        capability: format!("路径 {}", rel.display()),
                        reason: "存在目录穿越（.. 越出插件目录）".to_string(),
                    });
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(CapabilityError::Denied {
                    capability: format!("路径 {}", rel.display()),
                    reason: "拒绝含根前缀的路径".to_string(),
                });
            }
        }
    }

    if clean_parts.is_empty() {
        return Err(CapabilityError::Denied {
            capability: format!("路径 {}", rel.display()),
            reason: "路径不能为空或指向当前目录 `.`".to_string(),
        });
    }

    let root = canonical_base_dir(base)?;
    confine_parts_under(&root, &clean_parts, rel)
}

fn confine_parts_under(
    root: &Path,
    parts: &[&std::ffi::OsStr],
    orig: &Path,
) -> Result<PathBuf, CapabilityError> {
    let mut resolved = root.to_path_buf();
    for part in parts {
        let next = resolved.join(part);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::canonicalize(&next).map_err(|e| CapabilityError::Denied {
                    capability: format!("路径 {}", orig.display()),
                    reason: format!("无法解析符号链接 {}: {}", next.display(), e),
                })?;
                resolved = strip_verbatim(&target);
                if !resolved.starts_with(root) {
                    return Err(CapabilityError::Denied {
                        capability: format!("路径 {}", orig.display()),
                        reason: "路径经符号链接越出插件目录".to_string(),
                    });
                }
            }
            Ok(_) => {
                resolved = next;
                if !resolved.starts_with(root) {
                    return Err(CapabilityError::Denied {
                        capability: format!("路径 {}", orig.display()),
                        reason: "路径越出插件目录".to_string(),
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                resolved = next;
                if !resolved.starts_with(root) {
                    return Err(CapabilityError::Denied {
                        capability: format!("路径 {}", orig.display()),
                        reason: "路径越出插件目录".to_string(),
                    });
                }
            }
            Err(e) => {
                return Err(CapabilityError::Denied {
                    capability: format!("路径 {}", orig.display()),
                    reason: format!("无法检查路径 {}: {}", next.display(), e),
                });
            }
        }
    }
    if !resolved.starts_with(root) || resolved == root {
        return Err(CapabilityError::Denied {
            capability: format!("路径 {}", orig.display()),
            reason: "路径未落在插件子路径内".to_string(),
        });
    }
    Ok(resolved)
}

#[cfg_attr(not(feature = "wasm"), allow(dead_code))]
fn resolve_with_existing_ancestors(path: &Path, orig: &str) -> Result<PathBuf, CapabilityError> {
    let mut resolved = PathBuf::new();
    let mut missing = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => resolved.push(p.as_os_str()),
            Component::RootDir => resolved.push(Component::RootDir.as_os_str()),
            Component::Normal(part) => {
                resolved.push(part);
                if !missing {
                    match std::fs::symlink_metadata(&resolved) {
                        Ok(_) => {
                            let canon = std::fs::canonicalize(&resolved).map_err(|e| {
                                CapabilityError::Denied {
                                    capability: format!("preopen 目录 {}", orig),
                                    reason: format!(
                                        "无法解析路径组件 {}: {}",
                                        resolved.display(),
                                        e
                                    ),
                                }
                            })?;
                            resolved = strip_verbatim(&canon);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            missing = true;
                        }
                        Err(e) => {
                            return Err(CapabilityError::Denied {
                                capability: format!("preopen 目录 {}", orig),
                                reason: format!("无法检查路径 {}: {}", resolved.display(), e),
                            });
                        }
                    }
                }
            }
            Component::CurDir | Component::ParentDir => {
                return Err(CapabilityError::Denied {
                    capability: format!("preopen 目录 {}", orig),
                    reason: "路径规范化后仍含相对组件".to_string(),
                });
            }
        }
    }
    Ok(resolved)
}

/// 校验并约束清单声明的 `file_paths` 目录（用于 WASI preopen）。
///
/// 拒绝空串、`.`、文件系统根、盘符相对根路径、相对越界路径以及落在 `base` 之外的路径
/// （含前缀符号链接/目录联接指向外部的情况）。
#[cfg_attr(not(feature = "wasm"), allow(dead_code))]
pub(crate) fn confine_preopen_dir(base: &Path, raw: &str) -> Result<PathBuf, CapabilityError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Err(CapabilityError::Denied {
            capability: format!("preopen 目录 {}", raw),
            reason: "preopen 目录不能为空或 `.`".to_string(),
        });
    }
    let req = Path::new(trimmed);
    if !req.is_absolute() {
        if req.has_root() {
            return Err(CapabilityError::Denied {
                capability: format!("preopen 目录 {}", raw),
                reason: "拒绝无盘符的根相对路径".to_string(),
            });
        }
        return confine_path(base, req);
    }

    let root = canonical_base_dir(base)?;
    let normalized = normalize_path(req);
    if !is_valid_allowed_root(&normalized) {
        return Err(CapabilityError::Denied {
            capability: format!("preopen 目录 {}", raw),
            reason: "拒绝文件系统根目录或非法路径".to_string(),
        });
    }
    let target = resolve_with_existing_ancestors(&normalized, raw)?;
    if !target.starts_with(&root) {
        return Err(CapabilityError::Denied {
            capability: format!("preopen 目录 {}", raw),
            reason: "preopen 目录不在插件允许根目录内".to_string(),
        });
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_allowed_dir() -> &'static str {
        #[cfg(windows)]
        {
            r"C:\tmp\yq-plugin"
        }
        #[cfg(not(windows))]
        {
            "/tmp/yq-plugin"
        }
    }

    fn test_outside_path() -> &'static str {
        #[cfg(windows)]
        {
            r"C:\etc\passwd"
        }
        #[cfg(not(windows))]
        {
            "/etc/passwd"
        }
    }

    fn sample_set() -> CapabilitySet {
        CapabilitySet::from_decl(&PermissionDecl {
            file_paths: vec![test_allowed_dir().to_string()],
            network_domains: vec!["api.example.com".to_string(), "*.trusted.org".to_string()],
            commands: vec!["python3".to_string(), "echo".to_string()],
        })
    }

    #[test]
    fn allows_path_inside_declared_prefix() {
        let set = sample_set();
        let inside = Path::new(test_allowed_dir()).join("data.json");
        assert!(
            set.check(&Capability::FilePath(inside.to_string_lossy().into_owned()))
                .is_ok()
        );
    }

    #[test]
    fn denies_path_outside_prefix() {
        let set = sample_set();
        assert!(
            set.check(&Capability::FilePath(test_outside_path().to_string()))
                .is_err()
        );
    }

    #[test]
    fn denies_directory_traversal() {
        let set = sample_set();
        // /tmp/yq-plugin/../../etc/passwd → /etc/passwd → 拒绝
        let escaped = format!("{}/../../etc/passwd", test_allowed_dir());
        assert!(set.check(&Capability::FilePath(escaped)).is_err());
    }

    #[test]
    fn allows_exact_domain() {
        let set = sample_set();
        assert!(
            set.check(&Capability::NetworkDomain("api.example.com".to_string()))
                .is_ok()
        );
    }

    #[test]
    fn denies_unlisted_domain() {
        let set = sample_set();
        assert!(
            set.check(&Capability::NetworkDomain("evil.com".to_string()))
                .is_err()
        );
    }

    #[test]
    fn wildcard_domain_matches_subdomain_but_not_bare() {
        let set = sample_set();
        assert!(
            set.check(&Capability::NetworkDomain("a.trusted.org".to_string()))
                .is_ok()
        );
        assert!(
            set.check(&Capability::NetworkDomain("trusted.org".to_string()))
                .is_err()
        );
    }

    #[test]
    fn allows_whitelisted_command() {
        let set = sample_set();
        assert!(
            set.check(&Capability::Command("python3 plugin.py".to_string()))
                .is_ok()
        );
        assert!(
            set.check(&Capability::Command(
                "/usr/bin/python3 plugin.py".to_string()
            ))
            .is_ok()
        );
    }

    #[test]
    fn denies_non_whitelisted_command() {
        let set = sample_set();
        assert!(
            set.check(&Capability::Command("rm -rf /".to_string()))
                .is_err()
        );
    }

    #[test]
    fn empty_set_denies_everything() {
        let set = CapabilitySet::default();
        assert!(set.is_empty());
        assert!(
            set.check(&Capability::FilePath("/tmp".to_string()))
                .is_err()
        );
        assert!(
            set.check(&Capability::NetworkDomain("a.com".to_string()))
                .is_err()
        );
        assert!(set.check(&Capability::Command("ls".to_string())).is_err());
    }

    #[test]
    fn normalize_collapses_dots() {
        assert_eq!(
            normalize_path(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(normalize_path(Path::new("/a/./b")), PathBuf::from("/a/b"));
        assert_eq!(
            normalize_path(Path::new("/../../etc/passwd")),
            PathBuf::from("/etc/passwd")
        );
    }

    #[test]
    fn denies_empty_dot_root_and_relative_file_paths() {
        for bad in ["", ".", "./.", "relative/dir", "../escape", "/"] {
            let set = CapabilitySet::from_decl(&PermissionDecl {
                file_paths: vec![bad.to_string()],
                network_domains: vec![],
                commands: vec![],
            });
            assert!(
                set.check(&Capability::FilePath("/etc/passwd".to_string()))
                    .is_err(),
                "file_paths=[{bad:?}] must not allow /etc/passwd"
            );
            assert!(
                set.check(&Capability::FilePath(bad.to_string())).is_err(),
                "file_paths=[{bad:?}] must not allow {bad:?}"
            );
        }

        let valid = sample_set();
        assert!(valid.check(&Capability::FilePath(String::new())).is_err());
        assert!(valid.check(&Capability::FilePath(".".to_string())).is_err());
        assert!(
            valid
                .check(&Capability::FilePath("relative/file".to_string()))
                .is_err()
        );
    }

    #[test]
    fn confine_path_enforces_base_dir_boundary() {
        let dir = std::env::temp_dir().join(format!("yq_plugin_confine_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let expected_base = strip_verbatim(&std::fs::canonicalize(&dir).unwrap());

        assert_eq!(
            confine_path(&dir, Path::new("plugin.wasm")).unwrap(),
            expected_base.join("plugin.wasm")
        );
        assert_eq!(
            confine_path(&dir, Path::new("sub/../plugin.wasm")).unwrap(),
            expected_base.join("plugin.wasm")
        );
        assert!(confine_path(&dir, Path::new("")).is_err());
        assert!(confine_path(&dir, Path::new(".")).is_err());
        assert!(confine_path(&dir, Path::new("../evil.wasm")).is_err());
        assert!(confine_path(&dir, Path::new("sub/../../evil.wasm")).is_err());
        assert!(confine_path(&dir, Path::new("/etc/passwd")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_drive_relative_rooted_paths_on_windows_and_allows_absolute_subpaths() {
        #[cfg(windows)]
        {
            let bad = CapabilitySet::from_decl(&PermissionDecl {
                file_paths: vec![r"\Windows".to_string()],
                network_domains: vec![],
                commands: vec![],
            });
            assert!(bad.is_empty());
            assert!(
                bad.check(&Capability::FilePath(r"\Windows\System32".to_string()))
                    .is_err()
            );

            let valid = sample_set();
            assert!(
                valid
                    .check(&Capability::FilePath(
                        r"\tmp\yq-plugin\data.json".to_string()
                    ))
                    .is_err()
            );
        }

        let dir =
            std::env::temp_dir().join(format!("yq_plugin_preopen_abs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("existing")).unwrap();
        let expected_base = strip_verbatim(&std::fs::canonicalize(&dir).unwrap());

        let sub = dir.join("existing").join("nonexistent_sub");
        assert_eq!(
            confine_preopen_dir(&dir, &sub.to_string_lossy()).unwrap(),
            expected_base.join("existing").join("nonexistent_sub")
        );

        #[cfg(windows)]
        assert!(confine_preopen_dir(&dir, r"\Windows").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn confine_preopen_dir_rejects_symlink_and_broken_symlink_escapes() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("yq_plugin_symlink_{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("yq_plugin_outside_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        symlink(&outside, dir.join("link_out")).unwrap();
        symlink("/nonexistent_outside_target_12345", dir.join("broken_link")).unwrap();

        // 符号链接指向外部 + 尚不存在的子目录 → 必须拒绝
        assert!(
            confine_preopen_dir(
                &dir,
                &dir.join("link_out/nonexistent_sub").to_string_lossy()
            )
            .is_err()
        );
        assert!(confine_preopen_dir(&dir, "link_out/nonexistent_sub").is_err());

        // 悬空符号链接 → 无法确认目标仍在根目录内，必须拒绝
        assert!(
            confine_preopen_dir(
                &dir,
                &dir.join("broken_link/nonexistent_sub").to_string_lossy()
            )
            .is_err()
        );
        assert!(confine_preopen_dir(&dir, "broken_link").is_err());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(windows)]
    #[test]
    fn confine_preopen_dir_rejects_junction_escape_with_nonexistent_subpath() {
        let dir = std::env::temp_dir().join(format!("yq_plugin_junction_{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("yq_plugin_junc_out_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let link = dir.join("junc_out");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");

        assert!(
            confine_preopen_dir(&dir, &link.join("nonexistent_sub").to_string_lossy()).is_err()
        );
        assert!(confine_preopen_dir(&dir, "junc_out/nonexistent_sub").is_err());

        // 删除目标后成为悬空联接点，也必须拒绝
        std::fs::remove_dir_all(&outside).unwrap();
        assert!(
            confine_preopen_dir(&dir, &link.join("nonexistent_sub").to_string_lossy()).is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
