//! A narrow terminal stays conversational. Larger terminals keep a private
//! two-line activity summary; actual subjects are revealed only on F2.
use crate::app::AppState;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const SKY: Color = Color::Rgb(129, 200, 240);
const MINT: Color = Color::Rgb(132, 219, 196);
const WARM: Color = Color::Rgb(248, 199, 132);
const SOFT: Color = Color::Rgb(154, 166, 185);
const EDGE: Color = Color::Rgb(79, 96, 117);

fn panel(title: impl Into<String>, accent: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(EDGE))
        .title(Span::styled(
            format!(" {} ", title.into()),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ))
}

/// Scroll after wrapping, not before. CJK, combining marks, emoji and the
/// cursor use the same cell widths. Grapheme boundaries never split UTF-8.
fn wrap(text: &str, width: usize) -> Vec<&str> {
    let width = width.max(1);
    let mut out = vec![];
    for raw in text.split('\n') {
        let (mut start, mut used) = (0, 0);
        for (i, grapheme) in raw.grapheme_indices(true) {
            let w = grapheme.width();
            if used > 0 && used + w > width {
                out.push(&raw[start..i]);
                start = i;
                used = 0;
            }
            used += w;
        }
        out.push(&raw[start..]);
    }
    out
}

fn journal(frame: &mut Frame, area: Rect, app: &AppState) {
    let names = ["同行手帐", "新情况", "作品架", "操作卡"];
    let n = app.page;
    let mut title = String::from("同行");
    for (i, label) in names.iter().enumerate() {
        if n == i {
            title.push_str(&format!("  ◇ {label}"));
        } else {
            title.push_str(&format!("   {label}"));
        }
    }
    let body = if n == 3 {
        "F2  返回对话，保留未发送的输入\n← →  切换页面 · ↑ ↓  滚动\n\n/我们  核对近况    /习惯  我采用了哪些偏好\n/同行  管理长期旅程    /接着  读取接力点\n/回忆 话题  查证原话    /为什么 编号  查看跟进依据\n\n/同行 开始 星野笔记｜学会记录夜空\n/同行 下一步 1 画出第一张星图\n/同行 接力 1\n/跟进 稍后 1 24\n\n数字仅为示例。没有动作会因打开此页而执行。"
    } else if let Some(d) = &app.desk {
        d.pages[n].as_str()
    } else {
        "暂无手帐数据。检查连接、个人时间线开关与数据库迁移。"
    };
    let lines = wrap(body, area.width.saturating_sub(2) as usize);
    let max = lines
        .len()
        .saturating_sub(area.height.saturating_sub(2) as usize);
    let rows = lines.into_iter().skip(max.min(app.page_scroll)).map(|s| {
        let colour = if s.starts_with('/') {
            SKY
        } else if s.starts_with('#') {
            WARM
        } else {
            Color::Reset
        };
        Line::styled(s, Style::default().fg(colour))
    });
    frame.render_widget(
        Paragraph::new(Text::from_iter(rows)).block(panel(title, MINT)),
        area,
    );
}

fn conversation(frame: &mut Frame, area: Rect, app: &AppState) {
    let width = area.width.saturating_sub(2) as usize;
    let mut lines = Vec::new();
    for (role, content) in &app.messages {
        let color = match role.as_str() {
            "你" => SKY,
            "通知" => WARM,
            _ => MINT,
        };
        lines.push(Line::styled(
            format!("{role}  "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        lines.extend(wrap(content, width).into_iter().map(Line::raw));
        lines.push(Line::raw(""));
    }
    if app.streaming {
        lines.push(Line::styled(
            format!("{}  ", app.partner()),
            Style::default().fg(MINT),
        ));
        lines.extend(wrap(&app.stream_buffer, width).into_iter().map(Line::raw));
        lines.push(Line::styled("▌", Style::default().fg(MINT)));
    }
    if lines.is_empty() {
        let alias = app.partner();
        lines.push(Line::styled(
            format!("  {alias}  ·  今天从哪里继续？"),
            Style::default().fg(MINT),
        ));
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "  F2   摊开同行手帐",
            Style::default().fg(SKY),
        ));
        lines.push(Line::styled(
            "  /我们   看当前进度",
            Style::default().fg(SOFT),
        ));
        lines.push(Line::styled(
            "  /回忆   按话题查原话",
            Style::default().fg(SOFT),
        ));
        lines.push(Line::styled(
            "  /同行   开始一段旅程",
            Style::default().fg(SOFT),
        ));
    }
    let height = area.height.saturating_sub(2) as usize;
    let offset = (app.scroll as usize).min(lines.len().saturating_sub(height));
    let end = lines.len().saturating_sub(offset);
    let start = end.saturating_sub(height);
    let text = Text::from_iter(lines.into_iter().skip(start).take(end - start));
    frame.render_widget(
        Paragraph::new(text).block(panel("YunqiAgent  ·  对话", SKY)),
        area,
    );
}

fn sidebar(frame: &mut Frame, area: Rect, app: &AppState) {
    let split = Layout::vertical([Constraint::Length(7), Constraint::Min(3)]).split(area);
    let lines = if let Some(d) = &app.desk {
        vec![
            Line::styled(
                format!("  有记录的 {} 天", d.days),
                Style::default().fg(MINT),
            ),
            Line::raw(format!("  同行    {:>3} 项", d.journeys)),
            Line::raw(format!("  待核对  {:>3} 条", d.reviews)),
            Line::raw(format!("  草稿    {:>3} 份", d.drafts)),
            Line::styled("  F2   查看详情", Style::default().fg(SOFT)),
        ]
    } else {
        vec![Line::styled("  暂无手帐数据", Style::default().fg(SOFT))]
    };
    frame.render_widget(
        Paragraph::new(lines).block(panel("同行  /  速览", MINT)),
        split[0],
    );
    let lines: Vec<Line> = app
        .tool_status
        .iter()
        .rev()
        .take(usize::from(split[1].height.saturating_sub(2)))
        .rev()
        .map(|s| Line::raw(s.as_str()))
        .collect();
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel("活动", WARM))
            .wrap(Wrap { trim: true }),
        split[1],
    );
}

fn editor(frame: &mut Frame, area: Rect, app: &AppState) {
    let width = usize::from(area.width.saturating_sub(2)).max(1);
    let height = usize::from(area.height.saturating_sub(2)).max(1);
    let (body, hint) = if app.streaming {
        ("正在回应…  Esc / Ctrl+C 中断", true)
    } else if app.input.is_empty() {
        ("写点什么…  Enter 发送  ·  Alt+Enter 换行", true)
    } else {
        (app.input.as_str(), false)
    };
    let rows = wrap(body, width);
    let (mut y, mut x) = (0usize, 0usize);
    if !hint {
        let mut offset = 0;
        for (i, row) in rows.iter().enumerate() {
            let end = offset + row.len();
            if app.cursor < end
                || app.cursor == end && (i + 1 == rows.len() || app.input[end..].starts_with('\n'))
            {
                y = i;
                x = app.input[offset..app.cursor].width();
                if x == width {
                    y += 1;
                    x = 0;
                }
                break;
            }
            offset = end + usize::from(app.input[end..].starts_with('\n'));
        }
    }
    let skip = (y + 1).saturating_sub(height);
    let text = Text::from_iter(rows.into_iter().skip(skip).map(Line::raw));
    let style = if hint {
        Style::default().fg(SOFT)
    } else {
        Style::default()
    };
    frame.render_widget(
        Paragraph::new(text).block(panel("输入", SKY)).style(style),
        area,
    );
    if !app.streaming && area.height >= 3 && area.width >= 4 {
        frame.set_cursor_position((
            area.x + 1 + x.min(width - 1) as u16,
            area.y + 1 + (y - skip) as u16,
        ));
    }
}

pub fn render(frame: &mut Frame, app: &AppState) {
    let area = frame.area();
    let regions = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(if app.reading {
                0
            } else if area.height < 15 {
                3
            } else {
                5
            }),
            Constraint::Length(1),
        ])
        .split(area);
    if app.reading {
        journal(frame, regions[0], app);
    } else {
        if area.width >= 88 && area.height >= 18 {
            let panes =
                Layout::horizontal([Constraint::Min(52), Constraint::Length(28)]).split(regions[0]);
            conversation(frame, panes[0], app);
            sidebar(frame, panes[1], app);
        } else {
            conversation(frame, regions[0], app);
        }
        editor(frame, regions[1], app);
    }
    let footer = if app.reading {
        "  ← →  切页   ↑ ↓  滚动   F2 / Esc  返回".to_string()
    } else if let Some(note) = &app.notice {
        format!(" {note}")
    } else {
        format!(
            " {}  ·  F2 同行手帐  ·  /help  ·  {}",
            if app.streaming { "回应中" } else { "就绪" },
            app.short_prefix_hash()
        )
    };
    frame.render_widget(
        Paragraph::new(footer).style(Style::default().fg(SOFT)),
        regions[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn wraps_whole_graphemes_and_keeps_last_line_in_view() {
        assert_eq!(wrap("北窗abc\n家", 4), vec!["北窗", "abc", "家"]);
        assert_eq!(wrap("e\u{301}山", 2), vec!["e\u{301}", "山"]);
        let mut t = Terminal::new(TestBackend::new(42, 13)).unwrap();
        let mut app = AppState::new("marker".to_string());
        app.messages
            .push(("你".into(), format!("{}尾", "长".repeat(350))));
        t.draw(|f| render(f, &app)).unwrap();
        assert!(
            t.backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "尾")
        );
    }

    #[test]
    fn private_subjects_are_off_the_default_surface() {
        let mut app = AppState::new("marker".to_string());
        app.handle_event(crate::TuiEvent::Desk(Some(crate::Desk {
            partner: Some("南风".into()),
            days: 15,
            journeys: 2,
            reviews: 1,
            drafts: 0,
            pages: ["隐私内容".into(), "复核".into(), "作品".into()],
        })));
        for (w, h) in [(4, 3), (40, 11), (60, 16), (114, 32)] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            for reading in [false, true] {
                app.reading = reading;
                t.draw(|f| render(f, &app)).unwrap();
                if w >= 40 {
                    assert_eq!(
                        t.backend()
                            .buffer()
                            .content()
                            .iter()
                            .any(|cell| cell.symbol() == "隐"),
                        reading
                    );
                }
            }
        }
    }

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
