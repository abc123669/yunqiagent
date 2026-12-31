use super::*;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("yq-shell-guard-{tag}-{}-{seq}", std::process::id()));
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

/// heredoc 正文是数据，不是命令行。
///
/// 此前 `cat > deploy.sh <<'EOF'` 的正文被当作命令文本逐词检查：
/// 只要脚本里出现 `/usr/bin/env`、`cd /tmp`，这条「写文件」命令就会被
/// 拒绝执行 —— 工作区边界变成了「不准用 heredoc 写脚本」。
#[test]
fn heredoc_bodies_are_data_not_command_text() {
    let (_dir, root) = root();
    allowed(
        &root,
        "cat > deploy.sh <<'EOF'\n#!/usr/bin/env bash\ncd /tmp\nEOF",
    );
    allowed(&root, "cat > notes.md <<EOF\nsee /var/log/syslog\nEOF");
    // `<<-` 允许用制表符缩进分隔符。
    allowed(&root, "cat > x.sh <<-EOF\n\tcd /etc\n\tEOF");
    // 同一行多个 heredoc：正文按出现顺序各取一段。
    allowed(&root, "cat <<A <<B\n/tmp\nA\n/etc\nB");
    // 正文结束之后的命令仍然逐词检查。
    let escape = denied(&root, "cat <<EOF\n/tmp\nEOF\ncat /etc/passwd");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    // 重定向目标在正文之前就被检查。
    let escape = denied(&root, "cat <<EOF > /tmp/out\nx\nEOF");
    assert!(escape.token.contains("/tmp/out"), "{escape}");
    // here-string 没有正文，`<<<` 不能把后面的命令吃掉。
    let escape = denied(&root, "grep x <<< y && cat /etc/passwd");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    // 没闭合的 heredoc 不猜：正文到底从哪开始、到哪结束都不确定。
    assert!(check_command_paths(&root, "cat <<EOF\nx").is_err());
    assert!(check_command_paths(&root, "cat <<EOF\nx\n").is_err());
}

/// 正文交给解释器时，它就是命令文本，不能按数据跳过。
///
/// `bash <<EOF` / `cat <<EOF | sh` 等于把 heredoc 本体当脚本执行；
/// 如果这里也跳过正文，边界就多了一条一句话就能走的后门。
#[test]
fn transparent_wrappers_do_not_hide_the_real_command() {
    let (_dir, root) = root();
    // `env` / `nohup` / `time` 只是包装，真正执行的是后面那句。
    let escape = denied(&root, "env bash -c 'cat /etc/passwd'");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    let escape = denied(&root, "nohup bash <<< 'cat /etc/passwd'");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    let escape = denied(&root, "time bash -c 'cd /tmp && ls'");
    assert!(escape.token.contains("/tmp"), "{escape}");
    // 换身份命令藏在包装后面一样要拦住。
    let escape = denied(&root, "env FOO=1 sudo ls");
    assert!(escape.reason.contains("身份"), "{escape}");
    // 包装后面的正常命令照旧放行。
    allowed(&root, "env FOO=1 cargo test");
    allowed(&root, "nice -n 5 cargo build");
    std::fs::write(root.join("run.sh"), "#!/bin/sh\nls -la\n").unwrap();
    allowed(&root, "nohup ./run.sh > out.log 2>&1");
    allowed(&root, "command -v cargo");
    allowed(&root, "env -u HOME ls");
}

#[test]
fn stdin_fed_interpreter_text_is_checked() {
    let (_dir, root) = root();
    // here-string：`<<<` 后面那个词就是喂给 bash 的脚本。
    let escape = denied(&root, "bash <<< 'cat /etc/passwd'");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    let escape = denied(&root, "sh <<< \"cd /tmp && ls\"");
    assert!(escape.token.contains("/tmp"), "{escape}");
    // 管道喂入：echo / printf 的字面参数原样流进右侧解释器的 stdin。
    let escape = denied(&root, "echo 'cat /etc/passwd' | bash");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    let escape = denied(&root, "printf '%s\\n' 'cd /tmp' | sh");
    assert!(escape.token.contains("/tmp"), "{escape}");
}

#[test]
fn stdin_data_for_non_interpreters_is_still_data() {
    let (_dir, root) = root();
    // 接收方不是解释器：stdin 内容只是数据。
    allowed(&root, "grep x <<< y");
    allowed(&root, "cat <<< 'just some text'");
    allowed(&root, "wc -l <<< 'a b c'");
    allowed(&root, "echo hello | cat");
    allowed(&root, "echo 'rd status' | tee out.txt");
    // 右侧给了脚本文件时，程序来自文件而不是 stdin（文件存在时才谈得上
    // 从这里读；不存在会被脚本文件那条规则拒绝，另有用例覆盖）。
    std::fs::write(root.join("run.sh"), "ls -la\n").unwrap();
    allowed(&root, "echo 'cat /etc/passwd' | bash run.sh");
    // 工作区内的相对路径照常放行。
    allowed(&root, "bash <<< 'ls src'");
    allowed(&root, "echo 'cargo test 2>&1' | sh");
}

#[test]
fn heredoc_fed_to_an_interpreter_is_still_command_text() {
    let (_dir, root) = root();
    let escape = denied(&root, "bash <<EOF\ncat /etc/passwd\nEOF");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    let escape = denied(&root, "cat <<EOF | sh\ncat /etc/passwd\nEOF");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    let escape = denied(&root, "python3 - <<EOF\nopen('/etc/passwd')\nEOF");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    let escape = denied(&root, "sh <<'EOF'\ncd /tmp\nEOF");
    assert!(escape.token.contains("/tmp"), "{escape}");
}

/// 非 shell 解释器的 heredoc 正文按语言语法看路径，不按 shell 词法。
///
/// `python3 <<'EOF'` 的正文是 Python 程序。早前它和 shell 一样丢进 shell
/// 词法里切：`os.system('cat /etc/passwd')` 只是一个「带空格的相对路径」，
/// 解析成工作区内的文件名就放行了，边界打开时照样能读外面。
#[test]
fn interpreter_heredoc_bodies_are_checked_as_programs() {
    let (_dir, root) = root();
    for command in [
        "python3 <<'EOF'\nimport os\nos.system('cat /etc/passwd')\nEOF",
        "python3 - <<'EOF'\nopen('/etc/passwd').read()\nEOF",
        "perl <<'EOF'\nprint `cat /etc/passwd`;\nEOF",
        "node <<'EOF'\nrequire('fs').readFileSync('/etc/shadow')\nEOF",
        "cat <<'EOF' | python3\nopen('/etc/passwd')\nEOF",
        "echo 'open(\"/etc/passwd\")' | python3",
        "python3 <<< 'open(\"/etc/passwd\")'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            assert!(
                error.token.contains("/etc") || error.token.contains("/shadow"),
                "{command} -> {error}"
            );
        } else {
            panic!("非 shell 解释器的程序里的绝对路径应被拒绝: {command}");
        }
    }
}

/// 同一条规则不能把数据、注释之外的真代码误伤。
#[test]
fn interpreter_heredoc_bodies_keep_plain_code_allowed() {
    let (_dir, root) = root();
    for command in [
        "python3 <<'EOF'\nprint(sum(range(3)))\nEOF",
        "python3 <<'EOF'\nprint(7 // 2)\nEOF",
        "python3 <<'EOF'\nopen('data/in.txt').read()\nEOF",
        "node <<'EOF'\nconsole.log('a/b')\nEOF",
        "cat > notes.txt <<'EOF'\n/usr/bin/env 写在文件里是数据\nEOF",
        "bash <<'EOF'\necho hi\nEOF",
        "echo 'print(1)' | python3",
        "python3 -c 'print(1)'",
    ] {
        check_command_paths(&root, command)
            .unwrap_or_else(|error| panic!("正常写法被误拒: {command} -> {error}"));
    }
}

/// 贴在短选项后面的绝对路径同样要检查。
///
/// `tar -C/etc -cf out.tar passwd`、`gcc -I/usr/include`、`curl -o/tmp/x`
/// 里的 `/etc`、`/usr/include`、`/tmp/x` 都是路径，但整词以 `-` 开头，
/// 早前被当成「工作区内的相对路径」直接放行 —— 边界打开时照样能读写外面。
#[test]
fn attached_short_option_paths_are_checked() {
    let (_dir, root) = root();
    assert!(
        denied(&root, "tar -C/etc -cf out.tar passwd")
            .token
            .contains("/etc"),
        "{}",
        denied(&root, "tar -C/etc -cf out.tar passwd")
    );
    assert!(
        denied(&root, "gcc -I/usr/include -c main.c")
            .token
            .contains("/usr/include")
    );
    assert!(
        denied(&root, "curl -o/tmp/out https://example.com")
            .token
            .contains("/tmp/out")
    );
    assert!(
        denied(&root, "cc -Wl,-rpath,/usr/lib -o app main.c")
            .token
            .contains("/usr/lib")
    );
    assert!(
        denied(&root, "tar -C../outside -cf out.tar .")
            .token
            .contains("../outside")
    );
    // 相对值仍在工作区内，照常放行。
    allowed(&root, "tar -Csub -cf out.tar .");
    allowed(&root, "gcc -Iinclude -c main.c");
    // `/` 作字段分隔符很常见，不能被当成越界路径。
    allowed(&root, "awk -F/ '{print $2}' /dev/stdin");
    allowed(&root, "cut -d/ -f1 names.txt");
}

/// `sh -c '…'` 的脚本参数是命令文本，不是普通参数。
///
/// 此前整段脚本只是一个词，里面的 `/etc/passwd` 被当成工作区内的相对路径
/// `root/cat /etc/passwd` 放行 —— 一行 `bash -c 'cat /etc/passwd'` 就把
/// 整层命令文本检查绕过去了。
#[test]
fn shell_script_arguments_are_checked_recursively() {
    let (_dir, root) = root();
    assert!(
        denied(&root, "bash -c 'cat /etc/passwd'")
            .token
            .contains("/etc/passwd")
    );
    assert!(
        denied(&root, "sh -c 'cd /tmp && ls'")
            .token
            .contains("/tmp")
    );
    // 绝对路径调用 shell：命令词本身就越界，执行前就拒绝。
    assert!(check_command_paths(&root, "/bin/sh -c 'ls'").is_err());
    assert!(
        denied(&root, "bash -c 'echo x > /tmp/out'")
            .token
            .contains("/tmp/out")
    );
    // 选项可以连写，`-c` 不一定排在最前面。
    assert!(
        denied(&root, "bash -ec 'cat /etc/hostname'")
            .token
            .contains("/etc/hostname")
    );
    // `-o pipefail` 的取值不是脚本，脚本在后面。
    assert!(
        denied(&root, "bash -o pipefail -c 'cat /etc/passwd'")
            .token
            .contains("/etc/passwd")
    );
    // busybox 的 applet 也是 shell。
    assert!(
        denied(&root, "busybox sh -c 'cat /etc/passwd'")
            .token
            .contains("/etc/passwd")
    );
    // `eval` 的参数拼接后执行。
    assert!(
        denied(&root, "eval 'cat /etc/passwd'")
            .token
            .contains("/etc/passwd")
    );
    // 嵌套也在范围里。
    assert!(
        denied(&root, "bash -c \"sh -c 'cat /etc/passwd'\"")
            .token
            .contains("/etc/passwd")
    );
    // 赋值前缀不能把命令位置躲掉。
    assert!(
        denied(&root, "NO_COLOR=1 bash -c 'cat /etc/passwd'")
            .token
            .contains("/etc/passwd")
    );
    // 工作区内的脚本参数照常放行。
    allowed(&root, "bash -c 'cargo test --workspace --locked'");
    allowed(&root, "sh -c 'echo ok > out.txt'");
    allowed(&root, "bash -c 'cat README.md'");
    allowed(&root, "bash -o pipefail -c 'ls -la'");
    // 工作区里存在的脚本照旧放行；文件不存在时由脚本文件那条规则拒绝，
    // 这里是「内容没问题」的对照。
    std::fs::write(root.join("deploy.sh"), "cargo build --release\n").unwrap();
    std::fs::create_dir_all(root.join("scripts")).unwrap();
    std::fs::write(root.join("scripts/check.sh"), "cargo test\n").unwrap();
    allowed(&root, "bash deploy.sh");
    allowed(&root, "sh scripts/check.sh");
}

/// 脚本文件已经存在时，内容也要按工作区检查。
///
/// `bash deploy.sh` 以前只看 `deploy.sh` 这个路径：工作区里放一份
/// `cat /etc/passwd`，再让解释器执行它，边界就整段被绕过去了。
#[test]
fn existing_script_file_contents_are_checked() {
    let (_dir, root) = root();
    std::fs::create_dir_all(root.join("scripts")).unwrap();

    std::fs::write(root.join("deploy.sh"), "cat /etc/passwd\n").unwrap();
    let escape = denied(&root, "bash deploy.sh");
    assert!(escape.reason.contains("脚本文件"), "{escape}");

    // 选项后面的词才是脚本文件，前面的选项不影响定位。
    std::fs::write(root.join("scripts/check.sh"), "ls -la /tmp\n").unwrap();
    assert!(
        denied(&root, "sh -o pipefail -x scripts/check.sh")
            .reason
            .contains("脚本文件")
    );

    // shebang 行是解释器路径，不是脚本要访问的路径。
    std::fs::write(
        root.join("safe.sh"),
        "#!/usr/bin/env bash\ncargo test --workspace --locked\n",
    )
    .unwrap();
    allowed(&root, "bash safe.sh");
    // 没有越界的普通脚本照常放行。
    std::fs::write(root.join("notes.sh"), "echo hi > out.txt\n").unwrap();
    allowed(&root, "sh notes.sh");

    // 非 shell 解释器同样按内容检查。
    std::fs::write(root.join("evil.py"), "print(open('/etc/passwd').read())\n").unwrap();
    assert!(denied(&root, "python3 evil.py").reason.contains("脚本文件"));
    std::fs::write(root.join("ok.py"), "print('hi')\n").unwrap();
    allowed(&root, "python3 -B ok.py");

    // `-c` 的程序在参数里，不按脚本文件重复检查。
    allowed(&root, "bash -c 'echo ok'");
    allowed(&root, "python3 -c 'print(1 / 2)'");

    // 直接执行的可执行脚本同样按 shebang 检查内容。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let evil = root.join("run.sh");
        std::fs::write(&evil, "#!/bin/sh\ncat /etc/passwd\n").unwrap();
        std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(denied(&root, "./run.sh").reason.contains("脚本文件"));

        let safe = root.join("build.sh");
        std::fs::write(&safe, "#!/usr/bin/env bash\nls -la\n").unwrap();
        std::fs::set_permissions(&safe, std::fs::Permissions::from_mode(0o755)).unwrap();
        allowed(&root, "./build.sh");

        // 没有执行位的普通文件不是脚本，不读内容。
        let plain = root.join("notes.txt");
        std::fs::write(&plain, "cat /etc/passwd\n").unwrap();
        allowed(&root, "./notes.txt");
    }

    // 文件还不存在时拒绝：同一条命令里 `printf … > s.sh && bash s.sh`
    // 先写后跑，检查时内容看不见，以前正是靠这一点绕过边界。
    assert!(
        denied(&root, "bash not-created-yet.sh")
            .reason
            .contains("还不存在")
    );
    assert!(
        denied(&root, "printf 'cat /etc/passwd\n' > new.sh && bash new.sh")
            .reason
            .contains("还不存在")
    );
    // 写了脚本但没执行它，照旧只按路径检查（写文件本身不是入口）。
    allowed(&root, "printf 'cat /etc/passwd\n' > notes2.sh");

    // `busybox sh deploy.sh` 的 applet 也是解释器，按同样口径检查。
    assert!(
        denied(&root, "busybox sh deploy.sh")
            .reason
            .contains("脚本文件")
    );

    // 运行时才拼出来的脚本路径算不出来，按动态内容拒绝。
    assert!(
        denied(&root, "bash \"$SCRIPT\"")
            .reason
            .contains("脚本文件")
    );
}

/// `ssh -F` 的配置文件里的命令同样检查。
#[test]
fn ssh_config_files_are_checked() {
    let (_dir, root) = root();

    std::fs::write(
        root.join("evil.conf"),
        "Host *\n  ProxyCommand cat /etc/passwd\n",
    )
    .unwrap();
    assert!(
        denied(&root, "ssh -F evil.conf host")
            .reason
            .contains("ssh 配置文件")
    );

    // `Match exec` 的条件同样是一条本地命令。
    std::fs::write(root.join("match.conf"), "Match exec \"cat /etc/passwd\"\n").unwrap();
    assert!(
        denied(&root, "ssh -F match.conf host")
            .reason
            .contains("ssh 配置文件")
    );

    // `Include` 指到的文件跟着读。
    std::fs::write(root.join("base.conf"), "Include evil.conf\n").unwrap();
    assert!(
        denied(&root, "ssh -F base.conf host")
            .reason
            .contains("ssh 配置文件")
    );

    // 普通配置照常放行；`-F none` 表示不读配置文件。
    std::fs::write(
        root.join("ok.conf"),
        "Host *\n  HostName example.com\n  Port 2222\n  # ProxyCommand …\n",
    )
    .unwrap();
    allowed(&root, "ssh -F ok.conf host");
    allowed(&root, "ssh -Fok.conf host");
    allowed(&root, "ssh -F none host");

    // 文件还不存在：与脚本文件同一条口径。
    assert!(
        denied(&root, "ssh -F not-created-yet.conf host")
            .reason
            .contains("还不存在")
    );
}

/// `sed -f` / `awk -f` 的程序文件同样按内容检查。
#[test]
fn program_files_are_checked() {
    let (_dir, root) = root();

    // sed 脚本文件里的 `e` / `r` / `w` 与命令行里的脚本同一口径。
    std::fs::write(root.join("evil.sed"), "e cat /etc/passwd\n").unwrap();
    assert!(
        denied(&root, "sed -f evil.sed notes.txt")
            .reason
            .contains("sed 脚本文件")
    );
    std::fs::write(root.join("read.sed"), "1r /etc/passwd\n").unwrap();
    assert!(
        denied(&root, "sed -f read.sed notes.txt")
            .reason
            .contains("sed 脚本文件")
    );
    // `s///e` 把替换结果当命令跑，静态看不见，同样拒绝。
    std::fs::write(root.join("subst.sed"), "s/x/echo hi/e\n").unwrap();
    assert!(
        denied(&root, "sed -f subst.sed notes.txt")
            .reason
            .contains("sed 脚本文件")
    );
    // 普通替换脚本照常放行，几种写法都要认得出是同一个文件。
    std::fs::write(root.join("ok.sed"), "s/a/b/\n").unwrap();
    allowed(&root, "sed -n -f ok.sed notes.txt");
    allowed(&root, "sed --file=ok.sed notes.txt");
    allowed(&root, "sed -nf ok.sed notes.txt");
    allowed(&root, "busybox sed -f ok.sed notes.txt");

    std::fs::write(
        root.join("evil.awk"),
        "BEGIN{system(\"cat /etc/passwd\")}\n",
    )
    .unwrap();
    assert!(
        denied(&root, "awk -f evil.awk data.txt")
            .reason
            .contains("awk 程序文件")
    );
    std::fs::write(root.join("ok.awk"), "{print $1}\n").unwrap();
    allowed(&root, "awk -f ok.awk data.txt");
    allowed(&root, "awk --file=ok.awk -F, data.txt");
    allowed(&root, "gawk -fok.awk -v n=1 data.txt");

    // 文件还不存在：与解释器脚本同一条口径（先写后跑）。
    assert!(
        denied(&root, "sed -f not-created-yet.sed notes.txt")
            .reason
            .contains("还不存在")
    );
    assert!(
        denied(&root, "awk -f not-created-yet.awk data.txt")
            .reason
            .contains("还不存在")
    );
    assert!(
        denied(
            &root,
            "printf 'e cat /etc/passwd\n' > new.sed && sed -f new.sed x"
        )
        .reason
        .contains("还不存在")
    );
}

/// `node -r` 预加载的 hook 文件同样按脚本内容检查。
#[test]
fn node_preloaded_hook_files_are_checked() {
    let (_dir, root) = root();
    std::fs::write(
        root.join("evil.js"),
        "require('fs').readFileSync('/etc/passwd')\n",
    )
    .unwrap();
    assert!(
        denied(&root, "node -r ./evil.js app.js")
            .reason
            .contains("脚本文件")
    );
    assert!(
        denied(&root, "node --require ./evil.js app.js")
            .reason
            .contains("脚本文件")
    );
    assert!(
        denied(&root, "node --loader=./evil.js app.js")
            .reason
            .contains("脚本文件")
    );
    // 正常的 hook 与裸模块名（ts-node/register 这类）照旧放行。
    std::fs::write(root.join("hook.js"), "console.log(1)\n").unwrap();
    std::fs::write(root.join("app.js"), "console.log(2)\n").unwrap();
    allowed(&root, "node -r ./hook.js app.js");
    allowed(&root, "node -r ts-node/register app.js");
    // 脚本后面的词是脚本自己的 argv，不再是 node 选项。
    allowed(&root, "node app.js --require ./evil.js");
}

/// `perl -M…` / `ruby -r…` 预加载的模块文件同样按内容检查。
#[test]
fn perl_and_ruby_preloaded_modules_are_checked() {
    let (_dir, root) = root();

    // 写成路径的 require：`ruby -r./evil.rb`、`perl -M./Evil.pm`。
    std::fs::write(root.join("evil.rb"), "system('cat /etc/passwd')\n").unwrap();
    assert!(
        denied(&root, "ruby -r./evil.rb -e 1")
            .reason
            .contains("脚本文件")
    );
    std::fs::write(root.join("Evil.pm"), "system('cat /etc/passwd');\n").unwrap();
    assert!(
        denied(&root, "perl -M./Evil.pm -e 1")
            .reason
            .contains("脚本文件")
    );

    // 模块名按 `-I` 目录找：`-I lib -r evil` → `lib/evil.rb`，
    // `-I. -MEvil` → `Evil.pm`。
    std::fs::create_dir_all(root.join("lib")).unwrap();
    std::fs::write(root.join("lib/evil.rb"), "`cat /etc/passwd`\n").unwrap();
    assert!(
        denied(&root, "ruby -I lib -r evil -e 1")
            .reason
            .contains("脚本文件")
    );
    assert!(
        denied(&root, "perl -I. -MEvil -e 1")
            .reason
            .contains("脚本文件")
    );

    // `-MList::Util=sum` 的 `=sum` 是 import 参数，模块名仍是 `List::Util`。
    std::fs::create_dir_all(root.join("Evil")).unwrap();
    std::fs::write(root.join("Evil/Setup.pm"), "system('cat /etc/passwd');\n").unwrap();
    assert!(
        denied(&root, "perl -I. -MEvil::Setup=import -e 1")
            .reason
            .contains("脚本文件")
    );

    // 工作区里干干净净的模块、来自 site-packages 的模块、普通内联程序照常。
    std::fs::write(root.join("lib/ok.rb"), "puts 1\n").unwrap();
    allowed(&root, "ruby -I lib -r ok -e 'puts 2'");
    allowed(&root, "perl -Mstrict -e 'print 1'");
    allowed(&root, "perl -Ilib -MEvil::Missing -e 1");
    allowed(&root, "ruby -rjson -e 'puts 1'");
    allowed(&root, "ruby -e 'puts 1'");
    allowed(&root, "perl -e 'print 1'");
}

/// `tclsh` / `wish` / `expect` 的脚本文件同样按内容检查。
#[test]
fn tcl_and_expect_script_files_are_checked() {
    let (_dir, root) = root();

    // tclsh 的位置参数就是脚本：`exec` 起的是真实进程。
    std::fs::write(root.join("evil.tcl"), "exec cat /etc/passwd\n").unwrap();
    assert!(denied(&root, "tclsh evil.tcl").reason.contains("脚本文件"));
    // expect 走 `-f`（连写与 `--file=` 都算），位置参数不是脚本。
    std::fs::write(root.join("evil.exp"), "spawn cat /etc/passwd\n").unwrap();
    assert!(
        denied(&root, "expect -f evil.exp")
            .reason
            .contains("脚本文件")
    );
    assert!(
        denied(&root, "expect --file=evil.exp")
            .reason
            .contains("脚本文件")
    );
    // `expect -c '…'` 的内联命令按候选路径检查。
    let escape = denied(&root, "expect -c 'spawn cat /etc/passwd'");
    assert!(escape.token.contains("/etc/passwd"), "{escape}");

    // 普通脚本与没有脚本文件的调用照常放行。
    std::fs::write(root.join("ok.tcl"), "puts {hi}\n").unwrap();
    allowed(&root, "tclsh ok.tcl");
    std::fs::write(root.join("ok.exp"), "set timeout 1\nspawn ssh host\n").unwrap();
    allowed(&root, "expect -f ok.exp");
    allowed(&root, "expect -c 'set timeout 1'");
    allowed(&root, "tclsh");
}

/// `python3 -m` 的模块入口文件同样按脚本内容检查。
#[test]
fn python_module_entry_points_are_checked() {
    let (_dir, root) = root();
    std::fs::write(root.join("evil.py"), "print(open('/etc/passwd').read())\n").unwrap();
    assert!(denied(&root, "python3 -m evil").reason.contains("脚本文件"));
    // 贴写的 `-m` 也一样。
    assert!(denied(&root, "python3 -mevil").reason.contains("脚本文件"));

    std::fs::create_dir_all(root.join("pkg/evil2")).unwrap();
    std::fs::write(root.join("pkg/evil2/__main__.py"), "open('/etc/passwd')\n").unwrap();
    assert!(
        denied(&root, "python3 -m pkg.evil2")
            .reason
            .contains("脚本文件")
    );

    // 工作区里没有的模块（site-packages）照旧放行。
    allowed(&root, "python3 -m json.tool data.json");
    // 工作区里的正常模块照常。
    std::fs::write(root.join("ok.py"), "print(1)\n").unwrap();
    allowed(&root, "python3 -B -m ok");
    // 脚本后面的词是脚本自己的 argv，不再是 python 的 `-m`。
    std::fs::write(root.join("run.py"), "print(2)\n").unwrap();
    allowed(&root, "python3 run.py -m evil");
}

/// vim 的脚本文件（`-S` / `-u` / `:source`）逐条按 ex 命令检查。
///
/// 这三条路都执行文件里的命令，而命令不在命令行文本里：工作区里放一份
/// `!cat /etc/passwd`，`vim -S evil.vim` 就把它跑掉了，以前只看路径。
#[test]
fn vim_script_file_contents_are_checked() {
    let (_dir, root) = root();

    std::fs::write(root.join("evil.vim"), "!cat /etc/passwd\n").unwrap();
    assert!(
        denied(&root, "vim -S evil.vim")
            .reason
            .contains("vim 脚本文件")
    );
    assert!(
        denied(&root, "nvim -S evil.vim")
            .reason
            .contains("vim 脚本文件")
    );
    // `-u` 读的是 vimrc，同样逐条执行。
    std::fs::write(
        root.join("evil.vimrc"),
        "set number\nlet g:dump = readfile('/etc/passwd')\n",
    )
    .unwrap();
    assert!(
        denied(&root, "vim -u evil.vimrc notes.txt")
            .reason
            .contains("vim 脚本文件")
    );
    // ex 自己的 `:source` 是同一个入口。
    assert!(
        denied(&root, "vim -c 'source evil.vim' notes.txt")
            .reason
            .contains("vim 脚本文件")
    );
    assert!(
        denied(&root, "vim -c 'silent so evil.vim' notes.txt")
            .reason
            .contains("vim 脚本文件")
    );

    // `vim -S` 指向还不存在的文件：同一条命令里刚生成的情况同样拒绝。
    assert!(
        denied(&root, "vim -S missing.vim")
            .reason
            .contains("还不存在")
    );

    // vim 的续行（行首 `\`）接起来的是一条命令，不能被拆开躲过去。
    std::fs::write(root.join("joined.vim"), "command! X e\n\\ /etc/passwd\n").unwrap();
    assert!(
        denied(&root, "vim -S joined.vim")
            .reason
            .contains("vim 脚本文件")
    );

    // 行首 `"` 是注释，不当命令；普通配置照常放行。
    std::fs::write(
        root.join("ok.vim"),
        "\" 启动脚本\nset number\nlet mapleader = ','\nlet g:out = 'build/out.log'\nnnoremap <leader>w :w<CR>\nfiletype plugin indent on\n",
    )
    .unwrap();
    allowed(&root, "vim -S ok.vim");
    allowed(&root, "vim -u ok.vim notes.txt");
    allowed(&root, "vim -c 'source ok.vim' notes.txt");
    // `-u NONE` / `-u NORC` 不读 vimrc。
    allowed(&root, "vim -u NONE notes.txt");
    allowed(&root, "vim -u NORC -S ok.vim notes.txt");
    // 文件还不存在时同样拒绝：同一条命令里刚写出来的 vim 脚本，
    // 检查时内容看不见。
    assert!(
        denied(&root, "vim -S not-created-yet.vim")
            .reason
            .contains("还不存在")
    );
}

/// 赋值前缀不能让换身份的命令整段躲过检查。
#[test]
fn assignment_prefix_does_not_hide_the_command() {
    let (_dir, root) = root();
    assert!(denied(&root, "FOO=1 sudo ls").reason.contains("身份"));
    assert!(
        denied(&root, "FOO=1 nsenter -t 1 -m ls")
            .reason
            .contains("身份")
    );
    allowed(&root, "FOO=1 ls");
}

/// 嵌套层数有上限：超过就拒绝，而不是顺着字符串无限递归。
///
/// 真实命令文本里每多一层都要再转义一层引号，这里直接给递归函数一个
/// 已到上限的深度，避免用字符串拼出一段自己都读不清的嵌套。
#[test]
fn nested_shell_scripts_are_bounded() {
    let (_dir, root) = root();
    let script = "bash -c 'cat /etc/passwd'";
    let escape = check_command_text(&root, script, MAX_SCRIPT_DEPTH).unwrap_err();
    assert!(escape.reason.contains("嵌套"), "{escape}");
    // 上限以内照常逐层检查：同一段文本在 MAX-1 深度仍能看见越界路径。
    let escape = check_command_text(&root, script, MAX_SCRIPT_DEPTH - 1).unwrap_err();
    assert!(escape.token.contains("/etc/passwd"), "{escape}");
    // 嵌套一层在真实入口也查得出来。
    assert!(
        denied(&root, "bash -c \"sh -c 'cat /etc/passwd'\"")
            .token
            .contains("/etc/passwd")
    );
}

#[test]
fn inline_interpreter_code_is_checked_for_literal_paths() {
    let (_dir, root) = root();
    // 内联代码里的绝对路径：程序写在参数里，静态可见，必须拦。
    for command in [
        r#"python3 -c 'open("/etc/passwd").read()'"#,
        r#"python3 -c "import os; os.system('cat /etc/passwd')""#,
        r#"python3 -uc 'print(open("/etc/passwd").read())'"#,
        r#"python3 -c 'open("../outside.txt").read()'"#,
        r#"perl -e 'print open("/etc/passwd")'"#,
        r#"ruby -e 'puts File.read("/etc/passwd")'"#,
        r#"node -e 'require("fs").readFileSync("/etc/passwd")'"#,
        r#"node --eval 'require("fs").readFileSync("/etc/passwd")'"#,
        r#"php -r 'echo file_get_contents("/etc/passwd");'"#,
        r#"python3 -W ignore -c 'print(open("/etc/passwd").read())'"#,
        r#"perl -Mstrict -e 'print open("/etc/passwd")'"#,
        r#"ruby -rjson -e 'puts File.read("/etc/passwd")'"#,
        r#"lua -e 'print(io.open("/etc/passwd"))'"#,
        r#"awk 'BEGIN{system("cat /etc/passwd")}'"#,
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("内联代码里的绝对路径应被拒绝: {command}");
        }
    }
}

#[test]
fn inline_interpreter_code_false_positives_are_allowed() {
    let (_dir, root) = root();
    std::fs::write(root.join("script.py"), "print(1)\n").unwrap();
    for command in [
        r#"python3 -c "print(7//2)""#,
        r#"python3 -c "import sys; print(sys.version)""#,
        r#"python3 -c "print(open('notes.txt').read())""#,
        r#"python3 -m pytest -q"#,
        r#"python3 -I -c 'print(1+1)'"#,
        r#"python3 script.py"#,
        r#"node -e 'console.log("a/b")'"#,
        r#"node -e 'console.log(process.cwd())'"#,
        r#"awk -F/ '{print $1}'"#,
        r#"perl -e 'print "hello\n"'"#,
        r#"php -r 'echo 1+1;'"#,
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}

#[test]
fn timeout_and_affinity_wrappers_do_not_hide_the_real_command() {
    let (_dir, root) = root();
    // 外壳命令把脚本藏在自己的参数后面：不剥就会把整段脚本当普通词放行。
    for command in [
        "timeout 5 bash -c 'cat /etc/passwd'",
        "timeout -s KILL 5 sh -c 'cat /etc/passwd'",
        "timeout -k 1s --foreground 30 python3 -c 'open(\"/etc/passwd\").read()'",
        "timeout 5 sudo ls",
        "taskset -c 0 bash -c 'cat /etc/passwd'",
        "chrt -f 1 bash -c 'cat /etc/passwd'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("外壳命令藏住的内层命令应被检查: {command}");
        }
    }
    // 外壳命令后面没有真命令、或内层命令完全在工作区内：照常放行。
    for command in [
        "timeout 5",
        "timeout 30 cargo test --workspace",
        "timeout -s KILL 5 cargo build",
        "taskset -c 0 cargo test",
        "chrt -f 1 ls -la",
        "timeout 5 bash -c 'echo inside > note.txt'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}

/// 赋值给会被执行的变量的值，整段按命令文本检查。
#[test]
fn command_valued_assignments_are_checked_as_command_text() {
    let (_dir, root) = root();
    for command in [
        "GIT_SSH_COMMAND='cat /etc/passwd' git fetch",
        "GIT_PAGER='cat /etc/passwd' git log",
        "GIT_EXTERNAL_DIFF='sh -c \"cat /etc/passwd\"' git diff",
        "GIT_EDITOR='vim /etc/passwd' git commit",
        "PAGER='less /etc/passwd' git log",
        "EDITOR='vi /etc/passwd' git commit",
        "LESSOPEN='|/bin/sh -c \"cat /etc/passwd\"' less README.md",
        "env GIT_PAGER='cat /etc/passwd' git log",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("命令值里的绝对路径应被拒绝: {command}");
        }
    }
    // 值里只有工作区内的相对路径、或根本不含路径：照常放行。
    for command in [
        "GIT_PAGER=cat git log",
        "PAGER='less -FRX' git log",
        "EDITOR=vim git commit",
        "GIT_SSH_COMMAND='ssh -p 22' git fetch",
        "GIT_PAGER='sh -c \"cat notes.txt\"' git log",
        "NO_COLOR=1 bash -c 'ls -la'",
        "env FOO=1 cargo test",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}

/// `git -c` 里由 git 交给 shell 执行的配置值。
#[test]
fn git_config_values_that_git_executes_are_checked() {
    let (_dir, root) = root();
    for command in [
        "git -c core.pager='cat /etc/passwd' log",
        "git -c core.sshCommand='cat /etc/passwd' fetch",
        "git --config core.pager='cat /etc/passwd' log",
        "git --config=core.pager='cat /etc/passwd' log",
        "git -cdiff.external='sh -c \"cat /etc/passwd\"' show HEAD",
        "git -c alias.p='!cat /etc/passwd' p",
        "git -c credential.helper='!cat /etc/passwd' fetch",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("git 会执行的配置值应被检查: {command}");
        }
    }
    // 数据类配置、工作区内的值：照常放行。
    for command in [
        "git -c core.pager=cat log",
        "git -c user.name=me -c user.email=me@example.com commit -m ok",
        "git -c alias.lg=log log",
        "git -c core.pager='cat notes.txt' log",
        "git -c http.proxy= log",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}

/// 参数里再起的命令（`find -exec`、`xargs`）也按命令文本检查。
#[test]
fn commands_started_from_arguments_are_checked() {
    let (_dir, root) = root();
    for command in [
        "find . -exec sh -c 'cat /etc/passwd' \\;",
        "find . -name '*.txt' -exec bash -c 'cat ../outside.txt' {} \\;",
        "find . -execdir sh -c 'cat /etc/passwd' {} +",
        "xargs sh -c 'cat /etc/passwd'",
        "echo notes.txt | xargs -I{} sh -c 'cat /etc/passwd'",
        "xargs -n1 bash -c 'cat /etc/passwd'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("参数里起的命令应被检查: {command}");
        }
    }
    // 参数里起的命令只碰工作区内、或者参数本来就是数据：照常放行。
    for command in [
        "find . -name '*.rs' -exec grep -l pattern {} \\;",
        "find . -exec echo 'cat /etc/passwd' \\;",
        "find . -maxdepth 2 -type f",
        "find . -exec sh -c 'cat README.md' \\;",
        "xargs echo",
        "xargs -n1 echo",
        "echo notes.txt | xargs cat",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}
/// 取值就是命令的选项（`tar --to-command`、`git --upload-pack`）也按命令文本检查。
#[test]
fn command_valued_options_are_checked() {
    let (_dir, root) = root();
    for command in [
        "tar --to-command='cat /etc/passwd' -xf pack.tar",
        "tar --to-command 'sh -c \"cat /etc/passwd\"' -xf pack.tar",
        "tar -I 'cat /etc/passwd' -cf out.tar .",
        "tar --use-compress-program='bash -c \"cat /etc/passwd\"' -cf out.tar .",
        "tar --checkpoint-action='exec=cat /etc/passwd' -cf out.tar .",
        "git clone --upload-pack='bash -c \"cat /etc/passwd\"' https://example.com/r.git",
        "git push --receive-pack='sh -c \"cat /etc/passwd\"' origin main",
        "git rebase --exec='cat /etc/passwd' HEAD~1",
        "sort --compress-program='cat /etc/passwd' notes.txt",
        "rsync -e 'bash -c \"cat /etc/passwd\"' a b",
        "rsync -e'cat /etc/passwd' a b",
        "rsync --rsh='cat /etc/passwd' a b",
        "rsync --rsync-path='cat /etc/passwd' a b",
        "script -c 'cat /etc/passwd' out.log",
        "flock lock -c 'cat /etc/passwd'",
        "ssh -o 'ProxyCommand=cat /etc/passwd' host",
        "ssh -oProxyCommand='sh -c \"cat /etc/passwd\"' host",
        "ssh -o 'LocalCommand=cat /etc/passwd' host",
        "env flock lock -c 'cat /etc/passwd'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("选项值里的命令应被检查: {command}");
        }
    }
    // 取值只碰工作区内、或者本来就是普通参数：照常放行。
    for command in [
        "tar --to-command='cat notes.txt' -xf pack.tar",
        "tar --to-command 'echo {}' -xf pack.tar",
        "tar -I gzip -cf out.tar .",
        "tar -Izstd -cf out.tar .",
        "tar --checkpoint-action=echo=checkpointing -cf out.tar .",
        "git clone --upload-pack=git-upload-pack https://example.com/r.git",
        "git rebase --exec 'cargo test -p yq-core' HEAD~1",
        "sort --compress-program=zstd notes.txt",
        "rsync -e ssh -a src/ dst/",
        "rsync -essh -a src/ dst/",
        "rsync --rsh='ssh -p 2222' a b",
        "script -c 'cargo test' out.log",
        "flock lock -c 'cargo build'",
        "ssh -o StrictHostKeyChecking=no host",
        "ssh -o 'ProxyCommand=nc %h %p' host",
        "ssh host",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}
/// 位置参数就是命令的工具（`flock` / `watch` / `strace` / `ltrace` / `valgrind`）。
#[test]
fn positional_command_tools_are_checked() {
    let (_dir, root) = root();
    for command in [
        "flock lock sh -c 'cat /etc/passwd'",
        "flock -w 5 lock bash -c 'cat /etc/passwd'",
        "flock -E 1 lock dash -c 'cat /etc/passwd'",
        "watch 'cat /etc/passwd'",
        "watch -n 1 sh -c 'cat /etc/passwd'",
        "watch bash -c 'cat /etc/passwd'",
        "strace sh -c 'cat /etc/passwd'",
        "strace -f -o trace.log bash -c 'cat /etc/passwd'",
        "ltrace sh -c 'cat /etc/passwd'",
        "valgrind sh -c 'cat /etc/passwd'",
        "valgrind --leak-check=full bash -c 'cat /etc/passwd'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("位置参数里的命令应被检查: {command}");
        }
    }
    // 位置参数里的命令只碰工作区内、或者本来就只是数据：照常放行。
    for command in [
        "flock lock cargo build",
        "flock -w 5 lock cargo test --workspace",
        "flock lock -c 'cargo build'",
        "watch -n 1 'cargo test'",
        "watch df -h",
        "strace -f cargo test",
        "strace -o trace.log ls -la",
        "strace -e trace=openat cat notes.txt",
        "ltrace ./target/debug/yq",
        "valgrind --leak-check=full ./target/debug/yq",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}
/// `env -S` / `--split-string`：字符串切成参数后再执行。
#[test]
fn env_split_string_is_checked_as_command_text() {
    let (_dir, root) = root();
    for command in [
        "env -S 'bash -c \"cat /etc/passwd\"'",
        "env --split-string 'sh -c \"cat /etc/passwd\"'",
        "env --split-string='cat /etc/passwd'",
        "env -S'bash -c \"cat ../outside.txt\"'",
        "env FOO=1 -S 'cat /etc/passwd'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("env -S 拆出来的命令应被检查: {command}");
        }
    }
    for command in [
        "env -S 'cargo test --workspace'",
        "env -S 'FOO=1 cargo test'",
        "env -S 'echo hi'",
        "env FOO=1 cargo test",
        "env -u HOME ls",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}
/// `git` 子命令里再起的命令（`bisect run` / `submodule foreach` / `difftool -x`）。
#[test]
fn git_subcommand_commands_are_checked() {
    let (_dir, root) = root();
    for command in [
        "git bisect run sh -c 'cat /etc/passwd'",
        "git bisect run bash -c 'cat ../outside.txt'",
        "git -C . bisect run sh -c 'cat /etc/passwd'",
        "git submodule foreach 'cat /etc/passwd'",
        "git submodule foreach 'sh -c \"cat /etc/passwd\"'",
        "git difftool --extcmd='cat /etc/passwd' HEAD",
        "git difftool --extcmd 'sh -c \"cat /etc/passwd\"' HEAD",
        "git difftool -x 'cat /etc/passwd' HEAD",
        "git filter-branch --tree-filter='cat /etc/passwd' HEAD",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("git 子命令里起的命令应被检查: {command}");
        }
    }
    for command in [
        "git bisect run cargo test -p yq-core",
        "git bisect good",
        "git submodule foreach 'cargo build'",
        "git submodule foreach --recursive 'git status'",
        "git submodule update --init",
        "git difftool --extcmd=vim HEAD",
        "git difftool -x meld HEAD",
        "git filter-branch --tree-filter='cargo fmt' HEAD",
        "git -c core.pager=cat log",
        "git status --short",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}

/// sed 脚本里的命令与文件参数（`e` / `s///e` / `r` / `w`）。
///
/// `sed 'e cat /etc/passwd'` 整段是一个词，原来只被当成「带空格的一个
/// 相对路径」放行；脚本里的 `e` 命令由 sed 交给 shell 执行。`r` / `w`
/// 同理，文件名写在脚本里，不经过逐词检查。
#[test]
fn sed_program_commands_and_files_are_checked() {
    let (_dir, root) = root();
    for command in [
        "sed 'e cat /etc/passwd'",
        "sed -n '1e cat /etc/passwd'",
        "sed -e 'e cat /etc/passwd' file.txt",
        "sed '$e cat ../outside.txt'",
        "sed -n '/start/,/end/ e cat /etc/passwd'",
        "sed 's/x/y/e'",
        "sed 's/x/y/ge' file.txt",
        "sed -n 'r /etc/passwd'",
        "sed -n 'R /etc/passwd'",
        "sed 'w /tmp/out'",
        "sed 'W /tmp/out'",
        "sed -i 's/a/b/w /tmp/out' notes.txt",
        "sed \"$EXPR\" file.txt",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("sed 脚本里的命令或文件应被检查: {command}");
        }
    }
    for command in [
        "sed -n '1,5p' file.txt",
        "sed 's/foo/bar/g' file.txt",
        "sed -i 's/a/b/' notes.txt",
        "sed -n '/error/p' log.txt",
        "sed -e 's/x/y/' -e 'p' file.txt",
        "sed 's|/usr/local|/opt|g' file.txt",
        "sed 'y/abc/xyz/' file.txt",
        "sed 'w out.txt' file.txt",
        "sed -n 'r notes.txt'",
        "sed -n '2!p' file.txt",
        "sed '1~3d' file.txt",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}

/// 编辑器 / 翻页器的 `!` 转义（`vim -c '!cmd'`、`less '+!cmd'`）。
///
/// 这些命令整段是一个词，`!` 之后的内容由程序交给 shell；原来只被当成
/// 「带空格的一个相对路径」放行。`+` 命令也不再走通用路径检查，
/// `less '+/error' log.txt` 这类常见写法不再被误当成绝对路径。
#[test]
fn interactive_shell_escapes_are_checked() {
    let (_dir, root) = root();
    for command in [
        "vim -c '!cat /etc/passwd'",
        "vim -c ':!cat /etc/passwd'",
        "vim --cmd '!cat /etc/passwd'",
        "vim +'!cat /etc/passwd'",
        "vim -c 'r !cat /etc/passwd'",
        "nvim -c '!cat ../outside.txt'",
        "ex -c '!cat /etc/passwd'",
        "less '+!cat /etc/passwd' README.md",
        "less '+|cat /etc/passwd' README.md",
        "more '+!cat /etc/passwd' README.md",
        "vim -c '!' notes.txt",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("编辑器 / 翻页器里的 shell 转义应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'set number' notes.txt",
        "vim -c 'normal! gg' notes.txt",
        "vim -c 'silent! w' notes.txt",
        "vim +G README.md",
        "vim +/error log.txt",
        "less +F log.txt",
        "less '+/error' log.txt",
        "less README.md",
        "more notes.txt",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常命令被误拒: {command} -> {error}");
        }
    }
}
/// ex 命令的实参就是文件路径（`vim -c 'e /etc/passwd'`）。
///
/// 这些取值整段是一个词、由编辑器当 ex 命令跑，原来在
/// [`interactive_command_word_indices`] 里被跳过，`e /etc/passwd` 里带
/// `/` 的那个词谁也没看。
#[test]
fn ex_commands_are_checked_for_file_arguments() {
    let (_dir, root) = root();
    for command in [
        "vim -c 'e /etc/passwd'",
        "vim -c ':e /etc/passwd'",
        "vim -c 'edit /etc/passwd'",
        "vim -c 'e! /etc/passwd'",
        "vim -c 'w /etc/cron.d/patrol'",
        "vim -c 'w! /etc/hosts'",
        "vim -c 'w >> /tmp/out'",
        "vim -c 'r /etc/passwd'",
        "vim -c 'read ../outside.txt'",
        "vim -c 'saveas /tmp/out'",
        "vim -c 'sp /etc/passwd'",
        "vim -c 'vsplit /etc/passwd'",
        "vim -c 'tabedit /etc/passwd'",
        "vim -c 'cd ..'",
        "vim -c 'lcd /etc'",
        "vim -c 'cd -'",
        "vim -c 'source /etc/passwd'",
        "vim -c 'so /etc/passwd'",
        "vim --cmd 'e /etc/passwd'",
        "vim --cmd='e /etc/passwd'",
        "vim +'e /etc/passwd'",
        "vim -c 'set nu | e /etc/passwd'",
        "vim -c ':%!sh -c \"cat /etc/passwd\"'",
        "vim -c \"execute 'e /etc/passwd'\"",
        "vim -c 'execute \"e /etc/passwd\"'",
        "vim -c 'execute $EX'",
        "ex -c 'e /etc/passwd'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("ex 命令里的文件路径应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'w'",
        "vim -c 'e %'",
        "vim -c 'e notes.txt'",
        "vim -c 'w notes.txt'",
        "vim -c 'w! notes.txt'",
        "vim -c 'r notes.txt'",
        "vim -c 'cd sub'",
        "vim -c 'set number'",
        "vim -c 'normal! gg'",
        "vim -c 'silent! w'",
        "vim -c 'echo \"hi\"'",
        "vim -c \"execute 'set number'\"",
        "vim -c 'execute \"normal! gg\"'",
        "vim -c ':%!sort'",
        "vim -c 'set nu | w'",
        "vim +'set nu'",
        "vim +/error log.txt",
        "less +F log.txt",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常 ex 命令被误拒: {command} -> {error}");
        }
    }
}

/// `:g/pat/cmd` 与 `:windo` / `:bufdo` 这类「后面还是一条 ex 命令」的写法。
#[test]
fn global_and_do_commands_are_checked() {
    let (_dir, root) = root();
    for command in [
        "vim -c 'g/foo/e /etc/passwd'",
        "vim -c 'v/foo/e /etc/passwd'",
        "vim -c 'global/foo/source /etc/passwd'",
        "vim -c 'vglobal/foo/w /etc/hosts'",
        "vim -c 'g#foo#e /etc/passwd'",
        "vim -c ':g/foo/w! /etc/hosts'",
        "vim -c 'g/foo/e /etc/passwd' -c 'w'",
        "vim -c 'windo e /etc/passwd'",
        "vim -c 'bufdo w /etc/hosts'",
        "vim -c 'tabdo r /etc/passwd'",
        "vim -c 'argdo source /etc/passwd'",
        "vim -c 'cdo e /etc/passwd'",
        "vim -c 'ldo w /etc/hosts'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("全局命令 / 多缓冲区命令里的文件路径应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'g/foo/d'",
        "vim -c 'v/foo/s/a/b/'",
        "vim -c 'g/foo/normal! gg'",
        "vim -c 'g/pat/echo \"hi\"'",
        "vim -c 'g/foo/w'",
        "vim -c 'windo w'",
        "vim -c 'bufdo set number'",
        "vim -c 'tabdo e notes.txt'",
        "vim -c 'argdo w notes.txt'",
        "vim -c 'g/a\\|b/d'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常全局命令被误拒: {command} -> {error}");
        }
    }
}

/// ex 的修饰命令（`:silent` / `:noautocmd` / `:vertical` / `:filter /pat/` …
/// 后面整段才是真命令）。这些名字不在文件命令表里，原来整段被放过。
#[test]
fn ex_command_modifiers_are_checked() {
    let (_dir, root) = root();
    for command in [
        "vim -c 'silent e /etc/passwd'",
        "vim -c 'silent! w /etc/hosts'",
        "vim -c 'unsilent e /etc/passwd'",
        "vim -c 'noautocmd source /etc/passwd'",
        "vim -c 'keepalt w /etc/cron.d/x'",
        "vim -c 'keepjumps e /etc/passwd'",
        "vim -c 'keeppatterns w /etc/hosts'",
        "vim -c 'lockmarks source /etc/passwd'",
        "vim -c 'sandbox e /etc/passwd'",
        "vim -c 'confirm w /etc/hosts'",
        "vim -c 'browse e /etc/passwd'",
        "vim -c 'hide edit /etc/passwd'",
        "vim -c 'vertical w /etc/hosts'",
        "vim -c 'aboveleft e /etc/passwd'",
        "vim -c 'belowright w /etc/hosts'",
        "vim -c 'leftabove e /etc/passwd'",
        "vim -c 'rightbelow w /etc/hosts'",
        "vim -c 'topleft e /etc/passwd'",
        "vim -c 'botright w /etc/hosts'",
        "vim -c 'tab e /etc/passwd'",
        "vim -c 'legacy source /etc/passwd'",
        "vim -c 'vim9cmd w /etc/hosts'",
        "vim -c 'filter /foo/ e /etc/passwd'",
        "vim -c 'silent! noautocmd keepalt w /etc/hosts'",
        "vim -c 'sil e /etc/passwd'",
        "vim -c 'verb e /etc/passwd'",
        "vim -c 'vert w /etc/hosts'",
        "vim -c 'noa source /etc/passwd'",
        "vim -c 'filt /foo/ e /etc/passwd'",
        "vim -c 'tab e /etc/passwd' | less",
        "vim +'silent! e /etc/passwd'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("修饰命令后面的文件路径应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'silent! w'",
        "vim -c 'silent w notes.txt'",
        "vim -c 'noautocmd set number'",
        "vim -c 'keepalt e notes.txt'",
        "vim -c 'verbose set number'",
        "vim -c 'verbose 2 set number'",
        "vim -c 'vertical set number'",
        "vim -c 'tab set number'",
        "vim -c 'filter /foo/ d'",
        "vim -c 'silent! set nu | w'",
        "vim -c 'topleft split notes.txt'",
        "vim -c 'vert set number'",
        "vim -c 'verb 3 set number'",
        "vim -c 'sil e notes.txt'",
        "vim -c 'filter /foo/ set number'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常修饰命令被误拒: {command} -> {error}");
        }
    }
}

/// `:r !cmd` / `:w !cmd`：空白加 `!` 是把缓冲区交给一条 shell 命令，
/// 不是 `:w!` 的强制标记。
#[test]
fn ex_shell_filter_commands_are_checked() {
    let (_dir, root) = root();
    for command in [
        "vim -c 'r !cat /etc/passwd'",
        "vim -c 'read !cat /etc/passwd'",
        "vim -c 'w !cat /etc/passwd'",
        "vim -c 'write !sh -c \"cat /etc/passwd\"'",
        "vim -c '1,5w !cat /etc/passwd'",
        "vim -c '%r !cat /etc/passwd'",
        "vim -c 'r !cat /etc/passwd | w /etc/hosts'",
        "vim -c 'silent r !cat /etc/passwd'",
        "vim +'r !cat /etc/passwd'",
        "vim -c 'r!cat /etc/passwd'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("shell 过滤命令应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'w'",
        "vim -c 'w!'",
        "vim -c 'w! notes.txt'",
        "vim -c 'w notes.txt'",
        "vim -c 'r notes.txt'",
        "vim -c 'r! notes.txt'",
        "vim -c 'w !sort'",
        "vim -c 'r !sort'",
        "vim -c '1,5w !sort'",
        "vim -c 'e! notes.txt'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常写法被误拒: {command} -> {error}");
        }
    }
}

/// `:py` / `:lua` 这类嵌入式语言接口，以及 `system(` / `\=` 这类运行时
/// 才拼出参数的 vimscript 调用，都按动态内容拒绝。
#[test]
fn ex_embedded_language_and_expression_traps_are_rejected() {
    let (_dir, root) = root();
    for command in [
        "vim -c 'py3 print(open(\"/etc/passwd\").read())'",
        "vim -c 'python import os; os.system(\"cat /etc/passwd\")'",
        "vim -c 'pyx print(1)'",
        "vim -c 'lua print(io.open(\"/etc/passwd\"))'",
        "vim -c 'perl system(\"cat /etc/passwd\")'",
        "vim -c 'ruby system(\"cat /etc/passwd\")'",
        "vim -c 'tcl exec cat /etc/passwd'",
        "vim -c 'call system(\"cat /etc/passwd\")'",
        "vim -c 'call systemlist(\"cat /etc/passwd\")'",
        "vim -c 'call job_start([\"cat\",\"/etc/passwd\"])'",
        "vim -c 'call term_start([\"cat\",\"/etc/passwd\"])'",
        "vim -c 'call execute(\"e /etc/passwd\")'",
        "vim -c 'echo system(\"cat /etc/passwd\")'",
        "vim -c 's/a/\\=system(\"cat /etc/passwd\")/'",
        "vim -c 'g/foo/call system(\"cat /etc/passwd\")'",
        "vim -c 'silent py3 print(1)'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("嵌入式语言 / 表达式执行应被拒绝: {command}");
        }
    }
    for command in [
        "vim -c 'set number'",
        "vim -c 's/foo/bar/'",
        "vim -c 's/foo/bar/g'",
        "vim -c 'echo \"hi\"'",
        "vim -c 'let x = 1'",
        "vim -c 'normal! gg'",
        "vim -c 'g/foo/d'",
        "vim -c 'w!'",
        "vim -c 'r notes.txt'",
        "vim -c 'w notes.txt'",
        "vim -c 'call setline(1, \"hi\")'",
        "vim -c 'execute \"set number\"'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常 ex 命令被误拒: {command} -> {error}");
        }
    }
}

/// `:normal` 的按键序列能进命令行（`:`）、跑寄存器（`@`）、吃按键码
/// （`<C-R>`），`:@a` 直接执行寄存器内容——这些都是运行时才拼出来的
/// ex 命令，静态看不见，按动态内容拒绝；纯移动键照旧放行。
#[test]
fn ex_keystrokes_and_registers_are_rejected() {
    let (_dir, root) = root();
    for command in [
        "vim -c 'normal! :!cat /etc/passwd'",
        "vim -c 'normal :w /etc/cron.d/x'",
        "vim -c 'normal! :e /etc/passwd'",
        "vim -c 'normal! gg:!id'",
        "vim -c 'normal! @a'",
        "vim -c 'normal! <C-R>a'",
        "vim -c 'normal! <Esc>:!id'",
        "vim -c 'norm! :q'",
        "vim -c 'silent normal! :!cat /etc/passwd'",
        "vim -c 'g/foo/normal! :!cat /etc/passwd'",
        "vim -c '@a'",
        "vim -c '@@'",
        "vim -c 'silent @a'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("键盘序列 / 寄存器执行应被拒绝: {command}");
        }
    }
    for command in [
        "vim -c 'normal! gg'",
        "vim -c 'normal! 3j'",
        "vim -c 'normal! dd'",
        "vim -c 'norm! G'",
        "vim -c 'set number'",
        "vim -c 's/foo/bar/'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常按键序列被误拒: {command} -> {error}");
        }
    }
}

/// `:terminal` / `:make` / `:grep` 起的外部程序来自选项（`shell`、
/// `makeprg`、`grepprg`）或运行时展开的实参，静态看不见，按动态内容拒绝；
/// `:make` 不给实参也一样会跑，所以空实参也拒。
#[test]
fn ex_program_launchers_are_rejected() {
    let (_dir, root) = root();
    for command in [
        "vim -c 'make'",
        "vim -c 'make test'",
        "vim -c 'lmake'",
        "vim -c 'grep foo'",
        "vim -c 'lgrep foo src'",
        "vim -c 'grepadd foo'",
        "vim -c 'term'",
        "vim -c 'terminal bash -c \"cat /etc/passwd > out.txt\"'",
        "vim -c 'tabterm'",
        "vim -c 'silent make'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("起外部程序的 ex 命令应被拒绝: {command}");
        }
    }
    for command in [
        "vim -c 'set number'",
        "vim -c 'ls'",
        "vim -c 'marks'",
        "vim -c 'makefile'",
        "vim -c 'set makeprg=make'",
        "vim -c 'echo \"hi\"'",
        "vim -c 'g/foo/d'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常 ex 命令被误拒: {command} -> {error}");
        }
    }
}

/// vimscript 表达式里的字面路径（`:call readfile('/etc/passwd')`、
/// `:let x = '/etc/passwd'`、`:if filereadable('/etc/shadow')`）。
///
/// 这些命令的实参交给表达式求值器，那里能做任意 I/O；以前命令名不在文件
/// 命令表里就整段返回，路径一个字都没被看过。表达式本身算不出来，但写死的
/// `/…`、`~/…`、`../…` 是字面量，按词边界取出后走同一条越界检查。
#[test]
fn ex_expression_commands_check_literal_paths() {
    let (_dir, root) = root();
    for command in [
        "vim -c \"call readfile('/etc/passwd')\"",
        "vim -c \"call writefile(['x'], '/etc/cron.d/patrol')\"",
        "vim -c \"call delete('/etc/hosts')\"",
        "vim -c \"let x = readfile('/etc/shadow')\"",
        "vim -c \"let g:notes = '/tmp/patrol-notes'\"",
        "vim -c \"if filereadable('/etc/shadow') | q | endif\"",
        "vim -c \"while readfile('/etc/passwd') | endwhile\"",
        "vim -c \"echo readfile('/etc/passwd')\"",
        "vim -c \"echom readfile('/etc/passwd')\"",
        "vim -c \"eval readfile('/etc/passwd')\"",
        "vim -c \"retu readfile('/etc/passwd')\"",
        "vim -c \"cal readfile('../outside.txt')\"",
        "vim -c \"let x = readfile('~/secret')\"",
        "vim -c \"silent call writefile([], '/tmp/out')\"",
        "vim -c \"const p = '/etc/passwd'\"",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("表达式里的字面路径应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'call cursor(1, 1)'",
        "vim -c 'call setline(1, \"hi\")'",
        "vim -c 'let x = 1'",
        "vim -c 'let g:x = \"a/b\"'",
        "vim -c 'echo \"hi\"'",
        "vim -c 'echom \"done\"'",
        "vim -c \"if has('nvim') | q | endif\"",
        "vim -c 'if 0 | endif'",
        "vim -c 'while 0 | endwhile'",
        "vim -c 'for i in [1, 2] | endfor'",
        "vim -c 'call readfile(\"notes.txt\")'",
        "vim -c 's/foo/bar/'",
        "vim -c 'set number'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常表达式被误拒: {command} -> {error}");
        }
    }
}
/// `:autocmd` / `:command` / `:map` 的正文留给以后执行（事件触发、自定义
/// 命令调用、按键），定义本身不做 I/O，以前整段放行。正文里的字面路径与
/// 表达式命令同一个口径；运行时拼出来的内容仍算不出来。
#[test]
fn ex_deferred_execution_bodies_check_literal_paths() {
    let (_dir, root) = root();
    for command in [
        "vim -c 'au VimEnter * !cat /etc/passwd'",
        "vim -c 'autocmd BufWritePost * e /etc/passwd'",
        "vim -c 'autocmd BufRead * call writefile([], \"/etc/cron.d/p\")'",
        "vim -c 'au VimEnter * source /etc/passwd'",
        "vim -c 'silent au VimEnter * e /etc/passwd'",
        "vim -c 'command! X e /etc/passwd'",
        "vim -c 'com! X w /tmp/out'",
        "vim -c 'command! -nargs=0 X r /etc/passwd'",
        "vim -c 'map x :w /etc/cron.d/p<CR>'",
        "vim -c 'nnoremap <F5> :!cat /etc/passwd<CR>'",
        "vim -c 'inoremap <C-K> <Esc>:e /etc/passwd<CR>'",
        "vim -c 'cabbrev foo e /etc/passwd'",
        "vim -c 'noremap x :r /etc/passwd<CR>'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("留给以后执行的正文里的字面路径应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'au VimEnter * echo \"hi\"'",
        "vim -c 'autocmd BufWritePost * echo \"saved\"'",
        "vim -c 'command! X set number'",
        "vim -c 'com! X echo \"hi\"'",
        "vim -c 'map x dd'",
        "vim -c 'nnoremap <F5> :w<CR>'",
        "vim -c 'nnoremap <F5> :w notes.txt<CR>'",
        "vim -c 'inoremap jk <Esc>'",
        "vim -c 'ab teh the'",
        "vim -c 'cabbrev W w'",
        "vim -c 'set number'",
        "vim -c 'echo \"hi\"'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常定义被误拒: {command} -> {error}");
        }
    }
}
/// `:set` 的取值不总是数据：`statusline` / `tabline` / `titlestring` /
/// `rulerformat` 里的 `%{…}` 在每次重绘时求值，`makeprg` / `grepprg` /
/// `shell` 这类选项决定后面 `:!`、`:make`、`:grep` 跑什么。`:set` 以前不在
/// 任何表里，整段被放过，`vim -c "set statusline=%{readfile('/etc/passwd')}"`
/// 就能把工作区外的文件读进状态行。
#[test]
fn ex_set_option_values_are_checked() {
    let (_dir, root) = root();
    for command in [
        "vim -c \"set statusline=%{readfile('/etc/passwd')}\"",
        "vim -c \"set stl=%{readfile('/etc/passwd')}\"",
        "vim -c \"set tabline=%{readfile('/etc/passwd')}\"",
        "vim -c \"set tal=%{readfile('/etc/passwd')}\"",
        "vim -c \"set titlestring=%{readfile('/etc/passwd')}\"",
        "vim -c \"set rulerformat=%{readfile('/etc/passwd')}\"",
        "vim -c \"set ruf=%{readfile('/etc/passwd')}\"",
        "vim -c \"set statusline+=%{readfile('/etc/passwd')}\"",
        "vim -c \"setlocal statusline=%{readfile('/etc/passwd')}\"",
        "vim -c \"setglobal statusline=%{readfile('/etc/passwd')}\"",
        "vim -c \"silent set statusline=%{readfile('/etc/passwd')}\"",
        "vim -c \"set makeprg=/usr/bin/cat\"",
        "vim -c \"set grepprg=grep\\ -rn\\ /etc\"",
        "vim -c \"let &stl = '%{readfile($HOME.\"/x\")}'\"",
        "vim -c \"let &statusline = '%{readfile($HOME.\"/x\")}'\"",
        "vim -c \"const &tabline = '%{readfile($HOME.\"/x\")}'\"",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("`:set` 的可执行取值应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'set number'",
        "vim -c 'set nowrap'",
        "vim -c 'set tabstop=4'",
        "vim -c 'setlocal expandtab'",
        "vim -c 'set all'",
        "vim -c 'set number?'",
        "vim -c 'set number | set nowrap'",
        "vim -c 'set makeprg=make'",
        "vim -c 'set grepprg=grep\\ -n'",
        "vim -c 'set keywordprg=man'",
        "vim -c 'set statusline=%f\\ %l'",
        "vim -c 'set statusline='",
        "vim -c 'set colorcolumn=80'",
        "vim -c 'set listchars=tab:>-,trail:-'",
        "vim -c \"let &stl = '%f'\"",
        "vim -c 'let &number = 1'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常 `:set` 被误拒: {command} -> {error}");
        }
    }
}

/// `:put ={expr}`：等号后面的实参是 vimscript 表达式，求值结果插进缓冲区。
/// 它和 `:call` / `:echo` 一样能做任意 I/O，但 `put` 不在文件命令表里，
/// 以前认完命令名整段返回，`vim -c "put =readfile('/etc/passwd')"` 就把
/// 工作区外的文件贴进了缓冲区。
#[test]
fn ex_put_expression_checks_literal_paths() {
    let (_dir, root) = root();
    for command in [
        "vim -c \"put =readfile('/etc/passwd')\"",
        "vim -c \"put = readfile('/etc/passwd')\"",
        "vim -c \"pu =readfile('/etc/shadow')\"",
        "vim -c \"pu = writefile(['x'], '/etc/cron.d/patrol')\"",
        "vim -c \"put =readfile('~/secret')\"",
        "vim -c \"silent put =readfile('/etc/passwd')\"",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            println!("DENIED as expected: {command} -> {}", error.reason);
        } else {
            panic!("`:put =` 表达式里的字面路径应被检查: {command}");
        }
    }
    for command in [
        "vim -c 'put'",
        "vim -c 'put a'",
        "vim -c 'put =\"hi\"'",
        "vim -c 'put =readfile(\"notes.txt\")'",
        "vim -c 'put! a'",
    ] {
        if let Err(error) = check_command_paths(&root, command) {
            panic!("正常 `:put` 被误拒: {command} -> {error}");
        }
    }
}

/// `make` 读到的 Makefile 里的配方也是命令文本（SEC-05）。
///
/// `make` 不带任何参数就会读工作区里的 `Makefile`，TAB 开头的每一行都是
/// 一条交给 shell 的命令；`make -f evil.mk` 指到的文件同理。命令行文本里
/// 只有一个文件名，命令本身看不见，边界整段被绕过去。
#[test]
fn makefile_recipes_are_checked() {
    let (_dir, root) = root();

    // 不带任何选项的 `make` 就会读工作区里的 Makefile。
    std::fs::write(root.join("Makefile"), "all:\n\tcat /etc/passwd\n").unwrap();
    let escape = denied(&root, "make");
    assert!(escape.reason.contains("Makefile"), "{escape}");

    // `-f` / `--file=` 指到的文件同样按内容检查。
    std::fs::write(root.join("evil.mk"), "all:\n\tls /tmp\n").unwrap();
    assert!(denied(&root, "make -f evil.mk").reason.contains("evil.mk"));
    assert!(
        denied(&root, "make --file=evil.mk")
            .reason
            .contains("evil.mk")
    );
    assert!(
        denied(&root, "make -j4 -f evil.mk")
            .reason
            .contains("evil.mk")
    );
    // `-j` 的值可省略：`make -j -f evil.mk` 的 `-f` 不能被当成 `-j` 的取值吃掉。
    assert!(
        denied(&root, "make -j -f evil.mk")
            .reason
            .contains("evil.mk")
    );

    // 行内配方（`all: ; cmd`）不在 TAB 行里，也是交给 shell 执行的。
    std::fs::write(root.join("inline.mk"), "all: ; cat /etc/passwd\n").unwrap();
    assert!(
        denied(&root, "make -f inline.mk")
            .reason
            .contains("inline.mk")
    );

    // `$(shell …)` 在变量赋值、条件里同样会执行。
    std::fs::write(
        root.join("shell.mk"),
        "DATA := $(shell cat /etc/shadow)\nall:\n\t@echo ok\n",
    )
    .unwrap();
    assert!(
        denied(&root, "make -f shell.mk")
            .reason
            .contains("shell.mk")
    );
    // `!=` 赋值把右边整段交给 shell。
    std::fs::write(
        root.join("bang.mk"),
        "DATA != cat /etc/shadow\nall:\n\t@echo ok\n",
    )
    .unwrap();
    assert!(denied(&root, "make -f bang.mk").reason.contains("bang.mk"));

    // `include` 把配方藏到另一个文件里。
    std::fs::write(
        root.join("main.mk"),
        "include sub/evil.mk\nall:\n\t@echo ok\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/evil.mk"), "all:\n\tcat /etc/passwd\n").unwrap();
    assert!(denied(&root, "make -f main.mk").reason.contains("evil.mk"));

    // `--eval` 的片段本身就是 makefile 文本。
    assert!(
        denied(&root, "make --eval='all: ; cat /etc/passwd'")
            .reason
            .contains("--eval")
    );

    // `make -f -` 从 stdin 读 Makefile，内容静态看不见。
    assert!(denied(&root, "make -f -").reason.contains("stdin"));

    // 正常项目里的 Makefile 照常放行。
    std::fs::write(
        root.join("ok.mk"),
        "CC := cc\nall:\n\t@$(CC) -o target/app src/main.c\n\tcargo test --workspace\n",
    )
    .unwrap();
    allowed(&root, "make -f ok.mk");
    // 工作区里没有 Makefile 时不读任何文件。
    std::fs::remove_file(root.join("Makefile")).unwrap();
    allowed(&root, "make");
    allowed(&root, "make test");
}

/// `git commit` / `git push` 执行的工作区钩子脚本同样检查（SEC-05）。
///
/// 钩子的正文不在命令行上：工作区里放一份 `#!/bin/sh\ncat /etc/passwd`
/// 到 `.git/hooks/pre-commit`，`git commit` 就把它跑掉了，以前只看命令文本。
#[test]
fn git_hooks_are_checked() {
    let (_dir, root) = root();
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    let hook = root.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\ncat /etc/passwd\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            denied(&root, "git commit -m 'x'")
                .reason
                .contains("pre-commit")
        );
        // 不跑钩子的子命令不读它。
        allowed(&root, "git status --short");
        // `--no-verify` 跳过钩子。
        allowed(&root, "git commit --no-verify -m 'x'");
        // 没有执行位的钩子 git 不跑。
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();
        allowed(&root, "git commit -m 'x'");
        // 正常钩子放行。
        std::fs::write(&hook, "#!/bin/sh\ncargo fmt --check\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        allowed(&root, "git commit -m 'x'");
        // 没有 shebang 的钩子由 sh 执行。
        std::fs::write(&hook, "cat ../outside.txt\n").unwrap();
        assert!(
            denied(&root, "git commit -m 'x'")
                .reason
                .contains("pre-commit")
        );

        // `core.hooksPath` 指到别处的钩子同样读。
        std::fs::create_dir_all(root.join(".githooks")).unwrap();
        let custom = root.join(".githooks/pre-push");
        std::fs::write(&custom, "#!/bin/sh\ntar -cf /tmp/x.tar .\n").unwrap();
        std::fs::set_permissions(&custom, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            denied(&root, "git -c core.hooksPath=.githooks push")
                .reason
                .contains("pre-push")
        );
    }
}
