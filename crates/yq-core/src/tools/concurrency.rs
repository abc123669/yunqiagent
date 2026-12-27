// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 工具并发安全分类器与保序贪心批次划分器（Fail-Closed Concurrency Partitioner）。
//!
//! 面向单轮多工具调用并行调度：
//! - 严格遵循 **Fail-Closed 默认安全原则**：任何未知工具、格式畸形参数、缺失动作或无法静态证明
//!   只读的 shell 命令一律归类为 [`ConcurrencyMode::ExclusiveMutating`]（串行独占执行）；
//! - 仅对可静态证明无副作用的纯只读工具与只读子动作返回 [`ConcurrencyMode::ReadOnlyConcurrent`]；
//! - [`partition_tool_calls`] 严格保持原始调用顺序，将连续只读段按 `max_concurrent` 分块并发执行，
//!   遇到任意写/变更工具立即切出独立串行批次，确保读写语义与顺序因果完全等价于顺序执行。

use serde_json::Value;

/// 单次工具调用的并发安全分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConcurrencyMode {
    /// 可证明无副作用的只读调用，允许在同批次内与其他只读调用并发执行。
    ReadOnlyConcurrent,
    /// 可能修改本地状态、文件系统、远端状态或无法静态证明只读，必须独占串行执行。
    ExclusiveMutating,
}

/// 划分后的工具执行批次。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBatch {
    /// `true` 表示批内索引可并发执行；`false` 表示必须独占串行执行（通常为单个索引）。
    pub concurrent: bool,
    /// 对应原始 `calls` 切片中的下标，严格保序。
    pub indices: Vec<usize>,
}

/// 对单次工具调用进行 Fail-Closed 并发安全分类。
///
/// 任何未知工具名、非 JSON 对象参数、缺失或非法 `action`，以及无法静态证明只读的 `bash` 命令
/// 一律返回 [`ConcurrencyMode::ExclusiveMutating`]。
pub fn classify_tool_concurrency(tool_name: &str, args: &Value) -> ConcurrencyMode {
    let Some(obj) = args.as_object() else {
        // 参数畸形（非 JSON 对象）一律 fail-closed
        return ConcurrencyMode::ExclusiveMutating;
    };

    match tool_name {
        // 纯只读工具
        "read" | "search" | "fetch" | "time" | "timezone" | "repo_map" | "deep_research" => {
            ConcurrencyMode::ReadOnlyConcurrent
        }

        // 多动作工具：仅白名单只读子动作允许并发
        "memory" => match obj.get("action").and_then(Value::as_str) {
            Some("search" | "list" | "history" | "archived") => ConcurrencyMode::ReadOnlyConcurrent,
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "todo" => match obj.get("action").and_then(Value::as_str) {
            Some("read") => ConcurrencyMode::ReadOnlyConcurrent,
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "plan" => match obj.get("action").and_then(Value::as_str) {
            Some("ready" | "show") => ConcurrencyMode::ReadOnlyConcurrent,
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "persona" => match obj.get("action").and_then(Value::as_str) {
            Some("show" | "history") => ConcurrencyMode::ReadOnlyConcurrent,
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "delegate" => match obj.get("action").and_then(Value::as_str) {
            Some("list" | "status") => ConcurrencyMode::ReadOnlyConcurrent,
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "distributed_task" => match obj.get("action").and_then(Value::as_str) {
            Some("workers" | "providers" | "tasks" | "status") => {
                ConcurrencyMode::ReadOnlyConcurrent
            }
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "extension" => match obj.get("action").and_then(Value::as_str) {
            Some("servers" | "search" | "schema" | "resources" | "read_resource" | "prompts") => {
                ConcurrencyMode::ReadOnlyConcurrent
            }
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "browser" => match obj.get("action").and_then(Value::as_str) {
            Some("snapshot" | "console_errors") => ConcurrencyMode::ReadOnlyConcurrent,
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "desktop" => match obj.get("action").and_then(Value::as_str) {
            Some("list_windows" | "inspect_ui") => ConcurrencyMode::ReadOnlyConcurrent,
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "subagent" => match obj.get("action").and_then(Value::as_str) {
            Some("status" | "list") => ConcurrencyMode::ReadOnlyConcurrent,
            _ => ConcurrencyMode::ExclusiveMutating,
        },
        "bash" => classify_bash_concurrency(obj),

        // 未知工具与写/副作用工具一律 fail-closed
        _ => ConcurrencyMode::ExclusiveMutating,
    }
}

fn classify_bash_concurrency(obj: &serde_json::Map<String, Value>) -> ConcurrencyMode {
    if let Some(v) = obj.get("action") {
        match v.as_str() {
            Some("list") => return ConcurrencyMode::ReadOnlyConcurrent,
            Some("run") => {}
            // status（poll_job 会排空并变更未读增量输出）及非法类型 / send_input / kill / 未知 action 一律串行
            _ => return ConcurrencyMode::ExclusiveMutating,
        }
    }

    // 修改持久会话 cwd 或后台派生任务均会改变 ProcessManager 共享状态，必须独占串行
    if obj.get("cwd").is_some_and(|v| !v.is_null()) {
        return ConcurrencyMode::ExclusiveMutating;
    }
    if obj
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return ConcurrencyMode::ExclusiveMutating;
    }
    if obj.get("yield_secs").is_some_and(|v| !v.is_null()) {
        return ConcurrencyMode::ExclusiveMutating;
    }

    let Some(cmd) = obj.get("command").and_then(Value::as_str) else {
        return ConcurrencyMode::ExclusiveMutating;
    };

    if is_provably_readonly_shell_cmd(cmd) {
        ConcurrencyMode::ReadOnlyConcurrent
    } else {
        ConcurrencyMode::ExclusiveMutating
    }
}

/// 严格静态判断一条 shell 命令是否**可证明为单条只读命令**。
///
/// 遵循保守 Fail-Closed 规则（宁可串行，绝不误判为并发安全）：
/// - 零重定向（`>` / `>>` / `<`）、零分隔与管道（`;` / `&&` / `||` / `|` / `&`）、
///   零命令替换与变量展开（`$()` / `${}` / `$` / 反引号）、零多行与子 shell；
/// - 零危险变更选项（`-i` / `--in-place` / `-delete` / `--delete` / `-exec` / `-o` / `--output` 等）；
/// - 仅放行白名单只读命令前缀：`git status` / `git diff` / `git log` / `git show` /
///   `git branch`（仅只读查询标志如 `--show-current`）/ `git rev-parse` / `git ls-files`、
///   `ls`、`dir`、`pwd`、`cat`、`head`、`tail`（不含 `-f`/`--follow`）、`wc`、`which`、`where`、
///   `rg`（不含 `--pre`/`--replace`）、`find`（不含 `-delete`/`-exec*`/`-fprint*`）。
pub fn is_provably_readonly_shell_cmd(command: &str) -> bool {
    let Some(tokens) = tokenize_strict_simple_command(command) else {
        return false;
    };
    let Some((prog, args)) = tokens.split_first() else {
        return false;
    };

    // 禁止所有参数中的危险全局标志（-i / --in-place / -delete / --delete）
    if args.iter().any(|arg| is_globally_banned_flag(arg)) {
        return false;
    }

    match prog.as_str() {
        "git" => is_readonly_git_command(args),
        "ls" | "dir" | "pwd" | "cat" | "head" | "wc" | "which" | "where" => {
            !args.iter().any(|a| is_output_flag(a))
        }
        "tail" => !args.iter().any(|a| {
            is_output_flag(a)
                || matches!(a.as_str(), "-f" | "-F" | "--follow")
                || a.starts_with("--follow=")
                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains(['f', 'F']))
        }),
        "rg" => !args.iter().any(|a| {
            is_output_flag(a)
                || matches!(a.as_str(), "--pre" | "--pre-glob" | "--replace" | "-r")
                || a.starts_with("--pre=")
                || a.starts_with("--pre-glob=")
                || a.starts_with("--replace=")
        }),
        "find" => !args.iter().any(|a| {
            is_output_flag(a)
                || matches!(
                    a.as_str(),
                    "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                )
        }),
        _ => false,
    }
}

fn is_globally_banned_flag(arg: &str) -> bool {
    matches!(arg, "-i" | "--in-place" | "-delete" | "--delete") || arg.starts_with("--in-place=")
}

fn is_output_flag(arg: &str) -> bool {
    matches!(arg, "-o" | "--output") || arg.starts_with("--output=")
}

fn tokenize_strict_simple_command(command: &str) -> Option<Vec<String>> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 零容忍危险字符：重定向、链式操作符、管道、命令替换、变量展开、反斜杠转义、换行与 NUL。
    if trimmed.chars().any(|ch| {
        matches!(
            ch,
            '>' | '<' | ';' | '|' | '&' | '`' | '$' | '\\' | '\n' | '\r' | '\0'
        )
    }) {
        return None;
    }

    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;

    for ch in trimmed.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }

        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                in_token = true;
            }
            '(' | ')' | '{' | '}' | '!' => return None,
            c if c.is_ascii_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            other => {
                cur.push(other);
                in_token = true;
            }
        }
    }

    if quote.is_some() {
        return None;
    }
    if in_token {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return None;
    }
    Some(tokens)
}

fn is_readonly_git_command(args: &[String]) -> bool {
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--no-pager" => {
                idx += 1;
            }
            "-C" => {
                if idx + 1 >= args.len() {
                    return false;
                }
                idx += 2;
            }
            arg if arg.starts_with('-') => {
                // 拒绝 -c / --config-env / --exec-path 等一切可能触发外部执行的全局标志
                return false;
            }
            _ => break,
        }
    }

    let Some(subcmd) = args.get(idx).map(String::as_str) else {
        return false;
    };
    let rest = &args[idx + 1..];

    if rest.iter().any(|a| {
        is_output_flag(a) || matches!(a.as_str(), "--ext-diff" | "--textconv" | "--edit" | "-e")
    }) {
        return false;
    }

    match subcmd {
        "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" => true,
        "branch" => is_readonly_git_branch_args(rest),
        _ => false,
    }
}

fn is_readonly_git_branch_args(args: &[String]) -> bool {
    // 仅允许无参查询或严格只读查询标志；任何新建分支位置参数或 -d/-D/-m/-M/-f 一律拒绝。
    args.iter().all(|a| {
        matches!(
            a.as_str(),
            "--show-current"
                | "--list"
                | "-a"
                | "--all"
                | "-r"
                | "--remotes"
                | "-v"
                | "-vv"
                | "--verbose"
                | "--merged"
                | "--no-merged"
                | "--color"
                | "--no-color"
                | "--abbrev"
                | "--no-abbrev"
        ) || a.starts_with("--color=")
            || a.starts_with("--sort=")
            || a.starts_with("--format=")
    })
}

/// 保序贪心批次划分器：将一轮工具调用切分为可并发与串行独占批次序列。
///
/// 例如 `[R1, R2, R3, W1, R4, R5]` 在 `max_concurrent >= 3` 时切分为：
/// `Concurrent([0, 1, 2]) -> Serial([3]) -> Concurrent([4, 5])`；
/// 连续只读段长度超过 `max_concurrent.max(1)` 时自动按上限分块，始终严格保留原始相对顺序。
pub fn partition_tool_calls(calls: &[(String, Value)], max_concurrent: usize) -> Vec<ToolBatch> {
    let limit = max_concurrent.max(1);
    let mut batches: Vec<ToolBatch> = Vec::new();

    for (idx, (tool_name, args)) in calls.iter().enumerate() {
        match classify_tool_concurrency(tool_name, args) {
            ConcurrencyMode::ReadOnlyConcurrent => {
                if let Some(last) = batches.last_mut()
                    && last.concurrent
                    && last.indices.len() < limit
                {
                    last.indices.push(idx);
                } else {
                    batches.push(ToolBatch {
                        concurrent: true,
                        indices: vec![idx],
                    });
                }
            }
            ConcurrencyMode::ExclusiveMutating => {
                batches.push(ToolBatch {
                    concurrent: false,
                    indices: vec![idx],
                });
            }
        }
    }

    batches
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pure_read_tools_classify_as_concurrent_and_unknown_fail_closed() {
        for name in [
            "read",
            "search",
            "fetch",
            "time",
            "timezone",
            "repo_map",
            "deep_research",
        ] {
            assert_eq!(
                classify_tool_concurrency(name, &json!({})),
                ConcurrencyMode::ReadOnlyConcurrent,
                "pure read tool {name} should be concurrent"
            );
            // 非对象参数必须 fail-closed
            assert_eq!(
                classify_tool_concurrency(name, &json!(null)),
                ConcurrencyMode::ExclusiveMutating,
                "malformed null args for {name} must fail closed"
            );
        }

        // 未知工具与写工具一律 ExclusiveMutating
        for name in [
            "write",
            "edit",
            "apply_patch",
            "ask_user",
            "remind",
            "unknown_plugin_tool",
            "",
        ] {
            assert_eq!(
                classify_tool_concurrency(name, &json!({})),
                ConcurrencyMode::ExclusiveMutating,
                "mutating/unknown tool {name} must be exclusive"
            );
        }
    }

    #[test]
    fn multi_action_tools_split_readonly_and_mutating_precisely() {
        let readonly_cases = [
            ("memory", json!({"action": "search", "query": "rust"})),
            ("memory", json!({"action": "list"})),
            ("memory", json!({"action": "history", "id": 1})),
            ("memory", json!({"action": "archived"})),
            ("todo", json!({"action": "read"})),
            ("plan", json!({"action": "ready"})),
            ("plan", json!({"action": "show"})),
            ("persona", json!({"action": "show"})),
            ("persona", json!({"action": "history"})),
            ("delegate", json!({"action": "list"})),
            ("delegate", json!({"action": "status", "task_id": "t-1"})),
            ("distributed_task", json!({"action": "workers"})),
            ("distributed_task", json!({"action": "providers"})),
            ("distributed_task", json!({"action": "tasks"})),
            (
                "distributed_task",
                json!({"action": "status", "task_id": "t-1"}),
            ),
            ("extension", json!({"action": "servers"})),
            ("extension", json!({"action": "search", "query": "fs"})),
            ("extension", json!({"action": "schema", "tool": "x"})),
            ("extension", json!({"action": "resources"})),
            (
                "extension",
                json!({"action": "read_resource", "uri": "file://a"}),
            ),
            ("extension", json!({"action": "prompts"})),
            ("browser", json!({"action": "snapshot"})),
            ("browser", json!({"action": "console_errors"})),
            ("desktop", json!({"action": "list_windows"})),
            ("desktop", json!({"action": "inspect_ui"})),
            (
                "subagent",
                json!({"action": "status", "subagent_id": "s-1"}),
            ),
            ("subagent", json!({"action": "list"})),
            ("bash", json!({"action": "list"})),
        ];
        for (tool, args) in readonly_cases {
            assert_eq!(
                classify_tool_concurrency(tool, &args),
                ConcurrencyMode::ReadOnlyConcurrent,
                "expected readonly for {tool} {args}"
            );
        }

        let mutating_cases = [
            ("memory", json!({"action": "add", "content": "fact"})),
            (
                "memory",
                json!({"action": "replace", "old_text": "a", "content": "b"}),
            ),
            ("memory", json!({"action": "remove", "old_text": "a"})),
            ("memory", json!({})),
            ("todo", json!({"action": "write", "items": []})),
            (
                "todo",
                json!({"action": "update", "index": 1, "status": "done"}),
            ),
            ("plan", json!({"action": "init", "nodes": []})),
            ("plan", json!({"action": "start", "node_id": "a"})),
            ("plan", json!({"action": "complete", "node_id": "a"})),
            (
                "plan",
                json!({"action": "fail", "node_id": "a", "reason": "x"}),
            ),
            ("persona", json!({"action": "update"})),
            ("delegate", json!({"action": "submit", "goal": "work"})),
            ("distributed_task", json!({"action": "create", "goal": "x"})),
            ("extension", json!({"action": "call", "tool": "x"})),
            ("browser", json!({"action": "click", "selector": "#btn"})),
            ("desktop", json!({"action": "click", "x": 1, "y": 2})),
            (
                "subagent",
                json!({"action": "spawn", "role": "explore", "goal": "x"}),
            ),
            (
                "subagent",
                json!({"action": "cancel", "subagent_id": "s-1"}),
            ),
            ("bash", json!({"action": "status", "job_id": "j-1"})),
            ("bash", json!({"action": "kill", "job_id": "j-1"})),
            (
                "bash",
                json!({"action": "send_input", "job_id": "j-1", "input": "y\n"}),
            ),
            ("bash", json!({"command": "git status", "cwd": "/tmp"})),
            (
                "bash",
                json!({"command": "git status", "run_in_background": true}),
            ),
        ];
        for (tool, args) in mutating_cases {
            assert_eq!(
                classify_tool_concurrency(tool, &args),
                ConcurrencyMode::ExclusiveMutating,
                "expected exclusive for {tool} {args}"
            );
        }
    }

    #[test]
    fn provably_readonly_shell_cmd_allows_safe_queries_and_rejects_hazards() {
        let safe = [
            "git status",
            "git status --short",
            "git -C crates/yq-core status",
            "git diff --stat HEAD~1",
            "git log --oneline -n 10",
            "git branch --show-current",
            "git branch -a",
            "ls -la crates/yq-core",
            "dir crates",
            "pwd",
            "cat Cargo.toml",
            "head -n 20 Cargo.toml",
            "tail -n 20 Cargo.toml",
            "wc -l Cargo.toml",
            "which git",
            "where git",
            "rg ToolRegistry crates/yq-core/src",
            "find crates -maxdepth 2 -name '*.rs'",
        ];
        for cmd in safe {
            assert!(
                is_provably_readonly_shell_cmd(cmd),
                "safe readonly command should pass: {cmd}"
            );
            assert_eq!(
                classify_tool_concurrency("bash", &json!({"command": cmd})),
                ConcurrencyMode::ReadOnlyConcurrent
            );
            assert_eq!(
                classify_tool_concurrency("bash", &json!({"action": "run", "command": cmd})),
                ConcurrencyMode::ReadOnlyConcurrent
            );
        }

        let unsafe_cmds = [
            "",
            "   ",
            "rm -rf target",
            "cargo test",
            "git status > status.txt",
            "cat Cargo.toml >> out.txt",
            "ls && rm -rf /tmp/x",
            "ls; pwd",
            "ls || pwd",
            "cat Cargo.toml | wc -l",
            "cat $(whoami)",
            "cat `whoami`",
            "cat $HOME/.bashrc",
            "ls\npwd",
            "find . -delete",
            "find . -exec rm {} +",
            "sed -i 's/a/b/g' file.txt",
            "cat --in-place file.txt",
            "ls -i",
            "git commit -m 'msg'",
            "git branch new-feature",
            "git branch -D old",
            "git -c core.pager=evil log",
            "git diff --output=patch.diff",
            "rg --pre evil foo",
            "tail -f app.log",
            "GIT_PAGER=evil git log",
            "ls 'unclosed",
        ];
        for cmd in unsafe_cmds {
            assert!(
                !is_provably_readonly_shell_cmd(cmd),
                "unsafe command MUST fail closed: {cmd}"
            );
            assert_eq!(
                classify_tool_concurrency("bash", &json!({"command": cmd})),
                ConcurrencyMode::ExclusiveMutating
            );
        }
    }

    #[test]
    fn partition_tool_calls_preserves_order_and_chunks_by_max_concurrent() {
        let calls = vec![
            ("read".to_string(), json!({"path": "a.rs"})),
            ("search".to_string(), json!({"query": "foo"})),
            ("bash".to_string(), json!({"command": "git status"})),
            ("edit".to_string(), json!({"path": "a.rs"})),
            ("plan".to_string(), json!({"action": "show"})),
            (
                "memory".to_string(),
                json!({"action": "search", "query": "x"}),
            ),
        ];

        let batches = partition_tool_calls(&calls, 4);
        assert_eq!(
            batches,
            vec![
                ToolBatch {
                    concurrent: true,
                    indices: vec![0, 1, 2],
                },
                ToolBatch {
                    concurrent: false,
                    indices: vec![3],
                },
                ToolBatch {
                    concurrent: true,
                    indices: vec![4, 5],
                },
            ]
        );

        // max_concurrent = 2 应对首段 [0, 1, 2] 按 2 分块
        let chunked = partition_tool_calls(&calls, 2);
        assert_eq!(
            chunked,
            vec![
                ToolBatch {
                    concurrent: true,
                    indices: vec![0, 1],
                },
                ToolBatch {
                    concurrent: true,
                    indices: vec![2],
                },
                ToolBatch {
                    concurrent: false,
                    indices: vec![3],
                },
                ToolBatch {
                    concurrent: true,
                    indices: vec![4, 5],
                },
            ]
        );

        // max_concurrent = 0 时安全钳制为 1，不丢不乱序
        let clamped = partition_tool_calls(&calls, 0);
        let flattened: Vec<usize> = clamped
            .iter()
            .flat_map(|b| b.indices.iter().copied())
            .collect();
        assert_eq!(flattened, vec![0, 1, 2, 3, 4, 5]);
        assert!(clamped.iter().all(|b| b.indices.len() == 1));
    }

    #[test]
    fn backslash_escapes_tail_follow_clusters_and_bash_status_are_exclusive() {
        for cmd in [
            r"find . -d\elete",
            r"rg --p\re=evil foo",
            r"git diff --out\put=patch.diff",
            "tail -20f app.log",
            "tail -20F app.log",
            "tail -qf app.log",
        ] {
            assert!(
                !is_provably_readonly_shell_cmd(cmd),
                "bypass command MUST fail closed: {cmd}"
            );
            assert_eq!(
                classify_tool_concurrency("bash", &json!({"command": cmd})),
                ConcurrencyMode::ExclusiveMutating,
                "bypass command MUST classify as ExclusiveMutating: {cmd}"
            );
        }

        assert_eq!(
            classify_tool_concurrency("bash", &json!({"action": "status", "job_id": "j-1"})),
            ConcurrencyMode::ExclusiveMutating,
            "bash status drains unread job output and must remain ExclusiveMutating"
        );
    }
}
