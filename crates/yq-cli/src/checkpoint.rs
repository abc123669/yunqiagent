//! 单机 Agent 任务检查点。
//!
//! # 目标
//!
//! Agent 在执行长时间任务时，把**可恢复状态**持久化下来，使进程崩溃后能够
//! 恢复「已完成的操作 / 未完成的操作 / 当前阶段」，而不是从零重跑。
//!
//! # 实现
//!
//! 采用 **append-only JSONL + fsync**：
//!
//! - 每条记录是一次工具调用前后的状态快照；
//! - 写入后立即 `sync_data()`，保证崩溃不会留下半截行；
//! - 读取时跳过撕裂的末行，只认最后一条**完整**记录。
//!
//! # 边界（勿夸大）
//!
//! - **不回滚**已完成的外部副作用。恢复时把「已完成但结果未知」的操作标记为
//!   `unknown`，交由上层决定是否重放；绝不自动重放可能有副作用的操作。
//! - 不做任意 Bash 脚本的副作用静态分析（那部分由 `agent.rs` 的备份保护覆盖，
//!   且其覆盖范围本身有限）。
//! - 检查点只保存**摘要**（工具名 + 参数预览 + 结果），不保存完整 transcript，
//!   避免把整段对话混入持久化层。
//! - 落盘前用 `yq-redact` 抹掉参数预览、备注、待办和 provider 里的凭据。
//!   已有文件不回写。恢复读到的是脱敏后的摘要，本来也不会自动重放。
//!
//! # 背景
//!
//! 此前单机 Agent 的 `OpJournal`、todo、working_history、provider/output 预算
//! 全部是进程内状态，崩溃即丢。本模块提供第一个真实可用的持久化检查点基础。

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 默认检查点目录（相对用户配置目录）。
pub const DEFAULT_CHECKPOINT_DIR: &str = "checkpoints";

/// 单条检查点记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CheckpointRecord {
    /// 任务标识（同一任务的多次检查点共享）。
    pub task_id: String,
    /// 当前阶段（如 `planning` / `executing` / `verifying`）。
    pub phase: String,
    /// 事件发生时间（Unix 毫秒）。
    pub occurred_at_ms: u64,
    /// 当前待办列表（已完成项以 `[x]` 前缀表示）。
    pub todo: Vec<String>,
    /// 已确认完成的工具调用摘要。
    pub completed_tools: Vec<ToolCallSummary>,
    /// 「已开始但结果未知」的工具调用——恢复时必须人工/对账确认，不能自动重放。
    pub pending_tool: Option<ToolCallSummary>,
    /// 当前模型供应商（base_url + model）。
    pub provider: String,
    /// 已消耗的输出 token（用于恢复后继续受预算约束）。
    pub output_tokens_used: u64,
    /// 人类可读备注（如「正在执行 bash」）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 工具调用摘要。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCallSummary {
    /// 工具名（`read` / `bash` / `write` / `edit` / `todo` / `delegate` …）。
    pub tool: String,
    /// 参数预览（截断，避免把大参数整段落盘）。
    pub arguments_preview: String,
    /// 结果：`ok` / `error` / `unknown`。
    pub outcome: String,
}

impl ToolCallSummary {
    /// 构造一条摘要，参数预览最多保留 [`ARGUMENTS_PREVIEW_CHARS`] 字符。
    pub fn new(tool: impl Into<String>, arguments: impl AsRef<str>, outcome: &str) -> Self {
        // 先对完整参数脱敏，再截成预览。反过来做时，截断点可能落在
        // URL userinfo 的 @ 之前，URL 凭据规则认不出残片，
        // 密码前缀会原样进检查点 JSONL。
        let redacted = yq_redact::redact_secrets(arguments.as_ref());
        let arguments = redacted.as_str();
        let preview = if arguments.chars().count() > ARGUMENTS_PREVIEW_CHARS {
            let cut: String = arguments
                .chars()
                .take(ARGUMENTS_PREVIEW_CHARS - 1)
                .collect();
            format!("{cut}…")
        } else {
            arguments.to_string()
        };
        Self {
            tool: tool.into(),
            arguments_preview: preview,
            outcome: outcome.to_string(),
        }
    }
}

/// 参数预览上限（字符）。
pub const ARGUMENTS_PREVIEW_CHARS: usize = 200;

/// 一个任务的检查点存储。
///
/// 线程安全：内部用 `Mutex` 串行化写入，避免并发工具调用交错写坏文件。
///
/// 除 `save` 外，`path` / `load_latest` / `load_all` 是供恢复路径与运维查看
/// 使用的公开 API（单测与 `yunqiagent checkpoint` 均调用）；`cargo check`
/// 不编译 `#[cfg(test)]` 与外部二进制，故这里显式声明为有意保留。
#[allow(dead_code)]
#[derive(Debug)]
pub struct CheckpointStore {
    dir: PathBuf,
    task_id: String,
    file: Mutex<File>,
}

/// 校验检查点 `task_id`：必须非空且仅含单文件名安全字符 `[A-Za-z0-9_.-]`，
/// 拒绝 `/`、`\`、`..`、NUL 等路径穿越字符。
fn validate_task_id(task_id: &str) -> std::io::Result<()> {
    if task_id.is_empty()
        || task_id == "."
        || task_id == ".."
        || task_id.contains("..")
        || !task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("非法的检查点 task_id: {task_id:?}"),
        ));
    }
    Ok(())
}

#[allow(dead_code)]
impl CheckpointStore {
    /// 在 `dir` 下为 `task_id` 打开（或新建）检查点文件。
    ///
    /// 目录权限收紧到 0700，文件 0600（Windows 上由 ACL 尽力而为）。
    pub fn open(dir: impl AsRef<Path>, task_id: impl Into<String>) -> std::io::Result<Self> {
        let task_id = task_id.into();
        validate_task_id(&task_id)?;
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let path = dir.join(format!("{task_id}.jsonl"));
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self {
            dir,
            task_id,
            file: Mutex::new(file),
        })
    }

    /// 当前检查点文件路径。
    pub fn path(&self) -> PathBuf {
        self.dir.join(format!("{}.jsonl", self.task_id))
    }

    /// 本存储对应的任务标识。
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// 追加一条记录并 fsync。
    ///
    /// 崩溃安全性：`write_all` + `sync_data` 在同一把锁内完成，因此要么整条落盘、
    /// 要么完全不落盘，不会出现半截 JSON 行被后续读取误认为完整记录。
    pub fn save(&self, record: &CheckpointRecord) -> std::io::Result<()> {
        if record.task_id != self.task_id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "检查点 task_id 不匹配：文件 {}，记录 {}",
                    self.task_id, record.task_id
                ),
            ));
        }
        let line = serde_json::to_string(record)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        // 内存中的 record 不改。文件才是会留下来的那份，凭据在这一步抹掉。
        // 先整段序列化再脱敏，避免先截断把凭据切成规则对不上的残片。
        let line = yq_redact::redact_json_body(&line);
        let mut guard = self.file.lock().expect("检查点文件锁未中毒");
        guard.write_all(line.as_bytes())?;
        guard.write_all(b"\n")?;
        guard.sync_data()?;
        Ok(())
    }

    /// 读取最后一个**完整**记录。
    ///
    /// 从后往前找最后一条能解析的 JSON 行：撕裂的末行会被跳过，而不是让整个
    /// 检查点报废。
    pub fn load_latest(&self) -> std::io::Result<Option<CheckpointRecord>> {
        let path = self.path();
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut lines: Vec<String> = BufReader::new(file).lines().collect::<Result<_, _>>()?;
        // 从后往前找第一条可解析的完整行。
        for line in lines.drain(..).rev() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<CheckpointRecord>(line) {
                return Ok(Some(record));
            }
            // 解析失败的行视为撕裂末行，继续往前找。
        }
        Ok(None)
    }

    /// 读取全部记录（按时间顺序）。
    pub fn load_all(&self) -> std::io::Result<Vec<CheckpointRecord>> {
        load_records(self.path())
    }

    /// 当前时间戳（Unix 毫秒）。
    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// 只读加载某个检查点文件的全部记录。
///
/// 与 [`CheckpointStore::load_all`] 不同：**不打开/创建**文件，因此可用于
/// `checkpoint` 这类纯查看命令，不会为从未写过的任务凭空建文件。
pub fn load_records(path: impl AsRef<Path>) -> std::io::Result<Vec<CheckpointRecord>> {
    let file = match File::open(path.as_ref()) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<CheckpointRecord>(line) {
            out.push(record);
        }
    }
    Ok(out)
}

/// 便于测试/调用方构造记录。
pub fn record(task_id: &str, phase: &str, todo: Vec<String>) -> CheckpointRecord {
    CheckpointRecord {
        task_id: task_id.to_string(),
        phase: phase.to_string(),
        occurred_at_ms: CheckpointStore::now_ms(),
        todo,
        completed_tools: Vec::new(),
        pending_tool: None,
        provider: String::new(),
        output_tokens_used: 0,
        note: None,
    }
}

/// 便捷：把 todo 列表渲染为检查点用的字符串形式。
/// 单测覆盖；恢复路径接入后即被生产调用。
#[allow(dead_code)]
pub fn render_todo(todo: &[(bool, String)]) -> Vec<String> {
    todo.iter()
        .map(|(done, text)| format!("{} {}", if *done { "[x]" } else { "[ ]" }, text))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yq-checkpoint-{}-{name}", uuid_like()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn uuid_like() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        format!(
            "{:x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = temp_dir("roundtrip");
        let store = CheckpointStore::open(&dir, "task-1").unwrap();
        let mut rec = record(
            "task-1",
            "executing",
            vec!["[ ] 读文件".to_string(), "[ ] 改代码".to_string()],
        );
        rec.completed_tools
            .push(ToolCallSummary::new("read", r#"{"path":"/tmp/a"}"#, "ok"));
        rec.provider = "http://127.0.0.1:3000/v1:deepseek-chat".into();
        rec.output_tokens_used = 1234;
        store.save(&rec).unwrap();

        let loaded = store.load_latest().unwrap().expect("应能读到记录");
        assert_eq!(loaded.task_id, "task-1");
        assert_eq!(loaded.phase, "executing");
        assert_eq!(loaded.todo.len(), 2);
        assert_eq!(loaded.completed_tools.len(), 1);
        assert_eq!(loaded.completed_tools[0].tool, "read");
        assert_eq!(loaded.completed_tools[0].outcome, "ok");
        assert_eq!(loaded.output_tokens_used, 1234);
    }

    #[test]
    fn torn_last_line_is_skipped_not_fatal() {
        let dir = temp_dir("torn");
        let store = CheckpointStore::open(&dir, "task-2").unwrap();
        store
            .save(&record("task-2", "planning", vec!["[ ] a".to_string()]))
            .unwrap();

        // 模拟崩溃：直接追加半截 JSON 行（未经 save，绕过 fsync 保护）。
        {
            let mut f = OpenOptions::new().append(true).open(store.path()).unwrap();
            f.write_all(b"{\"task_id\":\"task-2\",\"phase\":\"executi")
                .unwrap();
        }

        let loaded = store.load_latest().unwrap().expect("应跳过撕裂末行");
        assert_eq!(loaded.phase, "planning");
    }

    #[test]
    fn missing_file_loads_none() {
        let dir = temp_dir("missing");
        let store = CheckpointStore::open(&dir, "task-3").unwrap();
        // 文件存在但为空（刚创建）
        assert!(store.load_latest().unwrap().is_none());
    }

    #[test]
    fn save_rejects_mismatched_task_id() {
        let dir = temp_dir("mismatch");
        let store = CheckpointStore::open(&dir, "task-4").unwrap();
        let err = store.save(&record("other-task", "x", vec![])).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn append_preserves_history() {
        let dir = temp_dir("append");
        let store = CheckpointStore::open(&dir, "task-5").unwrap();
        store
            .save(&record("task-5", "planning", vec!["[ ] a".to_string()]))
            .unwrap();
        store
            .save(&record(
                "task-5",
                "executing",
                vec!["[x] a".to_string(), "[ ] b".to_string()],
            ))
            .unwrap();
        let all = store.load_all().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].phase, "planning");
        assert_eq!(all[1].phase, "executing");
        let latest = store.load_latest().unwrap().unwrap();
        assert_eq!(latest.phase, "executing");
    }

    #[test]
    fn arguments_preview_is_truncated() {
        // 带空格的普通长文本。单个超长的纯字母数字串会被裸凭据规则整段抹掉，
        // 那样测不到「超长时截断并加省略号」。
        let long = "word ".repeat(ARGUMENTS_PREVIEW_CHARS);
        let summary = ToolCallSummary::new("bash", long.as_str(), "ok");
        assert!(summary.arguments_preview.chars().count() <= ARGUMENTS_PREVIEW_CHARS);
        assert!(summary.arguments_preview.ends_with('…'));
    }

    #[test]
    fn arguments_preview_is_redacted_before_truncation() {
        // 回归：长密码把 URL userinfo 的 @ 推到预览上限之外时，
        // 先截断再脱敏会把密码前缀原样写进检查点。
        let password = "Ab3xY9".repeat(ARGUMENTS_PREVIEW_CHARS / 3);
        let arguments =
            format!(r#"{{"command":"curl https://user:{password}@api.example.com/v1"}}"#);
        let summary = ToolCallSummary::new("bash", arguments.as_str(), "ok");
        assert!(
            !summary.arguments_preview.contains(&"Ab3xY9".repeat(3)),
            "{}",
            summary.arguments_preview
        );
        assert!(
            summary.arguments_preview.contains("[REDACTED]"),
            "{}",
            summary.arguments_preview
        );
        assert!(summary.arguments_preview.chars().count() <= ARGUMENTS_PREVIEW_CHARS);

        // 落盘路径同样不能留下残片。
        let dir = temp_dir("preview-redact");
        let store = CheckpointStore::open(&dir, "task-preview").unwrap();
        let mut rec = record("task-preview", "executing", Vec::new());
        rec.completed_tools.push(summary);
        store.save(&rec).unwrap();
        let raw = fs::read_to_string(store.path()).unwrap();
        assert!(!raw.contains(&"Ab3xY9".repeat(3)), "{raw}");
    }

    #[test]
    fn render_todo_marks_done_items() {
        let rendered = render_todo(&[(true, "完成 A".into()), (false, "做 B".into())]);
        assert_eq!(rendered[0], "[x] 完成 A");
        assert_eq!(rendered[1], "[ ] 做 B");
    }

    #[test]
    fn save_redacts_secrets_and_keeps_multiline_notes() {
        let dir = temp_dir("redact");
        let store = CheckpointStore::open(&dir, "task-redact").unwrap();
        let mut rec = record(
            "task-redact",
            "executing",
            vec!["token: s3cr3tvalue".to_string(), "[ ] 读文件".to_string()],
        );
        rec.completed_tools.push(ToolCallSummary::new(
            "bash",
            r#"{"command":"curl https://user:pass@api.example.com/v1"}"#,
            "ok",
        ));
        rec.provider = "https://user:pass@api.example.com/v1:deepseek-chat".into();
        rec.note = Some("line1\npassword: hunter2\nline3".into());
        store.save(&rec).unwrap();

        let raw = fs::read_to_string(store.path()).unwrap();
        assert!(!raw.contains("s3cr3tvalue"), "{raw}");
        assert!(!raw.contains("user:pass"), "{raw}");
        assert!(!raw.contains("hunter2"), "{raw}");
        assert!(raw.contains("[REDACTED]"), "{raw}");
        assert!(raw.contains("读文件"), "{raw}");

        let loaded = store.load_latest().unwrap().expect("应能读到脱敏后的记录");
        let note = loaded.note.expect("note");
        assert!(note.contains("line1\n"), "{note}");
        assert!(note.contains("\nline3"), "{note}");
        assert!(!note.contains("hunter2"), "{note}");
        assert_eq!(loaded.todo[1], "[ ] 读文件");
        assert!(
            !loaded.provider.contains("user:pass"),
            "{}",
            loaded.provider
        );
        assert!(
            !loaded.completed_tools[0]
                .arguments_preview
                .contains("user:pass"),
            "{}",
            loaded.completed_tools[0].arguments_preview
        );
    }

    #[test]
    fn open_rejects_unsafe_task_ids_and_accepts_sanitized_keys() {
        let dir = temp_dir("task-id-guard");
        for bad in [
            "",
            ".",
            "..",
            "../evil",
            "..\\evil",
            "a/b",
            "a\\b",
            "a..b",
            "bad\0id",
            "group:123",
        ] {
            let err = CheckpointStore::open(&dir, bad).unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "{bad:?} 应被拒绝"
            );
        }
        assert!(CheckpointStore::open(&dir, "c2c_AA_bb-1.2").is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn open_enforces_0700_dir_and_0600_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let store = CheckpointStore::open(&dir, "task-perms").unwrap();
        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }
}
