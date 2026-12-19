// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 远程聊天本人分级授权与写操作二次确认门禁（Remote Tiered Authorization）。
//!
//! 解除「远程聊天一刀切只给 `memory`」的僵化限制，同时守住零越权红线：
//! - **Guest（非授权远端用户）**：最小权限，仅开放 `memory` / `todo` / `ask_user`；
//! - **AdminReadonly（经 `[remote_auth].admin_users` 认证的本人/管理员）**：
//!   直接开放只读工具（`read` / `search` / `fetch` / `memory` / `todo` / `ask_user` / `persona`），
//!   并可对写操作/高危动作走显式确认门禁（一次性确认码 + TTL，防重放）；
//! - **TrustedOwner（显式信任私聊会话）**：完整能力，仍受可选 `interactive_workspace` 边界保护。

use std::collections::HashMap;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::RemoteAuthConfig;

/// 远程会话的授权等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTier {
    /// 未授权远端用户（最小权限：memory / todo / ask_user）
    Guest,
    /// 认证通过的管理员/本人（只读工具直通 + 写操作走确认门禁）
    AdminReadonly,
    /// 显式绑定的本机/信任私聊操作员
    TrustedOwner,
}

/// 把群会话键/群标识归一化成裸群 ID（去掉已知前缀）。
/// 配置里写 `qqgroup:<id>` / `qq_group:<id>` / `group:<id>` / 裸 `<id>` 都能命中。
fn bare_group_id(s: &str) -> &str {
    s.strip_prefix("qqgroup:")
        .or_else(|| s.strip_prefix("qq_group:"))
        .or_else(|| s.strip_prefix("group:"))
        .unwrap_or(s)
}

/// 判定给定会话键的远程授权等级。
///
/// 匹配规则（严格等值，绝不做宽松子串匹配以防冒充）：
/// 1. 与 `trusted_private_session` 精确相等 → `TrustedOwner`；
/// 2. 会话键本身，或剥掉 `c2c:` / `private:` / `user:` 前缀后的纯身份 ID
///    精确出现在 `cfg.admin_users`（仅限私聊会话，群聊永不自动提权）→ `AdminReadonly`；
/// 3. 其余一律 `Guest`。
pub fn resolve_remote_tier(
    session_key: &str,
    trusted_private_session: Option<&str>,
    cfg: &RemoteAuthConfig,
) -> RemoteTier {
    if trusted_private_session.is_some_and(|t| !t.is_empty() && t == session_key) {
        return RemoteTier::TrustedOwner;
    }
    // 群聊场景禁止隐式提权，避免群里其他人借壳触发管理员只读工具。
    // 唯一例外：被显式列进 `trusted_groups`（→ TrustedOwner，与本人私聊同权）
    // 或 `admin_groups`（→ AdminReadonly，仅只读工具）的群；未列出的群一律 Guest。
    let is_group = session_key.starts_with("group:")
        || session_key.starts_with("qq_group:")
        || session_key.starts_with("qqgroup:");
    if is_group {
        let bare = bare_group_id(session_key);
        let listed = |list: &[String]| {
            list.iter()
                .any(|g| !g.trim().is_empty() && bare_group_id(g.trim()) == bare)
        };
        if listed(&cfg.trusted_groups) {
            return RemoteTier::TrustedOwner;
        }
        if listed(&cfg.admin_groups) {
            return RemoteTier::AdminReadonly;
        }
        return RemoteTier::Guest;
    }
    if cfg.admin_users.is_empty() {
        return RemoteTier::Guest;
    }
    let bare_id = session_key
        .strip_prefix("c2c:")
        .or_else(|| session_key.strip_prefix("private:"))
        .or_else(|| session_key.strip_prefix("user:"))
        .or_else(|| session_key.strip_prefix("qq_c2c:"))
        .or_else(|| session_key.strip_prefix("qqc2c:"))
        .unwrap_or(session_key);

    let matched = cfg.admin_users.iter().any(|entry| {
        let e = entry.trim();
        !e.is_empty() && (e == session_key || e == bare_id)
    });
    if matched {
        RemoteTier::AdminReadonly
    } else {
        RemoteTier::Guest
    }
}

/// 等待管理员二次确认的一条高危/写操作请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingConfirmation {
    pub code: String,
    pub session_key: String,
    pub tool_name: String,
    pub summary: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// 高危/写操作二次确认闸门（内存态、一次性消费、带 TTL 过期清理）。
#[derive(Debug, Default)]
pub struct RemoteConfirmGate {
    pending: HashMap<String, PendingConfirmation>,
    seq: u64,
}

impl RemoteConfirmGate {
    /// 登记一条待确认的写/高危操作，返回 6 位短确认码（形如 `CFM-0001`）。
    pub fn issue(
        &mut self,
        session_key: &str,
        tool_name: &str,
        summary: &str,
        ttl_secs: u64,
        now: DateTime<Utc>,
    ) -> PendingConfirmation {
        self.purge_expired(now);
        self.seq = self.seq.wrapping_add(1);
        let code = format!("CFM-{:04}", self.seq % 10_000);
        let entry = PendingConfirmation {
            code: code.clone(),
            session_key: session_key.to_string(),
            tool_name: tool_name.to_string(),
            summary: summary.chars().take(160).collect(),
            created_at: now,
            expires_at: now + ChronoDuration::seconds(ttl_secs.clamp(30, 3600) as i64),
        };
        self.pending.insert(code, entry.clone());
        entry
    }

    /// 核销确认码（严格校验会话归属与过期时间，一次性消费防重放）。
    pub fn consume(
        &mut self,
        session_key: &str,
        code: &str,
        now: DateTime<Utc>,
    ) -> Result<PendingConfirmation, &'static str> {
        self.purge_expired(now);
        let norm = code.trim().to_ascii_uppercase();
        let Some(existing) = self.pending.get(&norm) else {
            return Err("确认码不存在或已过期");
        };
        if existing.session_key != session_key {
            return Err("确认码不属于当前会话，拒绝跨会话核销");
        }
        if existing.expires_at <= now {
            self.pending.remove(&norm);
            return Err("确认码已过期");
        }
        Ok(self.pending.remove(&norm).expect("verified key"))
    }

    pub fn purge_expired(&mut self, now: DateTime<Utc>) {
        self.pending.retain(|_, v| v.expires_at > now);
    }
}

/// 解析 `/confirm CFM-0001` 或 `确认 CFM-0001` 格式的确认指令。
pub fn parse_confirm_command(text: &str) -> Option<String> {
    let t = text.trim();
    let rest = t
        .strip_prefix("/confirm")
        .or_else(|| t.strip_prefix("确认"))?;
    let code = rest.trim();
    if code.is_empty() || code.len() > 24 {
        None
    } else {
        Some(code.to_ascii_uppercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_tier_grants_admin_readonly_only_in_private_and_blocks_groups() {
        let cfg = RemoteAuthConfig {
            admin_users: vec!["owner_openid_123".into(), "private:998877".into()],
            ..RemoteAuthConfig::default()
        };

        assert_eq!(
            resolve_remote_tier("c2c:owner_openid_123", None, &cfg),
            RemoteTier::AdminReadonly
        );
        assert_eq!(
            resolve_remote_tier("private:998877", None, &cfg),
            RemoteTier::AdminReadonly
        );
        // 群聊永不自动提权
        assert_eq!(
            resolve_remote_tier("group:owner_openid_123", None, &cfg),
            RemoteTier::Guest
        );
        // 陌生人保持最小权限
        assert_eq!(
            resolve_remote_tier("c2c:stranger_999", None, &cfg),
            RemoteTier::Guest
        );
        // 显式信任私聊仍为 TrustedOwner
        assert_eq!(
            resolve_remote_tier("c2c:owner_openid_123", Some("c2c:owner_openid_123"), &cfg),
            RemoteTier::TrustedOwner
        );
    }

    #[test]
    fn explicit_group_allowlist_overrides_group_guest_default() {
        let cfg = RemoteAuthConfig {
            admin_users: vec!["owner_openid_123".into()],
            trusted_groups: vec!["qqgroup:F7E0840EC8EC1BC6B19AF8DBEE1EEEA5".into()],
            admin_groups: vec!["group:ADMINONLY".into()],
            ..RemoteAuthConfig::default()
        };

        // 白名单群 → TrustedOwner（与本人私聊同权）
        assert_eq!(
            resolve_remote_tier("qqgroup:F7E0840EC8EC1BC6B19AF8DBEE1EEEA5", None, &cfg),
            RemoteTier::TrustedOwner
        );
        // 会话键前缀不同（qq_group:）但裸 ID 相同 → 一样命中
        assert_eq!(
            resolve_remote_tier("qq_group:F7E0840EC8EC1BC6B19AF8DBEE1EEEA5", None, &cfg),
            RemoteTier::TrustedOwner
        );
        // 配置写裸 ID 也能命中（双向前缀归一化）
        let cfg_bare = RemoteAuthConfig {
            trusted_groups: vec!["F7E0840EC8EC1BC6B19AF8DBEE1EEEA5".into()],
            ..RemoteAuthConfig::default()
        };
        assert_eq!(
            resolve_remote_tier("qqgroup:F7E0840EC8EC1BC6B19AF8DBEE1EEEA5", None, &cfg_bare),
            RemoteTier::TrustedOwner
        );
        // admin_groups → AdminReadonly
        assert_eq!(
            resolve_remote_tier("group:ADMINONLY", None, &cfg),
            RemoteTier::AdminReadonly
        );
        // 未列出的群仍是 Guest
        assert_eq!(
            resolve_remote_tier("qqgroup:OTHERGROUP", None, &cfg),
            RemoteTier::Guest
        );
        // 私聊本人不受影响
        assert_eq!(
            resolve_remote_tier("c2c:owner_openid_123", None, &cfg),
            RemoteTier::AdminReadonly
        );
        // 空名单 = 全部群 Guest（向后兼容）
        assert_eq!(
            resolve_remote_tier(
                "qqgroup:F7E0840EC8EC1BC6B19AF8DBEE1EEEA5",
                None,
                &RemoteAuthConfig::default()
            ),
            RemoteTier::Guest
        );
    }

    #[test]
    fn confirm_gate_is_session_bound_single_use_and_ttl_checked() {
        let now = Utc::now();
        let mut gate = RemoteConfirmGate::default();
        let issued = gate.issue("c2c:owner", "bash", "重启本地服务", 120, now);
        assert!(issued.code.starts_with("CFM-"));

        // 跨会话尝试核销被拒
        assert!(gate.consume("c2c:other", &issued.code, now).is_err());
        // 本会话核销成功
        let ok = gate.consume("c2c:owner", &issued.code, now).unwrap();
        assert_eq!(ok.tool_name, "bash");
        // 二次重放被拒
        assert!(gate.consume("c2c:owner", &issued.code, now).is_err());

        // 过期失效
        let issued2 = gate.issue("c2c:owner", "write", "写入配置", 60, now);
        assert!(
            gate.consume(
                "c2c:owner",
                &issued2.code,
                now + ChronoDuration::seconds(61)
            )
            .is_err()
        );
        assert_eq!(
            parse_confirm_command("/confirm cfm-0001").as_deref(),
            Some("CFM-0001")
        );
        assert_eq!(
            parse_confirm_command("确认 CFM-0002").as_deref(),
            Some("CFM-0002")
        );
    }
}
