//! 会话映射 —— 群 / 私聊会话键 → agent 会话 UUID。
//!
//! 同一 QQ 会话的多轮对话必须映射到同一个 agent 会话，才能共享历史与记忆。
//! 映射关系**持久化到磁盘**（JSON），进程重启后不丢上下文。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use uuid::Uuid;

/// 会话映射表。
///
/// 内部用 `BTreeMap`（**保序**）而非 `HashMap` —— 序列化结果稳定，
/// 便于人工检视与版本控制；且与 SPEC 的「禁无序集合」纪律一致。
pub struct SessionMap {
    /// 会话键 → 会话 UUID
    map: BTreeMap<String, Uuid>,
    /// 持久化路径
    path: PathBuf,
}

impl SessionMap {
    /// Strict open for services: a corrupt identity mapping must not be
    /// interpreted as "first start" and overwritten on the next message.
    pub fn try_open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let map = match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice::<BTreeMap<String, Uuid>>(&data)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        if map
            .values()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != map.len()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "QQ 会话映射有重复身份，请检查备份",
            ));
        }
        Ok(Self { map, path })
    }

    /// Compatibility for callers that cannot propagate I/O errors. Never
    /// overwrite a damaged map. Production callers use try_open directly.
    pub fn open(path: impl AsRef<Path>) -> Self {
        Self::try_open(path).unwrap_or_else(|_| {
            tracing::error!("QQ 会话映射不可读，拒绝写回");
            Self {
                map: BTreeMap::new(),
                path: PathBuf::new(),
            }
        })
    }

    pub fn try_get_or_create(&mut self, key: &str) -> std::io::Result<Uuid> {
        if let Some(id) = self.get(key) {
            return Ok(id);
        }
        let id = Uuid::new_v4();
        self.map.insert(key.to_string(), id);
        if let Err(e) = self.save() {
            self.map.remove(key);
            return Err(e);
        }
        Ok(id)
    }

    pub fn get_or_create(&mut self, key: &str) -> Uuid {
        self.try_get_or_create(key).unwrap_or_else(|_| {
            tracing::error!("QQ 会话映射未保存");
            *self.map.entry(key.to_owned()).or_insert_with(Uuid::new_v4)
        })
    }

    /// 仅查询，不新建。
    pub fn get(&self, key: &str) -> Option<Uuid> {
        self.map.get(key).copied()
    }

    /// 重置某个会话（下次说话开新会话）。
    pub fn reset(&mut self, key: &str) {
        if self.try_reset(key).is_err() {
            tracing::error!("QQ 会话重置未保存");
        }
    }

    pub fn try_reset(&mut self, key: &str) -> std::io::Result<()> {
        if let Some(old) = self.map.remove(key)
            && let Err(e) = self.save()
        {
            self.map.insert(key.to_string(), old);
            return Err(e);
        }
        Ok(())
    }

    /// 当前会话数量。
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// 落盘（原子写：先写临时文件再 rename）。
    fn save(&self) -> std::io::Result<()> {
        use std::io::Write;
        if self.path.as_os_str().is_empty() {
            return Err(std::io::Error::other("没有可写会话映射"));
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.map)?;
        let tmp = self.path.with_extension(format!("{}.tmp", Uuid::new_v4()));
        let mut file = std::fs::File::create_new(&tmp)?;
        let result = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        let result = result.and_then(|_| std::fs::rename(&tmp, &self.path));
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "yq_qq_sessionmap_test_{}_{}.json",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn damaged_map_is_not_replaced_on_next_message() {
        let path = tmp_path("damaged");
        std::fs::write(&path, "truncated").unwrap();
        assert!(SessionMap::try_open(&path).is_err());
        let mut map = SessionMap::open(&path);
        map.get_or_create("private:7");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "truncated");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn same_key_returns_same_uuid() {
        let path = tmp_path("same");
        let mut map = SessionMap::open(&path);
        let a = map.get_or_create("group:931409187");
        let b = map.get_or_create("group:931409187");
        assert_eq!(a, b);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn mapping_persists_across_reopen() {
        let path = tmp_path("persist");
        let id = {
            let mut map = SessionMap::open(&path);
            map.get_or_create("private:10001")
        };
        let reopened = SessionMap::open(&path);
        assert_eq!(reopened.get("private:10001"), Some(id));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reset_clears_mapping() {
        let path = tmp_path("reset");
        let mut map = SessionMap::open(&path);
        map.get_or_create("group:1");
        assert_eq!(map.len(), 1);
        map.reset("group:1");
        assert_eq!(map.len(), 0);
        let _ = std::fs::remove_file(&path);
    }
}
