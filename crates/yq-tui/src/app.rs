// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use crate::TuiEvent;

pub const DEFAULT_ASSISTANT_NAME: &str = "云栖";

/// 收件箱通知在对话里的署名 —— 与「你」「云栖」区分开。
pub const NOTICE_ROLE: &str = "通知";
pub struct AppState {
    pub assistant_name: String,
    pub messages: Vec<(String, String)>,
    pub input: String,
    pub cursor: usize,
    pub streaming: bool,
    pub stream_buffer: String,
    pub tool_status: Vec<String>,
    pub cache_prefix_sha256: String,
    pub scroll: u16,
    pub notice: Option<String>,
    pub should_quit: bool,
}

impl AppState {
    pub fn new(cache_prefix_sha256: String) -> Self {
        Self::with_assistant_name(cache_prefix_sha256, DEFAULT_ASSISTANT_NAME)
    }

    pub fn with_assistant_name(
        cache_prefix_sha256: String,
        assistant_name: impl Into<String>,
    ) -> Self {
        let name = assistant_name.into();
        let assistant_name = if name.trim().is_empty() {
            DEFAULT_ASSISTANT_NAME.to_string()
        } else {
            name.trim().to_string()
        };
        Self {
            assistant_name,
            messages: Vec::new(),
            input: String::new(),
            cursor: 0,
            streaming: false,
            stream_buffer: String::new(),
            tool_status: vec!["就绪".into()],
            cache_prefix_sha256,
            scroll: 0,
            notice: None,
            should_quit: false,
        }
    }
    pub fn begin_response(&mut self) {
        self.streaming = true;
        self.stream_buffer.clear();
        self.tool_status.clear();
        self.notice = None;
    }
    pub fn handle_event(&mut self, event: TuiEvent) {
        match event {
            TuiEvent::Delta(text) => self.stream_buffer.push_str(&text),
            TuiEvent::Progress(text) => self.tool_status.push(text),
            TuiEvent::Done { text, tools } => {
                if !text.is_empty() {
                    self.messages.push((self.assistant_name.clone(), text));
                }
                self.streaming = false;
                self.stream_buffer.clear();
                self.tool_status.push(format!("完成 · {tools} 次工具调用"));
            }
            TuiEvent::Error(error) => {
                self.streaming = false;
                self.stream_buffer.clear();
                self.notice = Some(error);
            }
            // 收件箱通知直接落进对话：用户不必再跑 `yq notices` 才看得到它想说的话。
            TuiEvent::Notice(text) => {
                if !text.trim().is_empty() {
                    self.messages.push((NOTICE_ROLE.into(), text));
                }
            }
        }
    }
    pub fn short_prefix_hash(&self) -> String {
        self.cache_prefix_sha256.chars().take(8).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_answer_is_committed_once_and_tool_count_is_shown() {
        let mut app = AppState::new("1234567890".into());
        app.begin_response();
        app.handle_event(TuiEvent::Delta("hello ".into()));
        app.handle_event(TuiEvent::Delta("world".into()));
        app.handle_event(TuiEvent::Progress("read src/main.rs".into()));
        app.handle_event(TuiEvent::Done {
            text: "hello world".into(),
            tools: 1,
        });
        assert!(!app.streaming);
        assert_eq!(app.messages, vec![("云栖".into(), "hello world".into())]);
        assert_eq!(app.tool_status.last().unwrap(), "完成 · 1 次工具调用");
        assert!(app.stream_buffer.is_empty());
    }

    #[test]
    fn inbox_notice_lands_in_transcript_without_touching_stream_state() {
        let mut app = AppState::new(String::new());
        app.begin_response();
        app.handle_event(TuiEvent::Notice("- [提醒] 喝水".into()));
        app.handle_event(TuiEvent::Notice("   ".into()));
        assert!(app.streaming, "通知不该打断正在进行的回答");
        assert_eq!(
            app.messages,
            vec![(NOTICE_ROLE.to_string(), "- [提醒] 喝水".to_string())],
            "空白通知不入对话，非空通知原样保留"
        );
        assert!(app.notice.is_none(), "通知不是错误，不占用错误脚注");
    }

    #[test]
    fn errors_clear_streaming_state_without_committing_partial_output() {
        let mut app = AppState::new(String::new());
        app.begin_response();
        app.handle_event(TuiEvent::Delta("partial".into()));
        app.handle_event(TuiEvent::Error("network down".into()));
        assert!(!app.streaming);
        assert!(app.messages.is_empty());
        assert_eq!(app.notice.as_deref(), Some("network down"));
    }

    #[test]
    fn b20_custom_assistant_name_replaces_hardcoded_label() {
        let mut app = AppState::with_assistant_name("abcd1234".into(), "阿栖");
        app.handle_event(TuiEvent::Done {
            text: "hi".into(),
            tools: 0,
        });
        assert_eq!(app.messages, vec![("阿栖".into(), "hi".into())]);
    }
}
