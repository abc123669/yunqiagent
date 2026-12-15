// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use crate::TuiEvent;

pub struct AppState {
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
        Self {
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
                    self.messages.push(("云栖".into(), text));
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
    fn errors_clear_streaming_state_without_committing_partial_output() {
        let mut app = AppState::new(String::new());
        app.begin_response();
        app.handle_event(TuiEvent::Delta("partial".into()));
        app.handle_event(TuiEvent::Error("network down".into()));
        assert!(!app.streaming);
        assert!(app.messages.is_empty());
        assert_eq!(app.notice.as_deref(), Some("network down"));
    }
}
