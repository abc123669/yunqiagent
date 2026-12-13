//! 本地通知收件箱。按原始字节记录已消费的完整行，命令行与 TUI 共用读游标。
//! 读写游标时锁住单独的锁文件，避免替换状态文件后锁还落在旧 inode 上。

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 单次最多取多少行。超出的留在文件里，下次再取。
pub const MAX_UNSEEN_LINES: usize = 50;

/// 通知文件名前缀（与 `yq_life::reminders::write_local_notice` 一致）。
const NOTICE_PREFIX: &str = "reminders-";

/// 已读偏移文件名（隐藏文件，不参与通知列表）。
const SEEN_FILE: &str = ".seen.json";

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
        let limit = limit.clamp(1, MAX_UNSEEN_LINES);
        if !self.dir.try_exists()? {
            return Ok(Vec::new());
        }
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join(".seen.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(Vec::new()),
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
        let mut state = self.load_state();
        let mut out = Vec::new();
        let mut changed = false;
        for name in self.notice_files()? {
            if out.len() >= limit {
                break;
            }
            let mut file = match fs::File::open(self.dir.join(&name)) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let size = file.metadata()?.len();
            let offset = state.files.get(&name).copied().unwrap_or_default();
            if offset == size {
                continue;
            }
            // 截断后从头读；长年积累的旧通知不应每轮全部读入内存。
            let mut cursor = if offset > size { 0 } else { offset };
            file.seek(SeekFrom::Start(cursor))?;
            let mut reader = BufReader::new(file);
            let mut bytes = Vec::new();
            while out.len() < limit {
                bytes.clear();
                reader.read_until(b'\n', &mut bytes)?;
                if !bytes.ends_with(b"\n") {
                    break;
                }
                // 损坏的 UTF-8 只影响显示，替换字符的编码长度不能推进文件游标。
                cursor += bytes.len() as u64;
                let text = String::from_utf8_lossy(&bytes);
                if !text.trim().is_empty() {
                    out.push(text.trim().to_string());
                }
            }
            if cursor != offset {
                state.files.insert(name, cursor);
                changed = true;
            }
        }

        if changed {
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
        let tmp = self.dir.join(format!("{SEEN_FILE}.tmp"));
        let body = serde_json::to_string(state).map_err(io::Error::other)?;
        fs::write(&tmp, body)?;
        // 替换失败时保留原游标，不能先删掉用户的已读记录。
        fs::rename(&tmp, &path)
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
    fn unrelated_files_are_ignored() {
        let inbox = temp_inbox("ignore");
        append(inbox.dir(), "notes.md", "- 不该出现\n");
        append(inbox.dir(), "reminders-2026-12-12.txt", "- 不该出现\n");
        assert!(inbox.take_unseen(10).unwrap().is_empty());
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn corrupted_utf8_and_truncation_do_not_consume_unread_lines() {
        let inbox = temp_inbox("cursor");
        let name = "reminders-2026-12-12.md";
        fs::create_dir_all(inbox.dir()).unwrap();
        let path = inbox.dir().join(name);
        fs::write(&path, b"- \xff\n- second\n").unwrap();
        assert_eq!(inbox.take_unseen(1).unwrap().len(), 1);
        assert_eq!(inbox.take_unseen(1).unwrap(), ["- second"]);
        fs::write(&path, "- new\n").unwrap();
        assert_eq!(inbox.take_unseen(1).unwrap(), ["- new"]);
        let _ = fs::remove_dir_all(inbox.dir());
    }

    #[test]
    fn simultaneous_frontends_do_not_repeat_the_same_unread_batch() {
        use std::sync::{Arc, Barrier};
        let inbox = temp_inbox("parallel");
        append(inbox.dir(), "reminders-2026-12-12.md", "- one\n- two\n");
        let ready = Arc::new(Barrier::new(12));
        let workers: Vec<_> = (0..12)
            .map(|_| {
                let inbox = inbox.clone();
                let ready = ready.clone();
                std::thread::spawn(move || {
                    ready.wait();
                    inbox.take_unseen(10).unwrap()
                })
            })
            .collect();
        let all: Vec<_> = workers
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();
        assert_eq!(all, ["- one", "- two"]);
        let _ = fs::remove_dir_all(inbox.dir());
    }
}
