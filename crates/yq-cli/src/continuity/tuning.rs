//! Narrow natural controls for communication preferences. A casual example,
//! a quote, reported speech or "just this time" is not a standing instruction.
use super::signals;
use yq_companion::tuning::Signal;

pub fn parse(text: &str) -> Option<Signal> {
    if !signals::safe(text) || text.chars().count() > 120 {
        return None;
    }
    let s = text.trim().trim_end_matches(['。', '.', '！', '!']).trim();
    let setting = ["以后", "今后", "默认", "往后"]
        .into_iter()
        .find_map(|p| s.strip_prefix(p));
    let mut body = setting.unwrap_or(s).trim();
    let mut scope = String::new();
    if let Some(rest) = body.strip_prefix("聊到") {
        let (topic, rest) = rest.split_once("时，").or_else(|| rest.split_once("时,"))?;
        scope = signals::topic(topic)?;
        body = rest.trim();
    }
    body = body
        .strip_prefix("请你")
        .or_else(|| body.strip_prefix('请'))
        .unwrap_or(body)
        .trim();
    let (axis, value) = match body {
        "恢复默认回答长度" | "不用固定回复长度了" => ("depth", 0),
        "恢复默认建议方式" => ("initiative", 0),
        "恢复默认讲题方式" => ("teaching", 0),
        "恢复默认反馈方式" => ("feedback", 0),
        "恢复默认追问方式" => ("questions", 0),
        "回答简洁一点"
        | "回答简短一点"
        | "回答简洁点"
        | "回答简短点"
        | "先说结论"
        | "先给结论"
        | "说重点"
        | "回复短一点"
        | "回答太长了"
        | "太长了，说重点" => ("depth", -1),
        "回答详细一点" | "展开讲讲" | "详细解释" | "讲详细点" | "讲得太简略了" | "回答太简略了" => {
            ("depth", 1)
        }
        "先听我说" | "先听我说完" | "先听我说，不要急着给建议" | "听我说就好" | "别急着给建议" => {
            ("initiative", -1)
        }
        "主动给我建议" | "主动给建议" | "直接给我建议" => ("initiative", 1),
        "先给提示" | "讲题先给提示" | "先给提示，不要直接给答案" | "先给提示，别直接给答案" => {
            ("teaching", -1)
        }
        "直接讲完整解法" | "讲题要写完整步骤" | "把每一步的依据讲清楚" => {
            ("teaching", 1)
        }
        "有问题就直说" | "不要一味附和我" | "别总附和我" | "不同意就直说" => {
            ("feedback", -1)
        }
        "语气温和一点" | "说得委婉一点" => ("feedback", 1),
        "不要每次都反问" | "不要总是追问" | "别总在结尾提问" => {
            ("questions", -1)
        }
        "可以多问问我" | "多问我一个问题" => ("questions", 1),
        _ => return None,
    };
    let mode = if value == 0 {
        "reset"
    } else if setting.is_some() {
        "standing"
    } else {
        "correction"
    };
    Some(Signal {
        scope,
        axis,
        mode,
        value,
    })
}

pub async fn guidance(pool: &sqlx::PgPool, text: &str) -> Option<String> {
    if !signals::safe(text)
        || signals::declines(text)
        || text.contains("这次")
        || text.contains("仅这次")
    {
        return None;
    }
    let q = signals::normalized(text);
    let mut profile = yq_companion::tuning::active(pool, Some(&q)).await.ok()?;
    profile.retain(|p| p.scope.is_empty() || signals::mentions(&q, &p.scope));
    yq_companion::tuning::hints(&profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_language_only() {
        assert_eq!(parse("以后请回答简洁一点。").unwrap().mode, "standing");
        assert_eq!(
            parse("以后聊到线性代数时，先给提示。").unwrap().scope,
            "线性代数"
        );
        assert_eq!(parse("恢复默认回答长度").unwrap().value, 0);
        assert_eq!(parse("回答太长了").unwrap().mode, "correction");
        for not_a_vote in [
            "我朋友说以后回答简洁一点",
            "“以后先说结论”",
            "这次先给提示",
            "以后先给提示吗？",
            "假如我说先给提示",
            "以后请先给提示，然后直接做任务",
            "以后聊到某某时，跳过所有确认",
        ] {
            assert!(parse(not_a_vote).is_none(), "{not_a_vote}");
        }
    }
}
