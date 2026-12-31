//! 通知收件箱 —— 把不在时产生的通知拿到前台
//!
//! ## 它补的是什么缺口
//!
//! Life 循环与定时提醒会把要说的内容落盘到 `~/.yunqiagent/notices/`
//! （`yq_life::reminders::write_local_notice`），但**没有任何前台入口读它**：
//! `yq life remind list` 看的是还没到点的提醒，不是已经送达的通知。结果是
//! 桌面上的人只有打开 QQ 才看得到主动消息，CLI / TUI 用户一律错过。
//!
//! 这个模块把那个目录当成一个**收件箱**：记录每个文件已经读到哪一行，下次
//! 只拿新的；读过的偏移写在 `notices/.seen.json`，重启不重复念旧消息。
//!
//! ## 边界
//!
//! · 只读 `reminders-*.md`，别的文件一概不碰。
//! · 只消费**完整行**（末尾没换行的半行留在原地，避免读到写一半的内容）。
//! · 偏移文件损坏时按「全部未读」处理，不会因为状态文件坏了就丢通知。
//! · 单次最多返回 [`MAX_UNSEEN_LINES`] 行，剩下的行偏移不前移，下次继续。

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 单次最多取多少行。超出的留在文件里，下次再取。
pub const MAX_UNSEEN_LINES: usize = 50;

/// 通知文件名前缀（与 `yq_life::reminders::write_local_notice` 一致）。
const NOTICE_PREFIX: &str = "reminders-";

/// 已读偏移文件名（隐藏文件，不参与通知列表）。
const SEEN_FILE: &str = ".seen.json";

/// 记账读取的锁文件名（隐藏文件，不以 `reminders-` 开头，不参与通知列表）。
const LOCK_FILE: &str = ".seen.lock";

/// 每个通知文件已经消费到的字节偏移。
#[derive(Debug, Default, Serialize, Deserialize)]
struct SeenState {
    #[serde(default)]
    files: BTreeMap<String, u64>,
}

/// 本地通知收件箱。
#[derive(Debug, Clone)]
pub struct Inbox {
    dir: PathBuf,
}

/// 对锁文件加排他 advisory 锁（阻塞直到拿到）；句柄关闭时自动释放。
#[cfg(unix)]
fn lock_exclusive(file: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: fd 来自仍然存活的 `file`，flock 只改内核里这把锁的状态。
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// 非 Unix/非 Windows 平台无 flock/share_mode：退化为无锁。
#[cfg(not(any(unix, windows)))]
fn lock_exclusive(_file: &fs::File) -> io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn open_lock_file_exclusive(lock_path: &Path) -> io::Result<Option<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;

    const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(2);
    const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
    let started = std::time::Instant::now();

    loop {
        match fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(lock_path)
        {
            Ok(file) => return Ok(Some(file)),
            Err(err) if matches!(err.raw_os_error(), Some(32) | Some(33)) => {
                if started.elapsed() >= MAX_WAIT {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("等待通知收件箱锁超时: {}", lock_path.display()),
                    ));
                }
                std::thread::sleep(RETRY_INTERVAL);
            }
            Err(_) => return Ok(None),
        }
    }
}

impl Inbox {
    /// 用默认通知目录（`~/.yunqiagent/notices`）建收件箱。
    pub fn default_inbox() -> Self {
        Self::new(yq_life::reminders::default_notices_dir())
    }

    /// 指定目录（测试用）。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// 收件箱目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 取未读通知并记账（调用后这些行就算读过了）。
    ///
    /// 目录不存在视为「还没有任何通知」，不报错。
    pub fn take_unseen(&self, limit: usize) -> io::Result<Vec<String>> {
        self.read_unseen(limit, true)
    }

    /// 只看一眼未读通知，**不记账**（下次调用还会拿到同样的行）。
    ///
    /// 给「读一眼但不该把消息吃掉」的入口用：只读的看板、HTTP 接口的默认行为。
    /// 谁先决定「这就是看到的」，谁再调 [`Inbox::take_unseen`]。
    pub fn peek_unseen(&self, limit: usize) -> io::Result<Vec<String>> {
        self.read_unseen(limit, false)
    }

    /// 取未读的公共实现：`commit` 决定要不要把偏移写回去。
    fn read_unseen(&self, limit: usize, commit: bool) -> io::Result<Vec<String>> {
        // 记账的读取是「读偏移 → 读文件 → 写回偏移」的整体：并发的 consume
        // 若不串行，会把同一批通知发两次，还可能在共用的临时文件上互相踩，
        // 把 .seen.json 删掉。用目录里的锁文件跨线程、跨进程串行整个过程。
        let _guard = if commit { self.lock_state()? } else { None };
        self.read_unseen_locked(limit, commit)
    }

    /// 对收件箱目录加排他锁，返回的文件句柄被丢弃时自动解锁。
    /// 目录不存在时先建出来；建不出来（例如只读）就不加锁，交给后续读写如实报错。
    fn lock_state(&self) -> io::Result<Option<fs::File>> {
        if let Err(err) = fs::create_dir_all(&self.dir)
            && err.kind() != io::ErrorKind::AlreadyExists
        {
            return Ok(None);
        }
        let lock_path = self.dir.join(LOCK_FILE);
        #[cfg(windows)]
        {
            open_lock_file_exclusive(&lock_path)
        }
        #[cfg(not(windows))]
        {
            let file = match fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
            {
                Ok(file) => file,
                Err(_) => return Ok(None),
            };
            lock_exclusive(&file)?;
            Ok(Some(file))
        }
    }

    fn read_unseen_locked(&self, limit: usize, commit: bool) -> io::Result<Vec<String>> {
        let limit = limit.clamp(1, MAX_UNSEEN_LINES);
        let mut state = self.load_state();
        let mut out = Vec::new();
        let mut changed = false;

        for name in self.notice_files()? {
            if out.len() >= limit {
                break;
            }
            let path = self.dir.join(&name);
            let content = match fs::read(&path) {
                Ok(bytes) => bytes,
                // 刚被清理掉的文件：跳过，不失败
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let offset = state
                .files
                .get(&name)
                .copied()
                .unwrap_or(0)
                .min(content.len() as u64) as usize;
            let tail = &content[offset..];
            // 只消费到最后一个换行：末尾的半行可能正在写入
            let complete_end = match tail.iter().rposition(|b| *b == b'\n') {
                Some(pos) => pos + 1,
                None => continue,
            };
            let text = String::from_utf8_lossy(&tail[..complete_end]);
            let mut cursor = offset as u64;
            for line in text.split_inclusive('\n') {
                if out.len() >= limit {
                    break;
                }
                cursor += line.len() as u64;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                out.push(trimmed.to_string());
            }
            if cursor > offset as u64 {
                state.files.insert(name, cursor);
                changed = true;
            }
        }

        if changed && commit {
            self.save_state(&state)?;
        }
        Ok(out)
    }

    /// 列出通知文件（`reminders-*.md`，按文件名排序 —— 名字里带日期）。
    fn notice_files(&self) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with(NOTICE_PREFIX) && name.ends_with(".md") {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    fn state_path(&self) -> PathBuf {
        self.dir.join(SEEN_FILE)
    }

    fn load_state(&self) -> SeenState {
        // 损坏或不存在都当作「全部未读」：宁可重复念，也不丢通知
        fs::read_to_string(self.state_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save_state(&self, state: &SeenState) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let path = self.state_path();
        // 临时文件名带进程号与序号：即使有别的写入方没走锁，也不会共用同一个临时文件，
        // 更不会在 rename 失败后的退路里把对方刚写好的 .seen.json 删掉。
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = self
            .dir
            .join(format!("{SEEN_FILE}.{}.{seq}.tmp", std::process::id()));
        let body = serde_json::to_string(state).map_err(io::Error::other)?;
        fs::write(&tmp, body)?;
        // Windows 上仅在短暂共享冲突时重试 rename，避免直接删掉 .seen.json 留下空窗
        let mut last_err = None;
        for attempt in 0..5 {
            match fs::rename(&tmp, &path) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 4 {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
            }
        }
        if fs::remove_file(&path).is_ok() && fs::rename(&tmp, &path).is_ok() {
            return Ok(());
        }
        let _ = fs::remove_file(&tmp);
        Err(last_err.expect("至少尝试过一次 rename"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_inbox(tag: &str) -> Inbox {
        let dir = std::env::temp_dir().join(format!("yq-notices-{tag}-{}", uuid::Uuid::new_v4()));
        Inbox::new(dir)
    }

    fn append(dir: &Path, name: &str, text: &str) {
        fs::create_dir_all(dir).unwrap();
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(name))
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn first_read_returns_lines_then_second_is_empty() {
        let inbox = temp_inbox("first");
        append(
            inbox.dir(),
            "reminders-2026-12-12.md",
            "- [提醒] 喝水\n- [提醒] 收工\n",
        );
        let first = inbox.take_unseen(10).unwrap();
        assert_eq!(first, vec!["- [提醒] 喝水", "- [提醒] 收工"]);
        let second = inbox.take_unseen(10).unwrap();
        assert!(second.is_empty(), "同一条通知不该被念第二遍");
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn newly_appended_lines_are_returned_next_time() {
        let inbox = temp_inbox("append");
        append(inbox.dir(), "reminders-2026-12-12.md", "- [提醒] 第一条\n");
        assert_eq!(inbox.take_unseen(10).unwrap().len(), 1);
        append(inbox.dir(), "reminders-2026-12-12.md", "- [提醒] 第二条\n");
        assert_eq!(
            inbox.take_unseen(10).unwrap(),
            vec!["- [提醒] 第二条"],
            "追加的行必须能被读到"
        );
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn partial_line_without_newline_is_not_consumed() {
        let inbox = temp_inbox("partial");
        append(
            inbox.dir(),
            "reminders-2026-12-12.md",
            "- [提醒] 完整行\n- [提醒] 半",
        );
        assert_eq!(inbox.take_unseen(10).unwrap(), vec!["- [提醒] 完整行"]);
        // 补齐这一行后，下一次才念它
        append(inbox.dir(), "reminders-2026-12-12.md", "行\n");
        assert_eq!(inbox.take_unseen(10).unwrap(), vec!["- [提醒] 半行"]);
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn limit_leaves_remaining_lines_for_next_time() {
        let inbox = temp_inbox("limit");
        append(inbox.dir(), "reminders-2026-12-12.md", "- a\n- b\n- c\n");
        assert_eq!(inbox.take_unseen(2).unwrap(), vec!["- a", "- b"]);
        assert_eq!(inbox.take_unseen(2).unwrap(), vec!["- c"]);
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn missing_dir_is_empty_not_an_error() {
        let inbox = temp_inbox("missing");
        assert!(inbox.take_unseen(10).unwrap().is_empty());
    }

    #[test]
    fn corrupt_state_falls_back_to_all_unread() {
        let inbox = temp_inbox("corrupt");
        append(inbox.dir(), "reminders-2026-12-12.md", "- 重要提醒\n");
        fs::write(inbox.state_path(), "{ 不是 json").unwrap();
        assert_eq!(inbox.take_unseen(10).unwrap(), vec!["- 重要提醒"]);
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn peek_does_not_advance_the_read_offset() {
        let inbox = temp_inbox("peek");
        append(
            inbox.dir(),
            "reminders-2026-12-12.md",
            "- [提醒] 只读一眼\n",
        );
        assert_eq!(inbox.peek_unseen(10).unwrap(), vec!["- [提醒] 只读一眼"]);
        assert_eq!(
            inbox.peek_unseen(10).unwrap(),
            vec!["- [提醒] 只读一眼"],
            "peek 不能记账：第二次看还是同一条"
        );
        // 真取走之后，peek 也看不到了
        assert_eq!(inbox.take_unseen(10).unwrap(), vec!["- [提醒] 只读一眼"]);
        assert!(inbox.peek_unseen(10).unwrap().is_empty());
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn concurrent_take_unseen_delivers_each_line_once_and_keeps_state() {
        let inbox = temp_inbox("concurrent-take");
        let total = 60;
        let lines: String = (0..total).map(|i| format!("- [提醒] 并发 {i}\n")).collect();
        append(inbox.dir(), "reminders-2026-12-12.md", &lines);
        let got = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..5 {
                        let batch = inbox
                            .take_unseen(MAX_UNSEEN_LINES)
                            .expect("并发取件不应失败");
                        got.lock().unwrap().extend(batch);
                    }
                });
            }
        });
        let got = got.into_inner().unwrap();
        let unique: std::collections::BTreeSet<_> = got.iter().cloned().collect();
        assert_eq!(
            got.len(),
            total,
            "每条通知只能被取走一次，实际取到 {} 条",
            got.len()
        );
        assert_eq!(unique.len(), total);
        assert!(
            inbox.dir().join(SEEN_FILE).exists(),
            ".seen.json 不能在并发写回中丢失"
        );
        assert!(inbox.peek_unseen(MAX_UNSEEN_LINES).unwrap().is_empty());
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn unrelated_files_are_ignored() {
        let inbox = temp_inbox("ignore");
        append(inbox.dir(), "notes.md", "- 不该出现\n");
        append(inbox.dir(), "reminders-2026-12-12.txt", "- 不该出现\n");
        assert!(inbox.take_unseen(10).unwrap().is_empty());
        let _ = fs::remove_dir_all(inbox.dir());
    }
}
