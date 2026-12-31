//! M2 black-box regression tests for `yq-life`.

use chrono::{Duration, Utc};

use yq_life::planner::{Validated, ValidatorInput, validate};
use yq_life::reminders::parse_due_time;
use yq_life::types::{ActivityKind, WakeDecision};

#[test]
fn parse_due_time_handles_multibyte_utf8_units_without_panicking() {
    let now = Utc::now();
    for bad in ["15分", "2小时", "1天", "in 5秒", "中", "15中", ""] {
        let res = parse_due_time(bad, now);
        assert!(res.is_err(), "expected Err for {bad:?}, got {res:?}");
    }

    assert_eq!(
        parse_due_time("in 15m", now).unwrap(),
        now + Duration::minutes(15)
    );
    assert_eq!(
        parse_due_time("+2h", now).unwrap(),
        now + Duration::hours(2)
    );
    assert_eq!(parse_due_time("1d", now).unwrap(), now + Duration::days(1));
    assert_eq!(
        parse_due_time("45s", now).unwrap(),
        now + Duration::seconds(45)
    );
}

#[test]
fn planner_validate_preserves_share_when_action_is_none_and_allowed() {
    let threads = Vec::new();
    let mut input = ValidatorInput::permissive(&threads);
    let decision = WakeDecision {
        action: ActivityKind::None,
        thread_id: None,
        goal: String::new(),
        share: Some("值得分享的一句话".to_string()),
        stop_condition: None,
    };

    assert_eq!(
        validate(&decision, &input),
        Validated::Ok(WakeDecision {
            action: ActivityKind::None,
            thread_id: None,
            goal: String::new(),
            share: Some("值得分享的一句话".to_string()),
            stop_condition: None,
        })
    );

    input.allow_share = false;
    assert_eq!(
        validate(&decision, &input),
        Validated::Ok(WakeDecision::none())
    );
}
