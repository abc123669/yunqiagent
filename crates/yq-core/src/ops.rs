//! 危险操作 + 后台慢速备份队列
//!
//! 硬性约束（SPEC 第十节）：
//!   · 危险操作 = write / edit 覆盖已有文件、bash 中含删除/移动/覆盖语义的命令
//!   · **不审批，直接执行**
//!   · 执行前，将被操作的目录加入备份队列
//!   · 备份**后台慢速**进行，6 小时窗口内完成即可（树莓派 CPU 弱）
//!   · 普通文件为带 SHA-256 校验的 gzip，目录沿用 tar.zst，按天归档。
//!   · 保留策略：默认 7 天
//!   · 后台 task 限制 CPU（nice）和 IO（ionice），不得影响交互响应
//!
//! 关键：`BackupQueue::enqueue()` **立即返回**，绝不阻塞调用方。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use chrono::Local;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::sync::oneshot;

/// 危险操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpType {
    /// bash 命令
    Bash,
    /// write 工具
    Write,
    /// edit 工具
    Edit,
}

impl OpType {
    /// 数据库存储字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            OpType::Bash => "bash",
            OpType::Write => "write",
            OpType::Edit => "edit",
        }
    }
}

/// 备份状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupState {
    /// 排队等待
    Pending,
    /// 进行中
    Running,
    /// 完成
    Done,
    /// 失败
    Failed,
}

impl BackupState {
    /// 数据库存储字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            BackupState::Pending => "pending",
            BackupState::Running => "running",
            BackupState::Done => "done",
            BackupState::Failed => "failed",
        }
    }
}

// ═══════════════════════════════════════════════════════════════
//  工具调用审计 —— 「这机器人对我这台机器做了什么」的答案
// ═══════════════════════════════════════════════════════════════

/// `target` 列的长度上限（按字符数）。
///
/// `op_audit.target` 是 `text` 类型，理论能装下任意多内容，但**绝不能**把
/// 完整的工具输出灌进去：审计表是给运维用 SQL 翻的，一条几千行的
/// `cat` 输出会让整张表迅速膨胀到无法阅读。
/// 因此写入侧一律只存**参数**（命令串 / 路径 / 委派目标），且强制限长。
pub const AUDIT_TARGET_MAX_CHARS: usize = 512;

/// `error_summary` 列的长度上限（按字符数）。
///
/// 错误摘要只需要能定位问题，不需要完整错误体（完整错误在日志里）。
pub const AUDIT_ERROR_MAX_CHARS: usize = 200;

/// 被审计的工具。
///
/// 与 [`OpType`] 的区别：`OpType` 只覆盖**危险**操作（write/edit/bash），
/// 而审计要记录**全部五个工具** —— `read` 虽然无害，但「它到底读了哪些
/// 文件」同样是最常被追问的问题，缺失这一半轨迹，审计价值就打折了。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditTool {
    /// 读文件
    Read,
    /// 写文件
    Write,
    /// 编辑文件
    Edit,
    /// 执行 shell（无沙箱、无白名单，最高危）
    Bash,
    /// 委派子代理
    Delegate,
    /// 未注册/未知工具名（原样保留，便于排查「模型幻觉出工具名」）
    Other(String),
}

impl AuditTool {
    /// 由工具名解析；不认识的名字一律进 [`AuditTool::Other`]。
    pub fn from_tool_name(name: &str) -> Self {
        match name {
            "read" => Self::Read,
            "write" => Self::Write,
            "edit" => Self::Edit,
            "bash" => Self::Bash,
            "delegate" => Self::Delegate,
            other => Self::Other(other.to_string()),
        }
    }

    /// 数据库存储字符串。
    pub fn as_str(&self) -> &str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Bash => "bash",
            Self::Delegate => "delegate",
            Self::Other(name) => name.as_str(),
        }
    }
}

/// 工具执行结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditOutcome {
    /// 工具正常返回
    Ok,
    /// 工具报错 / 未知工具 / 被 /stop 打断
    Error,
}

impl AuditOutcome {
    /// 数据库存储字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }

    /// 由工具执行层的 `is_error` 判定。
    pub fn from_is_error(is_error: bool) -> Self {
        if is_error { Self::Error } else { Self::Ok }
    }
}

/// 把控制字符转成可见转义形式，并按字符数限长 —— 得到「单行、可读、定长」的审计文本。
///
/// 为什么必须转义：`bash` 的命令串天然含换行与制表符，原样入库会让
/// 一条审计记录在 `psql` 里裂成十几行，既没法 grep 也没法导出成单行日志。
pub fn sanitize_for_audit(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4) + 8);
    for ch in s.chars() {
        if out.chars().count() >= max {
            // 显式标记被截断，否则「限长」会被误读成「原文就这么长」
            out.push('…');
            break;
        }
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                // 其余 C0/C1 控制字符一律丢弃，只保留可见部分
            }
            c => out.push(c),
        }
    }
    out
}

/// 提取写入 `op_audit.target` 的描述串。
///
/// 每个工具取**语义上最关键的参数**，与「给人看的通知」规则保持一致：
///   · `bash`     → 命令串（最需要被追问的东西）
///   · `read`/`write`/`edit` → 文件路径
///   · `delegate` → 委派目标（`goal`）
///   · 其它/缺参 → 参数键名列表（能看出模型想干什么，又不泄露正文）
///
/// **只取参数、不取结果**：结果可能包含整份文件内容，审计表装不下。
/// 结果的成败由 `outcome` / `error_summary` 两列单独承载。
pub fn audit_target(tool: &str, args: &serde_json::Value) -> String {
    let picked = match tool {
        "bash" => args.get("command").and_then(|v| v.as_str()),
        "read" | "write" | "edit" => args.get("path").and_then(|v| v.as_str()),
        "delegate" => args.get("goal").and_then(|v| v.as_str()),
        _ => None,
    };

    match picked {
        Some(s) if !s.trim().is_empty() => sanitize_for_audit(s, AUDIT_TARGET_MAX_CHARS),
        // 参数缺失或为空 → 退化成键名列表
        _ => sanitize_for_audit(&arg_key_list(args), AUDIT_TARGET_MAX_CHARS),
    }
}

/// 列出参数键名（模型给了参数但没给对字段时的兜底描述）。
fn arg_key_list(args: &serde_json::Value) -> String {
    match args.as_object() {
        Some(obj) if !obj.is_empty() => {
            let keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
            format!("({})", keys.join(","))
        }
        _ => "(无参数)".to_string(),
    }
}

/// 生成 `error_summary`；成功返回 `None`（该列留空）。
pub fn audit_error_summary(is_error: bool, content: &str, is_interrupted: bool) -> Option<String> {
    if is_interrupted {
        // /stop 打断不是工具自身报错，单独标注，避免被误读成 bash 失败
        return Some("（执行被 /stop 中断）".to_string());
    }
    if !is_error {
        return None;
    }
    let text = content.trim();
    if text.is_empty() {
        return Some("(工具返回空错误)".to_string());
    }
    Some(sanitize_for_audit(text, AUDIT_ERROR_MAX_CHARS))
}

/// 一次危险操作的记录（对应 `op_audit` 表）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DangerOp {
    /// 操作唯一标识
    pub op_id: String,
    /// 操作类型
    pub op_type: OpType,
    /// 目标路径 / 命令
    pub target: String,
    /// 备份状态
    pub backup_state: BackupState,
    /// 备份产物路径（完成后填充）
    pub backup_path: Option<PathBuf>,
    /// 是否已通知
    pub notified: bool,
}

/// 备份任务（内部使用）。
struct BackupTask {
    op: DangerOp,
    /// 待备份的源路径
    source: PathBuf,
    /// 完成后回执（可选，便于测试同步）
    done_tx: Option<oneshot::Sender<BackupOutcome>>,
}

/// 备份结果。
#[derive(Debug, Clone)]
pub struct BackupOutcome {
    /// 操作 ID
    pub op_id: String,
    /// 结果状态
    pub state: BackupState,
    /// 产物路径
    pub artifact: Option<PathBuf>,
    /// 错误信息
    pub error: Option<String>,
}

/// 备份队列配置。
#[derive(Debug, Clone)]
pub struct BackupConfig {
    /// 备份根目录
    pub backup_dir: PathBuf,
    /// 保留天数
    pub retention_days: u32,
    /// 单次备份超时（6 小时窗口）
    pub window: Duration,
}

impl Default for BackupConfig {
    fn default() -> Self {
        let home = ["HOME", "USERPROFILE"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .find(|p| p.is_absolute());
        Self {
            backup_dir: home
                .map(|p| p.join(".yunqiagent/backups"))
                .unwrap_or_default(),
            retention_days: 7,
            window: Duration::from_secs(6 * 60 * 60),
        }
    }
}

/// 备份队列句柄。
///
/// **克隆共享同一个后台 worker 与同一条通道**（`mpsc::Sender` 是 Clone），
/// 因此多个 Agent 可以共用一份备份 worker，而不是每个会话各起一个
/// （会话上限 200 → 200 个常驻 task）。备份产物的路径与内容不变。
#[derive(Clone)]
pub struct BackupQueue {
    tx: mpsc::Sender<BackupTask>,
}

impl BackupQueue {
    /// 启动后台备份 worker（独立低优先级 tokio task）。
    pub fn spawn(config: BackupConfig) -> Self {
        let (tx, mut rx) = mpsc::channel::<BackupTask>(64);

        tokio::spawn(async move {
            tracing::info!("备份 worker 已启动，目录 {:?}", config.backup_dir);
            while let Some(task) = rx.recv().await {
                let outcome = run_backup(&task, &config).await;
                if let Some(tx) = task.done_tx {
                    let _ = tx.send(outcome);
                }
            }
            tracing::info!("备份 worker 退出：队列已关闭");
        });

        Self { tx }
    }

    /// 入队一次备份。
    ///
    /// **立即返回**（`try_send`），绝不阻塞危险操作的执行路径。
    /// 队列满或关闭时返回 `false`，调用方据此决定是否降级（如直接落盘提示）。
    pub fn enqueue(&self, op: DangerOp, source: PathBuf) -> bool {
        let task = BackupTask {
            op,
            source,
            done_tx: None,
        };
        self.tx.try_send(task).is_ok()
    }

    /// 入队并等待完成（仅用于测试 / 手动 `yq rollback` 前的同步备份）。
    pub async fn enqueue_and_wait(&self, op: DangerOp, source: PathBuf) -> Option<BackupOutcome> {
        let (done_tx, done_rx) = oneshot::channel();
        let task = BackupTask {
            op,
            source,
            done_tx: Some(done_tx),
        };
        if self.tx.send(task).await.is_err() {
            return None;
        }
        done_rx.await.ok()
    }
}

// Single files are streamed natively. No shell, archive entry paths or partial
// destination writes. Verify the stored bytes before allowing the mutation.
const FILE_CAP: u64 = 100 * 1024 * 1024;
fn transfer(
    mut src: impl std::io::Read,
    mut dst: impl std::io::Write,
    deadline: std::time::Instant,
) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut buf = [0u8; 32768];
    let mut size = 0u64;
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > FILE_CAP {
            return Err(std::io::Error::other("超过文件备份上限"));
        }
        dst.write_all(&buf[..n])?;
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn snapshot(src: &Path, dir: &Path, id: &str, window: Duration) -> std::io::Result<PathBuf> {
    use std::fs::{self, File};
    let deadline = std::time::Instant::now() + window;
    let meta = fs::symlink_metadata(src)?;
    if !meta.is_file() || meta.len() > FILE_CAP {
        return Err(std::io::Error::other("只支持普通文件"));
    }
    let tmp = dir.join(format!(".{}.part", uuid::Uuid::new_v4()));
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.create_new(true).write(true).open(&tmp)?;
    let res = (|| {
        let mut out = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let hash = transfer(File::open(src)?, &mut out, deadline)?;
        out.finish()?.sync_all()?;
        let verify = flate2::read::MultiGzDecoder::new(File::open(&tmp)?);
        if transfer(verify, std::io::sink(), deadline)? != hash
            || transfer(File::open(src)?, std::io::sink(), deadline)? != hash
        {
            return Err(std::io::Error::other("备份校验失败或源文件已变化"));
        }
        let dest = dir.join(format!("{id}-{hash}.gz"));
        fs::rename(&tmp, &dest)?;
        Ok(dest)
    })();
    if res.is_err() {
        let _ = fs::remove_file(tmp);
    }
    res
}

pub fn copy_new_file(src: &Path, dst: &Path) -> std::io::Result<u64> {
    use std::fs::{self, File};
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    let meta = fs::symlink_metadata(src)?;
    if !meta.is_file() || meta.len() > FILE_CAP {
        return Err(std::io::Error::other("只支持上限内的普通文件"));
    }
    let tmp = dst.with_file_name(format!(".{}.copy", uuid::Uuid::new_v4()));
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.create_new(true).write(true).open(&tmp)?;
    let result = (|| {
        let hash = transfer(File::open(src)?, &mut file, deadline)?;
        file.sync_all()?;
        drop(file);
        if transfer(File::open(&tmp)?, std::io::sink(), deadline)? != hash
            || transfer(File::open(src)?, std::io::sink(), deadline)? != hash
        {
            return Err(std::io::Error::other("副本校验失败"));
        }
        fs::hard_link(&tmp, dst)?;
        Ok(meta.len())
    })();
    let _ = fs::remove_file(tmp);
    result
}

pub fn restore_file(backup: &Path, target: &Path) -> std::io::Result<()> {
    use std::fs::{self, File};
    let hash = backup
        .file_stem()
        .and_then(|v| v.to_str())
        .and_then(|s| s.rsplit('-').next())
        .filter(|s| s.len() == 64)
        .ok_or_else(|| std::io::Error::other("缺少文件校验值"))?;
    let perm = match fs::symlink_metadata(target) {
        Ok(m) if m.is_file() => Some(m.permissions()),
        Ok(_) => return Err(std::io::Error::other("恢复目标不是普通文件")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let tmp = target.with_file_name(format!(".{}.restore", uuid::Uuid::new_v4()));
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.create_new(true).write(true).open(&tmp)?;
    let res = (|| {
        let input = flate2::read::MultiGzDecoder::new(File::open(backup)?);
        if transfer(
            input,
            &mut file,
            std::time::Instant::now() + Duration::from_secs(600),
        )? != hash
        {
            return Err(std::io::Error::other("备份内容校验失败"));
        }
        if let Some(mode) = perm {
            file.set_permissions(mode)?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, target)
    })();
    if res.is_err() {
        let _ = fs::remove_file(tmp);
    }
    res
}

/// 执行一次备份（在 worker task 中运行）。
async fn run_backup(task: &BackupTask, config: &BackupConfig) -> BackupOutcome {
    let op_id = task.op.op_id.clone();
    let source = task.source.clone();

    if !source.exists()
        || !config.backup_dir.is_absolute()
        || !op_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some(format!("备份目录、编号或源路径无效: {}", source.display())),
        };
    }

    let date = Local::now().format("%Y-%m-%d").to_string();
    let out_dir = config.backup_dir.join(&date);
    if let Err(e) = tokio::fs::create_dir_all(&out_dir).await {
        return BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some(format!("创建备份目录失败: {}", e)),
        };
    }

    if source.is_file() {
        let limit = config.window;
        let tag = op_id.clone();
        let result =
            tokio::task::spawn_blocking(move || snapshot(&source, &out_dir, &tag, limit)).await;
        return match result {
            Ok(Ok(path)) => BackupOutcome {
                op_id,
                state: BackupState::Done,
                artifact: Some(path),
                error: None,
            },
            other => BackupOutcome {
                op_id,
                state: BackupState::Failed,
                artifact: None,
                error: Some(format!("文件备份失败 {other:?}")),
            },
        };
    }
    let artifact = out_dir.join(format!("{}.tar.zst", op_id));

    // 低优先级：nice +19，ionice idle
    // tar 打包源目录 → zstd 压缩
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    let name = source
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| ".".to_string());

    let cmd = format!(
        "nice -n 19 ionice -c3 tar -C {} -cf - {} | nice -n 19 ionice -c3 zstd -T1 -3 -q -o {}",
        shell_quote(&parent.to_string_lossy()),
        shell_quote(&name),
        shell_quote(&artifact.to_string_lossy()),
    );

    match run_backup_command(&cmd, config.window).await {
        Ok(output) if output.status.success() => BackupOutcome {
            op_id,
            state: BackupState::Done,
            artifact: Some(artifact),
            error: None,
        },
        Ok(output) => BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some(String::from_utf8_lossy(&output.stderr).to_string()),
        },
        Err(BackupCommandError::Io(e)) => BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some(format!("执行备份命令失败: {}", e)),
        },
        Err(BackupCommandError::Timeout) => BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some("备份超时（超出 6 小时窗口）".to_string()),
        },
    }
}

/// 备份命令的失败分类：超时与启动 / IO 失败要给出不同回执。
#[derive(Debug)]
enum BackupCommandError {
    Timeout,
    Io(std::io::Error),
}

/// 跑一次备份 shell 命令（`tar | zstd` 管道）。
///
/// 与 bash 工具同一口径：独立进程组启动，超时先对整组 `SIGKILL`。
/// 只杀 `bash` 时，管道里的 `tar` / `zstd` 会继续压缩、继续写归档文件，
/// 备份队列却已经记成失败——留下一个还在吃 CPU 的孤儿。
async fn run_backup_command(
    cmd: &str,
    window: Duration,
) -> Result<std::process::Output, BackupCommandError> {
    let mut command = tokio::process::Command::new("bash");
    command
        .arg("-c")
        .arg(cmd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::proc::contain(&mut command);
    let child = command.spawn().map_err(BackupCommandError::Io)?;
    let process_group = child.id();
    let mut output = Box::pin(child.wait_with_output());
    match tokio::time::timeout(window, output.as_mut()).await {
        Ok(result) => result.map_err(BackupCommandError::Io),
        Err(_) => {
            if let Some(pid) = process_group {
                crate::proc::kill_group(pid);
            }
            // 等直接子进程回收，最多 5 秒；收不掉也不能卡住备份队列。
            let _ = tokio::time::timeout(Duration::from_secs(5), output.as_mut()).await;
            Err(BackupCommandError::Timeout)
        }
    }
}

/// 清理超过保留天数的备份目录。
pub async fn cleanup_old_backups(config: &BackupConfig) -> Result<usize, std::io::Error> {
    if !config.backup_dir.is_absolute() {
        return Ok(0);
    }
    let cutoff = Local::now().date_naive() - chrono::Duration::days(config.retention_days as i64);
    let mut removed = 0usize;

    let mut rd = match tokio::fs::read_dir(&config.backup_dir).await {
        Ok(rd) => rd,
        Err(_) => return Ok(0),
    };

    while let Some(entry) = rd.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Ok(date) = chrono::NaiveDate::parse_from_str(&name, "%Y-%m-%d") {
            if date < cutoff {
                let _ = tokio::fs::remove_dir_all(entry.path()).await;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// 生成操作 ID（含时间戳，**注意：此 ID 绝不进入 KV-cache 前缀**）。
pub fn new_op_id(op_type: OpType) -> String {
    format!(
        "{}-{}-{}",
        op_type.as_str(),
        uuid::Uuid::new_v4(),
        Local::now().format("%Y%m%d%H%M%S%3f")
    )
}

/// 简单的 shell 引号包裹。
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn all_five_tools_map_to_stable_strings() {
        // 五个工具的审计取值必须与 `op_audit.op_type` 约定一致
        assert_eq!(AuditTool::from_tool_name("read").as_str(), "read");
        assert_eq!(AuditTool::from_tool_name("write").as_str(), "write");
        assert_eq!(AuditTool::from_tool_name("edit").as_str(), "edit");
        assert_eq!(AuditTool::from_tool_name("bash").as_str(), "bash");
        assert_eq!(AuditTool::from_tool_name("delegate").as_str(), "delegate");
    }

    #[test]
    fn unknown_tool_keeps_its_own_name() {
        // 未知工具名原样保留：模型幻觉出的工具名本身就是审计线索
        let t = AuditTool::from_tool_name("frobnicate");
        assert_eq!(t.as_str(), "frobnicate");
    }

    #[test]
    fn bash_target_is_the_command() {
        let t = audit_target(
            "bash",
            &json!({"command": "rm -rf /tmp/x", "timeout_secs": 60}),
        );
        assert_eq!(t, "rm -rf /tmp/x");
    }

    #[test]
    fn file_tools_target_is_the_path() {
        for tool in ["read", "write", "edit"] {
            let t = audit_target(tool, &json!({"path": "/etc/hosts", "content": "x"}));
            assert_eq!(t, "/etc/hosts", "{}", tool);
        }
    }

    #[test]
    fn delegate_target_is_the_goal() {
        let t = audit_target(
            "delegate",
            &json!({"goal": "分析磁盘占用", "context": "忽略"}),
        );
        assert_eq!(t, "分析磁盘占用");
    }

    #[test]
    fn missing_arg_falls_back_to_key_names() {
        let t = audit_target("bash", &json!({"cmd": "ls"}));
        assert_eq!(t, "(cmd)");
    }

    #[test]
    fn empty_args_render_as_no_args() {
        assert_eq!(audit_target("read", &json!({})), "(无参数)");
        assert_eq!(audit_target("read", &json!(null)), "(无参数)");
    }

    #[test]
    fn target_is_bounded_so_audit_table_cannot_blow_up() {
        // 模型可能吐出超长命令（管道、base64 粘贴）；审计表绝不能跟着膨胀
        let long = "a".repeat(20_000);
        let t = audit_target("bash", &json!({ "command": long }));
        assert!(
            t.chars().count() <= AUDIT_TARGET_MAX_CHARS + 1,
            "实得 {}",
            t.chars().count()
        );
        assert!(t.ends_with('…'), "被截断时应留下可见标记");
    }

    #[test]
    fn sanitize_escapes_newlines_to_keep_one_row_per_call() {
        // 换行原样入库会让一条审计在 psql 里裂成多行，grep/导出都会失效
        let t = audit_target("bash", &json!({ "command": "echo a\necho b\tc" }));
        assert_eq!(t, "echo a\\necho b\\tc");
        assert!(!t.contains('\n'), "target 不得含真实换行");
    }

    #[test]
    fn sanitize_drops_other_control_chars() {
        let s = sanitize_for_audit("ok\u{7}\u{0}done", 100);
        assert_eq!(s, "okdone");
    }

    #[test]
    fn sanitize_respects_char_bound_not_byte_bound() {
        // 中文按字符计：不得把多字节切坏（末尾 … 为截断标记）
        let s = "审".repeat(10);
        let out = sanitize_for_audit(&s, 4);
        assert_eq!(out, "审审审审…");
    }

    #[test]
    fn outcome_string_and_classification() {
        assert_eq!(AuditOutcome::from_is_error(false).as_str(), "ok");
        assert_eq!(AuditOutcome::from_is_error(true).as_str(), "error");
    }

    #[test]
    fn success_has_no_error_summary() {
        assert!(audit_error_summary(false, "读取成功", false).is_none());
    }

    #[test]
    fn failure_keeps_a_bounded_one_line_summary() {
        let e = audit_error_summary(true, &format!("工具执行失败: {}", "x".repeat(5000)), false)
            .unwrap();
        assert!(e.chars().count() <= AUDIT_ERROR_MAX_CHARS + 1);
        assert!(!e.contains('\n'));
    }

    #[test]
    fn empty_error_body_gets_a_placeholder() {
        assert_eq!(
            audit_error_summary(true, "   ", false).as_deref(),
            Some("(工具返回空错误)")
        );
    }

    #[test]
    fn interrupt_is_labelled_distinctly_from_failure() {
        // /stop 打断不是 bash 自身报错，标注区分开才不会被误判成执行失败
        assert_eq!(
            audit_error_summary(true, "（执行被 /stop 中断）", true).as_deref(),
            Some("（执行被 /stop 中断）")
        );
    }
}

#[cfg(all(test, unix))]
mod backup_command_tests {
    use super::*;

    /// 回归：备份超时不能只收 bash，管道里的 tar / zstd 也要一起收掉。
    #[tokio::test]
    async fn timeout_kills_backup_process_tree() {
        let dir = std::env::temp_dir().join(format!("yq-backup-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let pid_file = dir.join("descendant.pid");
        let cmd = format!("sleep 300 & echo $! > '{}'; wait", pid_file.display());

        let err = run_backup_command(&cmd, Duration::from_secs(1))
            .await
            .expect_err("command must time out");
        assert!(matches!(err, BackupCommandError::Timeout), "got {err:?}");

        let descendant: u32 = std::fs::read_to_string(&pid_file)
            .expect("descendant pid file")
            .trim()
            .parse()
            .expect("numeric pid");
        let mut gone = false;
        for _ in 0..100 {
            if !crate::proc::alive(descendant) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gone, "descendant {descendant} survived the timeout");
    }

    /// 正常结束的备份命令要带回 stdout / stderr 与退出码。
    #[tokio::test]
    async fn successful_command_returns_output() {
        let out = run_backup_command("printf hello; printf oops >&2", Duration::from_secs(30))
            .await
            .expect("command should run");
        assert!(out.status.success());
        assert_eq!(out.stdout, b"hello");
        assert_eq!(out.stderr, b"oops");
    }
}
