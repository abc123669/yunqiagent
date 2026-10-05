//! 危险操作 + 后台慢速备份队列
//!
//! 硬性约束（SPEC 第十节）：
//!   · 危险操作 = write / edit 覆盖已有文件、bash 中含删除/移动/覆盖语义的命令
//!   · **不审批，直接执行**
//!   · 执行前，将被操作的目录加入备份队列
//!   · 备份**后台慢速**进行，6 小时窗口内完成即可（树莓派 CPU 弱）
//!   · 压缩（zstd），按天归档：`~/.yunqiagent/backups/YYYY-MM-DD/<op_id>.tar.zst`
//!   · 保留策略：默认 7 天
//!   · 后台 task 限制 CPU（nice）和 IO（ionice），不得影响交互响应
//!
//! 关键：`BackupQueue::enqueue()` **立即返回**，绝不阻塞调用方。

use std::path::{Path, PathBuf};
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
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        Self {
            backup_dir: PathBuf::from(home).join(".yunqiagent/backups"),
            retention_days: 7,
            window: Duration::from_secs(6 * 60 * 60),
        }
    }
}

/// 备份队列句柄。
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
    pub async fn enqueue_and_wait(
        &self,
        op: DangerOp,
        source: PathBuf,
    ) -> Option<BackupOutcome> {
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

/// 执行一次备份（在 worker task 中运行）。
async fn run_backup(task: &BackupTask, config: &BackupConfig) -> BackupOutcome {
    let op_id = task.op.op_id.clone();
    let source = task.source.clone();

    if !source.exists() {
        return BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some(format!("源路径不存在: {}", source.display())),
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

    let fut = tokio::process::Command::new("bash")
        .arg("-c")
        .arg(&cmd)
        .output();

    match tokio::time::timeout(config.window, fut).await {
        Ok(Ok(output)) if output.status.success() => BackupOutcome {
            op_id,
            state: BackupState::Done,
            artifact: Some(artifact),
            error: None,
        },
        Ok(Ok(output)) => BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some(String::from_utf8_lossy(&output.stderr).to_string()),
        },
        Ok(Err(e)) => BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some(format!("执行备份命令失败: {}", e)),
        },
        Err(_) => BackupOutcome {
            op_id,
            state: BackupState::Failed,
            artifact: None,
            error: Some("备份超时（超出 6 小时窗口）".to_string()),
        },
    }
}

/// 清理超过保留天数的备份目录。
pub async fn cleanup_old_backups(config: &BackupConfig) -> Result<usize, std::io::Error> {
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
        "{}-{}",
        op_type.as_str(),
        Local::now().format("%Y%m%d%H%M%S%3f")
    )
}

/// 简单的 shell 引号包裹。
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
