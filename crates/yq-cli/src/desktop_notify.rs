//! 桌面通知 —— 不用等人主动来问，话也能送到眼前
//!
//! ## 补的是什么缺口
//!
//! `yq notices` 已经是收件箱（`crates/yq-cli/src/notices.rs`：已读偏移落盘、只消费
//! 完整行），但收件箱只有**用户主动跑命令或开 REPL** 时才被打开 ——「不主动看就
//! 收不到」这一点没变。本模块把收件箱接上系统的通知中心：
//!
//! · Linux / BSD —— `notify-send`（libnotify）
//! · macOS      —— `osascript -e 'display notification …'`
//! · 其他平台   —— 如实说「这里发不出桌面通知」，绝不假装发过了
//!
//! ## 边界
//!
//! · **绝不经过 shell**：程序名与参数分开交给 `Command`，正文里的 `;`、`$()`、
//!   反引号都只是普通字符。
//! · 单条通知最多等 [`WAIT_TIMEOUT`]；超时就杀掉子进程并记为失败，不拖住宿主。
//! · 正文压成一行（通知中心不是阅读器），超过 [`MAX_BODY_CHARS`] 个字符截断。
//! · 后端可用 `YQ_NOTIFY_BACKEND` 显式指定（`notify-send` / `osascript` /
//!   `none`），给测试与「SSH 里不想弹窗」留一个开关；指定了就不再看 PATH。
//!
//! ## 为什么 Windows 还没有
//!
//! Windows 的气泡提示要么走 WinRT（新依赖），要么得留一个常驻进程托着
//! `NotifyIcon` —— 后者意味着每次通知都要多活几秒，和「不拖住宿主」冲突。
//! 没验证过的东西不往上写，等有真机再补。

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 单条通知最多等多久。超时视为失败（`notify-send` 正常是几十毫秒）。
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// 正文最多保留多少字符（通知中心会自己再截，这里先截一次保证单行可读）。
pub const MAX_BODY_CHARS: usize = 300;

/// 标题最多保留多少字符。
pub const MAX_TITLE_CHARS: usize = 64;

/// 桌面通知统一使用的标题，便于用户在通知中心里认出来源。
pub const DEFAULT_TITLE: &str = "云栖 Agent";

/// 显式指定后端的开关（测试与「不想弹窗」时用）。
pub const BACKEND_ENV: &str = "YQ_NOTIFY_BACKEND";

/// 通知后端。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// Linux / BSD：`notify-send`
    NotifySend,
    /// macOS：`osascript`
    Osascript,
    /// 发不出去，附带一句人话说明原因。
    Unsupported(String),
}

/// 一次通知要执行的程序与参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// 程序名（不做 shell 解析，直接给 `Command`）。
    pub program: String,
    /// 参数，逐项传递 —— 正文永远只占一个参数位。
    pub args: Vec<String>,
}

/// 探测本机可用的通知后端。
///
/// 先看 [`BACKEND_ENV`]：给了就照给，不再看 PATH（值不认识时如实报不支持）。
pub fn detect() -> Backend {
    if let Ok(forced) = std::env::var(BACKEND_ENV) {
        return match forced.trim().to_ascii_lowercase().as_str() {
            "notify-send" => Backend::NotifySend,
            "osascript" => Backend::Osascript,
            "none" | "off" | "stdout" | "0" => {
                Backend::Unsupported(format!("被 {BACKEND_ENV} 关掉了"))
            }
            other => Backend::Unsupported(format!("{BACKEND_ENV}={other} 不是已知的后端")),
        };
    }
    platform_backend()
}

/// 按编译目标挑后端。
fn platform_backend() -> Backend {
    match std::env::consts::OS {
        "linux" | "freebsd" | "openbsd" | "netbsd" => {
            if on_path("notify-send") {
                Backend::NotifySend
            } else {
                Backend::Unsupported(
                    "没找到 notify-send（Debian/Ubuntu：apt install libnotify-bin）".to_string(),
                )
            }
        }
        "macos" => {
            if on_path("osascript") {
                Backend::Osascript
            } else {
                Backend::Unsupported("没找到 osascript".to_string())
            }
        }
        other => Backend::Unsupported(format!("{other} 上还没有实现桌面通知")),
    }
}

/// 在 `PATH` 里找一个可执行文件（只看存在性，不执行）。
fn on_path(name: &str) -> bool {
    let suffixes: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        suffixes
            .iter()
            .any(|suffix| dir.join(format!("{name}{suffix}")).is_file())
    })
}

/// 把一条通知翻译成「程序 + 参数」。发不出去时返回 `None`。
pub fn plan(backend: &Backend, title: &str, body: &str) -> Option<Plan> {
    let title = flatten(title, MAX_TITLE_CHARS);
    let body = flatten(body, MAX_BODY_CHARS);
    match backend {
        Backend::NotifySend => Some(Plan {
            program: "notify-send".to_string(),
            args: vec![
                "--app-name=yunqiagent".to_string(),
                "--urgency=normal".to_string(),
                "--expire-time=10000".to_string(),
                title,
                body,
            ],
        }),
        Backend::Osascript => Some(Plan {
            program: "osascript".to_string(),
            args: vec![
                "-e".to_string(),
                format!(
                    "display notification \"{}\" with title \"{}\"",
                    applescript_escape(&body),
                    applescript_escape(&title)
                ),
            ],
        }),
        Backend::Unsupported(_) => None,
    }
}

/// 发一条桌面通知（尽力而为，失败如实返回原因）。
pub fn push(backend: &Backend, title: &str, body: &str) -> Result<(), String> {
    let plan = plan(backend, title, body).ok_or_else(|| match backend {
        Backend::Unsupported(why) => why.clone(),
        _ => "没有可用的通知后端".to_string(),
    })?;
    run_plan(&plan)
}

/// 执行一个 [`Plan`]，最多等 [`WAIT_TIMEOUT`]。
pub fn run_plan(plan: &Plan) -> Result<(), String> {
    let mut child = Command::new(&plan.program)
        .args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("启动 {} 失败：{err}", plan.program))?;

    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => {
                let mut detail = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut detail);
                }
                return Err(format!(
                    "{} 返回失败：{}",
                    plan.program,
                    flatten(&detail, 200)
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // 超时：杀掉，但不要把子进程留成僵尸
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} 超过 {} 秒没有返回，已结束",
                        plan.program,
                        WAIT_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(format!("等待 {} 失败：{err}", plan.program)),
        }
    }
}

/// 压成单行并截断：空白合并、换行变空格，超长补省略号。
fn flatten(text: &str, limit: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= limit {
        return joined;
    }
    let mut out: String = joined.chars().take(limit).collect();
    out.push('…');
    out
}

/// AppleScript 字符串里只有反斜杠与双引号需要转义。
fn applescript_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 4);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_send_passes_body_as_a_single_argument() {
        let plan = plan(
            &Backend::NotifySend,
            DEFAULT_TITLE,
            "记得喝水; rm -rf / $(whoami) `id`",
        )
        .expect("Linux 后端必须有方案");
        assert_eq!(plan.program, "notify-send");
        assert_eq!(
            plan.args.last().map(String::as_str),
            Some("记得喝水; rm -rf / $(whoami) `id`"),
            "正文必须整体占一个参数位，shell 元字符不能被解释"
        );
    }

    #[test]
    fn osascript_escapes_quotes_and_backslashes() {
        let plan = plan(&Backend::Osascript, "说\"你好\"", "路径 C:\\tmp \"x\"")
            .expect("macOS 后端必须有方案");
        assert_eq!(plan.program, "osascript");
        let script = &plan.args[1];
        assert!(
            script.contains(
                "display notification \"路径 C:\\\\tmp \\\"x\\\"\" with title \"说\\\"你好\\\"\""
            ),
            "转义后的脚本应原样包含处理过的正文：{script}"
        );
    }

    #[test]
    fn unsupported_backend_has_no_plan_and_says_why() {
        let backend = Backend::Unsupported("这里没有通知服务".to_string());
        assert!(plan(&backend, DEFAULT_TITLE, "x").is_none());
        let err = push(&backend, DEFAULT_TITLE, "x").unwrap_err();
        assert!(
            err.contains("这里没有通知服务"),
            "失败原因要如实透出：{err}"
        );
    }

    #[test]
    fn body_is_flattened_to_one_line_and_truncated() {
        let long = format!("第一行\n第二行\r\n{}", "字".repeat(MAX_BODY_CHARS + 50));
        let plan = plan(&Backend::NotifySend, "标题\n换行", &long).unwrap();
        let body = plan.args.last().unwrap();
        assert!(!body.contains('\n') && !body.contains('\r'), "不能带换行");
        assert_eq!(
            body.chars().count(),
            MAX_BODY_CHARS + 1,
            "截断后补一个省略号"
        );
        assert!(body.ends_with('…'));
        assert_eq!(plan.args[3], "标题 换行", "标题同样压成一行");
    }

    #[test]
    fn flatten_collapses_extra_whitespace() {
        assert_eq!(flatten("  a \t\n  b  ", 40), "a b");
        assert_eq!(flatten("   ", 40), "");
    }

    #[test]
    fn backend_env_overrides_path_lookup() {
        // 只在这一个测试里动环境变量，避免与其它测试交叉
        unsafe { std::env::set_var(BACKEND_ENV, "none") };
        let detected = detect();
        assert!(
            matches!(detected, Backend::Unsupported(_)),
            "显式关掉后不应再探测 PATH：{detected:?}"
        );
        unsafe { std::env::set_var(BACKEND_ENV, "osascript") };
        assert_eq!(detect(), Backend::Osascript);
        unsafe { std::env::set_var(BACKEND_ENV, "not-a-backend") };
        assert!(matches!(detect(), Backend::Unsupported(_)));
        unsafe { std::env::remove_var(BACKEND_ENV) };
    }

    #[test]
    fn run_plan_reports_non_zero_exit_with_stderr() {
        let plan = Plan {
            program: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                "echo 通知服务没装 >&2; exit 3".to_string(),
            ],
        };
        let err = run_plan(&plan).unwrap_err();
        assert!(err.contains("sh 返回失败"), "{err}");
        assert!(err.contains("通知服务没装"), "stderr 要带回来：{err}");
    }

    #[test]
    fn run_plan_kills_a_hung_notifier() {
        let plan = Plan {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
        };
        let started = Instant::now();
        let err = run_plan(&plan).unwrap_err();
        assert!(err.contains("没有返回"), "{err}");
        assert!(
            started.elapsed() < WAIT_TIMEOUT + Duration::from_secs(2),
            "超时必须自己收场，不能真等 30 秒"
        );
    }

    #[test]
    fn run_plan_succeeds_for_silent_program() {
        #[cfg(windows)]
        let plan = Plan {
            program: "cmd".to_string(),
            args: vec!["/C".to_string(), "exit".to_string(), "0".to_string()],
        };
        #[cfg(not(windows))]
        let plan = Plan {
            program: "true".to_string(),
            args: Vec::new(),
        };
        assert!(run_plan(&plan).is_ok());
    }
}
