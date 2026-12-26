//! remind 工具 —— 让伙伴自己会记「到这个点提醒我」
//!
//! ## 它补的是什么缺口
//!
//! 2.0 的定时提醒早就有了：迁移 026 的 `life_reminders` 表、`yq life remind
//! add/list/cancel` 命令、LifeLoop 每轮唤醒前的到点轮询、`local` 渠道落盘
//! `~/.yunqiagent/notices/`。缺的是**模型侧入口**：用户在对话里说「明天九点
//! 提醒我交报告」，模型只能让他自己另开一个终端去敲命令 —— 这正是清单里
//! 「模型自己不会设提醒」那一条（工具索引 13）。
//!
//! ## 为什么用注入回调
//!
//! 提醒要落库，而 yq-core 不持有数据库池、也不能依赖 `yq-life`（会成环：
//! `yq-life` 已经依赖 `yq-core`）。所以时间解析、渠道规范化、SQL 全由接线方
//! 注入 [`RemindFn`] 完成，与 `fetch` / `delegate` 同一种接法。
//!
//! 分工写死，避免两边各说一套：
//!   · **本工具**只做与后端无关的校验：内容非空且 ≤500 字符、`when` 非空、
//!     渠道在 `local / qq / both` 里、`id` 非空、`limit` 落在 1..=50。
//!   · **接线方**负责把 `when` 解析成时刻（`+15m` / `in 2h` / RFC3339）、
//!     写库、以及把结果渲染成人话（含本地时区）。
//!
//! 未接线时（没有数据库池的路径、测试默认路径）保持**诚实失败**：宁可说
//! 「这次提醒没有记下来」，也不假装已经设好 —— 设了不响比没设更伤人。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde_json::Value;

use super::delegate::BoxFuture;
use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
pub const REMIND_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["add","list","cancel","reschedule"],"description":"add=设一条提醒；list=看看还有哪些没到点；cancel=撤掉一条；reschedule=把一条还没到点的提醒改到新时刻（同一条，不新建）"},"content":{"type":"string","description":"到点要说的话（1..=500 字符），如「给妈妈打电话」"},"when":{"type":"string","description":"什么时候提醒：+15m / in 2h / 1d，或带时区偏移的 RFC3339（如 2026-12-14T09:00:00+08:00）。相对时长按本机当前时间算；reschedule 用它给新的时刻"},"channel":{"type":"string","enum":["local","qq","both"],"description":"投递渠道，缺省跟随入口：终端入口缺省 local（落本机通知收件箱，yq notices / TUI 都能看到），远程入口（QQ / 官方私聊 / Telegram）缺省 qq（到点回推当前聊天，无法确认时保留待核）"},"repeat":{"type":"string","enum":["none","daily","weekdays","weekly"],"description":"重复：none=只响一次（缺省），daily=每天同一钟点，weekdays=每个工作日（跳过周六周日），weekly=每周某一天（必须同时给 weekday，如「每周三交周报」）。重复提醒到点响完自动推下一次，不用重设"},"weekday":{"type":"string","enum":["mon","tue","wed","thu","fri","sat","sun"],"description":"repeat=weekly 时是星期几；其它情况不要传"},"id":{"type":"string","description":"cancel / reschedule 要操作的提醒 id（UUID，从 list 结果里拿）"},"all":{"type":"boolean","description":"list 时是否连已送达、已取消的一起列，缺省只看未到点"},"limit":{"type":"integer","description":"list 条数上限 1..=50，缺省 10"}},"required":["action"]}"#;

/// 未接线时的描述（诚实披露）。
pub const REMIND_PLACEHOLDER_DESCRIPTION: &str =
    "记录定时提醒（当前未接线提醒后端，调用会返回未接入错误，请勿当作已设好）";

/// 固定区（system 前缀）里恒用的描述 —— **不带**接线状态。
///
/// ## 为什么不跟 `fetch` 一样在固定区写「未接线」
///
/// `fetch` 的占位文案里明说「当前未接线，请勿当作已读到内容」。那对取页是
/// 提醒「别信内容」，对提醒却是劝退：模型读到「没接线」就不会去调它，
/// 接好线的入口也一起哑掉。这里改成中性描述（只讲怎么用、到点去哪儿），
/// 接线与否体现在**工具定义**（运行时值，本来就属重启边界）与真实调用结果上：
/// 没接线时调用会明确报「没有记下来」，不会假装成功。
///
/// 另一个好处是固定区不随接线状态变字节，KV-cache 更稳。
/// 两种入口共用这一句：`serve-telegram` 这类入口工具面是完整的（不 restrict），
/// 但提醒缺省同样回推当前聊天。文案写成「缺省跟随入口」而不是写死 `local`，
/// 是为了让同一份固定区在两种入口下都不会误导模型去显式传 `local`。
pub const REMIND_STATIC_DESCRIPTION: &str = "记录定时提醒：用户说「明天九点提醒我…」「半小时后叫我一下」时用它落地，不必让他另开终端敲命令。when 支持 +15m / in 2h / 1d 或带偏移的 RFC3339；到点按渠道投递，缺省跟随入口：终端入口落本地通知收件箱（yq notices / TUI 都能看到），远程入口回推当前聊天";

/// 受限远程入口（QQ 群 / 官方私聊）的固定区描述。
///
/// 与 [`REMIND_STATIC_DESCRIPTION`] 分开写，是因为那边的工具面被 retain 到
/// 会话内能力（没有 bash / 文件工具），文案也顺带直说「这里缺省 qq」。
/// 不写接线状态的理由同上。
pub const REMOTE_REMIND_STATIC_DESCRIPTION: &str = "记录定时提醒：用户说「明天九点提醒我…」「半小时后叫我一下」时用它落地。when 支持 +15m / in 2h / 1d 或带偏移的 RFC3339；到点按渠道投递，这里缺省 qq（回推到当前聊天），推不出去会降级落本地收件箱";

/// 已接线时的描述。
///
/// 与 `fetch` 同理，`description` 是运行时值：接线前后固定区变一次字节，
/// 属重启边界，会话内稳定。
const ACTIVE_DESCRIPTION: &str = "记录定时提醒：用户说「明天九点提醒我…」「半小时后叫我一下」时用它落地，不必让他另开终端敲命令。when 支持 +15m / in 2h / 1d 或带偏移的 RFC3339；到点按渠道投递，缺省跟随入口：终端入口落本地通知收件箱（yq notices / TUI 都能看到），远程入口回推当前聊天";

/// 内容长度上限：与 `yq life remind add` 的校验同值。
pub const MAX_CONTENT_CHARS: usize = 500;

/// list 的默认与上限条数。
pub const DEFAULT_LIST_LIMIT: i64 = 10;
pub const MAX_LIST_LIMIT: i64 = 50;

/// 一次提醒后端调用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemindOp {
    /// 新建：`when` 是**原始**时间文本，解析交给接线方（它才懂 yq-life 的格式）。
    Add {
        content: String,
        when: String,
        channel: String,
        /// 重复规则（`None` / `daily` / `weekdays`）：响完自动推下一次。
        repeat: Option<String>,
        /// 设下这条提醒的会话键（`group:123` / `private:9` / `qqc2c:OPENID`）。
        ///
        /// `None` = 终端入口（本机收件箱）或尚未接线；远程入口由
        /// [`RemindTool::with_remote_flag_and_session`] 填，到点才能回到**当初设它
        /// 的那个会话**，而不是跟着「最近活跃」走。
        session_key: Option<String>,
    },
    /// 列出现有提醒。
    List { all: bool, limit: i64 },
    /// 撤销一条待触发提醒。
    Cancel { id: String },
    /// 把一条**还没到点**的提醒改到新时刻（同一条，不新建）。
    ///
    /// 用户说「晚十分钟」「别九点了，改成十点半」时走这里：取消再新建会换掉
    /// id、丢掉重复规则，列表里还会留一条已取消的残行。`when` 与 add 同格式。
    Reschedule { id: String, when: String },
}

/// 提醒回调：`Ok(人话结果)` = 后端已落库；`Err(原因)` = 解析/写库失败。
/// 错误串直接进工具结果（接线方负责脱敏，不得含连接串）。
pub type RemindFn = Arc<
    dyn Fn(RemindOp, Option<String>) -> BoxFuture<'static, Result<String, String>> + Send + Sync,
>;

/// remind 工具。`scheduler == None` 时诚实失败。
pub struct RemindTool {
    scheduler: Option<RemindFn>,
    /// 当前会话键（由入口在取用 Agent 时拨上）。
    ///
    /// 提醒只记在库里一行，到点该推回哪个群 / 哪个私聊，只有「设它的那一刻」
    /// 知道。此前这一列永远是 `NULL`，回推只能跟着「最近活跃会话」走 ——
    /// 你在 A 群设的提醒，可能响在 B 群。
    session_key: Arc<std::sync::Mutex<Option<String>>>,
    /// 是否运行在远程通道（QQ / 官方私聊）里。
    ///
    /// 同一份工具定义在两处入口复用，但「缺省投到哪里」必须不同：
    /// 终端入口的 `local` 是「本机收件箱，`yq notices` 就能看」，
    /// 而 QQ 用户看不到服务器的收件箱 —— 那边缺省投 `local` 等于设了不响。
    /// 因此远程会话里缺省改成 `qq`（走该通道的通知出口）。
    remote_channel: Arc<AtomicBool>,
}

impl RemindTool {
    /// 构造。`None` = 未接线（诚实占位失败）。
    pub fn new(scheduler: Option<RemindFn>) -> Self {
        Self {
            scheduler,
            remote_channel: Arc::new(AtomicBool::new(false)),
            session_key: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// 用调用方持有的「远程通道」开关构造，便于会话在运行期切换入口。
    pub fn with_remote_flag(scheduler: Option<RemindFn>, remote_channel: Arc<AtomicBool>) -> Self {
        Self {
            scheduler,
            remote_channel,
            session_key: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// 用调用方持有的开关构造：远程渠道 + **会话键**。
    ///
    /// 会话键是「到点回哪儿」的唯一依据，交给注册表持句柄，入口取用 Agent 时拨上。
    pub fn with_remote_flag_and_session(
        scheduler: Option<RemindFn>,
        remote_channel: Arc<AtomicBool>,
        session_key: Arc<std::sync::Mutex<Option<String>>>,
    ) -> Self {
        Self {
            scheduler,
            remote_channel,
            session_key,
        }
    }

    /// 当前会话键（未设置时为 `None`）。
    fn current_session_key(&self) -> Option<String> {
        self.session_key
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .filter(|key| !key.trim().is_empty())
    }

    /// 当前入口的缺省投递渠道。
    fn default_channel(&self) -> &'static str {
        if self.remote_channel.load(Ordering::Relaxed) {
            "qq"
        } else {
            "local"
        }
    }

    fn description(&self) -> &'static str {
        if self.scheduler.is_some() {
            ACTIVE_DESCRIPTION
        } else {
            REMIND_PLACEHOLDER_DESCRIPTION
        }
    }
}

#[async_trait]
impl Tool for RemindTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "remind",
            description: self.description(),
            input_schema: REMIND_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let mut op = parse_op_with_default(&args, self.default_channel())?;
        // 身份来自入口，模型参数不得选择别人的会话或把远程私聊写入共享收件箱。
        let owner = self.current_session_key();
        if self.remote_channel.load(Ordering::Relaxed) && owner.is_none() {
            return Err(ToolError::Other("远程会话未绑定，未操作提醒".into()));
        }
        if let RemindOp::Add {
            session_key,
            channel,
            ..
        } = &mut op
        {
            *session_key = owner.clone();
            if self.remote_channel.load(Ordering::Relaxed)
                || owner
                    .as_deref()
                    .is_some_and(|s| s.starts_with("feishu:") || s.starts_with("tg:"))
            {
                *channel = "qq".into();
            }
        }
        let Some(scheduler) = &self.scheduler else {
            return Err(ToolError::Other(
                "提醒后端未接线（这条路径没有数据库连接），这次提醒**没有**记下来；\
                 请如实告诉用户提醒没设成，别当成已设好"
                    .into(),
            ));
        };
        scheduler(op, owner)
            .await
            .map_err(|reason| ToolError::Other(format!("提醒没有记下来：{reason}")))
    }
}

/// 把参数 JSON 校验并转成 [`RemindOp`]。纯函数，便于单测。
///
/// 缺省渠道为 `local`（终端入口）。
pub fn parse_op(args: &Value) -> Result<RemindOp, ToolError> {
    parse_op_with_default(args, "local")
}

/// 同 [`parse_op`]，但缺省渠道由调用方给（远程入口传 `qq`）。
pub fn parse_op_with_default(args: &Value, default_channel: &str) -> Result<RemindOp, ToolError> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(ToolError::MissingArgument("action"))?;
    match action {
        "add" => {
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(ToolError::MissingArgument("content"))?;
            let chars = content.chars().count();
            if chars > MAX_CONTENT_CHARS {
                return Err(ToolError::InvalidArguments(format!(
                    "提醒内容 {chars} 字，超过上限 {MAX_CONTENT_CHARS} 字，请压短"
                )));
            }
            let when = args
                .get("when")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(ToolError::MissingArgument("when"))?;
            let channel = match args.get("channel").and_then(Value::as_str) {
                None => default_channel.to_string(),
                Some(raw) => {
                    let lowered = raw.trim().to_ascii_lowercase();
                    match lowered.as_str() {
                        "local" | "qq" | "both" => lowered,
                        other => {
                            return Err(ToolError::InvalidArguments(format!(
                                "非法渠道 `{other}`（可选：local / qq / both）"
                            )));
                        }
                    }
                }
            };
            let weekday = args
                .get("weekday")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
                .map(str::to_ascii_lowercase);
            let repeat = match args.get("repeat").and_then(Value::as_str) {
                None => None,
                Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "" | "none" | "once" => None,
                    "daily" => Some("daily".to_string()),
                    "weekdays" => Some("weekdays".to_string()),
                    "weekly" => {
                        // 「每周」不带周几就不落地：猜一天会让提醒在用户没预期的日子响。
                        let Some(day) = weekday.as_deref() else {
                            return Err(ToolError::InvalidArguments(
                                "repeat=weekly 必须同时给 weekday（mon..sun），例如「每周三交周报」"
                                    .to_string(),
                            ));
                        };
                        let number = match day {
                            "mon" | "monday" | "1" => 1,
                            "tue" | "tues" | "tuesday" | "2" => 2,
                            "wed" | "weds" | "wednesday" | "3" => 3,
                            "thu" | "thur" | "thurs" | "thursday" | "4" => 4,
                            "fri" | "friday" | "5" => 5,
                            "sat" | "saturday" | "6" => 6,
                            "sun" | "sunday" | "7" => 7,
                            other => {
                                return Err(ToolError::InvalidArguments(format!(
                                    "非法 weekday `{other}`（可选：mon / tue / wed / thu / fri / sat / sun）"
                                )));
                            }
                        };
                        Some(format!("weekly:{number}"))
                    }
                    other => {
                        return Err(ToolError::InvalidArguments(format!(
                            "非法重复规则 `{other}`（可选：none / daily / weekdays / weekly）"
                        )));
                    }
                },
            };
            // weekday 只在 repeat=weekly 时有意义：传了却忽略等于悄悄改用户的意思。
            if weekday.is_some()
                && !repeat
                    .as_deref()
                    .is_some_and(|rule| rule.starts_with("weekly:"))
            {
                return Err(ToolError::InvalidArguments(
                    "weekday 只在 repeat=weekly 时有效；要每周固定某天，请把 repeat 设成 weekly"
                        .to_string(),
                ));
            }
            Ok(RemindOp::Add {
                content: content.to_string(),
                when: when.to_string(),
                channel,
                repeat,
                // 纯解析层不认识会话：由 [`RemindTool::execute`] 补上。
                session_key: None,
            })
        }
        "list" => {
            let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            let limit = match args.get("limit").and_then(Value::as_i64) {
                None => DEFAULT_LIST_LIMIT,
                Some(raw) if raw <= 0 => {
                    return Err(ToolError::InvalidArguments(format!(
                        "limit 必须为正数（1..={MAX_LIST_LIMIT}），收到 {raw}"
                    )));
                }
                Some(raw) => raw.clamp(1, MAX_LIST_LIMIT),
            };
            Ok(RemindOp::List { all, limit })
        }
        "cancel" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(ToolError::MissingArgument("id"))?;
            Ok(RemindOp::Cancel { id: id.to_string() })
        }
        "reschedule" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(ToolError::MissingArgument("id"))?;
            let when = args
                .get("when")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(ToolError::MissingArgument("when"))?;
            Ok(RemindOp::Reschedule {
                id: id.to_string(),
                when: when.to_string(),
            })
        }
        other => Err(ToolError::InvalidArguments(format!(
            "未知 action `{other}`：可用 add / list / cancel / reschedule"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    fn recording_scheduler() -> (RemindFn, Arc<Mutex<Vec<RemindOp>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let f: RemindFn = Arc::new(move |op, _| {
            let sink = Arc::clone(&sink);
            Box::pin(async move {
                sink.lock().unwrap().push(op);
                Ok("好了".to_string())
            })
        });
        (f, seen)
    }

    #[test]
    fn add_defaults_to_local_channel_and_trims_content() {
        let op = parse_op(&json!({"action": "add", "content": "  给妈妈打电话  ", "when": "+2h"}))
            .expect("应解析成功");
        assert_eq!(
            op,
            RemindOp::Add {
                content: "给妈妈打电话".into(),
                when: "+2h".into(),
                channel: "local".into(),
                repeat: None,
                session_key: None,
            }
        );
    }

    #[test]
    fn add_defaults_to_the_entry_channel_and_explicit_channel_wins() {
        // 远程入口（QQ / 官方私聊）缺省回推该通道：缺省投 local 在那边等于设了不响。
        let op = parse_op_with_default(
            &json!({"action": "add", "content": "吃饭", "when": "+1h"}),
            "qq",
        )
        .expect("应解析成功");
        assert_eq!(
            op,
            RemindOp::Add {
                content: "吃饭".into(),
                when: "+1h".into(),
                channel: "qq".into(),
                repeat: None,
                session_key: None,
            }
        );
        // 模型显式指定时以它为准（有人就是想把提醒留在这台机器上）。
        let explicit = parse_op_with_default(
            &json!({"action": "add", "content": "吃饭", "when": "+1h", "channel": "local"}),
            "qq",
        )
        .expect("应解析成功");
        assert_eq!(
            explicit,
            RemindOp::Add {
                content: "吃饭".into(),
                when: "+1h".into(),
                channel: "local".into(),
                repeat: None,
                session_key: None,
            }
        );
    }

    #[tokio::test]
    async fn remote_entry_sends_qq_by_default_and_follows_the_shared_flag() {
        let (scheduler, seen) = recording_scheduler();
        let flag = Arc::new(AtomicBool::new(false));
        let tool = RemindTool::with_remote_flag(Some(scheduler), Arc::clone(&flag));

        tool.execute(json!({"action": "add", "content": "开会", "when": "+30m"}))
            .await
            .expect("终端入口应投 local");
        // 同一个工具实例（会话内不重建注册表）切到远程通道后，缺省随之为 qq。
        *tool.session_key.lock().unwrap() = Some("group:42".into());
        flag.store(true, Ordering::Relaxed);
        tool.execute(json!({"action": "add", "content": "开会", "when": "+30m"}))
            .await
            .expect("远程入口应投 qq");

        let seen = seen.lock().unwrap();
        let channels: Vec<&str> = seen
            .iter()
            .map(|op| match op {
                RemindOp::Add { channel, .. } => channel.as_str(),
                other => panic!("只应有 add：{other:?}"),
            })
            .collect();
        assert_eq!(channels, vec!["local", "qq"]);
    }

    #[test]
    fn add_rejects_empty_fields_and_bad_channel() {
        assert!(matches!(
            parse_op(&json!({"action": "add", "content": "   ", "when": "+2h"})),
            Err(ToolError::MissingArgument("content"))
        ));
        assert!(matches!(
            parse_op(&json!({"action": "add", "content": "喝水", "when": " "})),
            Err(ToolError::MissingArgument("when"))
        ));
        assert!(matches!(
            parse_op(&json!({"action": "add", "content": "喝水", "when": "+2h", "channel": "sms"})),
            Err(ToolError::InvalidArguments(_))
        ));
    }

    #[test]
    fn add_carries_repeat_rule_and_rejects_unknown_rule() {
        // 缺省：只响一次（与迁移 026 的一次性提醒逐字一致）。
        match parse_op(&json!({"action": "add", "content": "吃药", "when": "+1h"}))
            .expect("应解析成功")
        {
            RemindOp::Add { repeat, .. } => assert!(repeat.is_none()),
            other => panic!("应当是 add：{other:?}"),
        }
        // 每天 / 每个工作日：规范化成语义名（大小写不敏感）。
        for (raw, want) in [("daily", "daily"), ("WEEKDAYS", "weekdays"), ("none", "")] {
            match parse_op(
                &json!({"action": "add", "content": "吃药", "when": "+1h", "repeat": raw}),
            )
            .expect("应解析成功")
            {
                RemindOp::Add { repeat, .. } => {
                    if want.is_empty() {
                        assert!(repeat.is_none(), "`{raw}` 应等价于只响一次");
                    } else {
                        assert_eq!(repeat.as_deref(), Some(want));
                    }
                }
                other => panic!("应当是 add：{other:?}"),
            }
        }
        // 不认识的规则当场拒绝，别静默当成一次性。
        assert!(matches!(
            parse_op(
                &json!({"action": "add", "content": "吃药", "when": "+1h", "repeat": "hourly"})
            ),
            Err(ToolError::InvalidArguments(_))
        ));
    }

    #[test]
    fn add_weekly_needs_a_weekday_and_never_guesses_one() {
        // 「每周三交周报」：repeat=weekly + weekday=wed 落成 `weekly:3`
        match parse_op(&json!({
            "action": "add",
            "content": "交周报",
            "when": "+1h",
            "repeat": "weekly",
            "weekday": "wed"
        }))
        .expect("应解析成功")
        {
            RemindOp::Add { repeat, .. } => assert_eq!(repeat.as_deref(), Some("weekly:3")),
            other => panic!("应当是 add：{other:?}"),
        }
        // 大小写 / 全称 / 数字都认；周日可以用 7 或 sun。
        for (raw, want) in [
            ("MON", "weekly:1"),
            ("Sunday", "weekly:7"),
            ("7", "weekly:7"),
        ] {
            match parse_op(&json!({
                "action": "add",
                "content": "交周报",
                "when": "+1h",
                "repeat": "weekly",
                "weekday": raw
            }))
            .expect("应解析成功")
            {
                RemindOp::Add { repeat, .. } => assert_eq!(repeat.as_deref(), Some(want)),
                other => panic!("应当是 add：{other:?}"),
            }
        }
        // 只说「每周」不说周几：当场问清楚，不猜今天。
        assert!(matches!(
            parse_op(
                &json!({"action": "add", "content": "交周报", "when": "+1h", "repeat": "weekly"})
            ),
            Err(ToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            parse_op(&json!({
                "action": "add", "content": "交周报", "when": "+1h",
                "repeat": "weekly", "weekday": "holiday"
            })),
            Err(ToolError::InvalidArguments(_))
        ));
        // weekday 传了却被忽略等于悄悄改用户的意思：非 weekly 时也拒绝。
        assert!(matches!(
            parse_op(&json!({
                "action": "add", "content": "交周报", "when": "+1h",
                "repeat": "daily", "weekday": "wed"
            })),
            Err(ToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            parse_op(&json!({
                "action": "add", "content": "交周报", "when": "+1h", "weekday": "wed"
            })),
            Err(ToolError::InvalidArguments(_))
        ));
    }

    #[test]
    fn add_rejects_overlong_content() {
        let long = "字".repeat(MAX_CONTENT_CHARS + 1);
        assert!(matches!(
            parse_op(&json!({"action": "add", "content": long, "when": "+2h"})),
            Err(ToolError::InvalidArguments(_))
        ));
        // 恰好 500 字仍然合法（边界不放宽也不收紧）
        let exact = "字".repeat(MAX_CONTENT_CHARS);
        assert!(parse_op(&json!({"action": "add", "content": exact, "when": "+2h"})).is_ok());
    }

    #[test]
    fn list_limit_is_bounded_and_rejects_non_positive() {
        assert_eq!(
            parse_op(&json!({"action": "list"})).unwrap(),
            RemindOp::List {
                all: false,
                limit: DEFAULT_LIST_LIMIT
            }
        );
        assert_eq!(
            parse_op(&json!({"action": "list", "limit": 999, "all": true})).unwrap(),
            RemindOp::List {
                all: true,
                limit: MAX_LIST_LIMIT
            }
        );
        assert!(matches!(
            parse_op(&json!({"action": "list", "limit": 0})),
            Err(ToolError::InvalidArguments(_))
        ));
    }

    #[test]
    fn cancel_requires_id_and_unknown_action_is_rejected() {
        assert!(matches!(
            parse_op(&json!({"action": "cancel"})),
            Err(ToolError::MissingArgument("id"))
        ));
        assert!(matches!(
            parse_op(&json!({"action": "snooze"})),
            Err(ToolError::InvalidArguments(_))
        ));
    }

    #[tokio::test]
    async fn wired_tool_passes_validated_op_to_backend() {
        let (scheduler, seen) = recording_scheduler();
        let tool = RemindTool::new(Some(scheduler));
        let out = tool
            .execute(
                json!({"action": "add", "content": "交报告", "when": "+30m", "channel": "both"}),
            )
            .await
            .expect("接线后应成功");
        assert_eq!(out, "好了");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[RemindOp::Add {
                content: "交报告".into(),
                when: "+30m".into(),
                channel: "both".into(),
                repeat: None,
                session_key: None,
            }]
        );
    }

    #[tokio::test]
    async fn unwired_tool_fails_honestly_without_claiming_success() {
        let tool = RemindTool::new(None);
        let err = tool
            .execute(json!({"action": "add", "content": "交报告", "when": "+30m"}))
            .await
            .expect_err("未接线必须报错");
        let text = err.to_string();
        assert!(text.contains("没有"), "错误文案须说明没记下来: {text}");
        // 描述也要如实披露未接线，避免模型以为已经设好
        assert!(tool.definition().description.contains("未接线"));
    }

    #[tokio::test]
    async fn backend_error_is_surfaced_verbatim() {
        let f: RemindFn = Arc::new(|_op, _| {
            Box::pin(async { Err("无法解析提醒时间 `soon`".to_string()) })
        });
        let tool = RemindTool::new(Some(f));
        let err = tool
            .execute(json!({"action": "add", "content": "交报告", "when": "soon"}))
            .await
            .expect_err("后端失败要冒泡");
        assert!(err.to_string().contains("无法解析提醒时间"));
    }

    #[tokio::test]
    async fn add_carries_the_session_key_so_it_can_ring_back_where_it_was_set() {
        let (scheduler, seen) = recording_scheduler();
        let flag = Arc::new(AtomicBool::new(true));
        let key = Arc::new(Mutex::new(None));
        let tool =
            RemindTool::with_remote_flag_and_session(Some(scheduler), flag, Arc::clone(&key));

        assert!(tool.execute(json!({"action":"list"})).await.is_err());
        assert!(seen.lock().unwrap().is_empty());

        // 入口取用 Agent 时拨上会话键：设下的提醒记住「在哪儿设的」。
        *key.lock().unwrap() = Some("group:931409187".to_string());
        tool.execute(json!({"action": "add", "content": "交报告", "when": "+30m"}))
            .await
            .expect("应成功");
        match &seen.lock().unwrap()[0] {
            RemindOp::Add { session_key, .. } => {
                assert_eq!(session_key.as_deref(), Some("group:931409187"))
            }
            other => panic!("应当是 add：{other:?}"),
        }

        // list 的身份通过独立的回调参数传递。
        tool.execute(json!({"action": "list"}))
            .await
            .expect("应成功");
        assert!(matches!(seen.lock().unwrap()[1], RemindOp::List { .. }));
    }

    #[test]
    fn schema_lists_four_actions_and_requires_action() {
        let schema: Value =
            serde_json::from_str(REMIND_INPUT_SCHEMA).expect("schema 必须合法 JSON");
        assert_eq!(schema["required"], json!(["action"]));
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(["add", "list", "cancel", "reschedule"])
        );
        assert_eq!(
            schema["properties"]["channel"]["enum"],
            json!(["local", "qq", "both"])
        );
        // 重复规则：三档语义 +「不重复」；weekly 必须配 weekday，
        // 库里的检查约束（迁移 030）与 `normalize_repeat` 同源。
        assert_eq!(
            schema["properties"]["repeat"]["enum"],
            json!(["none", "daily", "weekdays", "weekly"])
        );
        assert_eq!(
            schema["properties"]["weekday"]["enum"],
            json!(["mon", "tue", "wed", "thu", "fri", "sat", "sun"])
        );
    }

    #[test]
    fn reschedule_needs_id_and_when_and_keeps_them_verbatim() {
        let op = parse_op(&json!({
            "action": "reschedule",
            "id": "  6f1a2b3c-0000-4000-8000-000000000000  ",
            "when": " +10m "
        }))
        .expect("应解析成功");
        assert_eq!(
            op,
            RemindOp::Reschedule {
                id: "6f1a2b3c-0000-4000-8000-000000000000".into(),
                when: "+10m".into(),
            }
        );
        // 改期必须知道改哪一条与改到什么时候：缺一项就说清楚缺什么，
        // 别让模型猜「是不是已经改好了」。
        assert!(matches!(
            parse_op(&json!({"action": "reschedule", "when": "+10m"})),
            Err(ToolError::MissingArgument("id"))
        ));
        assert!(matches!(
            parse_op(&json!({"action": "reschedule", "id": "abc"})),
            Err(ToolError::MissingArgument("when"))
        ));
        assert!(matches!(
            parse_op(&json!({"action": "reschedule", "id": "  ", "when": "+10m"})),
            Err(ToolError::MissingArgument("id"))
        ));
    }

    #[tokio::test]
    async fn reschedule_reaches_the_backend_without_a_session_key() {
        let (scheduler, seen) = recording_scheduler();
        let key: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let tool = RemindTool::with_remote_flag_and_session(
            Some(scheduler),
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&key),
        );
        *key.lock().unwrap() = Some("private:9".to_string());
        tool.execute(json!({"action": "reschedule", "id": "p1", "when": "in 2h"}))
            .await
            .expect("应成功");
        // 改期只动 due_at：不新建行，因此不带会话键（它已存在库里那一行上）。
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[RemindOp::Reschedule {
                id: "p1".into(),
                when: "in 2h".into(),
            }]
        );
    }
}
