//! 需要确认的动作使用独立 echo 并等候适配器回执。
//! 入队不等于受理；连接断开或超时也不等于明确拒绝。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::Action;

const PREFIX: &str = "yq-confirm:";
const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Receipt {
    /// 适配器确认受理，不能推断真人已读。
    Accepted,
    /// 明确未入队或适配器明确拒绝。
    Rejected,
    /// 动作可能送出，不应盲目重试。
    Unconfirmed,
}

struct Pending {
    started: bool,
    reply: oneshot::Sender<Receipt>,
}

#[derive(Clone, Default)]
pub(crate) struct ReceiptBook(Arc<Mutex<HashMap<String, Pending>>>);

impl ReceiptBook {
    /// 只拦截本模块产生且已被取消的动作，不影响现有普通出站队列。
    pub(crate) fn begin(&self, action: &Action) -> bool {
        let Some(echo) = action.echo.as_deref().filter(|v| v.starts_with(PREFIX)) else {
            return true;
        };
        let mut pending = self.0.lock().expect("receipt book");
        let Some(item) = pending.get_mut(echo) else {
            return false;
        };
        item.started = true;
        true
    }

    pub(crate) fn observe(&self, text: &str) {
        // 不用 ApiResponse 的缺省 retcode=0：省略回执码不能当作成功。
        #[derive(Deserialize)]
        struct Ack {
            echo: String,
            status: String,
            retcode: i32,
        }
        let Ok(ack) = serde_json::from_str::<Ack>(text) else {
            return;
        };
        let mut pending = self.0.lock().expect("receipt book");
        if !pending.get(&ack.echo).is_some_and(|p| p.started) {
            return;
        }
        let receipt = match (ack.status.as_str(), ack.retcode) {
            ("ok", 0) => Receipt::Accepted,
            ("failed", _) => Receipt::Rejected,
            _ => Receipt::Unconfirmed,
        };
        if let Some(item) = pending.remove(&ack.echo) {
            let _ = item.reply.send(receipt);
        }
    }
}

struct Reservation<'a> {
    book: &'a ReceiptBook,
    echo: String,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        // 取消 future 也会释放登记，反向 WS 离线时过期的动作不会在下一次连接后发出。
        self.book.0.lock().expect("receipt book").remove(&self.echo);
    }
}

#[derive(Clone)]
pub struct ConfirmedActions {
    pub(crate) actions: mpsc::Sender<Action>,
    pub(crate) book: ReceiptBook,
}

impl ConfirmedActions {
    pub async fn send(&self, action: Action) -> Receipt {
        let guard = Reservation {
            book: &self.book,
            echo: format!("{PREFIX}{}", Uuid::new_v4()),
        };
        let (reply, rx) = oneshot::channel();
        self.book.0.lock().expect("receipt book").insert(
            guard.echo.clone(),
            Pending {
                started: false,
                reply,
            },
        );
        if self
            .actions
            .try_send(action.with_echo(guard.echo.clone()))
            .is_err()
        {
            return Receipt::Rejected;
        }
        match tokio::time::timeout(WAIT, rx).await {
            Ok(Ok(receipt)) => receipt,
            _ => {
                let item = self
                    .book
                    .0
                    .lock()
                    .expect("receipt book")
                    .remove(&guard.echo);
                if item.is_some_and(|p| !p.started) {
                    Receipt::Rejected
                } else {
                    Receipt::Unconfirmed
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_request_is_never_written_on_reconnect() {
        let (actions, mut rx) = mpsc::channel(1);
        let book = ReceiptBook::default();
        let confirmed = ConfirmedActions {
            actions,
            book: book.clone(),
        };
        let task =
            tokio::spawn(async move { confirmed.send(Action::send_private_msg(1, "hello")).await });
        let queued = rx.recv().await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!book.begin(&queued));
        assert!(book.begin(&Action::send_group_msg(1, "normal")));
        assert!(book.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_retcode_wrong_echo_and_unrelated_acks_do_not_complete_a_request() {
        let (actions, mut rx) = mpsc::channel(2);
        let book = ReceiptBook::default();
        let confirmed = ConfirmedActions {
            actions,
            book: book.clone(),
        };
        let task =
            tokio::spawn(async move { confirmed.send(Action::send_private_msg(1, "hello")).await });
        let queued = rx.recv().await.unwrap();
        assert!(book.begin(&queued));
        let echo = queued.echo.unwrap();
        book.observe(&serde_json::json!({"echo":echo,"status":"ok"}).to_string());
        book.observe(r#"{"echo":"other","status":"ok","retcode":0}"#);
        assert_eq!(book.0.lock().unwrap().len(), 1);
        book.observe(&serde_json::json!({"echo":echo,"status":"failed","retcode":400}).to_string());
        assert_eq!(task.await.unwrap(), Receipt::Rejected);
        assert!(book.0.lock().unwrap().is_empty());
    }
}
