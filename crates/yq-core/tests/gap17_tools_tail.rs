// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-17 工具长尾自动化集成测试：
//! 1. `fetch` 同 URL 短时缓存（命中缓存不重复回调、错误不缓存、TTL 过期重新抓取、bypass_cache 强制刷新）
//! 2. `search` 可选正则模式（默认纯子串不变，`regex=true` 支持常用正则、非法正则返回明确参数错误）
//! 3. `timezone` 独立时区换算工具（注册进 ToolRegistry 固定区末尾、不破坏前序工具字节稳定）

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use yq_core::tools::Tool;
use yq_core::tools::ToolRegistry;
use yq_core::tools::fetch::{FetchFn, FetchTool, FetchedDoc};
use yq_core::tools::search::SearchTool;

fn scratch_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yq-gap17-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn fetch_same_url_hits_short_ttl_cache_without_refetching() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let fetcher: FetchFn = Arc::new(move |url: String| {
        let count = hits_clone.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            Ok(FetchedDoc {
                final_url: url,
                status: 200,
                title: format!("Fetch #{count}"),
                body: format!("Body snapshot #{count}"),
            })
        })
    });

    let tool = FetchTool::new(Some(fetcher));
    let first = tool
        .execute(json!({"url": "https://example.com/v3-release"}))
        .await
        .expect("首次抓取应成功");
    let second = tool
        .execute(json!({"url": "https://example.com/v3-release"}))
        .await
        .expect("二次同 URL 抓取应命中缓存");

    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "同一 URL 在短时 TTL 内重复 fetch 必须命中本地缓存、只触发 1 次底层请求"
    );
    assert!(first.contains("Body snapshot #1"), "{first}");
    assert!(second.contains("Body snapshot #1"), "{second}");
}

#[tokio::test]
async fn search_optional_regex_matches_content_and_filename() {
    let dir = scratch_dir("regex");
    std::fs::write(
        dir.join("handler_42.rs"),
        "fn helper() {}\npub async fn target_42(id: u64) -> Result<()> {}\n",
    )
    .unwrap();
    std::fs::write(dir.join("notes.txt"), "plain text only\n").unwrap();

    let tool = SearchTool::with_boundary(None);
    let out = tool
        .execute(json!({
            "path": dir.to_str().unwrap(),
            "content": r"^pub\s+async\s+fn\s+target_[0-9]+",
            "regex": true
        }))
        .await
        .expect("regex=true 应正常执行");
    assert!(
        out.contains("handler_42.rs:2:"),
        "search(regex=true) 必须按正则命中内容行，实际:\n{out}"
    );

    let name_out = tool
        .execute(json!({
            "path": dir.to_str().unwrap(),
            "name": r"^handler_\d+\.rs$",
            "regex": true
        }))
        .await
        .expect("name 正则检索应正常执行");
    assert!(
        name_out.contains("handler_42.rs"),
        "search(regex=true) 必须按正则命中文件名，实际:\n{name_out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn timezone_tool_is_registered_in_fixed_prefix_after_ask_user() {
    let rendered = ToolRegistry::render_for_prefix_with_memory();
    let ask_pos = rendered
        .find("[tool 11] name=ask_user\n")
        .expect("ask_user 必须保持在索引 11");
    let tz_pos = rendered
        .find("[tool 12] name=timezone\n")
        .expect("timezone 工具必须追加在索引 12（ask_user 之后），不可重排前序工具");
    assert!(ask_pos < tz_pos);

    let remote = ToolRegistry::render_for_remote_chat();
    assert!(
        remote.contains("name=timezone\n"),
        "纯计算无主机副作用的 timezone 工具也应对远端会话可见"
    );
}

#[tokio::test]
async fn timezone_tool_converts_dst_and_explicit_offsets_accurately() {
    use yq_core::tools::timezone::TimezoneTool;

    let tool = TimezoneTool::new();
    let out = tool
        .execute(json!({
            "time": "2026-07-15 20:00:00",
            "from_tz": "Asia/Shanghai",
            "to_tz": "America/New_York,Europe/London,Asia/Tokyo"
        }))
        .await
        .expect("时区换算应成功");
    assert!(
        out.contains("America/New_York (EDT / UTC-04:00 · 夏令时)"),
        "{out}"
    );
    assert!(out.contains("2026-07-15 周三 08:00:00"), "{out}");
    assert!(
        out.contains("Europe/London (BST / UTC+01:00 · 夏令时)"),
        "{out}"
    );
    assert!(out.contains("2026-07-15 周三 13:00:00"), "{out}");
    assert!(out.contains("Asia/Tokyo (JST / UTC+09:00)"), "{out}");
    assert!(out.contains("2026-07-15 周三 21:00:00"), "{out}");
}
