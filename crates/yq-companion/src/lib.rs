//! A personal agenda independent of whichever model, client or gateway is live.
//! Writes are explicit owner actions. No tool dispatch or goal mutation here.

// Reuse the return digest's visibility gate before limits and live lookups.
// This is owner-side SQL only. Nexus readers still read one granted view
// apiece; they never need this query or access to the underlying tables.
macro_rules! agenda_sql {
    ($tail:expr) => {
        concat!(
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/agenda.sql")),
            $tail
        )
    };
}

pub mod almanac;
pub mod checkins;
pub mod home;
pub mod identity;
pub mod nexus;
pub mod notes;
pub mod paths;
pub mod relay;
pub mod returning;
pub mod review;
pub mod studio;
pub mod tuning;

use anyhow::{Result, ensure};

/// One line of owner-authored data, not an instruction for the runtime.
pub fn line(input: &str, max: usize) -> Result<String> {
    let s = input.trim();
    ensure!(
        !s.is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control),
        "需要 1–{max} 个字符的单行文本"
    );
    ensure!(
        !s.contains([
            '<', '>', '[', ']', '{', '}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}',
            '\u{2069}'
        ]) && yq_core::tools::memory::scan_suspicious(s).is_none()
            && yq_redact::redact_secrets(s) == s,
        "请移除凭据、控制标记或嵌入指令"
    );
    Ok(s.to_string())
}

pub fn topic(input: &str) -> Result<String> {
    let t = line(input, 80)?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    ensure!(
        (2..=80).contains(&t.chars().count())
            && t.chars()
                .all(|c| c.is_alphanumeric() || " .-_/+#".contains(c))
            && t.starts_with(char::is_alphanumeric)
            && t.ends_with(char::is_alphanumeric),
        "话题须为 2–80 个字符的明确名称"
    );
    Ok(t)
}

pub fn enabled() -> bool {
    std::env::var("YQ_CONTINUITY").map_or(true, |s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "on" | "true" | "1" | "yes"
        )
    })
}
