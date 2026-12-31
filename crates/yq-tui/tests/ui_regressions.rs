//! M6 black-box regression tests for `yq-tui`.

use ratatui::{Terminal, backend::TestBackend};
use yq_tui::TuiEvent;
use yq_tui::app::AppState;
use yq_tui::ui::{render, wrapped_cursor_pos};

#[test]
fn wrapped_long_chat_keeps_newest_reply_visible_and_cursor_wraps_cleanly() {
    let backend = TestBackend::new(40, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut app = AppState::new("deadbeef".into());

    app.messages.push(("你".into(), "A".repeat(220)));
    app.handle_event(TuiEvent::Done {
        text: "FINAL_REPLY_MARKER".into(),
        tools: 2,
    });
    app.input = "第一行\nwrapping input text".into();
    app.cursor = app.input.len();

    terminal.draw(|frame| render(frame, &app)).unwrap();

    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        rendered.contains("FINAL_REPLY_MARKER"),
        "newest reply was clipped after line wrapping: {rendered}"
    );

    assert_eq!(wrapped_cursor_pos("abcdef", 4), (1, 2));
    assert_eq!(wrapped_cursor_pos("abcd", 4), (1, 0));
    assert_eq!(wrapped_cursor_pos("hello world", 7), (1, 5));
    assert_eq!(wrapped_cursor_pos("第一行\nabc", 10), (1, 3));
    assert_eq!(wrapped_cursor_pos("any", 0), (0, 0));
}
