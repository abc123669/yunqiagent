//! A per-turn hypothesis, never stored as a user fact. Only source IDs are
//! persisted for later erasure. Keep the original symptoms next to each trial.
use super::{Line, Stage, clauses, day_hint, overlap, terms};
use crate::presence::contains;
use chrono::{Local, NaiveDate};
use std::collections::HashSet;

fn clipped(text: &str) -> String {
    text.chars().take(85).collect()
}

fn previous_subject(lines: &[Line], index: usize, part: &str) -> Option<String> {
    let tokens = terms(part);
    let mut subjects = Vec::new();
    for (_, _, who, msg) in lines[..index].iter().rev().take(16) {
        if who != "user" {
            continue;
        }
        let pieces = clauses(msg).collect::<Vec<_>>();
        if pieces.len() >= 2 && contains(part, &["前者", "后者", "第一个", "第二个"]) {
            let n = if contains(part, &["前者", "第一个"]) {
                2
            } else {
                1
            };
            return Some(clipped(pieces[pieces.len() - n]));
        }
        for candidate in pieces {
            let score = overlap(&tokens, candidate);
            if score > 0 && !matches!(Stage::classify(candidate), Stage::Tried | Stage::Plan) {
                subjects.push((score, candidate));
            }
        }
    }
    subjects
        .into_iter()
        .max_by_key(|t| t.0)
        .map(|t| clipped(t.1))
}

fn description(lines: &[Line], index: usize, part: &str) -> String {
    if let Some(subject) = previous_subject(lines, index, part) {
        format!("「{subject}」相关的「{}」", clipped(part))
    } else {
        format!("「{}」", clipped(part))
    }
}

fn distinct(tokens: &HashSet<String>, s: &str) -> usize {
    let normalized = s.to_lowercase();
    tokens
        .iter()
        .filter(|w| {
            !matches!(
                w.as_str(),
                "试了"
                    | "办法"
                    | "试过"
                    | "已经"
                    | "还是"
                    | "了还"
                    | "个办"
                    | "不行"
                    | "没用"
                    | "方法"
                    | "后来"
                    | "没效"
                    | "效果"
                    | "昨天"
                    | "昨晚"
            ) && normalized.contains(w.as_str())
        })
        .count()
}

pub(super) fn resolve(lines: &[Line], q: &str, today: NaiveDate) -> Option<String> {
    let switching = contains(
        q,
        &[
            "另一个",
            "另一件",
            "另一项",
            "不是这个",
            "我说的不是",
            "另一个项目",
            "另外那个",
            "另一桩",
        ],
    );
    let mut wanted = day_hint(q);
    if switching {
        wanted = lines
            .iter()
            .rev()
            .filter(|r| r.2 == "user")
            .take(3)
            .find_map(|r| day_hint(&r.3));
    }
    let target = contains(
        q,
        &[
            "那个",
            "那个办法",
            "这个方法",
            "还是不行",
            "没用",
            "又失败",
            "那个方法",
            "那招",
            "还是没",
            "办法试",
            "试过了",
            "不管用",
            "没好",
            "那次",
        ],
    );
    if !switching && !target {
        return None;
    }
    let mut tried = Vec::new();
    let mut planned = Vec::new();
    for (index, (_, at, who, body)) in lines.iter().enumerate().rev() {
        if who != "user" {
            continue;
        }
        let age = (today - at.with_timezone(&Local).date_naive()).num_days();
        if wanted.is_some_and(|d| d != age) {
            continue;
        }
        if wanted.is_none()
            && tried
                .first()
                .is_some_and(|(_, _, prior_age)| *prior_age != age)
        {
            break;
        }
        for part in clauses(body) {
            if contains(
                part,
                &[
                    "那个办法",
                    "另一个",
                    "试了还是",
                    "那个方法",
                    "说的是",
                    "怎么",
                    "是不是",
                    "我说的",
                ],
            ) || part.chars().count() < 4
            {
                continue;
            }
            match Stage::classify(part) {
                Stage::Tried => tried.push((index, part, age)),
                Stage::Plan => planned.push((index, part, age)),
                _ => {}
            }
        }
        if tried.len() > 3 {
            break;
        }
    }
    let tokens = terms(q);
    if switching {
        let mut options = tried.clone();
        options.extend(planned);
        if options.len() != 2 {
            return Some("用户否定了上一轮猜测。用原话中的另一条线索重新理解，仍不唯一时问清对象。不要把猜测记成事实。".into());
        }
        let prior = lines.iter().rev().find(|l| l.2 == "assistant")?.3.as_str();
        let strength = |i: usize| distinct(&terms(options[i].1), prior);
        let i = if tried.len() == 1 || strength(0) > strength(1) {
            1
        } else if strength(0) < strength(1) {
            0
        } else {
            return Some(
                "上一次提了两种可能，但没有选定哪一个。不要假设两件都失败，只追问需要澄清的指代。"
                    .into(),
            );
        };
        let (idx, part, _) = options[i];
        let other = description(lines, idx, part);
        return Some(format!(
            "用户已否定上轮指代。现在只接这一件：{other}。之前是{}，别把另一件的步骤套上来。若不知道试过哪一步就问这一步。",
            Stage::classify(part).label()
        ));
    }
    if tried.is_empty() {
        return None;
    }
    let named: Vec<_> = tried
        .iter()
        .filter(|(_, p, _)| distinct(&tokens, p) > 0)
        .copied()
        .collect();
    if named.len() == 1 {
        tried = named;
    }
    match tried.as_slice() {
        [(idx, part, _)] => Some(format!(
            "本轮只接最有依据的这项尝试：{}。区分原来的现象和做过的处理，略过其他尚未验证的计划。别替人猜新的故障。",
            description(lines, *idx, part)
        )),
        [_, _, ..] => Some(format!(
            "指代不唯一。只发一个简短的二选一或多选问句，含各项动作的区别，不建议，不认定任一项成败。候选为{}。",
            tried
                .iter()
                .take(3)
                .map(|(_, part, _)| format!("「{}」", clipped(part)))
                .collect::<Vec<_>>()
                .join("或")
        )),
        _ => None,
    }
}
