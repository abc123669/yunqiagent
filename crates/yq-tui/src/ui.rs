use crate::app::AppState;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

fn is_wrap_whitespace(symbol: &str) -> bool {
    const NBSP: &str = "\u{00a0}";
    const ZWSP: &str = "\u{200b}";
    symbol == ZWSP || (symbol.chars().all(char::is_whitespace) && symbol != NBSP)
}

/// Exact width-only mirror of `ratatui::widgets::reflow::WordWrapper::process_input`
/// with `Wrap { trim: false }`, returning the display width of each wrapped visual row.
fn reflow_line_widths(line: &Line<'_>, max_line_width: u16) -> Vec<u16> {
    if max_line_width == 0 {
        return Vec::new();
    }
    let mut wrapped_widths: Vec<u16> = Vec::new();
    let mut line_width: u16 = 0;
    let mut line_empty = true;
    let mut word_width: u16 = 0;
    let mut word_empty = true;
    let mut pending_whitespace: std::collections::VecDeque<u16> = std::collections::VecDeque::new();
    let mut whitespace_width: u16 = 0;
    let mut non_whitespace_previous = false;

    for grapheme in line
        .iter()
        .flat_map(|span| span.styled_graphemes(Style::default()))
    {
        let symbol_width = grapheme.symbol.width() as u16;
        if symbol_width > max_line_width {
            continue;
        }
        let is_whitespace = is_wrap_whitespace(grapheme.symbol);

        let word_found = non_whitespace_previous && is_whitespace;
        let untrimmed_overflow =
            line_empty && word_width + whitespace_width + symbol_width > max_line_width;

        if word_found || untrimmed_overflow {
            if !pending_whitespace.is_empty() {
                line_width += whitespace_width;
                line_empty = false;
                pending_whitespace.clear();
                whitespace_width = 0;
            }
            if !word_empty {
                line_width += word_width;
                line_empty = false;
                word_width = 0;
                word_empty = true;
            }
        }

        let line_full = line_width >= max_line_width;
        let pending_word_overflow =
            symbol_width > 0 && line_width + whitespace_width + word_width >= max_line_width;

        if line_full || pending_word_overflow {
            let mut remaining_width = max_line_width.saturating_sub(line_width);
            wrapped_widths.push(line_width);
            line_width = 0;
            line_empty = true;

            while let Some(&w) = pending_whitespace.front() {
                if w > remaining_width {
                    break;
                }
                whitespace_width -= w;
                remaining_width -= w;
                pending_whitespace.pop_front();
            }

            if is_whitespace && pending_whitespace.is_empty() {
                continue;
            }
        }

        if is_whitespace {
            whitespace_width += symbol_width;
            pending_whitespace.push_back(symbol_width);
        } else {
            word_width += symbol_width;
            word_empty = false;
        }
        non_whitespace_previous = !is_whitespace;
    }

    if line_empty && word_empty && !pending_whitespace.is_empty() {
        wrapped_widths.push(0);
    }
    if !pending_whitespace.is_empty() {
        line_width += whitespace_width;
        line_empty = false;
    }
    if !word_empty {
        line_width += word_width;
        line_empty = false;
    }
    if !line_empty {
        wrapped_widths.push(line_width);
    }
    if wrapped_widths.is_empty() {
        wrapped_widths.push(0);
    }
    wrapped_widths
}

fn wrapped_rows_for_line(line: &Line<'_>, width: u16) -> usize {
    reflow_line_widths(line, width).len()
}

/// 计算 `text` 在给定内部宽度 `width` 下自动换行后的光标位置 `(row, col)`。
/// 与 `ratatui::widgets::Wrap { trim: false }` 对齐：按空白分词换行并消费换行边界空白，
/// 超宽词按字符折行，遇到显式 `\n` 换行。
pub fn wrapped_cursor_pos(text: &str, width: u16) -> (u16, u16) {
    if width == 0 {
        return (0, 0);
    }
    let mut total_rows: usize = 0;
    let mut last_col: u16 = 0;

    for logical_line in text.split('\n') {
        let line = Line::raw(logical_line);
        let widths = reflow_line_widths(&line, width);
        total_rows += widths.len();
        last_col = widths.last().copied().unwrap_or(0);
    }

    let mut row = total_rows.saturating_sub(1);
    let mut col = last_col;
    if col >= width {
        row += 1;
        col = 0;
    }
    (row.min(u16::MAX as usize) as u16, col)
}

pub fn render(frame: &mut Frame, app: &AppState) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(4),
            Constraint::Length(5),
            Constraint::Length(1),
        ])
        .split(frame.area());
    let main = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(72), Constraint::Percentage(28)])
        .split(areas[0]);

    let mut lines = Vec::new();
    for (role, content) in &app.messages {
        lines.push(Line::from(Span::styled(
            format!("{role}  "),
            Style::default()
                .fg(if role == "你" {
                    Color::Cyan
                } else {
                    Color::Green
                })
                .add_modifier(Modifier::BOLD),
        )));
        lines.extend(content.lines().map(Line::from));
        lines.push(Line::raw(""));
    }
    if app.streaming {
        lines.push(Line::from(Span::styled(
            "云栖  ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )));
        lines.extend(app.stream_buffer.lines().map(Line::from));
        lines.push(Line::from(Span::styled(
            "▌",
            Style::default().fg(Color::Green),
        )));
    }
    if lines.is_empty() {
        lines = vec![Line::from(Span::styled(
            "描述你要完成的任务。云栖可以读取、编辑文件并运行命令。",
            Style::default().fg(Color::DarkGray),
        ))];
    }
    let inner_width = main[0].width.saturating_sub(2);
    let visible_height = main[0].height.saturating_sub(2) as usize;
    let total_visual_lines: usize = if inner_width == 0 || visible_height == 0 {
        0
    } else {
        lines
            .iter()
            .map(|line| wrapped_rows_for_line(line, inner_width))
            .sum()
    };
    let max_scroll = total_visual_lines.saturating_sub(visible_height);
    let scroll = (app.scroll as usize).min(max_scroll);
    let scroll_y = max_scroll.saturating_sub(scroll).min(u16::MAX as usize) as u16;
    let chat = Paragraph::new(Text::from(lines))
        .block(Block::default().borders(Borders::ALL).title(" YunqiAgent "))
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0));
    frame.render_widget(chat, main[0]);

    let status: Vec<Line> = app
        .tool_status
        .iter()
        .rev()
        .take(main[1].height.saturating_sub(2) as usize)
        .rev()
        .map(|s| Line::raw(s.as_str()))
        .collect();
    frame.render_widget(
        Paragraph::new(status)
            .block(Block::default().borders(Borders::ALL).title(" 活动 "))
            .wrap(Wrap { trim: true }),
        main[1],
    );

    let placeholder = if app.input.is_empty() {
        "输入任务…（Alt+Enter 换行，Enter 发送）"
    } else {
        ""
    };
    let mut input = app.input.clone();
    if app.streaming {
        input = "Agent 正在工作…  Esc / Ctrl+C 中断".into();
    } else if !placeholder.is_empty() {
        input = placeholder.into();
    }
    let input_inner_width = areas[1].width.saturating_sub(2);
    let input_inner_height = areas[1].height.saturating_sub(2);
    let (cursor_row, cursor_col) = if !app.streaming && input_inner_width > 0 {
        let cursor_slice = &app.input[..app.cursor.min(app.input.len())];
        wrapped_cursor_pos(cursor_slice, input_inner_width)
    } else {
        (0, 0)
    };
    let input_scroll_y = if !app.streaming && !app.input.is_empty() && input_inner_height > 0 {
        cursor_row.saturating_sub(input_inner_height.saturating_sub(1))
    } else {
        0
    };
    frame.render_widget(
        Paragraph::new(input)
            .block(Block::default().borders(Borders::ALL).title(" 输入 "))
            .wrap(Wrap { trim: false })
            .scroll((input_scroll_y, 0)),
        areas[1],
    );

    let footer = if let Some(note) = &app.notice {
        format!(" {note} · /help 查看快捷键")
    } else {
        format!(
            " {}  ·  /help 快捷键  ·  {}",
            if app.streaming { "运行中" } else { "就绪" },
            app.short_prefix_hash()
        )
    };
    frame.render_widget(
        Paragraph::new(footer).style(Style::default().fg(Color::DarkGray)),
        areas[2],
    );
    if !app.streaming && input_inner_width > 0 && input_inner_height > 0 {
        let vis_row = cursor_row.saturating_sub(input_scroll_y);
        let x = areas[1].x + 1 + cursor_col.min(input_inner_width.saturating_sub(1));
        let y = areas[1].y + 1 + vis_row.min(input_inner_height.saturating_sub(1));
        frame.set_cursor_position((x, y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn renders_empty_and_busy_states_on_small_terminal() {
        let backend = TestBackend::new(60, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = AppState::new("deadbeef".into());
        terminal.draw(|frame| render(frame, &app)).unwrap();
        app.begin_response();
        app.stream_buffer = "正在执行任务".into();
        app.tool_status.push("read src/main.rs".into());
        terminal.draw(|frame| render(frame, &app)).unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "正")
        );
    }

    #[test]
    fn wrapped_chat_keeps_newest_reply_visible_and_cursor_wraps_with_width() {
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = AppState::new("deadbeef".into());
        // 第一条很长的消息会产生多行自动折行；最新一条消息必须仍可见。
        app.messages.push(("你".into(), "A".repeat(200)));
        app.messages
            .push(("云栖".into(), "FINAL_REPLY_MARKER".into()));
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            rendered.contains("FINAL_REPLY_MARKER"),
            "长消息折行后最新回复不能被裁掉: {rendered}"
        );

        assert_eq!(wrapped_cursor_pos("abcdef", 4), (1, 2));
        assert_eq!(wrapped_cursor_pos("abcd", 4), (1, 0));
        assert_eq!(wrapped_cursor_pos("hello world", 7), (1, 5));
        assert_eq!(wrapped_cursor_pos("hello w", 5), (1, 1));
        assert_eq!(wrapped_cursor_pos("hello ", 5), (1, 0));
        assert_eq!(wrapped_cursor_pos("第一行\nabc", 10), (1, 3));
        assert_eq!(
            wrapped_rows_for_line(&Line::raw("aaaaaaaaaaaa bbbbbbbbbbbb"), 12),
            2
        );
    }

    #[test]
    fn wrapped_chat_scroll_matches_word_wrapper_without_blank_overshoot() {
        // Reproduces C3 #1: inner_width = 12 (chat pane width 20 -> 72% is 14 -> inner 12)
        // With spaces at wrap boundaries, scroll_y must not overshoot and leave the pane blank.
        let backend = TestBackend::new(20, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = AppState::new("deadbeef".into());
        app.messages.push((
            "云栖".into(),
            "aaaaaaaaaaaa bbbbbbbbbbbb\ncccccccccccc dddddddddddd\nMARKER_AT_END".into(),
        ));
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let chat_text: String = (1..5)
            .flat_map(|y| (1..13).map(move |x| buf[(x, y)].symbol()))
            .collect();
        assert!(
            chat_text.contains("MARKER_AT_END"),
            "WordWrapper 换行后不得因行数高估导致 scroll_y 过冲白屏: {chat_text}"
        );
    }

    #[test]
    fn wrapped_cursor_matches_ratatui_wrap_for_hello_w_at_width_5() {
        // input box width 7 -> inner width 5; height 5 -> inner height 3
        let backend = TestBackend::new(7, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = AppState::new("deadbeef".into());
        app.input = "hello world".into();
        app.cursor = "hello w".len();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let pos = terminal.get_cursor_position().unwrap();
        let area = frame_input_area(terminal.size().unwrap());
        assert_eq!((pos.x - (area.x + 1), pos.y - (area.y + 1)), (1, 1));
    }

    fn frame_input_area(size: ratatui::layout::Size) -> ratatui::layout::Rect {
        let rect = ratatui::layout::Rect::new(0, 0, size.width, size.height);
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(4),
                Constraint::Length(5),
                Constraint::Length(1),
            ])
            .split(rect)[1]
    }
}
