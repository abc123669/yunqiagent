//! A failed append is not necessarily an empty append. Once any bytes may be
//! visible, the sender cannot safely schedule an automatic second copy.
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(super) enum Failure {
    NotWritten(io::Error),
    Unconfirmed(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::NotWritten(error)
    }
}

impl Failure {
    pub(super) fn into_io(self) -> io::Error {
        match self {
            Self::NotWritten(e) | Self::Unconfirmed(e) => e,
        }
    }

    pub(super) fn share_error(self) -> String {
        match self {
            Self::NotWritten(e) => format!("写本地通知失败: {e}"),
            Self::Unconfirmed(_) => crate::REMOTE_UNCONFIRMED.into(),
        }
    }
}

fn record<W: Write>(
    writer: &mut W,
    bytes: &[u8],
    sync: impl FnOnce(&W) -> io::Result<()>,
) -> Result<(), Failure> {
    let mut accepted = 0;
    while accepted < bytes.len() {
        let error = match writer.write(&bytes[accepted..]) {
            Ok(0) => io::ErrorKind::WriteZero.into(),
            Ok(n) => {
                accepted += n;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => e,
        };
        return Err(if accepted == 0 {
            Failure::NotWritten(error)
        } else {
            Failure::Unconfirmed(error)
        });
    }
    sync(writer).map_err(Failure::Unconfirmed)
}

// The foreground's three-second budget includes up to twenty records and
// their SQL round trips. Never park a blocking task indefinitely on flock.
const LOCK_WAIT: Duration = Duration::from_millis(60);

fn live(pending: &impl Fn() -> bool) -> io::Result<()> {
    if pending() {
        Ok(())
    } else {
        Err(io::Error::other("通知任务已取消"))
    }
}

fn acquire(file: &fs::File, start: Instant, pending: &impl Fn() -> bool) -> io::Result<()> {
    loop {
        live(pending)?;
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::Error(e)) => return Err(e),
            Err(fs::TryLockError::WouldBlock) => {
                let left = LOCK_WAIT.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "本地收件箱正忙"));
                }
                std::thread::sleep(left.min(Duration::from_millis(2)));
            }
        }
    }
}

pub(super) fn append(dir: &Path, line: &str) -> Result<PathBuf, Failure> {
    append_if(dir, line, || true)
}

pub(super) async fn append_async(dir: &Path, line: String) -> Result<PathBuf, Failure> {
    // Dropping a JoinHandle doesn't stop spawn_blocking. Keep an explicit
    // cancellation signal until admission; once bytes may exist, finish sync.
    let dir = dir.to_owned();
    let (probe, permit) = tokio::sync::oneshot::channel::<()>();
    let result =
        tokio::task::spawn_blocking(move || append_if(&dir, &line, || !probe.is_closed())).await;
    drop(permit);
    result.unwrap_or_else(|_| Err(Failure::Unconfirmed(io::Error::other("本地通知写入中断"))))
}

fn append_if(dir: &Path, line: &str, pending: impl Fn() -> bool) -> Result<PathBuf, Failure> {
    live(&pending)?;
    fs::create_dir_all(dir)?;
    let start = Instant::now();
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let single = line.replace(['\n', '\r'], " ");
    let bytes = format!("- {}\n", single.trim_end());
    // The inbox consumes only complete lines. Completing a previous writer's
    // torn last line would merge two messages and make a fragment look whole.
    // Preserve it for inspection and use a bounded, later-sorting segment.
    for part in 0..=8 {
        let suffix = if part == 0 {
            String::new()
        } else {
            format!(".part-{part:02}")
        };
        let path = dir.join(format!("reminders-{day}{suffix}.md"));
        let mut options = OpenOptions::new();
        options.create(true).read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        acquire(&file, start, &pending)?;
        let empty = file.metadata()?.len() == 0;
        if !empty {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last != [b'\n'] {
                continue;
            }
        }
        live(&pending)?;
        record(&mut file, bytes.as_bytes(), |f| {
            f.sync_all()?;
            #[cfg(target_os = "linux")]
            if empty {
                fs::File::open(dir)?.sync_all()?;
            }
            Ok(())
        })?;
        return Ok(path);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "本地通知分段均有未写完的末行，请先核对",
    )
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_queued_append_does_not_run_later() {
        let dir = std::env::temp_dir().join(format!("yq-queued-{}", uuid::Uuid::new_v4()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let (started, active) = tokio::sync::oneshot::channel();
            let busy = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            active.await.unwrap();
            tokio::select! {
                biased;
                _ = append_async(&dir, "不应写入".into()) => panic!("writing slot is occupied"),
                _ = std::future::ready(()) => {}
            }
            release.send(()).unwrap();
            busy.await.unwrap();
        });
        drop(runtime); // waits until all blocking work has drained
        assert!(!dir.exists());
    }

    struct Cut {
        left: usize,
        accepted: Vec<u8>,
        zero: bool,
    }

    impl Write for Cut {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let n = self.left.min(bytes.len()).min(3);
            if n == 0 && !self.zero {
                return Err(io::Error::other("test write interruption"));
            }
            self.accepted.extend(&bytes[..n]);
            self.left -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn every_short_write_boundary_distinguishes_no_effect_from_uncertainty() {
        let bytes = "- [提醒] 手记\n".as_bytes();
        for zero in [false, true] {
            for left in 0..bytes.len() {
                let mut cut = Cut {
                    left,
                    accepted: vec![],
                    zero,
                };
                let error = record(&mut cut, bytes, |_| {
                    panic!("incomplete records must not sync")
                })
                .unwrap_err();
                assert_eq!(cut.accepted, bytes[..left]);
                assert_eq!(matches!(error, Failure::NotWritten(_)), left == 0);
                assert_eq!(error.share_error() == crate::REMOTE_UNCONFIRMED, left > 0);
            }
        }
    }

    #[test]
    fn a_complete_write_without_confirmed_sync_is_not_retryable() {
        let mut output = Vec::new();
        let err = record(&mut output, b"done\n", |_| {
            Err(io::Error::other("test sync failure"))
        })
        .unwrap_err();
        assert!(matches!(err, Failure::Unconfirmed(_)));
        assert_eq!(output, b"done\n");
        let mut slow = Cut {
            left: 5,
            accepted: vec![],
            zero: false,
        };
        record(&mut slow, b"done\n", |_| Ok(())).unwrap();
        assert_eq!(slow.accepted, output);
    }
}
