//! Line-oriented offline harness for the actual compactor. No API access.
use serde_json::{Value, json};
use std::io::BufRead;
use yq_core::{compaction::*, message::Message};
fn main() {
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let v: Value = serde_json::from_str(&line).unwrap();
        let plan = CompactionPlan {
            next_epoch: v["epoch"].as_u64().unwrap() as u32,
            previous_summary: v["previous"].as_str().map(str::to_owned),
            evicted_messages: v["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| Message::user(s.as_str().unwrap().to_owned()))
                .collect(),
            retained_tail: vec![],
            before_tokens: 3000,
            target_tokens: 1000,
            emergency: false,
        };
        let (system, user) = build_compaction_prompt(&plan, 560);
        let input = v["summary"].as_str();
        let body = input
            .map(str::to_owned)
            .unwrap_or_else(|| deterministic_fallback_compact(&plan, 560));
        let audit = audit_summary(&plan, &body);
        let result = apply_compaction_result(plan, body, 0, 0, 560, input.is_some());
        println!(
            "{}",
            json!({"system":system,"user":user,"applied":result.summary_text,"semantic":result.used_llm,
            "missing":audit.missing,"new_numbers":audit.novel_numbers,"unsupported":audit.unsupported_completion,"reversed":audit.reversed_relation,"permission_conflict":audit.permission_conflict})
        );
    }
}
