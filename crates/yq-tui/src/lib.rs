//! Full-screen terminal client for YunqiAgent.
//!
//! The TUI owns terminal input and rendering. The host application owns the
//! agent loop and communicates through bounded channels.

pub mod app;
pub mod ui;

use std::{io, time::Duration};

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use tokio::sync::mpsc;

use app::AppState;

#[derive(Debug, Clone)]
pub enum TuiCommand {
    Submit(String),
    Cancel,
    Exit,
}

#[derive(Debug, Clone)]
pub struct Desk {
    pub days: i64,
    pub journeys: usize,
    pub reviews: usize,
    pub drafts: usize,
    pub partner: Option<String>,
    pub pages: [String; 3],
}

#[derive(Debug, Clone)]
pub enum TuiEvent {
    Desk(Option<Desk>),
    Delta(String),
    Progress(String),
    Done {
        text: String,
        tools: usize,
    },
    Error(String),
    /// 收件箱里的新通知（Life 循环 / 定时提醒落盘的消息），由宿主的轮询任务投递。
    Notice(String),
}

pub async fn run_tui(
    cache_prefix_sha256: String,
    commands: mpsc::Sender<TuiCommand>,
    events: mpsc::UnboundedReceiver<TuiEvent>,
) -> Result<()> {
    run_tui_until(
        cache_prefix_sha256,
        commands,
        events,
        std::future::pending(),
    )
    .await
}

/// Stop *inside* the terminal lifetime. Dropping the entire UI future on
/// a fatal backend error would skip raw-mode and alternate-screen cleanup.
pub async fn run_tui_until(
    cache_prefix_sha256: String,
    commands: mpsc::Sender<TuiCommand>,
    mut events: mpsc::UnboundedReceiver<TuiEvent>,
    fatal: impl Future<Output = anyhow::Error>,
) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
        let _ = disable_raw_mode();
        return Err(err.into());
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let result = tokio::select! {
        biased;
        error = fatal => Err(error),
        result = run_loop(&mut terminal, cache_prefix_sha256, commands, &mut events) => result,
    };
    let restore = restore_terminal(&mut terminal);
    result.and(restore)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;
    Ok(())
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    cache_prefix_sha256: String,
    commands: mpsc::Sender<TuiCommand>,
    events: &mut mpsc::UnboundedReceiver<TuiEvent>,
) -> Result<()> {
    let mut app = AppState::new(cache_prefix_sha256);
    loop {
        // event::poll is synchronous, so idle frames otherwise starve fatal.
        tokio::task::yield_now().await;
        terminal.draw(|f| ui::render(f, &app))?;
        if app.should_quit {
            break;
        }

        while let Ok(event) = events.try_recv() {
            app.handle_event(event);
        }

        if event::poll(Duration::from_millis(25))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    handle_key(&mut app, key, &commands).await
                }
                Event::Paste(text) if !app.reading && !app.streaming => {
                    app.input.insert_str(app.cursor, &text);
                    app.cursor += text.len();
                }
                _ => {}
            }
        }
    }
    let _ = commands.send(TuiCommand::Exit).await;
    Ok(())
}

async fn handle_key(
    app: &mut AppState,
    key: crossterm::event::KeyEvent,
    commands: &mpsc::Sender<TuiCommand>,
) {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('c') if app.streaming => {
                let _ = commands.send(TuiCommand::Cancel).await;
            }
            KeyCode::Char('c') | KeyCode::Char('q') => app.should_quit = true,
            KeyCode::Char('u') => {
                app.input.clear();
                app.cursor = 0;
            }
            KeyCode::Char('d') if app.input.is_empty() => app.should_quit = true,
            KeyCode::Char('a') => app.cursor = 0,
            KeyCode::Char('e') => app.cursor = app.input.len(),
            KeyCode::Char('l') => app.scroll = 0,
            _ => {}
        }
        return;
    }
    if key.code == KeyCode::F(2) {
        app.reading = !app.reading;
        app.page_scroll = 0;
        return;
    }
    if app.reading {
        match key.code {
            KeyCode::Esc => app.reading = false,
            KeyCode::Right | KeyCode::Tab => {
                app.page = (app.page + 1) % 4;
                app.page_scroll = 0;
            }
            KeyCode::Left | KeyCode::BackTab => {
                app.page = (app.page + 3) % 4;
                app.page_scroll = 0;
            }
            KeyCode::Up => app.page_scroll = app.page_scroll.saturating_sub(2),
            KeyCode::Down => app.page_scroll = app.page_scroll.saturating_add(2),
            KeyCode::Home => app.page_scroll = 0,
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Esc if app.streaming => {
            let _ = commands.send(TuiCommand::Cancel).await;
        }
        KeyCode::Esc => app.should_quit = true,
        KeyCode::Enter
            if key.modifiers.contains(KeyModifiers::ALT)
                || key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            app.input.insert(app.cursor, '\n');
            app.cursor += 1;
        }
        KeyCode::Enter => {
            let input = app.input.trim().to_string();
            if input.is_empty() || app.streaming {
                return;
            }
            if input == "/help" {
                app.input.clear();
                app.cursor = 0;
                app.notice =
                    Some("F2 同行手帐 · /我们 /同行 /回忆 · /clear 清屏 · /quit 退出".into());
                return;
            }
            if input == "/clear" {
                app.messages.clear();
                app.notice = Some("当前显示已清空".into());
                app.input.clear();
                app.cursor = 0;
                return;
            }
            if input == "/quit" {
                app.should_quit = true;
                return;
            }
            app.messages.push(("你".into(), input.clone()));
            app.input.clear();
            app.cursor = 0;
            app.begin_response();
            if commands.send(TuiCommand::Submit(input)).await.is_err() {
                app.streaming = false;
                app.notice = Some("Agent 后端已断开".into());
            }
        }
        KeyCode::Backspace if app.cursor > 0 => {
            let prev = app.input[..app.cursor]
                .char_indices()
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0);
            app.input.drain(prev..app.cursor);
            app.cursor = prev;
        }
        KeyCode::Delete if app.cursor < app.input.len() => {
            let end = app.cursor
                + app.input[app.cursor..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(0);
            app.input.drain(app.cursor..end);
        }
        KeyCode::Left if app.cursor > 0 => {
            app.cursor = app.input[..app.cursor]
                .char_indices()
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0)
        }
        KeyCode::Right if app.cursor < app.input.len() => {
            app.cursor += app.input[app.cursor..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(0)
        }
        KeyCode::Home => {
            app.cursor = app.input[..app.cursor]
                .rfind('\n')
                .map(|i| i + 1)
                .unwrap_or(0)
        }
        KeyCode::End => {
            app.cursor += app.input[app.cursor..]
                .find('\n')
                .unwrap_or(app.input.len() - app.cursor)
        }
        KeyCode::Up => match move_vertical(&app.input, app.cursor, false) {
            Some(cursor) => app.cursor = cursor,
            None => app.scroll = app.scroll.saturating_add(3),
        },
        KeyCode::Down => match move_vertical(&app.input, app.cursor, true) {
            Some(cursor) => app.cursor = cursor,
            None => app.scroll = app.scroll.saturating_sub(3),
        },
        KeyCode::Char(c) => {
            app.input.insert(app.cursor, c);
            app.cursor += c.len_utf8();
        }
        _ => {}
    }
}

fn move_vertical(input: &str, cursor: usize, down: bool) -> Option<usize> {
    let cursor = cursor.min(input.len());
    let prefix = &input[..cursor];
    let column = prefix.rsplit('\n').next()?.chars().count();
    if down {
        let next_start = cursor.checked_add(input[cursor..].find('\n')?)? + 1;
        let next_line_len = input[next_start..]
            .find('\n')
            .unwrap_or(input.len() - next_start);
        let next_line = &input[next_start..next_start + next_line_len];
        Some(
            next_start
                + next_line
                    .char_indices()
                    .nth(column.min(next_line.chars().count()))
                    .map(|(i, _)| i)
                    .unwrap_or(next_line.len()),
        )
    } else {
        let line_start = prefix.rfind('\n')?;
        let previous_prefix = &input[..line_start];
        let previous_start = previous_prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let previous_line = &input[previous_start..line_start];
        Some(
            previous_start
                + previous_line
                    .char_indices()
                    .nth(column.min(previous_line.chars().count()))
                    .map(|(i, _)| i)
                    .unwrap_or(previous_line.len()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::move_vertical;
    #[tokio::test]
    async fn deck_never_sends_or_drops_unsent_input() {
        let (tx, mut rx) = super::mpsc::channel(4);
        let mut app = super::AppState::new(String::new());
        app.input = "/同行 完成 3".into();
        app.cursor = app.input.len();
        use super::KeyCode::*;
        for code in [F(2), Right, Enter, Down, Esc] {
            super::handle_key(&mut app, crossterm::event::KeyEvent::from(code), &tx).await;
        }
        assert!(!app.should_quit && !app.reading);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.input, "/同行 完成 3");
        assert_eq!(app.page, 1);
    }

    #[test]
    fn vertical_cursor_navigation_preserves_column_for_multiline_unicode() {
        let input = "第一行\n短\n第三行";
        let cursor = "第一行".len();
        let down = move_vertical(input, cursor, true).unwrap();
        assert_eq!(&input[..down], "第一行\n短");
        let down_again = move_vertical(input, down, true).unwrap();
        assert_eq!(&input[..down_again], "第一行\n短\n第");
        let up = move_vertical(input, down_again, false).unwrap();
        assert_eq!(&input[..up], "第一行\n短");
    }
}
