//! OneBot message elements. Only direct text can invoke commands. References
//! and forward nodes are evidence and must never be reparsed as user input.
use serde_json::{Value, json};
use yq_onebot::{Action, Event, ws::Rpc};

#[derive(Clone, Debug)]
pub enum Reference {
    Reply(i64),
    Forward(String),
    Inline(String),
    Missing,
}

#[derive(Debug, Default)]
pub struct Elements {
    pub text: String,
    pub mentioned: bool,
    pub references: Vec<Reference>,
}

fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn decode(text: &str) -> String {
    text.replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&amp;", "&")
}

impl Elements {
    pub fn from_event(event: &Event, me: i64) -> Self {
        let mut elements = Self::default();
        match event.message.as_ref() {
            Some(Value::Array(parts)) if !parts.is_empty() => elements.segments(parts, me, true),
            Some(Value::String(text)) if !text.is_empty() => elements.cq(text, me),
            _ => elements.cq(event.raw_message.as_deref().unwrap_or_default(), me),
        }
        elements.text = elements.text.trim().to_owned();
        elements
    }

    fn segments(&mut self, parts: &[Value], me: i64, top: bool) {
        for part in parts {
            if let Some(kind) = part["type"].as_str() {
                self.segment(kind, &part["data"], me, top);
            }
        }
    }

    fn cq(&mut self, mut text: &str, me: i64) {
        while let Some((prefix, rest)) = text.split_once("[CQ:") {
            let Some((tag, suffix)) = rest.split_once(']') else {
                break;
            };
            self.text.push_str(&decode(prefix));
            let mut pairs = tag.split(',');
            let kind = pairs.next().unwrap_or_default();
            let mut data = json!({});
            for pair in pairs {
                if let Some((key, value)) = pair.split_once('=') {
                    data[key] = Value::String(decode(&value.replace("&#44;", ",")));
                }
            }
            // Raw string references can only retrieve a scoped reply. Never use
            // an opaque forward ID supplied through a string as a bearer token.
            self.segment(kind, &data, me, false);
            text = suffix;
        }
        self.text.push_str(&decode(text));
    }

    fn segment(&mut self, kind: &str, data: &Value, me: i64, top: bool) {
        match kind {
            "text" => self.text.push_str(data["text"].as_str().unwrap_or("")),
            "at" if number(&data["qq"]) == Some(me) => self.mentioned = true,
            "at" => self.text.push_str("【提及他人】"),
            "image" => self.text.push_str("【图片，未取得图像内容】"),
            "face" => self.text.push_str("【表情】"),
            "record" => self.text.push_str("【语音，未转写】"),
            "reply" | "forward" | "node" if self.references.len() < 4 => {
                let item = match kind {
                    "reply" => number(&data["id"]).map(Reference::Reply),
                    "forward" if top => data["id"]
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 512)
                        .map(|s| Reference::Forward(s.to_owned())),
                    "node" if top => rendered(&data["content"]).map(Reference::Inline),
                    _ => None,
                };
                self.references.push(item.unwrap_or(Reference::Missing));
            }
            "reply" | "forward" | "node" => {}
            _ => self.text.push_str("【未能读取此附件】"),
        }
    }
}

fn rendered(value: &Value) -> Option<String> {
    let mut elements = Elements::default();
    match value {
        Value::Array(parts) => elements.segments(parts, 0, false),
        Value::String(text) => elements.cq(text, 0),
        _ => return None,
    }
    let text = elements.text.trim();
    (!text.is_empty()).then(|| text.chars().take(2000).collect())
}

fn scoped_reply(data: &Value, id: i64, group: Option<i64>, user: i64, me: i64) -> Option<String> {
    if number(&data["message_id"]) != Some(id) {
        return None;
    }
    let author = number(&data["sender"]["user_id"])?;
    let peer = number(&data["target_id"]);
    match (group, data["message_type"].as_str()) {
        (Some(g), Some("group")) if number(&data["group_id"]) == Some(g) && author == user => {}
        (None, Some("private"))
            if data["group_id"].is_null()
                && ((author == user && peer.is_none_or(|v| v == me))
                    || (author == me && peer == Some(user))) => {}
        _ => return None,
    }
    rendered(&data["message"])
}

fn forwarded(value: &Value) -> Option<String> {
    let mut lines = Vec::new();
    for node in value.as_array()?.iter().take(10) {
        let body = node
            .pointer("/data/content")
            .or_else(|| node.get("content"))
            .or_else(|| node.get("message"));
        if let Some(line) = body.and_then(rendered) {
            lines.push(line)
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n").chars().take(3000).collect())
}

impl Reference {
    pub async fn fetch(&self, rpc: &Rpc, group: Option<i64>, user: i64, me: i64) -> Option<String> {
        let (action, params) = match self {
            Self::Reply(id) => ("get_msg", json!({"message_id":id})),
            Self::Forward(id) => ("get_forward_msg", json!({"id":id})),
            Self::Inline(text) => return Some(text.clone()),
            Self::Missing => return None,
        };
        let reply = rpc
            .call(Action {
                action: action.into(),
                params,
                echo: None,
            })
            .await?;
        if !reply.is_ok() {
            return None;
        }
        match self {
            Self::Reply(id) => scoped_reply(&reply.data, *id, group, user, me),
            Self::Forward(_) => forwarded(&reply.data["messages"]),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_parts_keep_null_strings_but_not_null_values_or_raw_placeholders() {
        let event: Event = serde_json::from_value(json!({
            "post_type":"message", "message_id":"-42",
            "raw_message":"[不支持的元素类型]这个",
            "message":[
                {"type":"reply","data":{"id":"-18"}},
                {"type":"at","data":{"qq":"73"}},
                {"type":"text","data":{"text":null}},
                {"type":"text","data":{"text":"这个"}},
                {"type":"image","data":{"url":"https://invalid/token"}},
                {"type":"text","data":{"text":" {\"值\":null}"}},
                {"type":"forward","data":{"id":"fwd"}}
            ]
        }))
        .unwrap();
        let parsed = Elements::from_event(&event, 73);
        assert_eq!(event.message_id, Some(-42));
        assert_eq!(parsed.text, "这个【图片，未取得图像内容】 {\"值\":null}");
        assert!(parsed.mentioned);
        assert!(matches!(
            parsed.references.as_slice(),
            [Reference::Reply(-18), Reference::Forward(_)]
        ));
    }

    #[test]
    fn cq_boundaries_and_escaped_user_text() {
        let mut parsed = Elements::default();
        parsed.cq("[CQ:at,qq=731][CQ:reply,id=4]&#91;CQ:reply,id=8&#93;", 73);
        assert!(!parsed.mentioned);
        assert_eq!(parsed.text, "【提及他人】[CQ:reply,id=8]");
        assert!(matches!(
            parsed.references.as_slice(),
            [Reference::Reply(4)]
        ));
    }

    #[test]
    fn remote_reply_requires_identity_and_scene() {
        let mut data = json!({"message_id":9,"message_type":"private",
            "sender":{"user_id":7},"message":"原话"});
        assert_eq!(scoped_reply(&data, 9, None, 7, 8).as_deref(), Some("原话"));
        assert!(scoped_reply(&data, 9, None, 8, 7).is_none());
        assert!(scoped_reply(&data, 9, None, 6, 8).is_none());
        assert!(scoped_reply(&data, 9, Some(7), 7, 8).is_none());
        data["message_type"] = json!("group");
        data["group_id"] = json!(1);
        assert!(scoped_reply(&data, 9, Some(2), 7, 8).is_none());
        assert!(scoped_reply(&data, 8, Some(1), 7, 8).is_none());
        assert!(scoped_reply(&data, 9, Some(1), 7, 8).is_some());
    }

    #[test]
    fn forwarded_nodes_are_bounded_non_recursive_evidence() {
        let nodes = json!([{"type":"node","data":{"content":[{"type":"text","data":{"text":"A"}}]}},
            {"message":"B"},{"content":null},{"content":[{"type":"reply","data":{"id":"12"}}]}]);
        assert_eq!(forwarded(&nodes).unwrap(), "A\nB");
    }
}
