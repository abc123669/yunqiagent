//! M3 black-box regression tests for `yq-hub`.

use serde_json::json;
use yq_distributed::executor::ExecutorEvent;
use yq_hub::adapters::opencode::map_opencode_event;

#[test]
fn map_opencode_event_filters_other_sessions_across_all_session_pointers() {
    let target_sid = "sess-target";

    // Matching session IDs in /properties/sessionID, /properties/part/sessionID, /properties/info/sessionID
    let matching = [
        json!({
            "type": "session.idle",
            "properties": { "sessionID": target_sid }
        }),
        json!({
            "type": "message.part.updated",
            "properties": { "part": { "sessionID": target_sid, "text": "hello" } }
        }),
        json!({
            "type": "message.updated",
            "properties": { "info": { "sessionID": target_sid }, "text": "world" }
        }),
    ];
    assert!(matches!(
        map_opencode_event(&matching[0], target_sid).as_slice(),
        [ExecutorEvent::Completed { exit_code: 0, .. }]
    ));
    assert!(matches!(
        map_opencode_event(&matching[1], target_sid).as_slice(),
        [ExecutorEvent::TextDelta { text }] if text == "hello"
    ));
    assert!(matches!(
        map_opencode_event(&matching[2], target_sid).as_slice(),
        [ExecutorEvent::TextDelta { text }] if text == "world"
    ));

    // Foreign session IDs must be dropped (empty Vec)
    let foreign = [
        json!({
            "type": "session.idle",
            "properties": { "sessionID": "sess-other" }
        }),
        json!({
            "type": "message.part.updated",
            "properties": { "part": { "sessionID": "sess-other", "text": "leak" } }
        }),
        json!({
            "type": "error",
            "properties": {
                "info": { "sessionID": "sess-other" },
                "error": { "message": "foreign failure" }
            }
        }),
        json!({
            "type": "permission.updated",
            "properties": { "id": "perm-1", "sessionID": "sess-other" }
        }),
    ];
    for ev in foreign {
        assert!(
            map_opencode_event(&ev, target_sid).is_empty(),
            "expected foreign session event to be filtered: {ev}"
        );
    }

    // Event with no sessionID field still maps normally
    let unscoped = json!({
        "type": "error",
        "properties": { "error": { "message": "global failure" } }
    });
    assert!(matches!(
        map_opencode_event(&unscoped, target_sid).as_slice(),
        [ExecutorEvent::Failed { class, message }]
            if class == "opencode_error" && message.contains("global failure")
    ));
}
