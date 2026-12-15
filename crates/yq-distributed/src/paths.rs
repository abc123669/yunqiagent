// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 跨平台用户主目录与 YunqiAgent 配置目录解析（单一口径）。
//!
//! 统一规则（Unix 与 Windows 一致，消除 CLI / Worker / Core / Life 之间的路径分叉）：
//! 1. 优先读取 `HOME`（非空且不全为空白字符）；
//! 2. 若 `HOME` 未设置或为空白，回退读取 `USERPROFILE`（非空且不全为空白字符）；
//! 3. 两者均缺失时返回 `None`，由调用方按场景 fail-closed 报错或退回 `./.yunqiagent`。

use std::ffi::OsString;
use std::path::PathBuf;

/// 默认应用配置目录名（`<home>/.yunqiagent`）。
pub const APP_CONFIG_DIR_NAME: &str = ".yunqiagent";

fn non_empty_os(value: Option<OsString>) -> Option<OsString> {
    value.filter(|v| !v.is_empty() && v.to_str().is_none_or(|s| !s.trim().is_empty()))
}

/// 纯函数：按统一 `HOME` → `USERPROFILE` 顺序解析用户主目录。
pub fn resolve_user_home_from_env(
    home: Option<OsString>,
    userprofile: Option<OsString>,
) -> Option<PathBuf> {
    non_empty_os(home)
        .or_else(|| non_empty_os(userprofile))
        .map(PathBuf::from)
}

/// 从当前进程环境变量按 `HOME` → `USERPROFILE` 顺序解析用户主目录。
pub fn resolve_user_home() -> Option<PathBuf> {
    resolve_user_home_from_env(std::env::var_os("HOME"), std::env::var_os("USERPROFILE"))
}

/// 纯函数：按统一 `HOME` → `USERPROFILE` 顺序解析 `<home>/.yunqiagent` 配置目录。
pub fn resolve_yunqi_config_dir_from_env(
    home: Option<OsString>,
    userprofile: Option<OsString>,
) -> Option<PathBuf> {
    resolve_user_home_from_env(home, userprofile).map(|h| h.join(APP_CONFIG_DIR_NAME))
}

/// 从当前进程环境变量解析 `<home>/.yunqiagent` 配置目录；两者均缺失时返回 `None`。
pub fn resolve_yunqi_config_dir() -> Option<PathBuf> {
    resolve_user_home().map(|h| h.join(APP_CONFIG_DIR_NAME))
}

/// 从当前进程环境变量解析 `<home>/.yunqiagent` 配置目录；
/// `HOME` 与 `USERPROFILE` 均缺失或为空白时退回相对路径 `./.yunqiagent`。
pub fn resolve_yunqi_config_dir_or_cwd() -> PathBuf {
    resolve_yunqi_config_dir().unwrap_or_else(|| PathBuf::from(".").join(APP_CONFIG_DIR_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_home_over_userprofile_when_both_are_present() {
        let resolved = resolve_user_home_from_env(
            Some(OsString::from("/home/alice")),
            Some(OsString::from(r"C:\Users\Alice")),
        );
        assert_eq!(resolved, Some(PathBuf::from("/home/alice")));

        let cfg_dir = resolve_yunqi_config_dir_from_env(
            Some(OsString::from("/home/alice")),
            Some(OsString::from(r"C:\Users\Alice")),
        );
        assert_eq!(
            cfg_dir,
            Some(PathBuf::from("/home/alice").join(".yunqiagent"))
        );
    }

    #[test]
    fn falls_back_to_userprofile_when_home_is_missing_or_blank() {
        let missing = resolve_user_home_from_env(None, Some(OsString::from(r"C:\Users\Alice")));
        assert_eq!(missing, Some(PathBuf::from(r"C:\Users\Alice")));

        let empty = resolve_user_home_from_env(
            Some(OsString::from("")),
            Some(OsString::from(r"C:\Users\Alice")),
        );
        assert_eq!(empty, Some(PathBuf::from(r"C:\Users\Alice")));

        let blank = resolve_yunqi_config_dir_from_env(
            Some(OsString::from("   \t ")),
            Some(OsString::from(r"C:\Users\Alice")),
        );
        assert_eq!(
            blank,
            Some(PathBuf::from(r"C:\Users\Alice").join(".yunqiagent"))
        );
    }

    #[test]
    fn returns_none_when_both_home_and_userprofile_are_missing_or_blank() {
        assert_eq!(resolve_user_home_from_env(None, None), None);
        assert_eq!(
            resolve_user_home_from_env(Some(OsString::from("")), Some(OsString::from("   "))),
            None
        );
        assert_eq!(
            resolve_yunqi_config_dir_from_env(Some(OsString::from(" ")), None),
            None
        );
    }
}
