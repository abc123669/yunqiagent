//! M5 black-box regression tests for `yq-qqofficial` public API/config/protocol contracts.

use std::time::Duration;

use yq_qqofficial::api::{ApiError, SendMessageBody};
use yq_qqofficial::gateway::ReconnectPolicy;
use yq_qqofficial::protocol::{CloseCode, EventType, Intents, OpCode, Payload};
use yq_qqofficial::{OfficialApi, OfficialConfig};

#[tokio::test]
async fn official_api_validates_empty_group_and_user_openids_before_network() {
    let cfg = OfficialConfig::new("100001", "test-secret");
    cfg.validate().unwrap();
    let api = OfficialApi::new(&cfg).unwrap();

    let group_err = api
        .send_group_message("   ", &SendMessageBody::text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(group_err, ApiError::MissingGroupOpenid),
        "expected MissingGroupOpenid, got {group_err:?}"
    );

    let c2c_err = api
        .send_c2c_message("", &SendMessageBody::text("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(c2c_err, ApiError::MissingUserOpenid),
        "expected MissingUserOpenid, got {c2c_err:?}"
    );
}

#[test]
fn reconnect_policy_backoff_saturates_without_overflow() {
    let policy = ReconnectPolicy::default();
    assert_eq!(policy.backoff(0), Duration::from_secs(1));
    assert_eq!(policy.backoff(10), Duration::from_secs(60));
    assert_eq!(policy.backoff(u32::MAX), Duration::from_secs(60));
}

#[test]
fn config_protocol_and_close_codes_match_contracts() {
    assert!(OfficialConfig::new("", "secret").validate().is_err());
    assert!(OfficialConfig::new("100001", "").validate().is_err());

    let identify = Payload::identify("abc_token", Intents::GROUP_AND_C2C, (0, 1));
    assert_eq!(identify.opcode(), Some(OpCode::Identify));
    let token = identify
        .d
        .as_ref()
        .and_then(|d| d.get("token"))
        .and_then(|v| v.as_str());
    assert_eq!(token, Some("QQBot abc_token"));

    assert!(CloseCode::from_u16(4914).is_fatal());
    assert!(CloseCode::from_u16(4915).is_fatal());
    assert!(CloseCode::from_u16(4009).must_reidentify());
    assert_eq!(
        EventType::from_event_name("GROUP_AT_MESSAGE_CREATE"),
        EventType::GroupAtMessageCreate
    );
    assert_eq!(EventType::from_event_name("RESUMED"), EventType::Other);
}
