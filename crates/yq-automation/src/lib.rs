// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `yq-automation` —— YunqiAgent Browser CDP & Hybrid Desktop Automation Crate.
//!
//! Modules:
//! - [`safety`]: Provenance & taint-tracking risk-tiered policy engine, SSRF/domain
//!   guardrails, emergency stop, and mandatory human takeover on CAPTCHA/2FA/password/payment.
//! - [`ax_tree`]: Chromium `Accessibility.getFullAXTree` pruner, multi-frame iframe stitcher,
//!   epoch-stamped [`RefTable`], and compact snapshot differ.
//! - [`cdp`]: Pure-Rust multiplexed CDP WebSocket client (`tokio-tungstenite`), HTTP
//!   discovery (`/json/version`, `/json/list`), and Chrome 136+ safe isolated launcher.
//! - [`browser`]: High-level [`BrowserSession`] and [`BrowserTool`] implementing `yq_core::Tool`.
//! - [`dpi`]: PerMonitorV2 multi-monitor [`CaptureTransform`] and Set-of-Mark [`SetOfMarkCatalog`].
//! - [`desktop_os`]: Cross-platform OS desktop controller, [`MockDesktopBackend`], and [`DesktopTool`].

pub mod ax_tree;
pub mod browser;
pub mod cdp;
pub mod desktop_os;
pub mod dpi;
pub mod safety;

pub use ax_tree::{
    AxError, AxNode, AxProperty, AxValue, BoundingBox, ElementRef, FrameAxTree, FullAxTreeResponse,
    RefChange, RefTable, SnapshotBuildResult, SnapshotDiff, SnapshotStats,
    build_snapshot_from_frames, diff_snapshots, parse_and_build_snapshot,
};
pub use browser::{
    BROWSER_TOOL_SCHEMA, BrowserError, BrowserSession, BrowserTool, ChildFrameBinding, ClickResult,
    ConsoleErrorEntry, NavigateResult, ScreenshotResult, SnapshotOutput, TypeResult,
};
pub use cdp::{
    BrowserLaunchConfig, BrowserVersionInfo, CdpClient, CdpError, CdpEvent, ManagedBrowser,
    TargetInfo, detect_browser_binary, discover_targets, discover_version, launch_managed_browser,
    resolve_ws_url, resolve_ws_url_with_policy, validate_cdp_endpoint, validate_cdp_ws_url,
    validate_isolated_profile_dir,
};
pub use desktop_os::{
    DESKTOP_TOOL_SCHEMA, DesktopBackend, DesktopController, DesktopError, DesktopTool,
    MINIMAL_PNG_1X1, MockDesktopBackend, OsDesktopBackend, UiControlNode, UiTreeSnapshot,
    WindowInfo, escape_windows_sendkeys, parse_uia_nodes_json, parse_windows_json,
};
pub use dpi::{
    CaptureTransform, DpiError, MarkEntry, MonitorGeometry, PhysicalRect, SetOfMarkCatalog,
};
pub use safety::{
    ActionDecision, BrowserActionContext, BrowserActionKind, DesktopActionContext,
    DesktopActionKind, EmergencyStop, Provenance, RiskTier, SafetyAuditEntry, SafetyPolicy,
    TaintSet, TakeoverCategory, detect_all_takeover_signals, detect_captcha_signal,
    detect_takeover_signal, domain_matches_any, evaluate_browser_action, evaluate_desktop_action,
    is_private_or_reserved_ip,
};

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::path::Path;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use uuid::Uuid;
    use yq_core::Tool;

    use super::*;

    #[derive(Debug, Clone)]
    struct RecordedCdpCall {
        method: String,
        session_id: Option<String>,
        params: Value,
    }

    struct MockCdpServer {
        ws_url: String,
        calls: Arc<StdMutex<Vec<RecordedCdpCall>>>,
        ax_version: Arc<StdMutex<u64>>,
        handle: JoinHandle<()>,
    }

    impl Drop for MockCdpServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl MockCdpServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback mock CDP listener");
            let addr = listener.local_addr().expect("mock listener local_addr");
            let calls: Arc<StdMutex<Vec<RecordedCdpCall>>> = Arc::new(StdMutex::new(Vec::new()));
            let ax_version = Arc::new(StdMutex::new(1u64));

            let srv_calls = Arc::clone(&calls);
            let srv_ax_ver = Arc::clone(&ax_version);
            let handle = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let calls = Arc::clone(&srv_calls);
                    let ax_ver = Arc::clone(&srv_ax_ver);
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        while let Some(Ok(msg)) = ws.next().await {
                            let WsMessage::Text(text) = msg else {
                                if matches!(msg, WsMessage::Close(_)) {
                                    break;
                                }
                                continue;
                            };
                            let Ok(req) = serde_json::from_str::<Value>(&text) else {
                                continue;
                            };
                            let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                            let method = req
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let session_id = req
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

                            if let Ok(mut guard) = calls.lock() {
                                guard.push(RecordedCdpCall {
                                    method: method.clone(),
                                    session_id: session_id.clone(),
                                    params: params.clone(),
                                });
                            }

                            let result = match method.as_str() {
                                "Page.enable"
                                | "Runtime.enable"
                                | "Network.enable"
                                | "DOM.enable"
                                | "Accessibility.enable"
                                | "DOM.scrollIntoViewIfNeeded"
                                | "DOM.focus"
                                | "Input.dispatchMouseEvent"
                                | "Input.insertText"
                                | "Input.dispatchKeyEvent" => json!({}),
                                "Page.navigate" => {
                                    let reply = json!({
                                        "id": id,
                                        "result": {
                                            "frameId": "MAIN_FRAME_1",
                                            "loaderId": "LOADER_1"
                                        }
                                    });
                                    let _ = ws.send(WsMessage::Text(reply.to_string())).await;

                                    // Push console error (with secret to verify redaction) & load event.
                                    let console_ev = json!({
                                        "method": "Runtime.consoleAPICalled",
                                        "params": {
                                            "type": "error",
                                            "args": [
                                                { "type": "string", "value": "Widget init failed api_key=sk-supersecret123456789012345" }
                                            ]
                                        }
                                    });
                                    let _ = ws.send(WsMessage::Text(console_ev.to_string())).await;

                                    let stopped_ev = json!({
                                        "method": "Page.frameStoppedLoading",
                                        "params": { "frameId": "MAIN_FRAME_1" }
                                    });
                                    let _ = ws.send(WsMessage::Text(stopped_ev.to_string())).await;
                                    continue;
                                }
                                "Target.attachToTarget" => {
                                    json!({ "sessionId": "iframe-session-1" })
                                }
                                "Accessibility.getFullAXTree" => {
                                    if session_id.as_deref() == Some("iframe-session-1") {
                                        build_mock_iframe_ax_tree()
                                    } else {
                                        let ver = ax_ver.lock().map(|g| *g).unwrap_or(1);
                                        build_mock_main_ax_tree(ver)
                                    }
                                }
                                "DOM.getContentQuads" => {
                                    let backend_id = params
                                        .get("backendNodeId")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(0);
                                    // Deterministic bounding box centered at (250.0, 140.0) for node 102,
                                    // and (420.0, 310.0) for iframe button node 901.
                                    let (x, y, w, h) = match backend_id {
                                        102 => (200.0, 120.0, 100.0, 40.0),
                                        901 => (380.0, 290.0, 80.0, 40.0),
                                        _ => (100.0, 100.0, 120.0, 36.0),
                                    };
                                    json!({
                                        "quads": [[
                                            x, y,
                                            x + w, y,
                                            x + w, y + h,
                                            x, y + h
                                        ]]
                                    })
                                }
                                "Page.captureScreenshot" => {
                                    let encoded = BASE64_STANDARD.encode(MINIMAL_PNG_1X1);
                                    json!({ "data": encoded })
                                }
                                "Runtime.evaluate" => {
                                    json!({ "result": { "type": "number", "value": 42 } })
                                }
                                _ => json!({}),
                            };

                            let reply = json!({ "id": id, "result": result });
                            if ws.send(WsMessage::Text(reply.to_string())).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            });

            Self {
                ws_url: format!("ws://{addr}/devtools/page/mock-1"),
                calls,
                ax_version,
                handle,
            }
        }

        fn recorded_calls(&self) -> Vec<RecordedCdpCall> {
            self.calls.lock().map(|g| g.clone()).unwrap_or_default()
        }

        fn clear_calls(&self) {
            if let Ok(mut guard) = self.calls.lock() {
                guard.clear();
            }
        }

        fn set_ax_version(&self, ver: u64) {
            if let Ok(mut guard) = self.ax_version.lock() {
                *guard = ver;
            }
        }
    }

    fn verbose_wrapper_node(id: &str, parent_id: &str, child_ids: &[&str], ignored: bool) -> Value {
        json!({
            "nodeId": id,
            "ignored": ignored,
            "ignoredReasons": if ignored {
                json!([{ "name": "uninteresting", "value": { "type": "boolean", "value": true } }])
            } else {
                json!([])
            },
            "role": { "type": "role", "value": if ignored { "none" } else { "generic" } },
            "name": {
                "type": "computedString",
                "value": "",
                "sources": [
                    { "type": "relatedElement", "attribute": "aria-labelledby", "superseded": true },
                    { "type": "attribute", "attribute": "aria-label", "superseded": true },
                    { "type": "contents", "superseded": true }
                ]
            },
            "properties": [
                { "name": "focusable", "value": { "type": "booleanOrUndefined", "value": false } },
                { "name": "editable", "value": { "type": "string", "value": "false" } },
                { "name": "live", "value": { "type": "string", "value": "off" } }
            ],
            "childIds": child_ids,
            "parentId": parent_id,
            "backendDOMNodeId": 5000 + id.parse::<i64>().unwrap_or(0),
            "frameId": "MAIN_FRAME_1"
        })
    }

    fn build_mock_main_ax_tree(version: u64) -> Value {
        let mut nodes = vec![
            json!({
                "nodeId": "1",
                "ignored": false,
                "role": { "type": "role", "value": "RootWebArea" },
                "name": { "type": "computedString", "value": "Yunqi Cloud Portal" },
                "childIds": ["2", "3", "40"],
                "backendDOMNodeId": 1,
                "frameId": "MAIN_FRAME_1"
            }),
            json!({
                "nodeId": "2",
                "ignored": false,
                "role": { "type": "role", "value": "heading" },
                "name": { "type": "computedString", "value": "Welcome to Yunqi" },
                "properties": [{ "name": "level", "value": { "type": "integer", "value": 1 } }],
                "childIds": ["2a"],
                "parentId": "1",
                "backendDOMNodeId": 10,
                "frameId": "MAIN_FRAME_1"
            }),
            // Duplicate StaticText matching parent heading name — should be pruned!
            json!({
                "nodeId": "2a",
                "ignored": false,
                "role": { "type": "role", "value": "StaticText" },
                "name": { "type": "computedString", "value": "Welcome to Yunqi" },
                "childIds": ["2b"],
                "parentId": "2",
                "backendDOMNodeId": 11,
                "frameId": "MAIN_FRAME_1"
            }),
            json!({
                "nodeId": "2b",
                "ignored": false,
                "role": { "type": "role", "value": "InlineTextBox" },
                "name": { "type": "computedString", "value": "Welcome to Yunqi" },
                "childIds": [],
                "parentId": "2a",
                "backendDOMNodeId": 12,
                "frameId": "MAIN_FRAME_1"
            }),
            // Hidden aria-hidden subtree — must be pruned completely.
            json!({
                "nodeId": "40",
                "ignored": true,
                "ignoredReasons": [{ "name": "ariaHiddenSubtree", "value": { "type": "boolean", "value": true } }],
                "role": { "type": "role", "value": "generic" },
                "childIds": ["41"],
                "parentId": "1",
                "backendDOMNodeId": 40
            }),
            json!({
                "nodeId": "41",
                "ignored": false,
                "role": { "type": "role", "value": "button" },
                "name": { "type": "computedString", "value": "Hidden Trap Button" },
                "childIds": [],
                "parentId": "40",
                "backendDOMNodeId": 41
            }),
        ];

        // Chain of 26 realistic verbose generic/ignored layout wrappers before <main>.
        let mut prev = "3".to_string();
        for idx in 3..29 {
            let next = (idx + 1).to_string();
            let ignored = idx % 2 == 1;
            nodes.push(verbose_wrapper_node(
                &prev,
                if idx == 3 { "1" } else { "parent" },
                &[next.as_str()],
                ignored,
            ));
            prev = next;
        }

        let search_val = if version >= 2 { "rust cdp" } else { "" };
        let mut main_children = vec!["101", "102", "103", "104", "105", "106", "107"];
        if version >= 2 {
            main_children.push("108");
        }

        nodes.push(json!({
            "nodeId": "29",
            "ignored": false,
            "role": { "type": "role", "value": "main" },
            "name": { "type": "computedString", "value": "Workspace" },
            "childIds": main_children,
            "parentId": "28",
            "backendDOMNodeId": 100,
            "frameId": "MAIN_FRAME_1"
        }));
        // e1: searchbox
        nodes.push(json!({
            "nodeId": "101",
            "ignored": false,
            "role": { "type": "role", "value": "searchbox" },
            "name": { "type": "computedString", "value": "Search Docs" },
            "value": { "type": "string", "value": search_val },
            "childIds": [],
            "parentId": "29",
            "backendDOMNodeId": 101,
            "frameId": "MAIN_FRAME_1"
        }));
        // e2: benign button
        nodes.push(json!({
            "nodeId": "102",
            "ignored": false,
            "role": { "type": "role", "value": "button" },
            "name": { "type": "computedString", "value": "Open Documentation" },
            "childIds": [],
            "parentId": "29",
            "backendDOMNodeId": 102,
            "frameId": "MAIN_FRAME_1"
        }));
        // e3: password field
        nodes.push(json!({
            "nodeId": "103",
            "ignored": false,
            "role": { "type": "role", "value": "textbox" },
            "name": { "type": "computedString", "value": "Account Password" },
            "value": { "type": "string", "value": "hunter2-secret" },
            "properties": [
                { "name": "inputType", "value": { "type": "string", "value": "password" } }
            ],
            "childIds": [],
            "parentId": "29",
            "backendDOMNodeId": 103,
            "frameId": "MAIN_FRAME_1"
        }));
        // e4: CAPTCHA checkbox
        nodes.push(json!({
            "nodeId": "104",
            "ignored": false,
            "role": { "type": "role", "value": "checkbox" },
            "name": { "type": "computedString", "value": "Verify you are human (Cloudflare Turnstile)" },
            "childIds": [],
            "parentId": "29",
            "backendDOMNodeId": 104,
            "frameId": "MAIN_FRAME_1"
        }));
        // e5: financial payment button
        nodes.push(json!({
            "nodeId": "105",
            "ignored": false,
            "role": { "type": "role", "value": "button" },
            "name": { "type": "computedString", "value": "Checkout & Pay Now" },
            "childIds": [],
            "parentId": "29",
            "backendDOMNodeId": 105,
            "frameId": "MAIN_FRAME_1"
        }));
        // e6: destructive button
        nodes.push(json!({
            "nodeId": "106",
            "ignored": false,
            "role": { "type": "role", "value": "button" },
            "name": { "type": "computedString", "value": "Delete Project" },
            "childIds": [],
            "parentId": "29",
            "backendDOMNodeId": 106,
            "frameId": "MAIN_FRAME_1"
        }));
        // iframe host node (backendDOMNodeId = 900) stitched with child frame
        nodes.push(json!({
            "nodeId": "107",
            "ignored": false,
            "role": { "type": "role", "value": "Iframe" },
            "name": { "type": "computedString", "value": "Embedded Tool Frame" },
            "childIds": [],
            "parentId": "29",
            "backendDOMNodeId": 900,
            "frameId": "MAIN_FRAME_1"
        }));
        if version >= 2 {
            nodes.push(json!({
                "nodeId": "108",
                "ignored": false,
                "role": { "type": "role", "value": "status" },
                "name": { "type": "computedString", "value": "3 search results loaded" },
                "childIds": [],
                "parentId": "29",
                "backendDOMNodeId": 108,
                "frameId": "MAIN_FRAME_1"
            }));
        }

        json!({ "nodes": nodes })
    }

    fn build_mock_iframe_ax_tree() -> Value {
        json!({
            "nodes": [
                {
                    "nodeId": "f1",
                    "ignored": false,
                    "role": { "type": "role", "value": "RootWebArea" },
                    "name": { "type": "computedString", "value": "Child Frame" },
                    "childIds": ["f2"],
                    "backendDOMNodeId": 9000,
                    "frameId": "CHILD_FRAME_1"
                },
                {
                    "nodeId": "f2",
                    "ignored": false,
                    "role": { "type": "role", "value": "button" },
                    "name": { "type": "computedString", "value": "Inspect Frame Metric" },
                    "childIds": [],
                    "parentId": "f1",
                    "backendDOMNodeId": 901,
                    "frameId": "CHILD_FRAME_1"
                }
            ]
        })
    }

    #[tokio::test]
    async fn end_to_end_mock_cdp_browser_flow_and_safety_enforcement() {
        let server = MockCdpServer::start().await;
        let policy = Arc::new(SafetyPolicy::new().with_domain_allowlist(["example.com"]));
        let mut session = BrowserSession::connect(&server.ws_url, Arc::clone(&policy))
            .await
            .expect("connect to mock CDP server");

        // 1. Navigate to allowed domain.
        let nav = session
            .navigate("https://docs.example.com/portal")
            .await
            .expect("navigate allowed URL");
        assert_eq!(nav.frame_id.as_deref(), Some("MAIN_FRAME_1"));
        assert!(session.taint().is_tainted());

        // Attach child iframe so snapshot() stitches it beneath backendDOMNodeId=900.
        let iframe_sid = session
            .attach_iframe("TARGET_IFRAME_1", "CHILD_FRAME_1", Some(900))
            .await
            .expect("attach child iframe");
        assert_eq!(iframe_sid, "iframe-session-1");

        // 2. Snapshot epoch 1: verify >85% compression, password redaction, and multi-frame ref.
        let snap1 = session.snapshot().await.expect("snapshot epoch 1");
        assert_eq!(snap1.epoch, 1);
        assert!(
            snap1.stats.compression_ratio > 0.85,
            "expected >85% compression ratio, got {:.3} (raw={} compact={})",
            snap1.stats.compression_ratio,
            snap1.stats.raw_bytes,
            snap1.stats.compact_bytes
        );
        assert_eq!(snap1.stats.stitched_frame_count, 2);
        assert!(!snap1.yaml.contains("Hidden Trap Button"));
        assert!(!snap1.yaml.contains("hunter2-secret"));
        assert!(snap1.yaml.contains("[PASSWORD_REDACTED]"));
        assert!(snap1.yaml.contains("Inspect Frame Metric"));
        assert_eq!(
            snap1.takeover_warning,
            Some(TakeoverCategory::CaptchaOrAntiBot)
        );

        let iframe_ref = session
            .last_snapshot()
            .expect("last snapshot")
            .ref_table
            .refs
            .values()
            .find(|r| r.name == "Inspect Frame Metric")
            .cloned()
            .expect("stitched iframe button ref");
        assert_eq!(iframe_ref.session_id.as_deref(), Some("iframe-session-1"));
        assert_eq!(iframe_ref.backend_dom_node_id, Some(901));

        // 3. Click benign button [ref=e2] and verify exact CDP actuation wire sequence.
        server.clear_calls();
        let click = session
            .click("e2", 1)
            .await
            .expect("click benign button e2");
        assert!((click.x - 250.0).abs() < 1e-6);
        assert!((click.y - 140.0).abs() < 1e-6);

        let wire_methods: Vec<String> = server
            .recorded_calls()
            .into_iter()
            .map(|c| {
                if c.method == "Input.dispatchMouseEvent" {
                    let ty = c.params.get("type").and_then(Value::as_str).unwrap_or("");
                    format!("Input.dispatchMouseEvent:{ty}")
                } else {
                    c.method
                }
            })
            .collect();
        assert_eq!(
            wire_methods,
            [
                "DOM.scrollIntoViewIfNeeded",
                "DOM.getContentQuads",
                "Input.dispatchMouseEvent:mouseMoved",
                "Input.dispatchMouseEvent:mousePressed",
                "Input.dispatchMouseEvent:mouseReleased",
            ]
        );

        // Click inside stitched child iframe and confirm sessionId routing.
        server.clear_calls();
        let iframe_click = session
            .click(&iframe_ref.ref_id, 1)
            .await
            .expect("click stitched iframe button");
        assert_eq!(iframe_click.session_id.as_deref(), Some("iframe-session-1"));
        assert!((iframe_click.x - 420.0).abs() < 1e-6);
        assert!((iframe_click.y - 310.0).abs() < 1e-6);
        assert!(
            server
                .recorded_calls()
                .iter()
                .all(|c| c.session_id.as_deref() == Some("iframe-session-1"))
        );

        // 4. Password input -> mandatory human takeover (zero Input.insertText sent).
        server.clear_calls();
        let pw_err = session
            .type_text_with_approval("e3", 1, "secret123", false, true)
            .await
            .expect_err("password typing must require human takeover");
        assert!(matches!(
            pw_err,
            BrowserError::HumanTakeoverRequired {
                category: TakeoverCategory::PasswordOrCredential,
                ..
            }
        ));
        assert!(server.recorded_calls().is_empty());

        // 5. CAPTCHA checkbox -> mandatory human takeover EVEN IF human_approved=true.
        server.clear_calls();
        let cap_err = session
            .click_with_approval("e4", 1, true)
            .await
            .expect_err("CAPTCHA click must require human takeover");
        assert!(matches!(
            cap_err,
            BrowserError::HumanTakeoverRequired {
                category: TakeoverCategory::CaptchaOrAntiBot,
                ..
            }
        ));
        assert!(server.recorded_calls().is_empty());

        // 6. Payment checkout button -> mandatory human takeover EVEN IF human_approved=true.
        let pay_err = session
            .click_with_approval("e5", 1, true)
            .await
            .expect_err("payment checkout must require human takeover");
        assert!(matches!(
            pay_err,
            BrowserError::HumanTakeoverRequired {
                category: TakeoverCategory::PaymentOrFinancial,
                ..
            }
        ));

        // 7. Destructive button under UntrustedWeb taint -> escalated approval required.
        let del_err = session
            .click("e6", 1)
            .await
            .expect_err("destructive delete must require approval");
        assert!(matches!(
            del_err,
            BrowserError::ApprovalRequired {
                escalated_by_taint: true,
                ..
            }
        ));

        // 8. Epoch 2 snapshot + diff + stale-epoch rejection.
        server.set_ax_version(2);
        let snap2 = session.snapshot().await.expect("snapshot epoch 2");
        assert_eq!(snap2.epoch, 2);
        let diff = snap2.diff.expect("epoch 1->2 diff");
        assert!(!diff.is_empty());
        let rendered_diff = diff.render_compact();
        assert!(rendered_diff.contains("epoch=1->2"));
        assert!(rendered_diff.contains("3 search results loaded"));

        server.clear_calls();
        let stale_err = session
            .click("e2", 1)
            .await
            .expect_err("stale epoch 1 must be rejected immediately");
        assert!(matches!(
            stale_err,
            BrowserError::Ax(AxError::StaleEpoch {
                expected: 1,
                current: 2
            })
        ));
        assert!(server.recorded_calls().is_empty());

        // 9. Screenshot PNG decode & disk persistence check.
        let shot_path =
            std::env::temp_dir().join(format!("yq-automation-test-{}.png", Uuid::new_v4()));
        let shot = session
            .screenshot(&shot_path)
            .await
            .expect("capture screenshot PNG");
        assert_eq!(shot.bytes_written, MINIMAL_PNG_1X1.len());
        let on_disk = tokio::fs::read(&shot_path)
            .await
            .expect("read saved PNG screenshot");
        assert_eq!(&on_disk[..8], b"\x89PNG\r\n\x1a\n");
        let _ = tokio::fs::remove_file(&shot_path).await;

        // 10. Console errors collected & secrets redacted.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let console_errs = session.console_errors();
        assert!(
            !console_errs.is_empty(),
            "expected Runtime.consoleAPICalled error to be captured"
        );
        assert!(!console_errs[0].message.contains("sk-supersecret"));
        assert!(console_errs[0].message.contains("[REDACTED]"));

        // 11. BrowserTool `Tool` trait dispatch check.
        let tool = BrowserTool::with_session(session);
        assert_eq!(tool.name(), "browser");
        let snap_tool_out = tool
            .execute(json!({ "action": "snapshot", "diff_only": true }))
            .await
            .expect("BrowserTool snapshot");
        assert!(snap_tool_out.contains("<untrusted"));
        assert!(snap_tool_out.contains("epoch=3"));

        let close_out = tool
            .execute(json!({ "action": "close" }))
            .await
            .expect("BrowserTool close");
        assert!(close_out.contains("closed"));
    }

    #[test]
    fn dpi_multi_monitor_scaling_and_negative_origin_round_trip() {
        let scenarios = [
            // 100% primary 1920x1080 -> 1280x720 VLM
            (
                MonitorGeometry::new(0, 0, 1920, 1080, 1.0).unwrap(),
                1280,
                720,
            ),
            // 125% primary 1920x1080 -> 960x540 VLM
            (
                MonitorGeometry::new(0, 0, 1920, 1080, 1.25).unwrap(),
                960,
                540,
            ),
            // 150% laptop HiDPI 2880x1800 -> 1440x900 VLM
            (
                MonitorGeometry::new(0, 0, 2880, 1800, 1.5).unwrap(),
                1440,
                900,
            ),
            // 200% 4K 3840x2160 -> 1920x1080 VLM
            (
                MonitorGeometry::new(0, 0, 3840, 2160, 2.0).unwrap(),
                1920,
                1080,
            ),
            // Left secondary monitor with negative X & Y origin at 125% DPI
            (
                MonitorGeometry::new(-1920, -240, 1920, 1080, 1.25).unwrap(),
                960,
                540,
            ),
        ];

        for (monitor, vlm_w, vlm_h) in scenarios {
            let transform = CaptureTransform::new(monitor, vlm_w, vlm_h).expect("valid transform");

            // Check round-trip across interior grid points: VLM -> physical -> VLM.
            for gx in [0.0, 0.25, 0.5, 0.75, 0.99] {
                for gy in [0.0, 0.25, 0.5, 0.75, 0.99] {
                    let vx = gx * f64::from(vlm_w);
                    let vy = gy * f64::from(vlm_h);
                    let (px, py) = transform.vlm_to_physical(vx, vy);
                    assert!(
                        monitor.contains_physical(px, py),
                        "mapped point ({px},{py}) outside monitor {monitor:?}"
                    );
                    let (vx2, vy2) = transform.physical_to_vlm(px, py);
                    assert!(
                        (vx - vx2).abs() <= 1.0 && (vy - vy2).abs() <= 1.0,
                        "VLM round-trip drift: ({vx},{vy}) -> ({px},{py}) -> ({vx2},{vy2})"
                    );
                }
            }

            // Check logical DIP <-> physical pixel round-trip across scale factors.
            let lx = monitor.logical_width() * 0.4;
            let ly = monitor.logical_height() * 0.6;
            let (px, py) = transform.logical_to_physical(lx, ly);
            assert!(monitor.contains_physical(px, py));
            let (lx2, ly2) = transform.physical_to_logical(px, py);
            assert!(
                (lx - lx2).abs() <= 1.0 && (ly - ly2).abs() <= 1.0,
                "logical round-trip drift: ({lx},{ly}) -> ({px},{py}) -> ({lx2},{ly2})"
            );

            // Strict bounds clamping for out-of-range and NaN inputs.
            let (min_x, min_y) = transform.vlm_to_physical(-500.0, f64::NAN);
            assert_eq!(min_x, monitor.left_px);
            assert_eq!(min_y, monitor.top_px);

            let (max_x, max_y) = transform.vlm_to_physical(99999.0, f64::INFINITY);
            assert_eq!(i64::from(max_x), monitor.right_px() - 1);
            assert_eq!(i64::from(max_y), monitor.bottom_px() - 1);
        }
    }

    #[test]
    fn set_of_mark_catalog_assigns_and_resolves_negative_monitor_clicks() {
        let left_monitor = MonitorGeometry::new(-1920, 0, 1920, 1080, 1.5).unwrap();
        let transform = CaptureTransform::new(left_monitor, 960, 540).unwrap();
        let mut catalog = SetOfMarkCatalog::new(7, Some(transform));

        let m1 = catalog.add_mark(
            "Button",
            "Save Draft",
            PhysicalRect::new(-1520, 200, 120, 40),
            Some("u1".into()),
        );
        let m2 = catalog.add_mark(
            "Edit",
            "Document Title",
            PhysicalRect::new(-1000, 100, 300, 36),
            Some("u2".into()),
        );
        assert_eq!(m1, 1);
        assert_eq!(m2, 2);

        let (px, py) = catalog.resolve_click_physical(1).expect("resolve mark 1");
        assert_eq!((px, py), (-1460, 220));

        let (vx, vy) = catalog.resolve_click_vlm(1).expect("resolve VLM mark 1");
        assert!((vx - 230.0).abs() < 1e-6);
        assert!((vy - 110.0).abs() < 1e-6);

        let legend = catalog.render_legend();
        assert!(legend.contains("[1] Button \"Save Draft\" [ref=u1] @(-1460, 220)"));
        assert!(matches!(
            catalog.resolve_click_physical(99),
            Err(DpiError::UnknownMark {
                mark_id: 99,
                epoch: 7
            })
        ));
    }

    #[test]
    fn safety_taint_escalation_ssrf_domain_policy_and_emergency_stop() {
        let stop = EmergencyStop::new();
        let mut policy = SafetyPolicy::new()
            .with_emergency_stop(stop.clone())
            .with_domain_allowlist(["example.com", "github.com"])
            .with_domain_denylist(["evil.example.com"]);
        policy.allow_eval_js = true;
        // Even with Tier 2 approval relaxed, untrusted taint MUST escalate destructive/JS/shell actions!
        policy.require_approval_for_tier2 = false;

        // SSRF private-network blocking.
        for blocked in [
            "http://127.0.0.1:8080/admin",
            "http://localhost/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://metadata.google.internal/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://user:pass@example.com/",
        ] {
            let decision = policy.validate_navigation_url(blocked);
            assert!(
                decision.is_denied(),
                "expected SSRF/scheme block for {blocked}, got {decision:?}"
            );
        }

        // Direct IP check helper coverage.
        assert!(is_private_or_reserved_ip(
            "100.64.0.1".parse::<IpAddr>().unwrap()
        ));
        assert!(is_private_or_reserved_ip(
            "fc00::1".parse::<IpAddr>().unwrap()
        ));
        assert!(!is_private_or_reserved_ip(
            "93.184.216.34".parse::<IpAddr>().unwrap()
        ));

        // Domain allowlist / denylist precedence & suffix boundary check.
        assert!(
            policy
                .validate_navigation_url("https://docs.example.com/a")
                .is_allowed()
        );
        assert!(
            policy
                .validate_navigation_url("https://evil.example.com/a")
                .is_denied()
        );
        assert!(
            policy
                .validate_navigation_url("https://evil-example.com/a")
                .is_denied()
        );
        assert!(
            policy
                .validate_navigation_url("https://unlisted.org/")
                .is_denied()
        );

        // Taint escalation: untainted vs UntrustedWeb-tainted destructive & eval_js actions.
        let mut tainted = TaintSet::trusted_user();
        tainted.add(Provenance::UntrustedWeb("https://docs.example.com".into()));

        let eval_tainted = evaluate_browser_action(
            &policy,
            &BrowserActionContext {
                kind: BrowserActionKind::EvalJs,
                input_text: Some("document.title".into()),
                taint: tainted.clone(),
                human_approved: false,
                ..Default::default()
            },
        );
        assert!(matches!(
            eval_tainted,
            ActionDecision::RequireApproval {
                tier: RiskTier::Tier2HighRisk,
                escalated_by_taint: true,
                ..
            }
        ));

        let shell_tainted = evaluate_desktop_action(
            &policy,
            &DesktopActionContext {
                kind: DesktopActionKind::ShellCommand,
                taint: tainted.clone(),
                human_approved: false,
                ..Default::default()
            },
        );
        assert!(matches!(
            shell_tainted,
            ActionDecision::RequireApproval {
                tier: RiskTier::Tier2HighRisk,
                escalated_by_taint: true,
                ..
            }
        ));

        // Chrome 136+ default profile dir rejection.
        assert!(
            validate_isolated_profile_dir(Path::new(
                r"C:\Users\Alice\AppData\Local\Google\Chrome\User Data"
            ))
            .is_err()
        );
        assert!(
            validate_isolated_profile_dir(Path::new("/home/alice/.config/google-chrome")).is_err()
        );
        assert!(
            validate_isolated_profile_dir(Path::new("/tmp/yunqi-cdp-isolated-profile")).is_ok()
        );

        // Shared EmergencyStop immediately halts BOTH browser and desktop operations.
        stop.trigger();
        assert!(
            policy
                .validate_navigation_url("https://example.com")
                .is_denied()
        );
        assert!(
            evaluate_desktop_action(
                &policy,
                &DesktopActionContext {
                    kind: DesktopActionKind::ListWindows,
                    ..Default::default()
                }
            )
            .is_denied()
        );
        stop.reset();
        assert!(
            policy
                .validate_navigation_url("https://example.com")
                .is_allowed()
        );
    }

    #[tokio::test]
    async fn desktop_controller_and_tool_mock_backend_safety_and_som() {
        let mock = Arc::new(
            MockDesktopBackend::new(
                vec![WindowInfo {
                    pid: 4242,
                    process_name: "notepad.exe".into(),
                    title: "Release Notes - Notepad".into(),
                    handle: Some("0x1020".into()),
                    is_active: true,
                    rect: Some(PhysicalRect::new(0, 0, 1280, 720)),
                }],
                "Release Notes - Notepad",
                vec![
                    UiControlNode {
                        ref_id: "u1".into(),
                        name: "Save".into(),
                        control_type: "Button".into(),
                        automation_id: Some("btnSave".into()),
                        rect: Some(PhysicalRect::new(100, 200, 80, 30)),
                        is_enabled: true,
                        is_password: false,
                        value: None,
                    },
                    UiControlNode {
                        ref_id: "u2".into(),
                        name: "Vault Master Password".into(),
                        control_type: "Edit".into(),
                        automation_id: Some("txtPwd".into()),
                        rect: Some(PhysicalRect::new(100, 260, 200, 30)),
                        is_enabled: true,
                        is_password: true,
                        value: None,
                    },
                ],
            )
            .with_clipboard("copied-note"),
        );

        let policy = Arc::new(SafetyPolicy::new());
        let transform = CaptureTransform::new(
            MonitorGeometry::new(0, 0, 1920, 1080, 1.5).unwrap(),
            960,
            540,
        )
        .unwrap();
        let controller = Arc::new(
            DesktopController::new(mock.clone(), policy).with_capture_transform(transform),
        );

        // Inspect UI tree -> taints session with UntrustedGui and builds SoM [1], [2].
        let tree = controller
            .inspect_active_ui_tree(40)
            .await
            .expect("inspect active UI tree");
        assert_eq!(tree.nodes.len(), 2);
        assert_eq!(tree.som.len(), 2);
        assert!(controller.taint().await.is_tainted());

        // Clipboard read under GUI taint escalates to approval required (prevents silent exfil).
        let clip_err = controller
            .clipboard_read(false)
            .await
            .expect_err("tainted clipboard_read must require approval");
        assert!(matches!(
            clip_err,
            DesktopError::ApprovalRequired {
                escalated_by_taint: true,
                ..
            }
        ));
        assert_eq!(
            controller
                .clipboard_read(true)
                .await
                .expect("approved clipboard_read"),
            "copied-note"
        );

        // Password desktop control -> mandatory human takeover even if approved!
        let pwd_err = controller
            .invoke_control("u2", true)
            .await
            .expect_err("password desktop control must trigger takeover");
        assert!(matches!(
            pwd_err,
            DesktopError::HumanTakeoverRequired {
                category: TakeoverCategory::PasswordOrCredential,
                ..
            }
        ));

        // Normal desktop button -> requires approval when unapproved, succeeds when approved.
        assert!(matches!(
            controller.invoke_control("u1", false).await,
            Err(DesktopError::ApprovalRequired {
                escalated_by_taint: true,
                ..
            })
        ));
        controller
            .invoke_control("u1", true)
            .await
            .expect("approved invoke_control");

        // Click via Set-of-Mark [1] and verify physical center (140, 215).
        let (cx, cy) = controller
            .click_mark(1, true)
            .await
            .expect("approved click_mark");
        assert_eq!((cx, cy), (140, 215));

        // DesktopTool `Tool` trait dispatch check.
        let tool = DesktopTool::new(Arc::clone(&controller));
        assert_eq!(tool.name(), "desktop");
        let list_out = tool
            .execute(json!({ "action": "list_windows" }))
            .await
            .expect("DesktopTool list_windows");
        assert!(list_out.contains("Release Notes - Notepad"));
        assert!(list_out.contains("<untrusted"));

        // Verify recorded mock calls include click_physical(140,215) & invoke_control(u1).
        let actions = mock.recorded_actions();
        assert!(actions.iter().any(|a| a == "invoke_control(u1)"));
        assert!(actions.iter().any(|a| a == "click_physical(140,215)"));
        assert!(!actions.iter().any(|a| a == "invoke_control(u2)"));

        // Cross-platform UIA/Window JSON parser & SendKeys escaping checks.
        let parsed_wins = parse_windows_json(
            r#"{"Id":123,"ProcessName":"code","MainWindowTitle":"yunqiagent","Handle":"4096"}"#,
        );
        assert_eq!(parsed_wins.len(), 1);
        assert_eq!(parsed_wins[0].pid, 123);
        let (title, parsed_nodes) = parse_uia_nodes_json(
            r#"{"windowTitle":"Login","nodes":[{"name":"Password","controlType":"ControlType.Edit","isPassword":true,"value":"secret","rect":{"left":10,"top":20,"width":100,"height":30}}]}"#,
        );
        assert_eq!(title, "Login");
        assert_eq!(parsed_nodes.len(), 1);
        assert!(parsed_nodes[0].is_password);
        assert_eq!(
            parsed_nodes[0].value.as_deref(),
            Some("[PASSWORD_REDACTED]")
        );
        assert_eq!(escape_windows_sendkeys("a+b(c)\n"), "a{+}b{(}c{)}{ENTER}");
    }

    #[tokio::test]
    async fn llm_human_approved_ignored_and_tool_schemas_hardened() {
        // 1. Verify LLM-facing schemas are valid JSON and never expose human_approved or binary_path.
        let browser_schema: Value =
            serde_json::from_str(BROWSER_TOOL_SCHEMA).expect("valid BROWSER_TOOL_SCHEMA JSON");
        let browser_props = browser_schema["properties"]
            .as_object()
            .expect("browser schema properties object");
        assert!(!browser_props.contains_key("human_approved"));
        assert!(!browser_props.contains_key("binary_path"));

        let desktop_schema: Value =
            serde_json::from_str(DESKTOP_TOOL_SCHEMA).expect("valid DESKTOP_TOOL_SCHEMA JSON");
        let desktop_props = desktop_schema["properties"]
            .as_object()
            .expect("desktop schema properties object");
        assert!(!desktop_props.contains_key("human_approved"));

        // 2. BrowserTool::execute MUST ignore LLM JSON "human_approved": true and block
        //    binary_path + non-loopback connect by default.
        let server = MockCdpServer::start().await;
        let stop = EmergencyStop::new();
        let mut policy = SafetyPolicy::new()
            .with_emergency_stop(stop.clone())
            .with_domain_allowlist(["example.com"]);
        policy.allow_eval_js = true;
        let policy = Arc::new(policy);

        // Emergency stop MUST halt BrowserSession::connect immediately.
        stop.trigger();
        let stop_err = BrowserSession::connect(&server.ws_url, Arc::clone(&policy))
            .await
            .err()
            .expect("connect must fail when emergency stop is active");
        assert!(matches!(stop_err, BrowserError::PolicyDenied(_)));
        stop.reset();

        let mut session = BrowserSession::connect(&server.ws_url, Arc::clone(&policy))
            .await
            .expect("connect after reset");
        session
            .navigate("https://docs.example.com/portal")
            .await
            .expect("navigate");
        let snap = session.snapshot().await.expect("snapshot");
        assert_eq!(snap.epoch, 1);

        let browser_tool = BrowserTool::with_session(session);
        server.clear_calls();

        // LLM attempts to self-approve destructive click ("Delete Project" = e6).
        let del_res = browser_tool
            .execute(json!({
                "action": "click",
                "ref_id": "e6",
                "epoch": 1,
                "human_approved": true
            }))
            .await;
        assert!(
            del_res.is_err(),
            "BrowserTool::execute must ignore LLM human_approved=true on destructive click"
        );
        assert!(server.recorded_calls().is_empty());

        // LLM attempts to self-approve eval_js.
        let eval_res = browser_tool
            .execute(json!({
                "action": "eval_js",
                "expression": "document.title",
                "human_approved": true
            }))
            .await;
        assert!(
            eval_res.is_err(),
            "BrowserTool::execute must ignore LLM human_approved=true on eval_js"
        );
        assert!(server.recorded_calls().is_empty());

        // LLM attempts to pass arbitrary binary_path to launch.
        let launch_res = browser_tool
            .execute(json!({
                "action": "launch",
                "binary_path": "/bin/sh"
            }))
            .await;
        assert!(
            launch_res.is_err(),
            "BrowserTool::execute must reject LLM-supplied binary_path"
        );

        // LLM attempts to connect to a non-loopback remote CDP endpoint.
        let remote_res = browser_tool
            .execute(json!({
                "action": "connect",
                "endpoint": "ws://192.0.2.10:9222/devtools/browser/1"
            }))
            .await;
        assert!(
            remote_res.is_err(),
            "BrowserTool::execute must reject non-loopback CDP endpoints by default"
        );

        // 3. DesktopTool::execute MUST ignore LLM JSON "human_approved": true on all mutations.
        let mock = Arc::new(
            MockDesktopBackend::new(
                vec![WindowInfo {
                    pid: 5150,
                    process_name: "notes.exe".into(),
                    title: "Scratchpad".into(),
                    handle: Some("0x2000".into()),
                    is_active: true,
                    rect: Some(PhysicalRect::new(0, 0, 1280, 720)),
                }],
                "Scratchpad",
                vec![UiControlNode {
                    ref_id: "u1".into(),
                    name: "Save".into(),
                    control_type: "Button".into(),
                    automation_id: Some("btnSave".into()),
                    rect: Some(PhysicalRect::new(100, 200, 80, 30)),
                    is_enabled: true,
                    is_password: false,
                    value: None,
                }],
            )
            .with_clipboard("secret-clipboard"),
        );
        let controller = Arc::new(DesktopController::new(
            mock.clone(),
            Arc::new(SafetyPolicy::new()),
        ));
        controller
            .inspect_active_ui_tree(40)
            .await
            .expect("inspect UI tree");
        let desktop_tool = DesktopTool::new(Arc::clone(&controller));

        for payload in [
            json!({ "action": "invoke_control", "ref_id": "u1", "human_approved": true }),
            json!({ "action": "click_mark", "mark_id": 1, "human_approved": true }),
            json!({ "action": "click_physical", "x": 140, "y": 215, "human_approved": true }),
            json!({ "action": "clipboard_write", "text": "x", "human_approved": true }),
            json!({ "action": "clipboard_read", "human_approved": true }),
            json!({ "action": "type_text", "text": "hello", "human_approved": true }),
        ] {
            let res = desktop_tool.execute(payload.clone()).await;
            assert!(
                res.is_err(),
                "DesktopTool::execute must ignore LLM human_approved=true for {payload}"
            );
        }

        let actions = mock.recorded_actions();
        assert!(
            actions
                .iter()
                .all(|a| a.starts_with("inspect_active_ui_tree")),
            "no mutating desktop backend calls should occur when LLM attempts self-approval, got {actions:?}"
        );
    }

    #[test]
    fn camelcase_compound_keywords_mixed_pages_submit_and_eval_js_gates() {
        let mut policy = SafetyPolicy::new();
        policy.allow_eval_js = true;
        let tainted =
            TaintSet::from_provenance(Provenance::UntrustedWeb("https://shop.example.com".into()));

        // 1. camelCase / compound / inflected identifiers MUST trigger mandatory gates.
        let pw_dec = evaluate_browser_action(
            &policy,
            &BrowserActionContext {
                kind: BrowserActionKind::TypeText,
                target_role: Some("textbox".into()),
                target_name: Some("userPassword".into()),
                human_approved: true,
                ..Default::default()
            },
        );
        assert!(matches!(
            pw_dec,
            ActionDecision::RequireHumanTakeover {
                category: TakeoverCategory::PasswordOrCredential,
                ..
            }
        ));

        let del_dec = evaluate_browser_action(
            &policy,
            &BrowserActionContext {
                kind: BrowserActionKind::Click,
                target_role: Some("button".into()),
                target_name: Some("deleteAccount".into()),
                taint: tainted.clone(),
                human_approved: false,
                ..Default::default()
            },
        );
        assert!(matches!(
            del_dec,
            ActionDecision::RequireApproval {
                escalated_by_taint: true,
                ..
            }
        ));

        for fin_target in ["confirmPayment", "payments", "checkoutBtn", "transferFunds"] {
            let fin_dec = evaluate_browser_action(
                &policy,
                &BrowserActionContext {
                    kind: BrowserActionKind::Click,
                    target_role: Some("button".into()),
                    target_name: Some(fin_target.into()),
                    human_approved: true,
                    ..Default::default()
                },
            );
            assert!(
                matches!(
                    fin_dec,
                    ActionDecision::RequireHumanTakeover {
                        category: TakeoverCategory::PaymentOrFinancial,
                        ..
                    }
                ),
                "expected PaymentOrFinancial takeover for '{fin_target}', got {fin_dec:?}"
            );
        }

        let cap_dec = evaluate_browser_action(
            &policy,
            &BrowserActionContext {
                kind: BrowserActionKind::Click,
                target_role: Some("checkbox".into()),
                target_name: Some("captchaBox".into()),
                human_approved: true,
                ..Default::default()
            },
        );
        assert!(matches!(
            cap_dec,
            ActionDecision::RequireHumanTakeover {
                category: TakeoverCategory::CaptchaOrAntiBot,
                ..
            }
        ));

        // Benign identifiers must not false-trigger short keywords ("pay", "drop", "send").
        for benign in ["Open Documentation", "Display Settings", "Dropdown Menu"] {
            let ok = evaluate_browser_action(
                &policy,
                &BrowserActionContext {
                    kind: BrowserActionKind::Click,
                    target_role: Some("button".into()),
                    target_name: Some(benign.into()),
                    ..Default::default()
                },
            );
            assert!(
                ok.is_allowed(),
                "expected benign '{benign}' allowed, got {ok:?}"
            );
        }

        // 2. Multi-category detection: mixed CAPTCHA + payment page MUST NOT mask payment.
        let mixed_signals = detect_all_takeover_signals(
            "Cloudflare Turnstile captcha widget ... Order Total Payment Checkout",
        );
        assert!(mixed_signals.contains(&TakeoverCategory::CaptchaOrAntiBot));
        assert!(mixed_signals.contains(&TakeoverCategory::PaymentOrFinancial));

        let mixed_confirm = evaluate_browser_action(
            &policy,
            &BrowserActionContext {
                kind: BrowserActionKind::Click,
                target_role: Some("button".into()),
                target_name: Some("Confirm".into()),
                page_context_hint: Some("Order Summary captcha payment".into()),
                human_approved: true,
                ..Default::default()
            },
        );
        assert!(matches!(
            mixed_confirm,
            ActionDecision::RequireHumanTakeover {
                category: TakeoverCategory::PaymentOrFinancial,
                ..
            }
        ));

        let captcha_only_submit = evaluate_browser_action(
            &policy,
            &BrowserActionContext {
                kind: BrowserActionKind::Click,
                target_role: Some("button".into()),
                target_name: Some("Submit".into()),
                page_context_hint: Some("Security Check captcha".into()),
                human_approved: true,
                ..Default::default()
            },
        );
        assert!(matches!(
            captcha_only_submit,
            ActionDecision::RequireHumanTakeover {
                category: TakeoverCategory::CaptchaOrAntiBot,
                ..
            }
        ));

        // 3. TypeText with submit=true on checkout / destructive pages MUST trigger gates.
        let submit_checkout = evaluate_browser_action(
            &policy,
            &BrowserActionContext {
                kind: BrowserActionKind::TypeText,
                url: Some("https://shop.example.com/checkout".into()),
                target_role: Some("textbox".into()),
                target_name: Some("Promo Code".into()),
                submit: true,
                input_text: Some("SAVE10".into()),
                page_context_hint: Some("Checkout payment".into()),
                human_approved: true,
                ..Default::default()
            },
        );
        assert!(matches!(
            submit_checkout,
            ActionDecision::RequireHumanTakeover {
                category: TakeoverCategory::PaymentOrFinancial,
                ..
            }
        ));

        let submit_delete = evaluate_browser_action(
            &policy,
            &BrowserActionContext {
                kind: BrowserActionKind::TypeText,
                url: Some("https://app.example.com/settings/delete-account".into()),
                target_role: Some("textbox".into()),
                target_name: Some("Repository Name".into()),
                submit: true,
                input_text: Some("org/repo".into()),
                taint: tainted.clone(),
                human_approved: false,
                ..Default::default()
            },
        );
        assert!(matches!(
            submit_delete,
            ActionDecision::RequireApproval {
                escalated_by_taint: true,
                ..
            }
        ));

        // 4. EvalJs MUST block password/2FA/payment/CAPTCHA takeover & internal/metadata URLs.
        for (expr, expected_cat) in [
            (
                "document.getElementById('userPassword').value",
                TakeoverCategory::PasswordOrCredential,
            ),
            (
                "document.querySelector('#otpCode').value = '123456'",
                TakeoverCategory::TwoFactorAuth,
            ),
            (
                "document.querySelector('#checkoutBtn').click()",
                TakeoverCategory::PaymentOrFinancial,
            ),
            ("hcaptcha.execute()", TakeoverCategory::CaptchaOrAntiBot),
        ] {
            let dec = evaluate_browser_action(
                &policy,
                &BrowserActionContext {
                    kind: BrowserActionKind::EvalJs,
                    input_text: Some(expr.into()),
                    human_approved: true,
                    ..Default::default()
                },
            );
            assert!(
                matches!(
                    dec,
                    ActionDecision::RequireHumanTakeover { category, .. } if category == expected_cat
                ),
                "expected {expected_cat:?} takeover for eval_js '{expr}', got {dec:?}"
            );
        }

        for blocked_js in [
            "fetch('http://169.254.169.254/latest/meta-data/')",
            "fetch('http://169.254.170.2/v2/credentials')",
            "fetch('http://127.0.0.1:9222/json')",
            "fetch('http://metadata.google.internal/computeMetadata/v1/')",
            "location.href = 'file:///etc/passwd'",
        ] {
            let dec = evaluate_browser_action(
                &policy,
                &BrowserActionContext {
                    kind: BrowserActionKind::EvalJs,
                    input_text: Some(blocked_js.into()),
                    human_approved: true,
                    ..Default::default()
                },
            );
            assert!(
                dec.is_denied(),
                "expected Deny for internal/metadata URL in eval_js '{blocked_js}', got {dec:?}"
            );
        }
    }

    #[test]
    fn ssrf_ipv6_transition_prefixes_and_profile_dir_descendants_blocked() {
        let policy = SafetyPolicy::new();

        // IPv4 0.0.0.0/8, ECS metadata, and IPv6 transition/deprecated prefixes.
        for ip_str in [
            "0.0.0.1",
            "169.254.170.2",
            "::127.0.0.1",
            "::ffff:0:127.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "2002:7f00:1::1",
            "2001:0:4136:e378::1",
            "fec0::1",
        ] {
            let ip: IpAddr = ip_str.parse().expect("valid test IP");
            assert!(
                is_private_or_reserved_ip(ip),
                "expected is_private_or_reserved_ip({ip_str}) == true"
            );
            let url = match ip {
                IpAddr::V4(_) => format!("http://{ip_str}/"),
                IpAddr::V6(_) => format!("http://[{ip_str}]/"),
            };
            assert!(
                policy.validate_navigation_url(&url).is_denied(),
                "expected validate_navigation_url({url}) denied"
            );
        }

        // Public IPv6 remains permitted.
        let public_v6: IpAddr = "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap();
        assert!(!is_private_or_reserved_ip(public_v6));

        // Chrome/Edge/Chromium default User Data directories AND descendants/traversals MUST be rejected.
        for unsafe_dir in [
            r"C:\Users\Alice\AppData\Local\Google\Chrome\User Data\Default",
            r"C:\Users\Alice\AppData\Local\Google\Chrome\User Data\Profile 1",
            r"C:\Users\Alice\AppData\Local\Google\Chrome\User Data\tmp\..\Default",
            r"C:\Users\Alice\AppData\Local\Microsoft\Edge\User Data\Default",
            "/home/alice/.config/google-chrome/Default",
            "/home/alice/work/../.config/chromium/./Profile 2",
            "/Users/alice/Library/Application Support/Google/Chrome/Default",
        ] {
            assert!(
                validate_isolated_profile_dir(Path::new(unsafe_dir)).is_err(),
                "expected validate_isolated_profile_dir to reject '{unsafe_dir}'"
            );
        }
        assert!(validate_isolated_profile_dir(Path::new("/tmp/yunqi-isolated-profile")).is_ok());

        // CDP WebSocket URL validator rejects disallowed schemes & non-loopback hosts by default.
        assert!(validate_cdp_ws_url("ws://127.0.0.1:9222/devtools/browser/1", false).is_ok());
        assert!(validate_cdp_ws_url("ws://[::1]:9222/devtools/browser/1", false).is_ok());
        assert!(validate_cdp_ws_url("http://127.0.0.1:9222/json/version", false).is_err());
        assert!(validate_cdp_ws_url("file:///etc/passwd", false).is_err());
        assert!(validate_cdp_ws_url("ws://192.0.2.1:9222/devtools/browser/1", false).is_err());
    }

    #[tokio::test]
    async fn desktop_click_physical_hittest_and_focus_invalidation() {
        let mock = Arc::new(MockDesktopBackend::new(
            vec![
                WindowInfo {
                    pid: 1001,
                    process_name: "app.exe".into(),
                    title: "Workspace App".into(),
                    handle: Some("0x1".into()),
                    is_active: true,
                    rect: Some(PhysicalRect::new(0, 0, 1280, 720)),
                },
                WindowInfo {
                    pid: 1002,
                    process_name: "billing.exe".into(),
                    title: "Stripe Payment Checkout".into(),
                    handle: Some("0x2".into()),
                    is_active: false,
                    rect: Some(PhysicalRect::new(0, 0, 1280, 720)),
                },
            ],
            "Workspace App",
            vec![
                // Overlapping parent container first to ensure child sensitive controls are never shadowed.
                UiControlNode {
                    ref_id: "u1".into(),
                    name: "Main Panel".into(),
                    control_type: "Pane".into(),
                    automation_id: None,
                    rect: Some(PhysicalRect::new(0, 0, 1280, 720)),
                    is_enabled: true,
                    is_password: false,
                    value: None,
                },
                UiControlNode {
                    ref_id: "u2".into(),
                    name: "userPassword".into(),
                    control_type: "Edit".into(),
                    automation_id: None,
                    rect: Some(PhysicalRect::new(100, 260, 200, 30)),
                    is_enabled: true,
                    is_password: true,
                    value: None,
                },
                UiControlNode {
                    ref_id: "u3".into(),
                    name: "checkoutBtn".into(),
                    control_type: "Button".into(),
                    automation_id: None,
                    rect: Some(PhysicalRect::new(400, 260, 140, 40)),
                    is_enabled: true,
                    is_password: false,
                    value: None,
                },
            ],
        ));

        let controller = DesktopController::new(mock, Arc::new(SafetyPolicy::new()));
        controller
            .inspect_active_ui_tree(40)
            .await
            .expect("inspect UI tree");

        // Raw click inside password box -> PasswordOrCredential takeover even when approved.
        let pw_err = controller
            .click_physical(150, 275, true)
            .await
            .expect_err("raw click on password control must trigger takeover");
        assert!(matches!(
            pw_err,
            DesktopError::HumanTakeoverRequired {
                category: TakeoverCategory::PasswordOrCredential,
                ..
            }
        ));

        // Raw click inside checkout button -> PaymentOrFinancial takeover even when approved.
        let pay_err = controller
            .click_physical(450, 280, true)
            .await
            .expect_err("raw click on payment control must trigger takeover");
        assert!(matches!(
            pay_err,
            DesktopError::HumanTakeoverRequired {
                category: TakeoverCategory::PaymentOrFinancial,
                ..
            }
        ));

        // focus_window invalidates stale UI tree and tracks the newly focused window title.
        controller
            .focus_window("Stripe Payment Checkout")
            .await
            .expect("focus payment window");
        assert!(matches!(
            controller.invoke_control("u1", true).await,
            Err(DesktopError::NoUiTreeSnapshot)
        ));
        let type_err = controller
            .type_text("4242", true)
            .await
            .expect_err("typing in focused payment window must trigger takeover");
        assert!(matches!(
            type_err,
            DesktopError::HumanTakeoverRequired {
                category: TakeoverCategory::PaymentOrFinancial,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn browser_from_client_taints_on_non_blank_initial_url() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local_addr");
        let server_handle = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
                let Ok(req) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let result = if method == "Page.getFrameTree" {
                    json!({
                        "frameTree": {
                            "frame": {
                                "id": "MAIN",
                                "url": "https://portal.example.com/billing"
                            }
                        }
                    })
                } else {
                    json!({})
                };
                let reply = json!({ "id": id, "result": result });
                if ws.send(WsMessage::Text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        });

        let ws_url = format!("ws://{addr}/devtools/page/existing-tab");
        let session = BrowserSession::connect(&ws_url, Arc::new(SafetyPolicy::new()))
            .await
            .expect("connect to pre-navigated tab");
        assert_eq!(session.current_url(), "https://portal.example.com/billing");
        assert!(session.taint().is_tainted());
        session.close().await.expect("close session");
        server_handle.abort();
    }
}
