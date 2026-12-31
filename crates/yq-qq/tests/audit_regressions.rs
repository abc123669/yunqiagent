//! M5 black-box regression tests for `yq-qq`.

use yq_qq::filter::is_mentioned;
use yq_qq::format::{CONTINUATION_MARK, format_reply_with_limit};

#[test]
fn is_mentioned_enforces_id_boundary_against_prefix_collisions() {
    assert!(is_mentioned("[CQ:at,qq=12345] hello", 12345));
    assert!(is_mentioned("[CQ:at,qq=12345,name=bot] hello", 12345));
    assert!(!is_mentioned("[CQ:at,qq=123456] hello", 12345));
    assert!(!is_mentioned("[CQ:at,qq=123450,name=other] hello", 12345));
    assert!(is_mentioned(
        "[CQ:at,qq=123456] ping [CQ:at,qq=12345]",
        12345
    ));
}

#[test]
fn format_reply_with_limit_keeps_continuation_chunks_within_limit() {
    let long_text = "这是一段需要被分片的测试文本。".repeat(30);

    for limit in [200usize, 50, 20, 5, 3, 1] {
        let chunks = format_reply_with_limit(&long_text, limit);
        assert!(
            chunks.len() > 1,
            "expected multiple chunks for limit={limit}"
        );
        for (idx, chunk) in chunks.iter().enumerate() {
            let count = chunk.chars().count();
            assert!(
                count <= limit,
                "chunk {idx} exceeded limit={limit}: len={count}, chunk={chunk:?}"
            );
            if idx > 0 && limit > CONTINUATION_MARK.chars().count() {
                assert!(
                    chunk.starts_with(CONTINUATION_MARK),
                    "continuation chunk {idx} missing mark for limit={limit}: {chunk:?}"
                );
            }
        }
    }

    // limit=0 returns unsplit single chunk without panicking
    assert_eq!(
        format_reply_with_limit("hello", 0),
        vec!["hello".to_string()]
    );
}
