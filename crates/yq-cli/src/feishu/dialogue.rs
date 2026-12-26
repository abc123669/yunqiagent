//! Text turns. A bounded inbox remains open during generation and between shards.
use super::*;

fn plain(s: &str) -> &str {
    s.trim()
        .trim_end_matches(['。', '！', '!', '，', ',', '…', '.', '～', '~'])
        .trim()
}
fn quiet_payload(s: &str) -> Option<&str> {
    let s = plain(s);
    if s.contains(['?', '？']) {
        return None;
    }
    [
        "不用回了",
        "不用回复",
        "不用回复了",
        "不用回",
        "别回了",
        "先别回",
        "不必回复",
        "不用再回了",
        "不用回答了",
    ]
    .iter()
    .find_map(|v| {
        let prior = s.strip_suffix(v)?;
        if prior.is_empty() || prior.ends_with(['，', ',', '。', ' ', '\n', '！']) {
            Some(prior.trim_end_matches(['，', ',', '。', ' ', '\n', '！']))
        } else {
            None
        }
    })
}
fn quiet(s: &str) -> bool {
    quiet_payload(s).is_some()
}
pub(super) fn opening(s: &str) -> bool {
    let s = s.trim();
    !s.starts_with('/')
        && !s.contains(['?', '？'])
        && s.chars().count() <= 25
        && (unfinished(s)
            || s.ends_with(['，', ',', '：', ':', '…'])
            || [
                "跟你说",
                "听我说",
                "我想说",
                "我有件事",
                "我想问个事",
                "有个事情",
                "慢慢说",
                "还没说完",
                "我先说完",
            ]
            .iter()
            .any(|p| plain(s).ends_with(p)))
}
fn unfinished(s: &str) -> bool {
    let s = s.trim();
    !s.contains(['?', '？'])
        && (matches!(
            s,
            "帮我"
                | "麻烦你"
                | "我想"
                | "我想让你"
                | "能不能帮我"
                | "你能不能"
                | "我跟你讲"
                | "我还没说完"
                | "我有个"
                | "对了"
                | "等等"
                | "你先听"
                | "等一下"
                | "还有就是"
        ) || (s.chars().count() <= 18
            && ([
                "那个",
                "这件",
                "那个事",
                "那件事",
                "那条",
                "这个",
                "把",
                "给",
                "改成",
                "换成",
                "我想让你",
                "帮我把",
            ]
            .iter()
            .any(|w| s.ends_with(w))
                && !s.contains(['。', '！']))))
}
fn correction(s: &str) -> bool {
    matches!(s.trim(), "停" | "停！" | "停。")
        || crate::continuity::natural_forget(s).is_some()
        || quiet(s)
        || [
            "等等",
            "等一下",
            "不是",
            "先不要",
            "先别",
            "不用了",
            "打住",
            "停下",
            "停一停",
            "重来",
            "更正",
            "换成",
            "换个",
            "我改主意",
            "刚才说错",
            "别弄",
            "别改",
            "另一个",
            "先停",
            "停一下",
            "改成",
            "改为",
            "别发",
            "先别发",
            "算了",
            "说错了",
            "不对",
            "撤回",
            "取消",
            "/忘记 ",
            "/更正 ",
        ]
        .iter()
        .any(|p| s.trim_start().starts_with(p))
}

pub(super) async fn gather(
    message: &mut MessageEvent,
    jobs: &mut mpsc::Receiver<MessageEvent>,
    pending: &mut VecDeque<MessageEvent>,
    ids: &mut Vec<String>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(5200);
    let mut fragment = unfinished(message.text.as_deref().unwrap_or_default());
    for _ in 0..5 {
        let next = if let Some(m) = pending.pop_front() {
            m
        } else {
            let until = deadline.min(
                tokio::time::Instant::now()
                    + Duration::from_millis(if fragment { 2200 } else { 650 }),
            );
            match tokio::time::timeout_at(until, jobs.recv()).await {
                Ok(Some(m)) => m,
                _ => break,
            }
        };
        if message.chat_id != next.chat_id
            || message.sender_open_id != next.sender_open_id
            || next
                .text
                .as_deref()
                .is_none_or(|s| s.trim_start().starts_with('/'))
        {
            pending.push_front(next);
            break;
        }
        ids.push(next.message_id);
        let line = next.text.unwrap();
        let text = message.text.as_mut().unwrap();
        text.push('\n');
        text.push_str(&line);
        let was_fragment = fragment;
        fragment = opening(&line)
            || ["这句话", "这段话", "下面的内容", "这段文字"]
                .iter()
                .any(|v| line.ends_with(v));
        if (was_fragment && !fragment)
            || line.ends_with(['?', '？', '。', '！', '!'])
            || quiet(&line)
        {
            break;
        }
    }
}

fn split_for_delivery(request: &str, text: &str) -> Vec<String> {
    let split = crate::presence::contains(
        request,
        &[
            "分两条",
            "分三条",
            "分四条",
            "分成四条",
            "分条发",
            "分成两条",
            "分成三条",
            "一条条发",
        ],
    );
    if split && !request.contains("不要分") && !request.contains("别分") {
        let parts: Vec<_> = text
            .split_inclusive('\n')
            .filter(|s| !s.trim().is_empty())
            .collect();
        if (2..=4).contains(&parts.len()) {
            return parts
                .into_iter()
                .flat_map(crate::telegram::split_reply)
                .collect();
        }
    }
    crate::telegram::split_reply(text)
}

fn superseded(message: &MessageEvent, pending: &VecDeque<MessageEvent>) -> bool {
    pending.iter().any(|m| {
        m.chat_id == message.chat_id
            && m.sender_open_id == message.sender_open_id
            && m.text.as_deref().is_some_and(correction)
    })
}

async fn finish(handler: &dyn ChatHandler, label: &str, accepted: &str, state: &'static str) {
    tracing::info!(
        outcome = state,
        accepted_chars = accepted.chars().count(),
        "feishu text delivery"
    );
    if let Err(error) = handler.finish_delivery(label, accepted, state).await {
        tracing::warn!(%error,"飞书回执写库失败，保留 pending，禁止自动重发");
    }
}
pub(super) async fn deliver_attachment(
    api: &FeishuApi,
    handler: &dyn ChatHandler,
    chat: &str,
    label: &str,
    reply: &str,
) {
    let mut accepted = String::new();
    let mut parts = crate::telegram::split_reply(reply).into_iter().peekable();
    while let Some(part) = parts.next() {
        if send_text_with_retry(api, chat, &part).await.is_err() {
            return finish(handler, label, &accepted, "unconfirmed").await;
        }
        accepted.push_str(&part);
        if parts.peek().is_some()
            && handler
                .finish_delivery(label, &accepted, "checkpoint")
                .await
                .is_err()
        {
            return;
        }
    }
    finish(handler, label, &accepted, "accepted").await;
}

async fn send_reply_part(
    api: &FeishuApi,
    chat: &str,
    part: &str,
    key: uuid::Uuid,
    message: &MessageEvent,
    jobs: &mut mpsc::Receiver<MessageEvent>,
    pending: &mut VecDeque<MessageEvent>,
) -> std::result::Result<(), ApiError> {
    for attempt in 0..=SEND_RETRIES {
        if attempt > 0 {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1 << (attempt - 1));
            while pending.len() < JOB_QUEUE {
                match tokio::time::timeout_at(deadline, jobs.recv()).await {
                    Ok(Some(next)) => pending.push_back(next),
                    _ => break,
                }
                if superseded(message, pending) {
                    return Err(ApiError::Rejected("改口，取消延迟重试".into()));
                }
            }
            tokio::time::sleep_until(deadline).await;
        }
        match api.send_text_keyed(chat, part, key).await {
            Err(ApiError::Transient(_)) if attempt < SEND_RETRIES => continue,
            result => return result,
        }
    }
    unreachable!()
}

pub(super) async fn respond(
    api: &FeishuApi,
    handler: &dyn ChatHandler,
    message: MessageEvent,
    jobs: &mut mpsc::Receiver<MessageEvent>,
    pending: &mut VecDeque<MessageEvent>,
) -> &'static str {
    let chat = &message.chat_id;
    let text = message.text.as_deref().unwrap().trim();
    if message.chat_type != "p2p" && text.starts_with("/主动") {
        send_text_chunks(api, chat, "主动联系只能在已授权的个人私聊中设置。").await;
        return "private_only";
    }
    if let Some(payload) = quiet_payload(text) {
        if message.chat_type == "p2p"
            && let Some(pool) = &api.inbox
        {
            let id = crate::api_session_id(&session_label(chat));
            // Cancellation is actionable even when no chat bubble was requested.
            if let Err(error) = crate::continuity::listen(pool, id, payload).await {
                tracing::warn!(%error,"静默记录失败");
                return "control_error";
            }
        }
        tracing::info!(outcome = "explicit_silence", "飞书用户要求停止回复");
        return "explicit_silence";
    }
    let label = event_label(&message);
    let private = message.chat_type == "p2p";
    // The stable label already identifies the speaker. Keep the actual
    // utterance intact for quotes, commands and exact-match erasure.
    if !private && message.sender_open_id.is_empty() {
        return "missing_sender";
    }
    let generation = tokio::time::timeout(
        Duration::from_secs(120),
        handler.draft(&label, text, private),
    );
    tokio::pin!(generation);
    let mut listening = true;
    // Let an in-progress tool finish and persist its effects. Suppress its old draft only.
    let result = loop {
        tokio::select! {
            biased;
            next=jobs.recv(),if listening && pending.len()<JOB_QUEUE=>match next{Some(m)=>pending.push_back(m),None=>listening=false},
            result=&mut generation=>break result
        }
    };
    let mut state = "accepted";
    let mut reply = match result {
        Ok(Ok(crate::presence::Draft::Quiet(reason))) => {
            finish(handler, &label, "", reason).await;
            return reason;
        }
        Ok(Ok(crate::presence::Draft::Say(reply))) if !reply.trim().is_empty() => reply,
        Ok(Ok(_)) => {
            state = "empty";
            tracing::warn!(outcome = "empty", "模型返回空内容");
            "这次没收到有效答复，请再试一次。".into()
        }
        Ok(Err(error)) => {
            state = "error";
            tracing::warn!(%error,outcome="error","飞书处理失败");
            "刚才那条没处理成。涉及操作的结果请先核对。".into()
        }
        Err(_) => {
            state = "timeout";
            tracing::warn!(outcome = "timeout", "飞书处理超时");
            "刚才那条处理超时了。涉及操作的结果请先核对。".into()
        }
    };
    if state != "accepted"
        && let Some(pool) = &api.inbox
    {
        let effect=sqlx::query_scalar::<_,Value>("SELECT s.tool_calls->'effect' FROM sessions s JOIN feishu_inbox i
              ON i.session_id=s.session_id AND i.seq::text=s.tool_calls->>'inbox'
              WHERE i.app_id=$1 AND i.message_id=$2 AND s.role='pending' AND s.tool_calls ? 'effect'")
            .bind(&api.app_id).bind(&message.message_id).fetch_optional(pool).await;
        if let Ok(Some(effect)) = effect {
            let tool = if effect["tool"] == "remind" {
                "提醒"
            } else {
                "清单"
            };
            let result = match effect["state"].as_str() {
                Some("done") => "已经更新",
                Some("failed") => "没有更新成功",
                _ => "结果还待核对",
            };
            reply = format!("{tool}{result}。后面的回复没能生成，我没有重复执行。");
        }
    }
    let mut accepted = String::new();
    reply = yq_qq::sanitize::for_user(&reply, text);
    let mut parts = split_for_delivery(text, &reply).into_iter().peekable();
    let mut ordinal = 0;
    while let Some(part) = parts.next() {
        while pending.len() < JOB_QUEUE {
            match jobs.try_recv() {
                Ok(m) => pending.push_back(m),
                Err(_) => break,
            }
        }
        let mut stale = superseded(&message, pending);
        if !stale && api.inbox.is_some() {
            match api.wakeup_controls(&message).await {
                Ok(lines) => stale = lines.iter().any(|s| correction(s)),
                Err(_) => {
                    finish(handler, &label, &accepted, "receipt_error").await;
                    return "receipt_error";
                }
            }
        }
        if stale {
            let state = if accepted.is_empty() {
                "superseded"
            } else {
                "partial"
            };
            finish(handler, &label, &accepted, state).await;
            return state;
        }
        let key = uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_URL,
            format!(
                "feishu/{}/{chat}/{}/{ordinal}",
                api.app_id, message.message_id
            )
            .as_bytes(),
        );
        if let Err(error) = send_reply_part(api, chat, &part, key, &message, jobs, pending).await {
            if superseded(&message, pending) {
                let outcome = if accepted.is_empty() {
                    "superseded"
                } else {
                    "partial"
                };
                finish(handler, &label, &accepted, outcome).await;
                return outcome;
            }
            tracing::warn!(%error,"停止发送后续片段");
            finish(handler, &label, &accepted, "unconfirmed").await;
            return "unconfirmed";
        }
        accepted.push_str(&part);
        ordinal += 1;
        if parts.peek().is_some()
            && handler
                .finish_delivery(&label, &accepted, "checkpoint")
                .await
                .is_err()
        {
            return "receipt_error";
        }
    }
    finish(handler, &label, &accepted, state).await;
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_bubbles_are_opt_in_and_preserve_line_order() {
        let text = "甲\n乙";
        assert_eq!(split_for_delivery("分两条发", text).concat(), text);
        assert_eq!(split_for_delivery("分两条发", text).len(), 2);
        assert_eq!(split_for_delivery("不要分两条", text).len(), 1);
        assert_eq!(split_for_delivery("给我两行", text).len(), 1);
        assert_eq!(split_for_delivery("分成四条发", "春\n夏\n秋\n冬").len(), 4);
    }
    #[test]
    fn stops_require_a_clear_instruction_and_questions_do_not_wait() {
        for text in ["收到，先别回。", "辛苦啦，不用回复了！", "不用回"] {
            assert!(quiet(text));
        }
        for text in [
            "他说不用回了是什么意思？",
            "你不用回家吗",
            "不必回复这四个字怎么写",
            "我不是说不用回了",
        ] {
            assert!(!quiet(text));
        }
        assert!(!opening("停车费多少？"));
        assert!(opening("还有件事想跟你说"));
    }
}
