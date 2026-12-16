// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use crate::app::AppState;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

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
            format!("{}  ", app.assistant_name),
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
            format!(
                "描述你要完成的任务。{}可以读取、编辑文件并运行命令。",
                app.assistant_name
            ),
            Style::default().fg(Color::DarkGray),
        ))];
    }
    let visible_height = main[0].height.saturating_sub(2) as usize;
    let max_scroll = lines.len().saturating_sub(visible_height);
    let scroll = (app.scroll as usize).min(max_scroll);
    let end = lines.len().saturating_sub(scroll);
    let start = end.saturating_sub(visible_height);
    let visible_lines = lines
        .into_iter()
        .skip(start)
        .take(end.saturating_sub(start));
    let chat = Paragraph::new(Text::from_iter(visible_lines))
        .block(Block::default().borders(Borders::ALL).title(" YunqiAgent "))
        .wrap(Wrap { trim: false });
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
    frame.render_widget(
        Paragraph::new(input)
            .block(Block::default().borders(Borders::ALL).title(" 输入 "))
            .wrap(Wrap { trim: false }),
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
    if !app.streaming && areas[1].width > 3 {
        let cursor_slice = &app.input[..app.cursor.min(app.input.len())];
        let column = cursor_slice.rsplit('\n').next().unwrap_or("").width() as u16;
        let row = cursor_slice.matches('\n').count() as u16;
        let x = areas[1].x + 1 + column.min(areas[1].width.saturating_sub(3));
        frame.set_cursor_position((
            x,
            areas[1].y + 1 + row.min(areas[1].height.saturating_sub(2)),
        ));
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
}
