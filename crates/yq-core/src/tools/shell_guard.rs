//! shell 命令文本里的字面路径检查（SEC-05 的补充层）。
//!
//! ## 它能做什么
//!
//! 边界打开时，bash 工具把子进程的 cwd 钉在工作区根，但命令文本本身还能写
//! 绝对路径、`cd` 出去或者把重定向指到工作区外。这里在**执行前**扫一遍命令
//! 文本：任何字面路径（`/etc/passwd`、`../x`、`~/y`、`--output=/tmp/z`、
//! `FOO=/tmp/z`、重定向目标）解析后必须落在工作区内，否则拒绝执行。
//!
//! ## 它不能做什么（诚实边界）
//!
//! **这不是沙箱。** 它只处理能静态看见的字面路径：
//!
//! * 带变量展开、命令替换或通配符的路径无法静态求值，一律按越界拒绝
//!   （宁可挡住一条合法命令，也不放一条算不准的）。
//! * 通过 `eval`、脚本文件内容、`sh -c` 里再拼字符串等方式构造的路径不在
//!   这条检查的范围，独立执行身份和挂载命名空间也仍未实现。因此台账里
//!   SEC-05 只能算「部分修复」。
//!
//! 关闭边界（交互操作员默认）时这个模块不参与，行为与从前一致。

use std::path::{Component, Path, PathBuf};

/// 一次越界：被拒绝的原始 token 和原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellPathEscape {
    pub token: String,
    pub reason: String,
}

impl std::fmt::Display for ShellPathEscape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "命令文本里的路径越出工作区：{}（{}）",
            self.token, self.reason
        )
    }
}

/// 允许写死在工作区外的设备路径。只放「写了也改不到文件」的那几个。
const ALLOWED_DEVICE_PATHS: &[&str] = &[
    "/dev/null",
    "/dev/stdin",
    "/dev/stdout",
    "/dev/stderr",
    "/dev/tty",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/full",
];

/// 会直接绕开工作区边界的命令：各自带独立执行身份或命名空间。
const FORBIDDEN_COMMANDS: &[&str] = &[
    "sudo", "su", "doas", "pkexec", "nsenter", "chroot", "setpriv", "runuser",
];

#[derive(Debug, PartialEq, Eq)]
struct Word {
    text: String,
    /// 含 `$` / 反引号 / 通配符：无法静态求值。
    dynamic: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(Word),
    Op,
}

/// 检查命令文本里出现的字面路径是否都在 `root` 内。
///
/// `root` 必须是已规范化的真实目录（[`yq_distributed::WorkspaceBoundary::root`]）。
pub fn check_command_paths(root: &Path, command: &str) -> Result<(), ShellPathEscape> {
    let tokens = tokenize(command)?;
    // 一条简单命令的词边界：操作符之间。`cd` 的「无参数 / `-`」要看段内结构。
    // 先看段（命令本身是否会换身份 / 离开工作区），再看段里每个词的字面路径，
    // 这样 `sudo cat /etc/passwd` 报的是「换身份」而不是先撞上路径。
    let mut segment: Vec<&Word> = Vec::new();
    for token in &tokens {
        match token {
            Token::Op => {
                check_one_segment(root, &segment)?;
                segment.clear();
            }
            Token::Word(word) => segment.push(word),
        }
    }
    check_one_segment(root, &segment)?;
    Ok(())
}

fn check_one_segment(root: &Path, segment: &[&Word]) -> Result<(), ShellPathEscape> {
    check_segment(segment)?;
    for word in segment {
        check_word(root, word)?;
    }
    Ok(())
}

fn check_segment(segment: &[&Word]) -> Result<(), ShellPathEscape> {
    let Some(command) = segment.first() else {
        return Ok(());
    };
    let name = command
        .text
        .rsplit('/')
        .next()
        .unwrap_or(command.text.as_str());
    if FORBIDDEN_COMMANDS.contains(&name) {
        return Err(ShellPathEscape {
            token: command.text.clone(),
            reason: "命令会以其它身份或命名空间绕开工作区边界".into(),
        });
    }
    if matches!(name, "cd" | "pushd" | "popd") {
        // 无参数回 HOME、`-` 回 OLDPWD，两者都在工作区外。
        match segment.get(1) {
            None => {
                return Err(ShellPathEscape {
                    token: command.text.clone(),
                    reason: "不带参数会回到 HOME，工作区外".into(),
                });
            }
            Some(arg) if arg.text == "-" => {
                return Err(ShellPathEscape {
                    token: format!("{} -", command.text),
                    reason: "`-` 会回到上一个目录，工作区外".into(),
                });
            }
            Some(arg) if arg.dynamic => {
                return Err(ShellPathEscape {
                    token: arg.text.clone(),
                    reason: "目录含变量或通配展开，无法静态确认在工作区内".into(),
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_word(root: &Path, word: &Word) -> Result<(), ShellPathEscape> {
    let text = word.text.as_str();
    if text.is_empty() {
        return Ok(());
    }
    // URL 不是文件系统路径；`file://` 例外，按路径检查。
    if let Some(rest) = text.strip_prefix("file://") {
        return check_literal(root, rest, word.dynamic);
    }
    if text.contains("://") {
        return Ok(());
    }
    // `NAME=value` / `--flag=value`：只看等号右边。
    if let Some((head, value)) = text.split_once('=') {
        let assignment = (head
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && head.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            || head.starts_with('-');
        if assignment {
            return check_literal(root, value, word.dynamic);
        }
    }
    check_literal(root, text, word.dynamic)
}

fn check_literal(root: &Path, raw: &str, dynamic: bool) -> Result<(), ShellPathEscape> {
    if raw.is_empty() || !path_like(raw) {
        return Ok(());
    }
    if dynamic {
        return Err(ShellPathEscape {
            token: raw.to_string(),
            reason: "路径含变量或通配展开，无法静态确认在工作区内".into(),
        });
    }
    let resolved = resolve(root, raw)?;
    let canonical = canonicalize_existing_prefix(&resolved);
    if canonical.starts_with(root) || is_allowed_device(raw) {
        return Ok(());
    }
    Err(ShellPathEscape {
        token: raw.to_string(),
        reason: format!("解析为 {}", canonical.display()),
    })
}

fn path_like(raw: &str) -> bool {
    raw == "." || raw == ".." || raw.contains('/') || raw.starts_with('~')
}

fn is_allowed_device(raw: &str) -> bool {
    ALLOWED_DEVICE_PATHS.contains(&raw)
        || raw.starts_with("/dev/fd/")
        || raw.starts_with("/proc/self/fd/")
}

fn resolve(root: &Path, raw: &str) -> Result<PathBuf, ShellPathEscape> {
    let expanded: PathBuf = if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
        match home {
            Some(home) => {
                let mut path = PathBuf::from(home);
                if raw.len() > 1 {
                    path.push(&raw[2..]);
                }
                path
            }
            None => {
                return Err(ShellPathEscape {
                    token: raw.to_string(),
                    reason: "`~` 无法展开（HOME 未设置）".into(),
                });
            }
        }
    } else if raw.starts_with('~') {
        return Err(ShellPathEscape {
            token: raw.to_string(),
            reason: "不支持 `~user` 形式".into(),
        });
    } else {
        PathBuf::from(raw)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    normalize_lexically(&joined, raw)
}

/// 纯字面 `..` 归一化。走到根之上说明本来就出去了，直接拒绝。
fn normalize_lexically(path: &Path, raw: &str) -> Result<PathBuf, ShellPathEscape> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(ShellPathEscape {
                        token: raw.to_string(),
                        reason: "`..` 走到文件系统根之上".into(),
                    });
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Ok(out)
}

/// 把仍然存在的**最长前缀**规范化，再拼回不存在的尾部。
///
/// 这样 `ws/link-to-etc/passwd` 这类经过符号链接的路径也会被解析到真实位置，
/// 而不是只看字面。路径整体不存在时退化成字面结果。
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(&current) {
            let mut out = canonical;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = current.file_name().map(|name| name.to_os_string()) else {
            return path.to_path_buf();
        };
        rest.push(name);
        if !current.pop() {
            return path.to_path_buf();
        }
    }
}

fn tokenize(command: &str) -> Result<Vec<Token>, ShellPathEscape> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut dynamic = false;
    let mut in_word = false;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err(unterminated("'")),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.peek().copied() {
                            Some(c @ ('$' | '`' | '"' | '\\')) => {
                                word.push(c);
                                chars.next();
                            }
                            _ => word.push('\\'),
                        },
                        Some('$' | '`') => {
                            dynamic = true;
                            word.push('$');
                        }
                        Some(c) => word.push(c),
                        None => return Err(unterminated("\"")),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(c) => word.push(c),
                    None => word.push('\\'),
                }
            }
            '#' if !in_word => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '$' => {
                in_word = true;
                dynamic = true;
                word.push('$');
                if chars.peek() == Some(&'(') {
                    word.push('(');
                    chars.next();
                    let mut depth = 1usize;
                    for c in chars.by_ref() {
                        word.push(c);
                        match c {
                            '(' => depth += 1,
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            '`' => {
                in_word = true;
                dynamic = true;
                word.push('`');
                for c in chars.by_ref() {
                    word.push(c);
                    if c == '`' {
                        break;
                    }
                }
            }
            '*' | '?' | '[' | ']' | '{' | '}' => {
                in_word = true;
                dynamic = true;
                word.push(ch);
            }
            c if c.is_whitespace() => {
                if in_word {
                    tokens.push(Token::Word(Word {
                        text: std::mem::take(&mut word),
                        dynamic: std::mem::take(&mut dynamic),
                    }));
                    in_word = false;
                }
            }
            '&' | '|' | ';' | '(' | ')' | '<' | '>' => {
                if in_word {
                    tokens.push(Token::Word(Word {
                        text: std::mem::take(&mut word),
                        dynamic: std::mem::take(&mut dynamic),
                    }));
                    in_word = false;
                }
                let doubled = matches!(
                    (ch, chars.peek().copied()),
                    ('&', Some('&'))
                        | ('|', Some('|'))
                        | ('>', Some('>'))
                        | ('<', Some('<'))
                        | ('&', Some('>'))
                        | ('>', Some('|'))
                        | (';', Some(';'))
                );
                if doubled {
                    chars.next();
                }
                tokens.push(Token::Op);
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        tokens.push(Token::Word(Word {
            text: word,
            dynamic,
        }));
    }
    Ok(tokens)
}

fn unterminated(quote: &str) -> ShellPathEscape {
    ShellPathEscape {
        token: quote.to_string(),
        reason: format!("引号 {quote} 没有闭合，无法确认命令文本"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir()
                .join(format!("yq-shell-guard-{tag}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(std::fs::canonicalize(&dir).expect("canonical"))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn root() -> (Scratch, PathBuf) {
        let scratch = Scratch::new("ws");
        let root = scratch.path().to_path_buf();
        (scratch, root)
    }

    fn allowed(root: &Path, command: &str) {
        if let Err(error) = check_command_paths(root, command) {
            panic!("命令应放行但被拒绝: {command} -> {error}");
        }
    }

    fn denied(root: &Path, command: &str) -> ShellPathEscape {
        check_command_paths(root, command).expect_err(&format!("命令应被拒绝但放行了: {command}"))
    }

    #[test]
    fn plain_commands_are_allowed() {
        let (_dir, root) = root();
        allowed(&root, "cargo test --workspace --locked");
        allowed(&root, "ls -la");
        allowed(&root, "echo hello world");
        allowed(&root, "git status --short");
    }

    #[test]
    fn relative_paths_inside_the_workspace_are_allowed() {
        let (_dir, root) = root();
        allowed(&root, "ls target/debug");
        allowed(&root, "cat ./src/main.rs");
        allowed(&root, "cat sub/../README.md");
        allowed(&root, "cd sub && cargo build");
        allowed(&root, "echo ok > out.txt");
        allowed(&root, "cargo test 2>&1");
        allowed(&root, "cargo test 2>/dev/null");
    }

    #[test]
    fn absolute_paths_are_allowed_inside_the_workspace() {
        let (_dir, root) = root();
        let inside = root.join("src/lib.rs");
        allowed(&root, &format!("cat {}", inside.display()));
        allowed(&root, &format!("cd {} && ls", root.display()));
    }

    #[test]
    fn escapes_are_rejected() {
        let (_dir, root) = root();
        assert!(
            denied(&root, "cat /etc/passwd")
                .token
                .contains("/etc/passwd")
        );
        assert!(
            denied(&root, "cat ../outside.txt")
                .token
                .contains("../outside.txt")
        );
        assert!(
            denied(&root, "cat ../../etc/shadow")
                .token
                .contains("../../etc/shadow")
        );
        assert!(
            denied(&root, "echo x > /tmp/log")
                .token
                .contains("/tmp/log")
        );
        assert!(
            denied(&root, "echo x >> /var/log/syslog")
                .token
                .contains("/var/log/syslog")
        );
        assert!(denied(&root, "cd /tmp && ls").token.contains("/tmp"));
        assert!(denied(&root, "cd").reason.contains("HOME"));
        assert!(denied(&root, "cd -").reason.contains("上一个目录"));
    }

    #[test]
    fn tilde_expands_to_home_and_is_rejected() {
        let (_dir, root) = root();
        // 测试环境的 HOME 不会在工作区里。
        let escape = denied(&root, "cat ~/.ssh/id_rsa");
        assert!(escape.token.contains("~/.ssh/id_rsa"), "{escape}");
    }

    #[test]
    fn flag_and_assignment_values_are_checked() {
        let (_dir, root) = root();
        assert!(
            denied(&root, "cargo test --target-dir=/tmp/target")
                .token
                .contains("/tmp/target")
        );
        assert!(
            denied(&root, "FOO=/etc/passwd bash -c true")
                .token
                .contains("/etc/passwd")
        );
        allowed(&root, "cargo test --target-dir=target");
    }

    #[test]
    fn dynamic_paths_are_rejected() {
        let (_dir, root) = root();
        assert!(denied(&root, "cat $HOME/secret").reason.contains("变量"));
        assert!(denied(&root, "cat ${HOME}/secret").reason.contains("变量"));
        assert!(denied(&root, "cat /tmp/*.log").reason.contains("通配"));
        assert!(denied(&root, "cd $HOME").reason.contains("变量"));
    }

    #[test]
    fn urls_and_devices_are_not_paths() {
        let (_dir, root) = root();
        allowed(
            &root,
            "curl -sS https://api.github.com/repos/abc123669/yunqiagent",
        );
        allowed(
            &root,
            "psql postgres://yunqi:pw@127.0.0.1:5432/yunqiagent -c 'select 1'",
        );
        allowed(&root, "echo x > /dev/null");
        allowed(&root, "cat /dev/stdin");
    }

    #[test]
    fn forbidden_commands_are_rejected() {
        let (_dir, root) = root();
        assert!(denied(&root, "sudo ls").reason.contains("身份"));
        assert!(denied(&root, "chroot . /bin/sh").reason.contains("身份"));
        assert!(denied(&root, "nsenter -t 1 -m ls").reason.contains("身份"));
    }

    #[test]
    fn symlink_inside_workspace_pointing_outside_is_rejected() {
        let (_dir, root) = root();
        let outside = Scratch::new("outside");
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "s").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), root.join("escape")).unwrap();
        let escape = denied(&root, "cat escape/secret.txt");
        assert!(escape.reason.contains("解析为"), "{escape}");
    }

    #[test]
    fn quoted_paths_are_still_checked() {
        let (_dir, root) = root();
        assert!(
            denied(&root, "cat '/etc/passwd'")
                .token
                .contains("/etc/passwd")
        );
        assert!(
            denied(&root, "cat \"/etc/passwd\"")
                .token
                .contains("/etc/passwd")
        );
        allowed(&root, "echo 'a b'");
    }

    #[test]
    fn unterminated_quote_is_rejected() {
        let (_dir, root) = root();
        assert!(check_command_paths(&root, "echo 'oops").is_err());
        assert!(check_command_paths(&root, "echo \"oops").is_err());
    }
}
