//! UI snapshots have their own channel, never the agent transcript. A failed
//! refresh clears the display instead of leaving an old suggestion actionable.
use anyhow::Result;
use sqlx::PgPool;
use std::{io::IsTerminal, sync::Arc, time::Duration};
use tokio::sync::{Notify, mpsc};
use yq_tui::{Desk, TuiCommand, TuiEvent};

fn snapshot(home: yq_companion::home::Home) -> Desk {
    use std::fmt::Write;
    let mut shelf = String::new();
    for d in &home.drafts {
        let _ = writeln!(
            shelf,
            "#{} · {}  {}\n  截至 {} · 本地草稿，未执行\n",
            d.id,
            d.topic,
            d.title,
            d.expires_at.format("%Y-%m-%d")
        );
    }
    if shelf.is_empty() {
        shelf.push_str("还没有可审的作品。\n先在终端用 companion studio preview 旅程号 核对材料。");
    } else {
        shelf.push_str("在终端用 companion studio show 草稿号 查阅完整内容。");
    }
    Desk {
        days: home.recorded_days,
        journeys: home.today.len(),
        reviews: home.inbox.len(),
        drafts: home.drafts.len(),
        partner: home.identity.partner.as_ref().map(|l| l.name.clone()),
        pages: [
            home.render(),
            yq_companion::review::render(&home.inbox),
            shelf,
        ],
    }
}

pub fn refresh(
    pool: PgPool,
    events: mpsc::UnboundedSender<TuiEvent>,
    signal: Arc<Notify>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while yq_companion::enabled() {
            let state =
                tokio::time::timeout(Duration::from_secs(2), yq_companion::home::local(&pool))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(snapshot);
            if events.send(TuiEvent::Desk(state)).is_err() {
                break;
            }
            tokio::select! {
                _=tokio::time::sleep(Duration::from_secs(45))=>{},
                _=signal.notified()=>{},
                _=events.closed()=>break,
            }
        }
    })
}

/// No provider construction, tool registration, or background model task.
pub async fn offline(bootstrap: PgPool) -> Result<()> {
    let (pool, rejected) = yq_db::runtime::pinned_pool(bootstrap).await?;
    anyhow::ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "请在交互终端运行手帐；管道输出请用 companion home"
    );
    let (tx, mut rx) = mpsc::channel(8);
    let (events, updates) = mpsc::unbounded_channel();
    let signal = Arc::new(Notify::new());
    let refresh = refresh(pool.clone(), events.clone(), signal.clone());
    let worker = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                TuiCommand::Submit(input) => {
                    let text = crate::continuity::inspect_local(&pool, "desk", &input)
                        .await
                        .unwrap_or_else(|| {
                            "离线手帐不向模型发送消息。用 /同行 查看本地操作，或运行 tui 进入聊天。"
                                .into()
                        });
                    if events.send(TuiEvent::Done { text, tools: 0 }).is_err() {
                        break;
                    }
                    signal.notify_one();
                }
                TuiCommand::Cancel => {}
                TuiCommand::Exit => break,
            }
        }
    });
    let result = yq_tui::run_tui_until(
        "离线手帐".into(),
        tx,
        updates,
        crate::database_rejection(rejected),
    )
    .await;
    worker.abort();
    refresh.abort();
    result
}
