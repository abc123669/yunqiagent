# RC3a 日志脱敏与工作区边界复核

## YQ-033　确认共享脱敏遗漏，已补齐本次已知格式

合流后，`crates/yq-redact/src/lib.rs` 的字符串键名和字节键名维护两份规则，认证方案识别不含 QQBot 与 ApiKey。按空格扫描时，转义引号里的多词凭据会被截断，Cookie 的后续项可能漏出。Telegram 机器人凭据在路径中，普通 URL 查询参数处理无法覆盖。

- `sensitive_key` 与纯文本扫描统一使用 `sensitive_key_bytes`。补充 Cookie、Set-Cookie、passphrase、privateKey、以 _key、_cookie 或 _passphrase 结尾的字段，大小写和连字符统一处理。裸词 key、普通英文 Basic 和无关路径仍沿用原有约束。
- `is_scheme_word` 和 `consume_secret_value` 覆盖 QQBot 与 ApiKey，区分值的开头引号以及转义层级。Cookie 字段处理分号连接的多项，字面 HTTP Cookie 头遮盖至行尾，保留下一行诊断。
- `mask_bot_paths` 在文本拆词前处理路径中的数字型 bot ID 和凭据，支持冒号及其百分号编码，保留后续方法名。只在合成字符串上验证，未向 Telegram 或 QQ 发送请求。
- 本次检查时，`crates/yq-cli/src/api.rs` 的消息处理错误分支已经将错误文本交给共享脱敏后写日志，并向请求方返回通用错误。共享函数不能覆盖绕开它的直接日志，不能保证阻止任意编码、分片或异常结构内的信息泄露。宽泛的 _key 后缀也可能遮盖业务键。未清理旧日志、数据库或备份。

**验证**　直接用 rustc 编译当前 `yq-redact/src/lib.rs`，链接本地工作区的 serde_json，18 项全部通过。新增测试 `masks_transport_secrets_without_consuming_the_next_log_line`、`bot_path_redaction_preserves_method_and_unrelated_text` 只用 FIXTURE 标识和 .invalid 域名。检查了转义引号、多项 Cookie、嵌套 JSON、路径、方法及无关文字的保留。可用 `cargo test --locked -p yq-redact` 复验。

## YQ-039　确认 Windows 路径识别不足，静态保护已加强

合流后，`crates/yq-core/src/tools/shell_guard.rs` 中 `path_like` 忽略反斜杠和盘符，未引用的反斜杠还可能先被 shell 词法处理吞掉。内联程序扫描会在盘符后的冒号处截断。调用点在 `crates/yq-core/src/tools/bash.rs`，仅启用工作区边界时检查。按现有约定保留本地管理员显式不启用边界的操作模式，未修改 `interactive_workspace` 的默认值或启停行为。空配置没有文件系统隔离能力。

- `tokenize` 在检查副本中保留可见的 Windows 路径分隔符，`path_candidates` 识别内联程序中的 Windows 绝对路径。选项、赋值、文件 URL 和脚本读取沿用共同校验。短选项的盘符识别排除 Perl 模块名的双冒号。
- `resolve` 在访问文件系统前拒绝可辨识的 UNC、设备路径、根相对路径、盘符相对路径和其他驱动器。规范化分隔符后比较现有最长前缀的实际位置和工作区根。设备描述符例外只接受纯数字编号。
- 新增测试 `bounded_windows_literals_use_the_workspace_and_never_contact_network_paths` 使用临时目录、合成盘符与 .invalid 标识，只检查文本和返回值，不执行输入命令。覆盖引号内外、父目录、短选项、文件 URL、内联代码、工作区内相对和绝对路径。曾发现将 Perl 模块分隔符误判为盘符，保留原回归后修正。直接用 rustc 编译当前文件并链接本地 yq_distributed，Windows 上最终 57 项全部通过。可用 `cargo test --locked -p yq-core shell_guard` 复验。

**仍有边界**　检查和执行之间存在时间差（TOCTOU）。在实际打开文件前，路径、目录、符号链接、联接点或脚本内容仍可能变化。静态解析也无法穷举解释器运行时拼接、动态加载和子进程行为。当前工作区检查并未建立独立执行身份或操作系统沙箱，不能把任意不可信命令视作已安全隔离。本次没有验证生产机器权限、真实远端文件系统或竞态下的隔离保证。
