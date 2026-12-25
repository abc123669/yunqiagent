//! A per-turn hypothesis, never stored as a user fact. Only source IDs are
//! persisted for later erasure. Keep the original symptoms next to each trial.
use super::{Guidance, Line, Stage, clauses, day_hint, overlap, terms};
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

pub(super) fn resolve(lines: &[Line], q: &str, today: NaiveDate) -> Option<Guidance> {
    if q.chars().count() > 55
        || contains(
            q,
            &[
                "写成",
                "压成",
                "提炼",
                "总结",
                "改成",
                "发给",
                "给我",
                "帮我",
                "都试",
                "分别",
                "对比",
                "两个",
                "列出",
                "是什么",
                "几",
                "多少",
                "哪一个",
                "还记得",
                "不要",
                "没试过",
                "如果",
                "说的是不是",
                "原样",
            ],
        )
    {
        return None;
    }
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
        if options.len() == 1 {
            let (index, part, _) = options[0];
            let reverse = if contains(part, &["后者", "第二个"]) {
                Some(2)
            } else if contains(part, &["前者", "第一个"]) {
                Some(1)
            } else {
                None
            };
            if let Some(offset) = reverse
                && let Some(paired) = lines[..index].iter().rev().take(12).find_map(|l| {
                    let pieces = clauses(&l.3).collect::<Vec<_>>();
                    (l.2 == "user" && pieces.len() >= 2)
                        .then(|| clipped(pieces[pieces.len() - offset]))
                })
            {
                return Some(Guidance::Narrow(format!(
                    "用户说的另一件是「{paired}」。只接这件事，只有之前的描述，没有已尝试的步骤。简短确认你改回来的对象。"
                )));
            }
        }
        if options.len() != 2 {
            return Some(Guidance::Hint("用户否定了上一轮猜测。用原话中的另一条线索重新理解，仍不唯一时问清对象。不要把猜测记成事实。".into()));
        }
        let prior = lines.iter().rev().find(|l| l.2 == "assistant")?.3.as_str();
        let strength = |i: usize| distinct(&terms(options[i].1), prior);
        let i = if tried.len() == 2 && prior.contains("」还是「") {
            // With two alternatives and no unique antecedent, check the
            // other branch tentatively, rather than replaying the same question.
            return Some(Guidance::Alternatives(vec![clipped(options[1].1)]));
        } else if tried.len() == 1 || strength(0) > strength(1) {
            1
        } else if strength(0) < strength(1) {
            0
        } else {
            return Some(Guidance::Hint(
                "上一轮有两种解释，未确定指代，先弄清用户在纠正什么。".into(),
            ));
        };
        let (idx, part, _) = options[i];
        if let Some(subject) = previous_subject(lines, idx, part) {
            return Some(Guidance::Reframe(format!("{subject}。{}。", clipped(part))));
        }
        return Some(Guidance::Reframe(clipped(part)));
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
    if !contains(
        q,
        &[
            "不行",
            "没用",
            "没好",
            "没变",
            "失败",
            "还是",
            "无效",
            "不管用",
            "不灵",
            "没效果",
            "没解决",
            "不太行",
            "不成",
            "不管事",
            "不对",
            "没改善",
            "老样子",
            "不好使",
            "又出",
        ],
    ) {
        return None;
    }
    match tried.as_slice() {
        [(idx, part, _)] => Some(Guidance::Narrow(format!(
            "本轮只接最有依据的这项尝试：{}。区分原来的现象和做过的处理，略过其他尚未验证的计划。不要杜撰新故障，最多问一个有用的问题。",
            description(lines, *idx, part)
        ))),
        [_, _, ..] if tried.len() <= 3 => {
            let choices = tried.iter().map(|(_, p, _)| clipped(p)).collect::<Vec<_>>();
            if choices.iter().all(|v| v.chars().count() <= 45) && choices[0] != choices[1] {
                Some(Guidance::Alternatives(choices))
            } else {
                Some(Guidance::Hint("有多个尝试，请先确认指代。".into()))
            }
        }
        _ => None,
    }
}
