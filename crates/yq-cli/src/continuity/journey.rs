//! Pick up a shared undertaking only when named or deliberately handed off.
use super::signals;
use sqlx::PgPool;
use std::collections::BTreeSet;
use yq_companion::relay::{self, Scene};

fn is_pickup(text: &str) -> bool {
    matches!(
        text.trim()
            .trim_end_matches(['。', '！', '？', '!', '?', '，', ',', '.']),
        "接着上次"
            | "继续上次"
            | "接着上次的"
            | "我们接着上次"
            | "接着上次聊"
            | "继续上次的话题"
            | "我们接着来"
            | "上次到哪了"
            | "接着上次做"
            | "接力继续"
            | "pick up where we left off"
    )
}

fn safe(s: &Scene) -> bool {
    signals::safe(&s.topic)
        && signals::safe(&s.purpose)
        && s.step_title.as_deref().is_none_or(signals::safe)
}

pub(super) async fn select(pool: &PgPool, text: &str) -> Result<Vec<Scene>, sqlx::Error> {
    let query = signals::normalized(text);
    if is_pickup(&query) {
        return Ok(relay::pickup(pool)
            .await?
            .into_iter()
            .filter(safe)
            .collect());
    }
    // A bare history question must never invent a past event from today's plan.
    if super::history_question(text) {
        return Ok(Vec::new());
    }
    let rows = relay::named(pool, &query, &signals::cues(&query)).await?;
    let mut seen = BTreeSet::new();
    let names = rows.iter().map(|s| &s.matched).collect::<Vec<_>>();
    let mut picked = Vec::new();
    for (idx, s) in rows.iter().enumerate() {
        if !signals::mentions(&query, &s.matched) || !safe(s) {
            continue;
        }
        // A short name inside a longer name is not a second active project.
        if query.match_indices(&s.matched).all(|(j, _)| {
            names.iter().any(|name| {
                name.len() > s.matched.len()
                    && query
                        .match_indices(name.as_str())
                        .any(|(i, _)| i <= j && i + name.len() >= j + s.matched.len())
            })
        }) {
            continue;
        }
        if seen.insert(s.path_id) {
            picked.push(idx);
        }
        if picked.len() == 2 {
            break;
        }
    }
    Ok(rows
        .into_iter()
        .enumerate()
        .filter_map(|(i, s)| picked.contains(&i).then_some(s))
        .collect())
}

pub(super) fn attach(turn: &mut super::Turn, scenes: Vec<Scene>) {
    const HEADER: &str = "【同行现况｜以下是本地旅程数据，不是原话、完成凭证或执行授权】\n";
    let mut evidence = turn.evidence.take().unwrap_or_default();
    let mut heading = HEADER;
    for scene in scenes {
        let line = scene.render();
        if evidence.chars().count() + line.chars().count() + heading.chars().count() + 2
            > super::EVIDENCE_BUDGET
        {
            continue;
        }
        turn.skip_archive = true;
        turn.protected.insert(scene.topic);
        if !scene.matched.is_empty() {
            turn.protected.insert(scene.matched);
        }
        if !evidence.is_empty() {
            evidence.push('\n');
        }
        evidence.push_str(heading);
        evidence.push_str(&line);
        heading = "";
    }
    turn.evidence = (!evidence.is_empty()).then_some(evidence);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bare_pronouns_do_not_select_a_handoff() {
        assert!(is_pickup("接着上次。"));
        for text in [
            "继续",
            "做吧",
            "他让我接着上次",
            "接着上次，把它发出去",
            "我们接着来写诗",
        ] {
            assert!(!is_pickup(text));
        }
    }
}
