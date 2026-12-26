# YunqiAgent 2.0 → 3.0.0 开发台账

## 2026-11-27 源码基线

本轮以用户指定完整包中的源码目录为工作树。父提交为 \`6abf26f\`，归档包含 36 条历史提交、已修改的 CLI／LLM／Core 文件，以及尚未跟踪的 \`gate.rs\`、\`shared.rs\`。这些归档内变更保留。部署配置、令牌文件、会话快照、备份和二进制留在原包中。归档内历史运维资料只用于了解背景。

工作区有 17 个 Rust crate。归档的 README、SPEC、修复说明和历史评测描述的是不同阶段。部署、评测结论和已落地能力以源代码入口及本轮复验为准。

## 现状与验收口径

| 子系统 | 归档中可确认的实现 | 本轮或后续验收 |
|---|---|---|
| 陪伴运行时 | CLI、TUI、桌面 stdio、OneBot/Kenkin、官方 QQ。原生工具、文本兼容、停机信号、滚动上下文和前缀缓存 | 工作区测试。真实 QQ、真实 Provider、独立运行的桌面 GUI 仍需验收 |
| 分布式 | Tailnet WS、Worker token、Inventory、租约、事件 outbox、Provider 断路器、Master 验收 | 本轮增加启动握手及序号顺序事务。需验证 Linux/Windows 混合 Worker、物理断网、进程树退出、长驻 |
| PostgreSQL | 迁移 001–011、pgvector、分区、会话和投递台账 | 本轮追加 012、013。旧迁移 SQL 保持原样 |
| 记忆 | 五种历史 kind、PostgreSQL CRUD、四路融合算法、按需注入 | 正常入口只传空向量，实际召回依赖全文和中文词元，时间和重要度调整排序。向量生成、冲突确认、记忆版本、长期承诺跟踪仍待接入 |
| Life Loop | 定时、安静模式、静默选项、预算、探索、候选分享、Hub 闲时委派 | 本轮保护官方 QQ 目的地。模型的结构化 \`share\` 字段仍是旧协议，独立通知工具和可验证的认知闭环待实现 |
| Agent Hub | 本机 Codex、OpenCode、DSH 路由，分布 Worker 实现 Codex、Claude Code、Hermes | 静态能力表加探测。不同入口覆盖不同，版本特性、真实凭据、取消和恢复仍需逐适配器验证 |
| UI 和事件 | TUI、桌面进程的 stdio 事件、Worker WebSocket、Hub 列表和日志 | 本归档中没有可验收的 Web UI 工程，桌面 stdio 不等同于桌面前端验收 |
| 插件与人格 | Persona 配置加载、插件 registry、stdio RPC、WASM 壳 | 保留 Persona 配置路径。插件隔离和长期人格连续性需要独立评测 |
| 世界状态和目标 | 本轮增加数据库和本地操作员 CLI | 版本历史、事实证据标签、目标依赖、暂停／恢复、终态结果。模型自主目标、关注队列、目标冲突分析和经验复用未接入 |

## 统一问题清单

| ID | 优先级 | 状态 | 问题与证据 |
|---|---|---|---|
| SEC-01 | P0 | 修复，需线上验收 | QQ 会话此前可调用主机读写、命令和委派。运行时默认只注册会话记忆和待办，拒绝未注册调用发生在备份和执行之前。只有显式授权的私聊能恢复主机能力 |
| SEC-02 | P0 | 修复，需线上验收 | QQ 全库召回和工具 CRUD 可跨会话。SQL 在候选产生及读写前限定受信会话键。历史无归属数据保留给本机操作员 |
| SEC-03 | P0 | 修复，需线上验收 | OneBot 反向 WS 忽略 token，断连后写循环会阻塞重连。握手鉴权、非回环配置检查、消息大小上限和双向结束处理已接入 |
| DIST-01 | P0 | 修复，需多机验收 | Worker 原先在 Master 接受前启动。租约 v2 分离分配和执行授权。未授过权的 v2 预约才会被自动重领，旧协议遗留和已授权任务保留为 recovering |
| DIST-02 | P1 | 修复，需多机验收 | 事件缺口后的终态原先能越序生效，数据库应用失败仍可能推进 ACK。现仅对连续序列应用，SQL 错误随事务回滚，持久结果是执行终态的传输入口 |
| ERR-01 | P1 | 已实现（B6 闭环） | 已于 2026-12-15 在 `yq-distributed::diagnostic`（并经 `yq-core::error` 重导出与任务局部作用域透传）定义 6 类统一错误分类（`Transient` / `Permanent` / `Auth` / `PolicyDenied` / `RateLimited` / `ContextOverflow`）、严重度（`ErrorSeverity`）、请求级 `CorrelationId` 生成/透传约定（`X-Correlation-Id` / `YQ_CORRELATION_ID`）与脱敏回执 `ErrorReceipt`；`yq-core`、`yq-db`、`yq-llm`、`yq-master`、`yq-hub` 与 `yq-cli`（REPL / Gateway HTTP+WS / QQ / Agent / Hub 委派与重试）已统一接入映射、同一 `correlation_id` 串联与 `yq-redact` 脱敏守门单测 |
| CONC-01 | P1 | 修复 | 同会话并发重置 /stop、journal，覆盖工具状态和历史。第二条正在处理的会话消息收到忙反馈。总并发闸门保留，取消等待修复潜在丢唤醒 |
| SEC-04 | P1 | 修复，需线上验收 | 官方 QQ 后台分享目标由最近会话改成显式收件人，仅该私聊自动读取心迹上下文。令牌片段和入站正文停止写控制台。Hub 适配器输出、执行事件、Worker 诊断与 LLM 诊断统一走共享 `yq-redact`（键值、引号多词值、方案词、URL 凭据，且保留多行原文排版）。检查点 JSONL 在 `CheckpointStore::save` 落盘前走同一份脱敏，不回写已有文件；`checkpoint` 命令打印 provider 和备注时再过一遍。工具证据 `[TOOL_TRACE]` 以及 `op_audit` 的 target、error_summary、backup_path 在写入前脱敏。控制台侧的进度行、工具调用解析失败片段、`YQ_DEBUG_RAW` 落盘、Agent/LLM 错误 Display、Hub 取消失败日志和 OneBot 连接 URL 同样走 `yq-redact`。同轮回灌给模型的工具结果原文和会话正文不在这条范围。没有线上或 soak 验收 |
| MEM-01 | P1 | 修复，需真库验收 | 工具从有限范围寻找唯一条目、先查后写导致并发重复和覆盖修改。按作用域和 kind 串行精确去重，唯一匹配在数据库查找，更新和删除携带快照条件 |
| MEM-02 | P1 | 部分修复（B10 补齐评测口径） | 无相关性条目依然进入 Prompt，且模型写入无来源。召回需要全文、词元或向量命中。模型写入标记 agent_tool 与待核实。**2026-12-15（B10 / GAP-16）**：已在隔离 PostgreSQL 16 + pgvector 0.8.7 + `pg_trgm` 1.6 上完成 `zhparser`/`pg_trgm`/Rust bigram+HNSW 取舍评估与 40 记忆×20 查询真实中文数据集对照评测（`docs/chinese-retrieval-eval.md`、`crates/yq-memory/src/eval.rs`、`scripts/zh_retrieval_eval.py`）：3.0.0 保留零定制 `pgvector` 镜像并将 `zhparser` 定位为可选优化项，清理 `search.rs` 误导性 `TODO(阶段四)`；热窗口下真实本地 `nomic-embed-text` 混合 RRF `Recall@5=0.850`（优于关键词 `0.700` 与向量单路 `0.600`），冷窗口（+600 行挤出 500 行窗口）下无向量关键词跌至 `0.050` 而 HNSW 混合 RRF 保持 `1.000`。自动语义冲突合并已在 028 生命周期落盘，中文原生多语嵌入模型线上实测仍按需接入 |
| DIST-03 | P1 | 部分修复 | Worker 执行错误有时占住并行槽，验证 timeout 只包等待进程且可能卡在输出管道。增加退出通知并限制整个验证调用。跨平台杀进程树、续租确认、验证取消仍未验收 |
| SEC-05 | P1 | 部分修复 | 共享 `confine_path`：边界开启时 read/write/edit 拒绝越出工作区的路径（含 `..`、绝对路径、符号链接），bash 的 cwd 钉在工作区根。Life Loop 与 companion_delegate 把工作目录收进 `[hub].default_workspace`，Hub 启动前拒绝非规范化目录；Worker 任务目录和验收文件走同一 helper。默认交互注册表（REPL / TUI / 桌面 / 授权私聊 / `hub submit`）默认仍无边界；可在 `[hub].interactive_workspace` 显式打开同一条边界（见下节），留空即与从前一致。bash 工具与备份命令（`tar` / `zstd` 管道）2026-12-09 起在 Unix 上按独立进程组启动，超时先整组 `SIGKILL` 再回收直接子进程（此前 `kill_on_drop` 只收直接子进程，`cargo test` 或压缩进程会在工具报超时后继续写工作区）；Windows 侧仍是只收直接子进程。2026-12-10 起边界打开时 bash 还会在执行前检查命令文本里的字面路径（`crates/yq-core/src/tools/shell_guard.rs`）：绝对路径、`..` 逃逸、`~`、重定向目标、`--flag=value` / `NAME=value` 的取值都按工作区根解析并拒绝越界；带变量 / 通配展开的路径无法静态求值，按越界拒绝；`sudo` / `su` / `chroot` / `nsenter` 这类会换身份或命名空间的命令直接拒绝；贴在短选项后面的值（`-C/etc`、`-I/usr/include`、`-Wl,-rpath,/usr/lib`）按逗号分组、剥掉选项字母后检查，单独的 `/` 当字段分隔符放过（`awk -F/`、`cut -d/`），因此 `-C/` 这种只给根目录的写法探测不到。heredoc 正文按数据跳过（`cat > s.sh <<'EOF'` 是写文件，不再被正文里的 `/usr/bin/env` 误伤），但同一逻辑行把正文交给解释器时（`bash <<EOF`、`cat <<EOF | sh`、`python3 <<EOF`）正文就是命令文本，照常逐词检查，避免一条 `bash <<EOF` 就成为后门。2026-12-10 起同一层还会递归检查解释器的脚本参数：`bash -c '…'`、`sh -ec '…'`、`busybox sh -c '…'`、`eval '…'` 里的脚本按同一套规则再扫一遍（最多 4 层，超过就拒绝），命令位置前面的 `NAME=value` 赋值前缀也会先跳过再认命令，`FOO=1 sudo …` / `FOO=1 bash -c '…'` 不再躲过检查；脚本**文件**的内容（`bash deploy.sh`）仍然不在范围。同一轮还收了 stdin 一侧：解释器从 stdin 读到的静态文本按命令文本检查——here-string（`bash <<< '…'`、`sh <<< '…'`）和 `echo` / `printf` 管道喂入（`echo 'cat /etc/passwd' | bash`）；接收方不是解释器（`grep x <<< y`）或已给脚本文件（`echo … | bash run.sh`）时 stdin 仍是数据，`bash <<< "$CMD"` 这种运行时拼出来的内容照旧算不出来。透明包装命令（`env` / `command` / `exec` / `nohup` / `nice` / `time` / `setsid` / `stdbuf` / `ionice` / `builtin`，以及 `timeout` / `taskset` / `chrt` 这类带时长或亲和性参数的外壳）同样先剥掉再认命令：`env bash -c '…'` 按 bash 检查，`env FOO=1 sudo …` 仍按换身份拒绝，`xargs` 这种会改造参数的除外。2026-12-10 起非 shell 解释器的内联代码也查字面路径：`python3 -c '…'`、`perl -e`、`ruby -e`、`node -e` / `--eval`、`php -r`、`lua -e` 和 `awk '…'` 的程序参数（带取值的选项如 `-W ignore`、`-Mstrict`、`-rjson` 先跳过），按词边界取出 `/…`、`~/…`、`../…` 候选再按工作区解析（`//` 整除与 JS 注释不被误判）；脚本**文件**内容仍不在范围，`eval "$cmd"` 这种运行时字符串同样算不出来。2026-12-10 起非 shell 解释器**从 stdin 读到的程序**也按候选路径扫：`python3 <<'EOF'` 的 heredoc 正文、`echo '…' | python3` 的管道字面量、`python3 <<< '…'` 的 here-string，此前都丢进 shell 词法里切，`os.system('cat /etc/passwd')` 只是「一个带空格的相对路径」，解析成工作区内的文件名就放行了；现在这类正文按 `path_candidates` 取词边界上的 `/…`、`~/…`、`../…` 候选再走同一条越界检查，shell 解释器（`bash <<EOF`、`cat <<EOF | sh`）仍按命令文本递归，数据型 heredoc（`cat > s.sh <<EOF`）照旧跳过。注释里写着绝对路径同样会被拒（`python3 -c '# /etc/passwd'` 早前就是这样，这里保持一致）。2026-12-10 起赋值给会被程序执行的变量（`GIT_SSH_COMMAND`、`GIT_EXTERNAL_DIFF`、`GIT_PAGER` / `PAGER` / `MANPAGER`、`GIT_EDITOR` / `GIT_SEQUENCE_EDITOR` / `EDITOR` / `VISUAL`、`LESSOPEN` / `LESSCLOSE`）以及 `git -c` 里由 git 交给 shell 执行的配置项（`core.pager`、`core.sshCommand`、`core.editor`、`core.fsmonitor`、`diff.external`、`interactive.diffFilter`、`sequence.editor`、`pager.*`、`alias.*='!…'`、`*.command` / `*.clean` / `*.smudge` / `*.process` / `*.driver` / `*.helper`）整段按命令文本检查：`GIT_SSH_COMMAND='cat /etc/passwd' git fetch`、`git -c core.pager='cat /etc/passwd' log` 此前被当成「一个带空格的字面路径」放行，现在按里面的真命令拒绝；普通变量赋值（`NO_COLOR=1`）和 `git -c user.name=…` 这类数据类配置不受影响。同一起点还把「参数里再起的命令」接了进来：`find -exec` / `-execdir` / `-ok` / `-okdir` 的子命令与 `xargs` 后面的命令，按同一套规则（换身份、逐词路径、`-c` 脚本递归、stdin 一侧）再查一遍，`find . -exec sh -c 'cat /etc/passwd' \;`、`xargs sh -c 'cat /etc/passwd'` 不再被当成普通参数；`xargs` 从 stdin 拼进来的数据仍然静态看不见，命令行里写死的部分照常检查。2026-12-10 起「选项取值就是命令」的写法也按命令文本检查：`tar --to-command` / `--use-compress-program` / `-I` / `--checkpoint-action=exec=…`、`git --upload-pack` / `--receive-pack` / `--exec`、`sort --compress-program`、`rsync -e` / `--rsh` / `--rsync-path`、`script -c`、`flock -c`、`ssh -o ProxyCommand=…` / `LocalCommand=…` 的取值原来只是一个普通词，被解析成工作区内的相对路径就放行；现在按同一套规则（换身份、逐词路径、`-c` 脚本递归、stdin 一侧）再查一遍，长选项认 `--opt=value`、短选项也认贴写的 `-Ivalue` / `-essh`，`ssh -o` 只认那两项、`tar --checkpoint-action` 只认 `exec=` 前缀，`StrictHostKeyChecking=no` 这类选项值不受影响。同一轮还收了「位置参数就是命令」的工具：`flock <file> cmd`、`watch '…'`（watch 把剩余参数拼成一条字符串交给 `sh -c`）、`strace` / `ltrace` / `valgrind` 后面那条命令，都按同一套规则再查一遍，深度与脚本递归共用 4 层上限；`flock lock sh -c 'cat /etc/passwd'`、`watch 'cat /etc/passwd'`、`strace -f -o trace.log bash -c '…'` 不再被当成普通参数。同一轮还收了 `env -S '…'` / `--split-string='…'`：这段字符串被 env 切成参数后再执行，本质是一条命令行，原来在剥离包装命令时被当成「选项取值」跳过；`env -S 'bash -c "cat /etc/passwd"'` 现在按命令文本拒绝。同一轮还收了 `git` 子命令里再起的命令：`git bisect run <cmd>`（argv 直接执行，按位置参数那段检查）、`git submodule foreach '<cmd>'`（子命令交给 shell，拼成一条字符串检查）、`git difftool` / `git mergetool` 的 `--extcmd=` / `-x`、`git filter-branch` 的 `--tree-filter=` / `--index-filter=` / `--msg-filter=` / `--commit-filter=` / `--tag-name-filter=`，`git bisect run sh -c 'cat /etc/passwd'`、`git submodule foreach 'cat /etc/passwd'` 不再被当成普通参数。2026-12-10 起 sed 的脚本参数也按 sed 语法扫一遍：`e <cmd>` 的文本当成命令检查，不带参数的 `e`（命令来自模式空间）与 `s///e`（替换结果当命令）按动态内容拒绝，`r` / `R` / `w` / `W` 的文件参数按路径检查；`sed 'e cat /etc/passwd'`、`sed -n 'r /etc/passwd'`、`sed 'w /tmp/out'` 不再被当成一个带空格的字面路径放行。脚本词本身不再走逐词路径检查，`sed -n '/error/p' log.txt` 这类常见写法也不再被误拒。2026-12-10 起编辑器与翻页器的 shell 转义也按命令文本检查：`vim -c` / `--cmd` 的取值、`vim` / `less` / `more` 的 `+cmd` 里，处于命令位置的 `!`（翻页器还有 `|`）之后的内容走同一套检查；`vim -c '!cat /etc/passwd'`、`less '+!cat /etc/passwd'` 此前被当成「带空格的一个相对路径」放行。`+` 命令与 `-c` 取值不再走通用逐词路径检查（它们是程序不是路径），`less '+/error' log.txt`、`vim +/error` 这类搜索写法也不再被误拒；2026-12-10 起 ex 命令的实参也按文件路径检查：`vim -c` / `--cmd` / `+cmd` 里的 `e` / `edit` / `r` / `read` / `w` / `write` / `saveas` / `sp` / `split` / `vsp` / `tabe` / `pedit` / `cd` / `lcd` / `tcd` / `source` 等命令的文件参数按工作区解析，`vim -c 'e /etc/passwd'`、`vim -c 'w /etc/cron.d/x'`、`vim -c 'source /etc/passwd'` 此前整段只是一个被跳过的词；`:w >> file` 的 `>>` 与 `%` / `#` 不算路径，`vim -c 'w'`、`vim -c 'cd sub'` 照常执行。`:execute` 只认整段就是一个字符串字面量的写法（`vim -c "execute 'e /etc/passwd'"` 拒绝），带拼接、变量、函数调用的表达式按动态内容拒绝；范围后的过滤器（`:%!sh -c '…'`）按命令文本检查。2026-12-10 起 `:g` / `:v` / `:global` / `:vglobal` 也算进来：模式用任意非字母数字字符当分隔符（`g/pat/d`、`g#pat#d`），取出模式后面那条 ex 命令再查一遍，`vim -c 'g/foo/e /etc/passwd'`、`vim -c 'v/foo/w /etc/hosts'` 不再放行；`:windo` / `:bufdo` / `:tabdo` / `:argdo` / `:cdo` / `:ldo` / `:cfdo` / `:lfdo` 后面整段就是一条 ex 命令，同样递归检查。命令行里带 `|` 的模式（`g/a\|b/e /etc/passwd`）在按 `|` 分段时已经看不见，`:normal` 的按键序列和 `@` 寄存器也仍看不见。2026-12-10 起 ex 的**修饰命令**也算进来：`:silent` / `:silent!` / `:unsilent` / `:verbose` / `:noautocmd` / `:keepalt` / `:keepjumps` / `:keeppatterns` / `:lockmarks` / `:sandbox` / `:confirm` / `:browse` / `:hide` / `:vertical` / `:aboveleft` / `:belowright` / `:leftabove` / `:rightbelow` / `:topleft` / `:botright` / `:tab` / `:legacy`（含 `:sil` / `:verb` / `:vert` / `:noa` 这类不撞车的缩写）自己不做事，后面整段才是真正的命令，原来认完 `silent` 这个名字就直接返回，`vim -c 'silent e /etc/passwd'`、`vim -c 'silent! w /etc/cron.d/x'`、`vim -c 'noautocmd source /etc/passwd'` 整段被放过；`:verbose 2 …` 的计数和 `:filter /pat/ cmd` 的模式会先跳过再查命令，`:vim9cmd` 只认全名（`:vim9` 缩写认不出）。同一轮还把 ex 里其余「内容静态看不见」的执行入口接进来：`:r!cmd` / `:read!cmd` 是 shell 过滤命令（`:read` 没有强制标记，`!` 紧跟命令名就是执行命令、把输出读进缓冲区，此前被当成「强制标记 + 一个叫 `cmd` 的文件」），`:w !cmd` 同样按命令文本检查；`:python` / `:py3` / `:pyx` / `:lua` / `:perl` / `:ruby` / `:tcl` / `:mzscheme` 这些嵌入式语言接口、`system(` / `systemlist(` / `job_start(` / `term_start(` / `execute(` 调用，以及 `:s///\=` 替换表达式，都按动态内容拒绝——`vim -c 'py3 print(open("/etc/passwd").read())'`、`vim -c 'call system("cat /etc/passwd")'`、`vim -c 'r!cat /etc/passwd'` 此前整段放行。`normal!`、`silent! w` 里的 `!` 只是普通字符。2026-12-11 起再看一层键盘与寄存器入口：`:normal` / `:norm` 的按键序列里出现 `:`（打开命令行）、`@`（跑寄存器）或 `<…>`（按键码）时按动态内容拒绝，`:@a` / `:@@` 直接执行寄存器内容同样拒绝——`vim -c 'normal :w /etc/cron.d/x'`、`vim -c 'normal! <C-R>a'`、`vim -c '@a'` 此前整段放行；纯移动键（`normal! gg`、`normal! 3j`）照旧放行。同一轮还把 `:terminal` / `:term` / `:tabterm` 与 `:make` / `:lmake` / `:grep` / `:lgrep` / `:grepadd` / `:lgrepadd` 按动态内容拒绝：它们起的程序与参数来自 `shell` / `makeprg` / `grepprg` 或运行时展开的实参，`:make` 连实参都可以不给——`vim -c 'make'`、`vim -c 'terminal bash -c "cat /etc/passwd > out.txt"'` 此前都放行。2026-12-11 起 vimscript 表达式的字面路径也算进来：`:call` / `:let` / `:const` / `:if` / `:elseif` / `:while` / `:for` / `:echo` / `:eval` / `:return` 这些命令的实参交给表达式求值器，而 `readfile` / `writefile` / `delete` 能做任意 I/O——`vim -c "call readfile('/etc/passwd')"`、`vim -c "call writefile(['x'], '/etc/cron.d/patrol')"`、`vim -c "if filereadable('/etc/shadow') | q | endif"` 此前整段放行；表达式本身算不出来，里面写死的 `/…`、`~/…`、`../…` 按词边界取出后走同一条越界检查（与 `python3 -c '…'` 同一口径），字符串里写绝对路径同样被拒。2026-12-11 起「留给以后执行的正文」也算进来：`:autocmd`（`:au`）、`:command`（`:com`）、`:map` / `:noremap` 一族与 `:abbreviate` 一族把正文留给事件触发、自定义命令调用或按键时执行，定义本身不做 I/O，以前认完命令名就整段返回——`vim -c 'au VimEnter * !cat /etc/passwd'` 启动时就执行，`vim -c 'command! X e /etc/passwd'` 再把 `:X` 交给它，`vim -c 'nnoremap <F5> :!cat /etc/passwd<CR>'` 同理；现在正文里的 `/…`、`~/…`、`../…` 按词边界取出走同一条越界检查，运行时拼出来的内容（`map x :!$CMD<CR>`）仍算不出来。2026-12-11 起 `:set` / `:setlocal` / `:setglobal` 的取值同样检查：表达式类选项（`statusline` / `tabline` / `titlestring` / `iconstring` / `rulerformat`）里的 `%{…}` 会在重绘时执行 vimscript，按动态内容拒绝，`:let` / `:const` 用 `&opt` 赋同样的值也拒；命令类选项（`makeprg` / `grepprg` / `shell` / `keywordprg` / `equalprg` / `formatprg`）的取值按命令文本里的字面路径检查，`vim -c "set statusline=%{readfile('/etc/passwd')}"`、`set makeprg=/usr/bin/cat` 此前整段放行，`set makeprg=make`、`set statusline=%f\ %l` 照常。2026-12-11 起 `:put ={expr}` 的表达式也按字面路径检查（`vim -c "put =readfile('/etc/passwd')"` 此前整段放行）。这仍是**意外拦截**而不是沙箱：运行时才拼出来的字符串（`eval "$cmd"`、变量展开后的路径）算不出来，独立执行身份、Windows 进程树、挂载命名空间、统一结构授权和危险操作审批都未做，不能记为验收通过。2026-12-11 起脚本文件内容也检查：`bash deploy.sh`、`sh scripts/check.sh`、`python3 run.py`，以及直接执行的可执行脚本 `./run.sh`（按 shebang 判断用哪种语法），都会在文件存在时读一遍再按同一套规则检查，上限 256 KiB、超限或路径含变量按动态拒绝，shebang 行本身跳过；文件还不存在时，解释器拿到的脚本文件与 `./x.sh` / `./gen.py` 这类名字认得出的脚本直接拒绝（同一条命令里刚 `printf … > s.sh` 生成再执行正是这样绕过边界的，检查时内容看不见；`./target/debug/yq` 这种还没 build 的编译产物照原样放行）；2026-12-11 起 vim 的脚本文件也逐条检查：`vim -S script.vim`（启动后把文件里的 ex 命令逐条跑）、`vim -u vimrc` 与 ex 自己的 `:source file` / `:so file` 执行的都不是命令行文本里的东西，所以文件存在时按 ex 语法逐条检查（`\` 续行合并、行首 `"` 是注释），上限同样 256 KiB，`-u NONE` / `NORC` / `DEFAULTS` 不读文件；`vim -S evil.vim`（正文 `!cat /etc/passwd`）此前只看路径；2026-12-11 起解释器选项里预加载的代码也按脚本内容检查：`python3 -m pkg.mod` 的模块入口（工作区里的 `pkg/mod.py` / `pkg/mod/__main__.py`；给了 `-m` 就没有脚本文件，后面的词是模块的 argv）与 `node -r` / `--require` / `--loader` / `--experimental-loader` / `--import` 指向的 hook 文件，`python3 -m evil`、`node -r ./evil.js` 此前整段放行；工作区里找不到的模块与 `ts-node/register` 这类裸模块名照旧放行 ；2026-12-11 起 `sed -f script.sed` / `--file=…` 与 `awk -f prog.awk`（含 `-fprog.awk`、`--file=`，以及 `gawk` / `mawk` / `nawk` / `busybox sed` / `busybox awk`）的程序**文件**也读一遍：sed 文件按 sed 语法找 `e` / `s///e` / `r` / `w`，awk 文件按候选路径扫描（`system(…)`、`getline < "…"`、`print > "…"`），文件还不存在时与解释器脚本同一条口径直接拒绝 ；2026-12-11 起 `ssh -F config` 指到的配置文件也读一遍：`ProxyCommand` / `LocalCommand` 与 `Match exec "…"` 是本地命令，按命令文本检查，`Include` 的简单路径跟着读（相对路径按配置文件所在目录解析，带通配或变量按动态内容拒绝），`-F none` 不读文件；`ssh -o ProxyCommand=…` 此前已在命令文本里查过，`-F` 这条一直只看路径；2026-12-11 起 `perl -M…` / `-m…` 与 `ruby -r…` 预加载的模块文件也读一遍：写成路径的 require（`-r./evil.rb`、`-M./Evil.pm`）按脚本文件查，模块名按 `-I` 目录（相对工作区根解析）去找 `Foo/Bar.pm` / `foo.rb`，找到才读，来自 site-packages 的照旧放行——`perl -I. -MEvil -e 1`、`ruby -I lib -r evil -e 1` 此前整段放行 ；2026-12-11 起 `tclsh` / `wish` / `expect` 的脚本文件也读一遍：`tclsh script.tcl` 的位置参数、`expect -f` / `--file=` 的取值按候选路径扫描（`spawn` / `exec` 起的是真实进程），`expect -c '…'` 的内联命令同样按候选路径查，`expect` 没有位置参数形式的脚本；2026-12-11 起 `make` 读到的 Makefile 也逐条检查：TAB 开头的配方（先剥掉行首的 `@` / `-` / `+`）按命令文本检查，行内配方（`all: ; cat /etc/passwd`）、`$(shell …)` 与 `NAME != …` 赋值同样按命令文本检查，`include` / `-include` / `sinclude` 的简单路径跟着读（相对 Makefile 所在目录，最多 4 层），`-C` 目录按它找默认 Makefile（`GNUmakefile` / `makefile` / `Makefile`）；`--eval='…'` 的片段按 makefile 文本检查；`-f -`、含变量/通配的 include 目标、还不存在的 Makefile 按算不准拒绝。`make` / `make -f evil.mk` 的配方此前整段看不见；2026-12-11 起 git 执行的钩子脚本也读一遍：`commit` / `merge` / `push` / `checkout` / `switch` / `rebase` / `am` / `gc` 会跑 `<git-dir>/hooks/` 下同名的可执行文件（没有 shebang 时按 `sh`，有 shebang 时按解释器判断语法），`-c core.hooksPath=…` 指到别处时按它找，`--no-verify` 跳过钩子时不读；没有执行位的钩子 git 自己也不跑 |
| LIFE-01 | P1 | 部分修复 | 官方分享路径把占坑和送达拆开（迁移 023）。同一候选只有一条通知。发送还没开始的过期占坑可以接手；已经进入 attempting，或后续分片失败，都失败关闭，不标 sent，也不整段重发。`logged` 只记意图，不计 `shares_sent`。没有线上渠道验收，也没有 soak |
| DIST-04 | P1 | 部分修复 | 软件控制已接入，真实断电浸泡未做，不能记为验收通过。协议升到 v3，注册时双方都拒绝非 v3 对端。Master 拒绝续租时发 RevokeLease。连接还在时，未应答续租要满 60 秒才围栏，并且不超过授予的 `lease_expires_at`。断线后停在 `lease_expires_at` 加 15 秒宽限，即使没有 RevokeLease。回执是 LeaseFenced。迁移 022 的 replay_capable 默认 false，当前适配器都是 unproven，确认重放不会把它们重新排队。没有执行证据的 v2 未授权预约仍可自动重领 |
| HUB-01 | P2 | 部分闭环（B8 推进） | 默认 `hub submit` 只把任务入队为 queued，不自行启动。serve / `Hub::boot` 的常驻消费者只领取还没有 execution 行的 queued 任务。running、orphaned、recovered_unknown 不自动重放。`--wait` 只做本机验证。工作台的只读一侧（`hub tasks`）列全部九种任务状态并脱敏显示原因；`hub retry` / `hub retry --process-dead-confirmed` 支持终态复制与实测 pid 确认重驱动。**2026-12-15（B8 / GAP-13）**：(1) `Hub::boot` 新增常驻执行器后台心跳（每 60s 探活并刷新存活执行器的 `hub_executors.updated_at`，保留人工 `enabled=false` 位）；`hub capacity` 默认显式标注为静态注册快照并计算 `snapshot_age_secs` / `stale`（过期阈值 300s），新增 `hub capacity --live` 只读实时探活（CLI 探路径+版本，HTTP 探 `/global/health`）与 `adapter_maturity` 展示；(2) 清理 `crates/yq-hub/src/adapters/opencode.rs` 全部 9 处 `TODO-实测`（锁定 `?directory=` + header + body、`sessionID` 跨会话隔离、标准多行 `data:` SSE 拼接、`:` 心跳注释、EOF 尾帧冲刷、`properties.delta`/`part.text` 与 `permission.updated/asked` 选项提取），并将尚未在真实上游二进制完成端到端验收的 **OpenCode / Hermes** 明确标注为**实验性**适配器；(3) 完成 `hub_executions` DB 级唯一约束评估（见下节：禁止对 `(executor)` 建唯一约束以免破坏 `concurrency_http=2` 与多 `auto` 预留，继续保留 `pg_advisory_xact_lock`）。本步不把 DIST-04、soak、跨机掉电或 OpenCode/Hermes 真机实跑记为验收通过 |
| CTX-01 | P2 | 部分修复（B10 补齐基线与缓存观测） | 3.0.0 上下文压缩引擎 v2（迁移 `029_compaction_checkpoints.sql`、`[compaction]` 配置与 `YQ_AUTO_COMPACT*`）已落地自适应水位、Stage 1 `[OBS_MASKED]` 观测遮罩、Stage 2 压缩前记忆外溢与六槽位摘要及五端跨重启检查点恢复（KV-cache 固定区零污染）。**2026-12-15（B10 / GAP-15）**：`yq-usage` 新增 `compute_cache_hit_rate` / `pct_or_unknown` 并在 `usage today|month|by-agent|by-model` 报表输出 prompt 缓存命中率（兼容 OpenAI 包含口径与 Anthropic 分离口径，缺明细保持「未知」不伪造 0%）；`sysmon` 优先读 `/proc/self/status` `VmRSS`（页大小无关，兼容树莓派 16KB 页）；补齐可复现基线采集脚本 `scripts/perf_baseline.py` 与 `yq-memory` 检索基准 `perf_retrieval_bench`，在 release 二进制 + 隔离 PG16+pgvector 上实测对比 SPEC §17（详见 `V3-B10-REPORT.md`）。按成本自动路由模型与按任务动态裁剪工具子集留待 3.0.x 演进 |
| CKP-01 | P2 | 已闭环（B9，无自动重放） | **2026-12-15（B9 / GAP-14）**：(1) `/stop` 新增在途工具执行守卫（`StopSignal::enter_tool` + `wait_drained`）、写前快照预入账（`prepare_and_execute`）、串行化回滚锁与原子日志消费（`OpJournal::take_all` + `stop_and_rollback`），并补齐 24 轮×6 并发工具×4 并发 `/stop` 风暴与多层同文件 LIFO 确定性回滚压测；(2) `checkpoint.rs` / `agent.rs` / `yunqiagent checkpoint inspect|reconcile` 补齐写前 `pending_tool` 落盘、撕裂末行防粘连补换行、只读对账分析与人工确认门禁（必填 `--operator`/`--evidence`/`--confirm`、未决工具 `--pending-disposition applied|not-applied|aborted`、可选 `--expected-ms` CAS 防陈旧对账、凭据脱敏与路径穿越拦截）；按诚实边界仍绝不自动重放外部副作用 |
| COG-01 | P2 | 第一阶段 | 世界事实和目标已持久化，自动 Observe→Learn、Attention、Experience Learning 和 Life Loop 消费尚未实施 |
| DOC-01 | P3 | 已对齐 3.0.0 | 已于 2026-12-15 将 `README.md`、`docs/first-usable.md`、`docs/rd-status.md`、`docs/upgrade-ledger.md`、`docs/quickstart.md`、`docs/deploy-runbook.md` 与 `docs/release-rollback.md` 的版本号（`3.0.0`）、工具链（`rust-toolchain.toml` `1.90.0`）、迁移（`001`–`029`）、测试计数及 `gateway`/`[vision]`/`[remote_auth]`/`[compaction]` 入口全部对齐 3.0.0 源码，并配集成测试 `v3_docs_and_systemd_guard` 守门 |

## 决策与风险

1. **分布式启动授权放在 Master 事务中。** 以记录缺失推测执行未开始，会把网络不确定性转换为潜在的重复副作用。备选是所有断线任务人工恢复，实施简单，但会丢失安全的重分配能力。启动授权提交后 ACK 丢失时可能进入人工恢复，这是保守的可用性取舍。兼容风险是 v2 需要配对升级 Master 与 Worker。
2. **会话键由传输层生成，作用域在 SQL 生效。** 采用现有可持久键，OneBot 群、OneBot 私聊、官方群、官方私聊和 Guild 使用不同命名空间。旧记录缺少可靠归属，批量迁移会错误共享个人信息，因此只由操作员按证据迁入。群内是群共享空间。一个库共用多个同类独立机器人实例时需要扩展每实例命名空间。
3. **对远端默认最小工具集合。** 省略提示词里的敏感工具定义，同时在执行前验证注册表。备选是模型仅靠提示免责，无法约束伪造调用。授权私聊依然需要用户管理程序账户及其工作区权限。OneBot 反向非回环模式应经受控网络或加密反代，Bearer 不提供传输保密。
4. **世界事实写入采用 CAS 修订和不可覆盖的历史。** 先实现本地操作员入口，以证明持久性和证据语义。备选是将状态直接纳入全局 Prompt，会污染上下文并把推断当事实。目标依赖只能引用已存在目标，禁止回写依赖边，因此当前 API 无循环。目标完成依据仍由操作员核对。
5. **记忆采用较少 SQL 往返。** 工具不再扫描最近 500 条判断是否重复，以及扫描 1000 条汇报字数。去重使用事务 advisory lock。代价是同一条记忆的并发写入串行，精确去重与全文索引仍需大数据量压测。Prompt 方案变更会更新固定前缀哈希，应在滚动部署时观察 1 次冷缓存波动。

## 升级和接续

- 停止接收新的分布任务并记录正在执行的 attempt，备份 PostgreSQL，用新二进制运行 \`yunqiagent migrate\`。迁移 012、013 为新增字段和表。协调替换 Master 与 Worker。当前 unproven 适配器（Codex、Claude Code、Hermes、OpenCode、DeepSeek Harness）不能把 \`yunqiagent reconcile-task <uuid> --confirmed-safe-to-replay\` 当作恢复手段。该命令不会重新入队：确认重放返回 \`ReplayNotProven\`，任务保持 recovering。操作员应清理现场后提交新任务。步骤见 docs/release-rollback.md。
- 根据需要显式配置 \`YQ_ONEBOT_ACCESS_TOKEN\`、\`YQ_TRUSTED_ONEBOT_USER_ID\`、\`YQ_TRUSTED_OFFICIAL_OPENID\`、\`YQ_LIFE_OFFICIAL_C2C_OPENID\`。推荐先在回环端点用测试账号验证授权策略。历史记忆由本机 \`mem list\` 管理，按可信归属迁入对应 \`conversation:<session-key>\`。
- 先完成隔离数据库和跨机故障演练，并落实对账证据的采集，再接事件驱动认知。下一批优先做作用域内的记忆版本、冲突与承诺，以及有权限边界的目标到注意力队列接线。
- 使用一次性数据库运行 \`cargo test --workspace --locked -- --ignored\` 之前，需要为真实适配器用例准备各自环境。以 \`YQ_TEST_DATABASE_URL\` 指定隔离数据库，优先分别运行本台账验证部分所列用例。

## 本地操作入口

执行迁移后，可使用以下命令记录尚未核实的信息，查阅世界状态修订，以及登记一个具有完成条件的目标。

```text
yunqiagent state observe project:demo ready --value false --evidence uncertain --source operator
yunqiagent state observe project:demo ready --value true --evidence observed --source smoke-test --expected-revision 1
yunqiagent state world project:demo ready --history
yunqiagent state add-goal "复核项目就绪状态" --done-when "验收记录已写入" --priority 70
yunqiagent state goals
yunqiagent state transition-goal <GOAL_ID> pause
yunqiagent state transition-goal <GOAL_ID> resume
yunqiagent state transition-goal <GOAL_ID> complete --outcome "已核对验收记录"
```

世界事实证据区分 `observed`、`inferred`、`uncertain`。变更现有事实需要显式提供当前修订号，冲突时先读取再决定如何改写。多个依赖通过重复的 `--depends-on <GOAL_ID>` 参数提供。目标终态会记录操作员提交的结果。

## 验证记录

### 真实本地环境

- Windows x64，Rust 1.99.1。通过 `cargo fmt --all --check`、`cargo check --workspace --locked`、`cargo clippy --workspace --locked --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast` 和 `cargo build --locked -p yq-cli --bin yunqiagent`。默认测试 862 通过、0 失败、16 条环境用例被默认跳过。工作树 Git diff 空白检查通过。
- 在独立 PostgreSQL 17.12 + pgvector 0.8.7 上执行 14 条数据库用例，每条使用新测试库。全部通过。覆盖 13 条迁移的全新安装，001–011 升级到 013、重复执行迁移、旧任务保留启动状态、32 个并发操作精确记忆去重、会话隔离、陈旧快照拒绝、世界修订竞态、目标依赖流转、Hub 存储、Life 预算与回执持久化、Usage 幂等。
- 两个分布式用例覆盖真实 PostgreSQL 与回环 WebSocket、启动许可、已授权租约过期、无确认拒绝重放、先取消后迟到授权、事件乱序和确认游标。Worker 端使用协议夹具，Provider 使用合成配置和执行事件。
- 实际执行 CLI 的迁移、世界事实写入与修订、目标创建和暂停。停止并启动本机测试 PostgreSQL 后，再次运行 CLI 读取两版事实及暂停目标，并恢复、完成目标。测试数据库进程在验收后已停止。
- OneBot 的鉴权拒绝和重连走真实回环 Socket。插件 stdio 往返在 Windows 使用实际 PowerShell 子进程。首轮测试暴露了旧测试的 HOME／WSL 假设、HTTP 夹具未读完请求和代理干扰，现有断言均保留。
- 真库环境使用 [EDB PostgreSQL 发行包](https://www.enterprisedb.com/download-postgresql-binaries)，pgvector 按 [官方 Windows 构建方式](https://github.com/pgvector/setup-pgvector) 编译，缺失的头文件由 [微软 Windows SDK NuGet 包](https://www.nuget.org/packages/Microsoft.Windows.SDK.CPP/) 提供。

### 模拟与剩余验收

- 真实 Provider、Codex、Claude Code、Hermes、OpenCode 和 DSH 的账号、版本、恢复与用量仍需逐端点验证。OpenCode 环境测试在本次环境得到 502，DSH 环境测试缺少配置。有关适配器的静态结论和夹具用例保留各自证据。
- 完成了服务逻辑、协议与数据库的局部并发和恢复测试。跨机断电、长任务进程树、真实群消息、数小时／数天稳定性、生产内存与延迟指标待验证。
- 查询减少了全库预览扫描，默认的远端工具定义缩短，数据库去重增加一次事务锁。尚无可以外推到生产负载的延迟、吞吐或 Token 成本数据。


## 第二阶段进行记录（2026-11-28）

- 以此工作树及现有未提交变更为基线。编辑前重跑工作区测试，得到 862 通过、0 失败、16 项默认跳过。记录中的 14 项真库用例加 2 项外部适配器用例，与这 16 项对应。原始“888 项”报告或执行命令尚未找到。归档源码的条件编译计数可重建 888，详见第二阶段验收。原归档中唯一缺失的测试名是旧 Linux 重领规则用例，上一阶段已用启动围栏用例接续。
- 迁移 014 增加记忆修订和受保护事实的更正提议，015 增加授权检查、持久事件和经过核验的经验，016 增加作用域内的增量向量索引。001–013 的已发布迁移内容保持原样。
- 认知队列的首个受控动作是核验被操作员授权的目标。仅相关世界事实及授权会话的少量相关记忆进入模型上下文。模型可调用 verify_goal 或保持安静，实际完成由事务核对最新的观察事实、授权和目标依赖。活动没有通知权限。
- 反复运行的动作有两类。目标完成、经验落库和终态在同一事务提交，持久模型决策可以复用。旧 Life 活动可能产生外部副作用，其执行前领取持久槽位，丢失回执后保留 needs_review，避免自动重放。
- Embedding 启用要求显式配置端点、模型版本和确切会话。索引由独立进程批量领取，在发起网络 I/O 前释放数据库锁。查询只有 650 ms 语义预算，失败后回到现有关键词检索。当前使用固定 1024 维 PostgreSQL 列，维度不匹配会记录错误并延后索引。
- 阶段验证进度。已有迁移升级、记忆更正、向量换代和认知闭环用例通过隔离 PostgreSQL 加本机 HTTP 夹具。跨进程网络故障脚本及完整回归继续执行，结果记录于本节后续验收。

### 第二阶段架构决策

1. 认知授权绑定精确的事实键、期望值和可选会话。模型只负责判断语义是否相符。Rust 在事务内重新确认观察证据、事实版本、授权、依赖和租约。开放任意更新目标或直接信任模型声称完成都会扩大权限面，暂缓这两种设计。
2. 以事件 ID 作为稳定关联 ID，每次领取产生新的 Trace ID。已持久化的模型决策可以重放核验，经验记录与完成动作同事务提交。Life tick 复用这个事件台账，外部副作用结果不明时进入 needs_review。此版本认知错误信封和 Trace ID 在新链路内持久化，旧 QQ、Hub、Master 与 Worker 仍主要使用各自的请求、任务和尝试 ID。
3. 模型提出对已确认记忆的修改时生成待审提议。只有操作员纠正才替换已确认内容，旧内容进入历史。直接编辑模型的待核实笔记也会保留上一修订。相比推断语义冲突并自动覆盖，这个方案保留可信来源及回溯能力，代价是自动冲突识别范围限于已定位的旧条目。
4. 向量索引租约与原始记忆同存 PostgreSQL。外部响应只能提交给原领取租约，编辑正文时会清空旧索引并使迟到结果失效。当前向量列固定 1024 维，每条记忆保留一个活动版本。更换模型时，后台查询只召回匹配已配置版本的向量。避免同时运行同一作用域的不同版本索引进程。
5. Master 和 Worker 加入显式 --local-only 用于真实进程故障演练，明确限制为回环，仍逐 Worker 鉴权。普通入口保持 Tailnet 地址校验与 V2 线协议。旧版注册会收到明确拒绝，Worker 对已确认的拒绝退出。

### 第二阶段验收

- Windows 上执行 cargo fmt、cargo check、严格 cargo clippy、完整工作区测试及两程序构建。常规测试 871 通过、0 失败、20 项默认跳过。all-targets 列表为 890 项，普通命令还执行 1 项 doctest。
- 归档测试源码有 889 条声明。按类 Unix 默认特性扣掉 1 项 Windows 专有用例、1 项默认关闭的 WASM 用例，并加 1 项 doctest，可重建 888。Windows 归档口径排除 16 项 Unix 专有和 1 项 WASM，再计 doctest，得到 873。上一阶段 Windows 的执行清单比归档增加 6 个测试名，其中 1 个接续了旧启动规则测试，净增 5 项，得到 Windows 实测库存 878 项，其中 862 执行、16 默认跳过。当前阶段恢复了 Worker 模块中被整体 Unix gate 排除的 9 项跨平台测试，保留仅使用 shell fixture 的用例条件。
- PostgreSQL 17.12 与 pgvector 0.8.7，18 条用例各自使用全新测试库，全部通过。覆盖 001–011→016 迁移、重跑迁移、记忆纠正与历史隔离、版本化批量向量索引、维度错误、模型工具权限、保持安静、检查点恢复、用户前台抢占、上下文溢出压缩与既有 Master/Hub/Life 回归。
- 循环调用使用真实 Rust 运行路径和 PostgreSQL。测试 Provider 经回环 HTTP 提供可控响应。额外执行各独立 CLI 进程，事实未到时零请求，事实写入后完成一次模型工具调用并持久化关闭目标。
- 本机网络演练运行实际 Master 和 Worker 二进制，经回环 TCP 转发。执行中断开转发并终止 Master，Worker 仍将完成事件写入磁盘且数据库无回执。终止 Worker、重启双方并恢复网络后，任务验证成功。数据库只记录一次执行尝试、一个完成事件，隔离工作区只出现一次执行效果。Codex 进程由受控 JSONL 测试夹具替代，旧协议拒绝由独立旧版本握手夹具验证。
- 相同任务的上下文溢出夹具中，压缩请求从 1008 字节降到 931 字节，减少 77 字节。缺少证据的核验为零模型调用，恢复已有核验决策也为零模型调用。生产 Token、缓存命中率和延迟尚无实测。新事件记录 Provider 回报的 prompt、completion、cached tokens，以及 HTTP 尝试次数和模型应答总耗时。

### 入口与部署

运行迁移 014–016 前，停止新的后台派发，核对未确认的 Worker 尝试和 Life 通知，备份数据库并留存旧版二进制。在独立恢复库中验迁移与回滚后再升级生产。回滚时先冻结派发并保全升级后产生的业务记录。把升级前快照恢复到独立实例，确认旧二进制和原迁移记录一致后再切换，避免旧 SQLx 校验因新增版本记录拒绝启动。升级后产生的事实、核验记录和未确认操作需要人工对账。

~~~text
yunqiagent migrate
yunqiagent state add-goal "确认服务已就绪" --done-when "观察记录确认服务就绪"
yunqiagent state authorize-check <GOAL_ID> --subject service:demo --predicate ready --equals true
yunqiagent state observe service:demo ready --value true --evidence observed --source operator
yunqiagent state process-check
yunqiagent state check-status <GOAL_ID>
yunqiagent state revoke-check <GOAL_ID>
yunqiagent mem proposals --session <SESSION_KEY>
yunqiagent mem correct <MEMORY_ID> --session <SESSION_KEY> --expected "旧值" --content "确认的新值"
yunqiagent mem history <MEMORY_ID> --session <SESSION_KEY>
yunqiagent mem index --watch
~~~

启用 Life 后，常驻调度会在 Full 模式且未处于勿扰时段消费授权事件。可选 --memory-session 指定唯一允许纳入上下文的会话。向量进程使用 YQ_EMBEDDING_URL、YQ_EMBEDDING_MODEL、YQ_EMBEDDING_VERSION、YQ_EMBEDDING_SESSION 和可选 YQ_EMBEDDING_TOKEN。应将这些配置限定在已获授权的 Provider 和会话。

### 余项

- 跨机器、真实模型、真实外部 Agent、生产消息送达和长时间压测均未验收。本机网络故障演练覆盖进程与重放协议，执行器依旧使用夹具。
- 新认知运行时的已授权动作是核验已有目标。通用外部委托、结果反馈、自主目标创建、世界状态写入、更多事件源及跨服务 Trace 尚未统一接入。Life 旧探索仍保留独立决策逻辑，调度和持久槽位已共用。
- 下一阶段优先把经过验证的外部执行结果纳入同一事件队列，并打通跨进程 Trace、结果核验、可重放标记及独立日预算。随后补全语义冲突检测、效果验证和真实模型成本对照。

## 第二阶段续开发（2026-11-29）

从当前工作树继续，已有的 V2 协议、014–016 迁移、认知核验和测试均保留。重新执行上一轮工作区测试，仍为 871 通过、20 条环境用例默认跳过。新代码沿原队列、工具和 Master 状态机接线。

### 本轮状态与决策

- **取消与恢复。** 对同一任务和尝试加行锁，取消与执行或核验回执按提交顺序结算。已请求取消的任务停止领取新的核验，Worker 可以终止正在运行的核验直接子进程。失联的核验在收不到回执时标记恢复中，后来仅接受对应尝试的独立回执。取消不回滚已经发生的效果，审计保留收到的执行回执及处置原因。
- **分布式结果接入。** 操作员通过 state authorize-task-result 绑定已存在任务。迁移 017 把 Master 状态投影到保留命名空间 distributed-task:<TASK_ID>/outcome，追加世界事实修订，并在同一事务进入认知队列。成功结果须经过独立验收，核验前的执行完成、失败和取消均不会关闭目标。待核对状态保留任务关联和处置。普通事实写入和普通授权入口拒绝保留命名空间。
- **关联和预算。** 分布式核验事件以任务 ID 作为 Correlation ID，Worker 尝试 ID 和认知每次领取的 Trace ID 各自保留。Master 与认知共享结构化故障记录。迁移 018 提供 PostgreSQL 核验请求预算，按 UTC 日执行，默认预留上限 32 个 HTTP 尝试。每次模型核验保守预留最多 2 个名额，预算不足时推迟到下一 UTC 日，保留事件重试次数。YQ_COGNITIVE_MODEL 可以指定当前 Provider 上的后台核验模型，缓存前缀保持稳定。
- **记忆。** 迁移 019 支持操作员接纳或驳回更正提议。接纳前会核对作用域与原版本并保留旧修订，重复请求和过期的提议不会重新应用。混合检索排除余弦距离超过 0.60 的向量候选，关键词候选及来源可信度规则保留。017–019 追加执行，既有迁移未改。
- **隔离。** 跟进验证使用同一台机器上的独立 PostgreSQL、实际 Master 和 Worker 进程及回环故障转发。测试执行器和模型响应使用夹具。用户的生产节点、数据库和消息渠道不在实施范围内。

测试、升级和余项见本节后续记录。

### 本轮验收与接续

- 通过全工作区格式、编译、严格 Clippy 和二进制构建。最后一次全量回归 871 通过、0 失败、23 项默认跳过。首轮并行执行时，已有 SSE 配额切换用例报告了额外主路请求。该用例独立连续五次通过，串行重跑整套工作区测试通过，未修改此用例或其断言。
- 21 条 PostgreSQL 集成用例各使用独立库并全部通过。覆盖 011→019 与重复迁移、核验取消在租约过期后接收迟到回执、操作员记忆提议作用域和版本校验、每日预算推迟且保留事件重试次数，以及此前的索引、核验、注意力和检查点回归。
- 扩展 scripts/stage2_network_smoke.py 并复跑最终二进制。真实 Master 与 Worker 通过本机 TCP relay，Codex 和模型是夹具。覆盖协议拒绝、执行期间断线、双方重启与 outbox 重放、在线取消和离线取消后迟到执行回执。在线取消的执行夹具没有写入完成证明。离线取消保留工作区已写入的完成证明和对账记录，未派发核验，也未关闭绑定目标。
- 已验证真正的任务结果→世界状态→认知事件→原生工具→目标与经验提交。普通观察入口无法覆盖分布式结果。目标暂停期间 Master 仍可发布结果，恢复目标后队列可以消费它。核验结果和取消审计以任务 ID 关联，保持原来的执行与认知尝试 Trace ID。

~~~text
yunqiagent migrate
yunqiagent state authorize-task-result <GOAL_ID> --task <TASK_ID>
yunqiagent state check-status <GOAL_ID>
yunqiagent mem resolve-proposal <PROPOSAL_ID> accept --session <SESSION_KEY>
yunqiagent mem resolve-proposal <PROPOSAL_ID> reject --session <SESSION_KEY>
~~~

升级需先备份并核对在途尝试，再应用 017–019。上节的独立备份恢复与回滚流程继续适用。模型核验的请求预算按 2 个名额预留，配置 0 或 1 会延后需要模型的核验。已保存决定的复核和确定性的安静结束不消耗模型预算。

跨物理机器、真实 Provider 与执行器、全进程树终止、生产消息送达及长时间运行仍待验收。本轮统一了分布式取消、失联与认知故障记录，尚未扩展到全部服务和插件。下一轮可沿已接入的任务结果事件补授权委托、全链路追踪和真实目标工作流的原生工具，保持效果回执与验证事务分离。

## 第三阶段续开发（2026-11-29）

- 延续本工作树，保留 V2、现有认知队列和迁移 017–019。原基线并行测试复现了 HTTP 夹具曾记录额外连接的失败。测试仍断言实际 HTTP 请求次数。夹具已调整为收到完整请求后再计数，并明确结束响应输出流。
- 迁移 020 加入按 Provider 路由和模型登记的实测能力。探针使用合成数据，要求原生工具、工具回执和下一轮原生确认。核验路由只使用近期通过探针的模型提供多轮读取。已有单次核验保持有限、严格的原生工具权限。
- 用户指定的 LongCat-2.5 已在真实网关通过两轮探针。合成证据充足的流程完成目标，2 次模型调用，591 输入、59 输出 Token，Provider 报告缓存 0，模型耗时 7560 ms。合成证据不足的流程安静结束，2 次调用，611 输入、101 输出 Token，缓存 128，模型耗时 5906 ms。没有向消息平台发通知。
- 新增长期运行措施包括默认 360 分钟 Life 定时周期、Worker 作业对象或进程组隔离，以及以绝对截止时间结束异常关闭 stdout 的进程。Windows 创建时先挂起，分配 Job 后再恢复，防止执行器启动时派生出未隔离进程。
- 迁移 021 提供显式授权的跟进目标草案。草案持久化核对来源事实版本、目标状态、租约和授权。任何草案都由操作员审阅，草案本身不授予执行权限。

### 第三阶段验收结论

真实 LongCat-2.5 验收已覆盖两轮原生工具、核验成功、保持安静和授权草案。Codex 与 Claude Code 直接验收均写入准确证据。额外运行真实 Claude Code 的本机 Master/Worker 链路，Master 独立验收后，真实模型关闭了与该任务关联的目标。格式、严格 Clippy、工作区回归 873 项和独立 PostgreSQL 回归 21 项均通过，驻留调度另通过 23.140 秒短测。详细指标、已验证范围、复跑入口及升级与回滚步骤见 docs/stage3-acceptance.md。

## DIST-04 软件控制（2026-11-29）

PR #1 的开发起点是 `9e600af77e9f316674c4871907585626b6e44e40`，只作为合入前的 `v2.0.0-dev` 标签目标，不是当前操作基线。当前操作基线是合并提交 `68014554ee8a3ffcf9a845d496ba3de97375e248`（短 `6801455`）。本轮只做能在工作区证明的三项控制，DIST-04 仍是部分修复，不是可发布基线。发布与回滚见 docs/release-rollback.md，soak 与跨机入口见 docs/soak-acceptance.md。

- **租约撤销通知。** 续租成功回 `LeaseRenewed`，`StaleLease` 回 `RevokeLease`。数据库错误不当作租约丢失，也不拆掉 Worker 会话。Worker 对匹配的 attempt 杀掉已启动执行器，并写 `LeaseFenced`。这不是操作员取消，不会走 `ExecutionCancelled`。没有取消请求时，Master 把仍在执行的尝试收成 `recovering`。已经请求取消时，同一条围栏回执把任务标成 `cancelled`。非 v3 Worker 在注册时被拒绝，不会进入会收到 `RevokeLease` 的会话，也不能假定它自己停掉执行器。
- **可重放标记。** `ExecutorCapabilities.replay_capability` 缺省和未知都是 `unproven`。只有 JSON 字符串 `proven` 算可重放。领取尝试时把该标记写入 `distributed_task_attempts.replay_capable`（迁移 022，旧行默认 false）。`start_fenced` 只表示 v2 需要启动授权。一旦有 `AgentStarted`、`ToolCallStarted`、`ToolCallCompleted`、`AgentProcessCompleted`、`LeaseFenced` 或 `ExecutionCancelled`，即使状态仍是 `assigned` 也不自动重领。`--confirmed-safe-to-replay` 不能重放未标记的适配器；尝试次数用尽时仍标记失败，那不是重放。当前 Codex、Claude Code、Hermes、OpenCode 和 DeepSeek Harness 都显式标为 `unproven`。
- **连接中的未应答预算和断线宽限。** 套接字还在时，未应答的 `LeaseRenew` 使用 60 秒预算，覆盖一次最长心跳往返，并且不会晚于授予的 `lease_expires_at`。15 秒不再作为连接仍在时的围栏。断线后停在 `lease_expires_at` 加 15 秒宽限，即使没有 `RevokeLease`。连接和发送如果超过当前截止，会先停掉执行器再放弃这次会话。验收在执行器槽释放后仍续自己的租约。已请求取消的尝试收到 `LeaseFenced` 后按取消结算，没有取消请求的仍进入 recovering。

未授权且没有执行证据的 v2 预约仍会自动重领，DIST-01 的这条规则保留。事件仍按连续序号应用，本轮没有改 ACK 规则。

本环境没有带 pgvector 的一次性 PostgreSQL，因此 `provider_failover_db` 里更新后的重放断言和 `upgrade_db` 里 `replay_capable` 默认 false 的检查都没有执行。它们仍是 `ignored`。工作区里跑过的命令和结果记在 `docs/rd-status.md`。

协议现在是 v3。Master 在注册时拒绝非 v3 Worker。Worker 要求注册应答带 `protocol_version: 3`，缺省或旧值会直接退出，不再重连续租。因此不能只靠文档要求配对升级。旧 Worker 不会进入新 Master 的会话，因此不会因为解析不了 `RevokeLease` 而掉线。应用迁移 022 前先备份。已有 recovering 任务不会因为这次升级变成可重放。`--confirmed-safe-to-replay` 对当前适配器会返回未证明，任务保持 recovering。这是故意的失败关闭，不是日常恢复路径。

真实多机断电、半开连接在租约宽限内的物理行为、进程树在跨机器掉电后的状态，都还没有验收。DIST-03 里 Unix 跨机器、混合 Worker 和物理断开仍未验收。下一次进入 DIST-04 应从断电浸泡和上述被忽略的数据库用例开始，而不是把本轮记成关闭。

## HUB-01 第一步（2026-11-29）

默认 `hub submit` 只插入 `queued` 并返回，一次性进程不再自己拉起执行协程。`serve` / `Hub::boot` 在接管扫描之后启动常驻消费者。消费者只领取状态仍是 `queued`、且 `hub_executions` 里还没有这一任务的行。领取发生在适配器启动之前，先写下 `starting` 行。

`running`、`orphaned`、`recovered_unknown` 不在领取范围内。已有执行行的任务也不会因为状态仍显示 queued 而被再领一次。接管扫描仍按 pid 把未完成执行标成 recovered_unknown 或 orphaned，不重放。`--wait` 只对本条尚未开始的任务做本机验证，不扫其它队列，也不是默认路径。

2026-12-09 补一片容量预留：路由把「已领取、还没回填执行器」的 `auto` 行按
最坏情况算进每个候选的占用（`decide_executor` 的 `current_task` 排除自己的
那一条），两个 Hub 不会再按同一份快照选中同一个单并发执行器。领取之后路由
才发现全部候选并发已满时（`NoExecutorAvailable::capacity_only`），收回那条
尚未启动的 `starting` 行（`HubStore::release_unstarted_claim`），任务留在
`queued` 等下一轮，不再写成 `no_executor` 终态。这一步仍不是按执行器的原子
预留：预留发生在领取之后，`hub_executions` 没有执行器维度的唯一约束；也没有
改变 DIST-04 或 soak 的验收结论。

2026-12-09 再补一片按执行器的原子预留，针对 #48 评审指出的整批退回：
轮询一次领走的 `auto` 条数若等于总并发（例如 codex-cli 上限 1 + opencode
上限 2，三条 queued），每条路由都把另外两条未回填的 `auto` 行算进每个候选，
于是全部判定并发已满并收回领取，下一轮重复，队列不再前进。现在评分只统计
已经回填成具体执行器的活跃行。监督协程在与领取相同的容量 advisory 锁内，
按路由优先序把这条 `starting` 行写成第一个仍有空位的执行器
（`HubStore::reserve_executor_for_starting_claim`）。后到的预留会看到前一条
已经写上的执行器，因此同一批会分别落到不同候选，而不是一起退回。锁内发现
具体并发都已满时，仍收回尚未启动的 `starting` 行，任务留在 `queued`。
收回失败会重试有限次数，减少「queued 却带着执行行、之后再也领不到」的窗口。
`hub_executions` 仍然没有执行器维度的唯一约束，串行化靠这把 advisory 锁。
仍是 `auto` 的活跃行，只有在执行行还是 `starting`、任务还是 `queued`、
任务上的执行器也仍是 auto 时，才当成尚未预留的领取而不摊到候选上。
旧监督协程可能已经启动适配器却没回填执行行；这类行按最坏情况计入每一个候选。
这不改变 DIST-04 或 soak 的验收结论。

这一步没有任务工作台，也没有动态能力发现。

2026-12-09 把 `hub submit --wait` 的满载语义定下来：并发位已满时不再立刻返回 `queued`，而是在 CLI 里轮询等空位，直到领到任务、任务被取消或进入其它终态；等待不写终态、不写执行行，Ctrl-C 只退出等待。首次满载在 stderr 提示一次。行为变更写进 [first-usable.md](first-usable.md)。回归护栏是 `yq-cli` 的真库用例 `hub_integration_tests::wait_submit_polls_for_a_free_slot_and_returns_on_cancel`（占满并发位 → 不返回也不写执行行；取消 → 收口为 cancelled；让位 → 真的领到），已接进 `db-tests.yml` 的一次性库，和存储层的 `capacity_claim_db::blocked_claim_succeeds_after_a_slot_frees` 一起覆盖。`--wait` 仍只是本机验证用途。

2026-12-09 补了工作台的只读一侧。`hub tasks` 原先手写六种状态，把 `awaiting_approval`、`recovering`、`needs_review` 这三种恰好在崩溃接管后最需要人看一眼的任务静默漏掉；原因是状态清单散落在 CLI 里，状态机新增取值时没有任何东西会红。现在 `TaskStatus::ALL` 是唯一清单，`hub tasks` 遍历它，另加一列「说明」：有失败原因就显示原因（例如 `hub restart takeover: orphaned`），没有就退回目标前缀，统一过一遍 `yq-redact`、压成单行、按字符截断。`hub tasks --json` 仍是整行结构，不截断。

2026-12-09 修掉工作台的一个开门就绊人的毛病：`hub executors` / `tasks` / `events` / `cancel` 以前都不跑迁移，只有 `scan` / `submit` / `retry` 跑。在一个刚建好、还没建表的新库上，这四个子命令会直接抛 SQL「relation "hub_tasks" does not exist」，而不是一句话说清。现在 `cmd_hub` 入口统一跑一次迁移（文件嵌在二进制里、幂等），再把动作分派给 `cmd_hub_on`。回归护栏是真库用例 `hub_integration_tests::hub_read_commands_migrate_a_fresh_database`：在用例里新建一个空库，走入口跑四个子命令，必须全部成功；已接进 `db-tests.yml`。

2026-12-09 补了 HUB-01 的「动态能力发现」只读一侧：`hub capacity` 打印每个已登记执行器的类型、启用位、是否在路由白名单、并发上限、当前活跃（`starting` + `running` 执行行）与还能领几个，另外单列「未回填执行器的 auto 领取」——那是已经花掉、还没落到具体执行器的并发位。数据来自新增的 `Manager::capacity_snapshot()`，口径与领取事务里的 `CapacityLimits` 一致；它只读，不改状态、不占锁，也不参与派发决策（派发仍只认 `claim_unstarted_queued_within_capacity`）。上限来自路由策略常量，因为 `hub_executors` 没有并发列。`--json` 输出 `{executors, unassigned_auto_claims}`。单测 `capacity_snapshot_reports_limits_active_and_unassigned_claims` 覆盖上限/活跃/可用/不可路由执行器与未回填领取计数。这仍不是「能力发现」的全部：能力摘要与探测时间还没进这张表，工作台也还没有重驱动。

2026-12-09 给 `hub capacity` 的每行补上 `path` / `version` / `registered_at` 三个字段（表头「版本 / 探测(UTC) / 路径」）。注册表是 `hub scan` 时的快照，二进制被删、升级或改名后它不会自己失效；只看「可用位」会把过时信息当成实时容量。探测时间让操作员能判断这份快照是否还可信。

2026-12-15（B8 / GAP-13）补齐执行器心跳与 `hub_executions` 约束评估：
- **实时心跳与只读探活**：`Hub::boot` 现启动常驻执行器心跳循环（`Manager::spawn_executor_heartbeat`，默认 60s），对已登记执行器执行有界探活并仅刷新健康执行器的 `hub_executors.updated_at`（不覆盖人工 `enabled=false`，也不自动删除不可达项）。`hub capacity` 默认模式显式标注为静态注册快照并输出 `snapshot_mode="static_registry_snapshot"`、`snapshot_age_secs`、`stale`（默认 300s 阈值）、`probe_status` 与 `adapter_maturity`；新增 `hub capacity --live` 只读实时探活模式（`snapshot_mode="live_probe"`，CLI 探路径/版本、HTTP 探 `/global/health`，绝不写库）。
- **OpenCode / Hermes 实测清理与实验性边界**：清空 `crates/yq-hub/src/adapters/opencode.rs` 全部 9 处 `TODO-实测`，通过本地回环 HTTP+SSE 夹具锁定 `?directory=`、多行 `data:` 拼接、`:` 心跳注释、跨 `sessionID` 隔离、EOF 尾帧冲刷、`properties.delta`/`part.text` 与 `permission.updated/asked` 选项解析。由于当前宿主机未安装真实 `opencode` / `hermes` 上游可执行程序，OpenCode 与 Hermes 在 3.0.0 仍明确标注为**实验性**适配器（`registry::adapter_maturity` 分别返回 `experimental` / `experimental_worker_only`）。
- **`hub_executions` DB 级唯一约束评估**：
  1. **不能建立执行器维度唯一约束**（如 `UNIQUE (executor) WHERE state IN ('starting', 'running')`）：`RoutePolicy::concurrency_http = 2` 要求 `opencode` 合法并存 2 条活跃执行行；预留回填前允许并存多条 `executor = 'auto'` 的 `starting` 行；且显式指定执行器的提交按设计绕过自动并发策略。因此容量 N 的串行化继续由事务级 `pg_advisory_xact_lock(HUB_CAPACITY_ADVISORY_KEY)` 承担（已由 `capacity_claim_db` 4 项真库并发测试验证）。
  2. **任务维度活跃唯一约束**（`UNIQUE (task_id) WHERE state IN ('starting', 'running')`）：生产写入已统一经 `claim_unstarted_in_tx`（先 `FOR UPDATE` 锁 `hub_tasks` 行再检查既有执行行）；3.0.0 迁移集已封板在 `001`–`029`（40/40 真库用例通过），故不在 3.0.0 追加额外迁移，保留为 3.0.x/3.1 可选的 `CREATE UNIQUE INDEX CONCURRENTLY` 纵深防御项。

2026-12-09 补了第一个恢复动作：`hub retry --task-id <id>` 把一条已落终态的任务复制成新的 `queued` 任务——原行一行不改（失败原因、事件、执行行都留作证据），新任务 `payload.retry_of` 记来源、清空幂等键、默认只入队不启动。只允许 `failed` / `cancelled` / `needs_review`：`succeeded` 和在途状态直接拒绝；还有 `starting` / `running` / `recovered_unknown` 执行行时也拒绝（否则同一份工作区会同时跑两个 agent；`recovered_unknown` 恰恰是 pid 仍存活、Hub 无法重新附着的行，任务虽已标 `failed` 但进程没死，绝不能当死任务重试）。它不自动重放 `orphaned` / `recovered_unknown`（`orphaned` 行表示进程已死，本身不在存活检查里，`hub retry` 已可显式重试；`recovered_unknown` 要带确认开关，见下条），也没有重驱动（把接管留下的行拉回队列）与动态能力发现（执行器实时容量与可用性快照）。它不改变 DIST-04：当前适配器仍是 unproven，不自动重放未证明的执行，真实断电、soak 和跨机掉电仍未验收。

2026-12-09 给 HUB-01 补上重驱动的一侧：`hub retry --task-id <id> --process-dead-confirmed`。接管扫描留下 `recovered_unknown` 时，pid 仍存活、Hub 无法重新附着，任务被诚实标成 `failed`，默认拒绝重试（否则同一工作区会同时跑两个 agent）。操作员确认那个进程确实不在之后，带这个开关才放行：放行前还会在本机再实测一次 pid，探到存活就拒绝并指出 pid（确认不能覆盖实测）；`starting` / `running` 永远不被这个开关解锁。原任务仍然一行不改——`recovered_unknown` 执行行留在库里作证据，新任务 `payload` 记 `retry_of` 与 `retry_confirmed_process_dead: true`，`--json` 输出 `replayed_recovered_unknown`。它只重驱动「已确认进程退出」的那一条，`orphaned` 本来就可用 `hub retry` 直接重试；仍不做自动重放。

### wasmtime 27 → 51（WASI preview1）升级（2026-12-09）

`yq-plugin` 的 WASM 轨从 `wasmtime` / `wasmtime-wasi` 27.0.0 升到 51.0.1。清单里写的是 52，但 crates.io 上 52 只有 `52.0.0-rc.1`，最新稳定线是 51.0.1，所以落在 51，不跟 rc。这一步一次做完，没有退成 27→中间→52 的分批：实际破坏面只有 WASI preview1 的构造与链接 API，运行模型没变。

API 变化与影响面（逐条）：
- 宿主上下文：`WasiCtx` + 自定义 `WasiView`（`ctx()`/`table()`）不再存在，换成 `wasmtime_wasi::p1::WasiP1Ctx`；`WasiCtxBuilder::build()` 改为 `build_p1()`。Store 的数据类型直接就是 `WasiP1Ctx`，不再需要 `ResourceTable`。
- 链接：`wasmtime_wasi::add_to_linker_sync(&mut linker)` 挪到 `wasmtime_wasi::p1::add_to_linker_sync(&mut linker, |ctx| ctx)`。
- 权限与管道：`DirPerms` / `FilePerms` 两个枚举合并成一个 `FsPerms`（`preopened_dir` 由 4 参变 3 参，`FsPerms::ReadWrite` 等价于原来的 READ|MUTATE + READ|WRITE）；`pipe::MemoryOutputPipe` / `MemoryInputPipe` 挪到 `wasmtime_wasi::p2::pipe`。
- 运行模型没变：仍是一次调用一个实例、`Linker::instantiate` 后调 `_start`、stdin 写请求、stdout 读响应。默认 feature 关闭，所以**不开 `wasm` 的构建、产物和运行时行为零变化**；开 `wasm` 的构建只是依赖版本变了。

顺带修掉一个真伤：旧实现取回 stdout 的那段代码恒返回空 `Vec`（注释写着「取回 stdout 内容」，实际没有读），任何插件都不可能解析成功；现在从 `MemoryOutputPipe::contents()` 真读。新增运行时用例 `wasm::tests::wasi_command_round_trips_json_over_stdio`（手写 WAT 编成模块，走 fd_write 把 JSON 写到 stdout），这是 `--features wasm` 唯一的运行时护栏，并已接进 `ci.yml` 的独立一步（主 workspace 测试不编译该 feature）。

验证：`cargo test --workspace` 全绿；`cargo test -p yq-plugin --features wasm` 28 passed（含新用例）；`cargo clippy -p yq-plugin --features wasm --all-targets -- -D warnings` 与 `cargo fmt --check` 干净。这不改变 DIST-04 / soak 的结论。

## SEC-05 工作区路径边界（部分修复）

本机 read / write / edit / bash 以及 Hub 拉起的外部 agent，原先都按进程的 OS 帐号活动。备份只是事后副本，不是沙箱。台账要求的受限执行身份、子进程树隔离、统一结构授权和危险操作审批，这一轮都没有做，所以 SEC-05 仍是部分修复，不是验收通过。

这一轮只加一条路径边界，并且只在无人值守入口打开：

- `yq_distributed::confine_path` / `WorkspaceBoundary` 是共用判断。相对路径拼在工作区根上；绝对路径、`..` 和指到外面的符号链接都拒绝。尚不存在的文件尾部可以留下，供 write 创建，但父级一旦越界就失败。
- 边界打开时，read / write / edit 在读盘或建目录之前走这条判断。bash 子进程的 cwd 钉在工作区根。破坏性 shell 目标如果越界，快照阶段直接拒绝执行，避免备份去读工作区外面的文件。
- Life Loop 委派和 `companion_delegate` 用 `[hub].default_workspace`（空则是提交时的进程当前目录）当根。模型另行给出的目录必须落在这棵根里，结果写成规范化绝对路径。文件系统根（`/`）不能当这个根。
- Hub 对 `source` 为 `life` 或 `companion_delegate` 的任务，在适配器启动前要求工作目录已经是规范化的真实目录。`.`、`..` 和被换成符号链接的路径不会启动。操作员的 `hub submit`（`source=cli`）不走这道闸。
- Worker 的任务相对目录和验收 `required_files` 改为同一 helper。注册工作区本身仍由操作员配置，本轮不另加更窄的根。

没有打开边界的入口：REPL、TUI、桌面、授权私聊，以及 `ToolRegistry::new_default` / `Agent::new`。台账把本机和授权私聊的执行能力记在 OS 帐号上，这一轮不改默认交互注册表。之后补了 `[hub].interactive_workspace`（默认关闭）把这几处收进同一条边界，见「默认交互入口的可选边界」。

仍未覆盖，不能写成已关闭：

- bash 命令文本里能静态看见的字面路径（绝对路径、`..`、`~`、重定向、`--flag=value` / `NAME=value` 取值、`-C/etc` 这种贴着的短选项值）2026-12-10 起在边界打开时执行前拒绝；带变量 / 通配展开的路径按越界拒绝。它只是意外拦截，`eval`、脚本内容仍能出去，cwd 也不是操作系统沙箱。
- 非 shell 解释器的内联代码（`python3 -c '…'`、`perl -e`、`ruby -e`、`node -e`、`php -r`、`lua -e`、`awk '…'`）2026-12-10 起同样在边界打开时检查字面路径：代码按词边界取 `/…`、`~/…`、`../…` 候选，再走同一条越界判断；`//` 整除、JS 注释、`"a/b"` 这类相对路径不误伤。脚本**文件**内容与运行时拼出来的字符串仍不在范围。
- 赋值给会被执行的变量、以及 `git -c` 里 git 会交给 shell 的配置项，2026-12-10 起同样按命令文本检查：`GIT_SSH_COMMAND`、`GIT_EXTERNAL_DIFF`、`GIT_PAGER` / `PAGER`、`EDITOR` / `VISUAL`、`LESSOPEN`，和 `git -c core.pager=…` / `core.sshCommand` / `diff.external` / `alias.x='!…'`。此前它们只是「一个带空格的字面路径」，被解析成工作区内的相对路径放过去。`xargs` 不在此列：它拼进来的行要么已经按字面检查过，要么静态看不见。
- 参数里再起的命令同样按命令文本检查：`find -exec` / `-execdir` / `-ok` / `-okdir` 的子命令、`xargs` 后面的命令。`find . -exec sh -c 'cat /etc/passwd' \;` 此前只是一个普通词。`xargs` 从 stdin 拼进来的数据仍看不见（`cat list | xargs cat`），命令行里写死的部分照常查。
- ex 命令覆盖「实参就是文件路径」的命令、`:execute` 的字面量写法、`:g/pat/cmd`、`:windo` / `:bufdo` 这类多缓冲区命令、`:silent!` / `:vertical` / `:filter /pat/` 等修饰命令，以及 `:r!cmd` / `:w !cmd` 这类 shell 过滤命令；嵌入式语言接口（`:python` / `:lua` …）和 `system(` / `job_start(` / `execute(` 调用、`:s///\=` 表达式按动态内容拒绝。2026-12-11 起 `:normal` / `:norm` 按键序列里的 `:`、`@`、`<…>` 与 `:@a` / `:@@` 寄存器执行按动态内容拒绝，纯移动键照旧放行。2026-12-11 起 `:terminal` / `:term` / `:tabterm` 与 `:make` / `:lmake` / `:grep` / `:lgrep` / `:grepadd` / `lgrepadd` 也按动态内容拒绝（程序与参数来自 `shell` / `makeprg` / `grepprg`）。2026-12-11 起 `:set` / `:setlocal` / `:setglobal` 的取值也查：`statusline` / `tabline` / `titlestring` / `iconstring` / `rulerformat` 里的 `%{…}` 在每次重绘时执行 vimscript，按动态内容拒绝——`vim -c "set statusline=%{readfile('/etc/passwd')}"`、`vim -c "let &stl = '%{readfile($HOME.\"/x\")}'"` 此前整段放行（`:let` / `:const` 用 `&opt` 赋值是同一件事的另一种写法，一并按动态内容拒绝）；`makeprg` / `grepprg` / `shell` / `keywordprg` / `equalprg` / `formatprg` 的取值按命令文本里的字面路径检查，`set makeprg=/usr/bin/cat`、`set grepprg=grep\ -rn\ /etc` 被拒，`set makeprg=make`、`set statusline=%f\ %l` 照旧放行。2026-12-11 起 `:put ={expr}` 也查：`=` 后面的实参是 vimscript 表达式，求值结果插进缓冲区，`vim -c "put =readfile('/etc/passwd')"` 此前整段放行；表达式本身算不出来，里面写死的 `/…`、`~/…`、`../…` 按词边界取出走同一条越界检查，`:put a` / `:put!` 取寄存器照旧放行。仍看不见的是 `:vim9` 缩写、`:map` / `:autocmd` 正文里运行时才拼出来的命令、脚本文件里的命令（`vim -S x.vim`），以及用户自定义命令（`:command` 定义了什么静态看不出来）。vim 的 `:s` 没有「把替换结果当命令跑」的标志位（`e` 只是「找不到不报错」），此前把它列成缺口是错的，这里更正；`sed` 的 `s///e` 才是执行，仍按动态内容拒绝。
- 没有单独的执行身份。进程仍是服务帐号。
- Hub 的进程组回收曾是另一条线，没有接到这道路径边界上。2026-12-09 起 bash 工具与备份命令在 Unix 上也按独立进程组启动、超时整组回收（PR #63、#64）；Windows 侧、Worker 以外的进程树仍未覆盖。
- 没有统一的结构授权，危险操作仍然不审批、直接执行后备份。
- 检查发生在打开文件之前，不是对后续系统调用的强制隔离，替换目录的竞态不在本轮范围内。
- 直接往 `hub_tasks` 写入一条 `source=life` 且工作目录已是任意规范化绝对路径的记录，Hub 只验证它仍是这个真实目录，不再次对照 `[hub].default_workspace`。允许根在 Life 和 companion_delegate 的提交点生效。

怎么打开：在 `config.toml` 的 `[hub]` 里把 `default_workspace` 设成一个已存在、且不是文件系统根的目录。Life 与 delegate 会把工作目录收进该目录。留空时用进程当前目录，当前目录若是 `/` 则委派直接失败。

怎么核对：`cargo test --locked -p yq-distributed confine::`、`cargo test --locked -p yq-core boundary_tests`、`cargo test --locked -p yq-hub unattended_life_task`、`cargo test --locked -p yq-cli bounded_agent_does_not_snapshot`。默认注册表无边界由 `database_backed_agent_wires_distributed_task_to_master` 里的断言覆盖。

### 默认交互入口的可选边界（2026-12-09）

前面几节只在无人值守入口打开边界。交互入口（REPL / TUI / 桌面 stdio / 授权私聊 / `hub submit`）此前完全不受限，这一节把同一份 `WorkspaceBoundary` 接到它们上面，**做成可选，默认关闭**，所以默认行为一个字都没变。

- 配置项是 `[hub].interactive_workspace`（`config.toml`）。空串 = 关闭。非空时必须是已存在、且不是文件系统根的目录；配了却不可用（不存在、不是目录、是 `/`）**启动直接报错**，不静默退回无边界。
- REPL、TUI、桌面 `desktop-stdio` 三个入口构造 Agent 时把 `boundary` 传给同一个 `Agent::new`，read / write / edit 与 bash 的 cwd 收进该目录；边界打开时启动横幅在 stderr 说明一句（桌面 stdout 是 NDJSON，不掺横幅）。
- 授权私聊（`serve` 的受信会话、`serve-official` 的 `YQ_TRUSTED_OFFICIAL_OPENID`）走 `SessionStore::with_interactive_boundary`，只作用于受信会话；非受信会话本来就只有 `memory` / `todo`，不受影响。
- `hub submit` 在提交前把 workspace 收进这条边界（`confine_submit_workspace`）：必须是边界内已存在的目录，结果改写成规范化绝对路径；越界或不存在直接拒绝，不让适配器在边界外启动。
- `Agent::workspace_boundary()` 是只读诊断口径，用于核对某个会话到底有没有边界。

仍然没有覆盖，不能记成 SEC-05 验收通过：边界约束 read / write / edit、bash 的 cwd，以及命令文本里能静态看见的字面路径（`crates/yq-core/src/tools/shell_guard.rs`；`eval` 里运行时拼出来的字符串、`sh -c` 里再拼的字符串、`:call` 一类表达式里运行时拼出来的路径（`readfile(g:path)`）以及 `:autocmd` / `:map` 正文里运行时拼出来的命令不在这条检查内）；没有单独执行身份、统一结构授权和危险操作审批；进程树隔离只在 Unix 侧（bash 工具、备份命令、Hub 适配器启动路径）有进程组回收，Windows 侧没有；检查发生在打开文件之前，不是内核级隔离，替换目录的竞态不在范围内；直接往 `hub_tasks` 写一条 `source=cli` 的记录绕过 `hub submit` 的检查时，Hub 侧不会重复对照这条边界。

怎么核对：`cargo test --locked -p yq-cli --bin yunqiagent interactive`、`cargo test --locked -p yq-cli --bin yunqiagent submit_workspace`、`cargo test --locked -p yq-cli --bin yunqiagent trusted_private_session_carries_the_interactive_boundary`、`cargo test --locked -p yq-cli --bin yunqiagent hub_interactive_workspace_parses_and_defaults_empty`。

## LIFE-01 占坑与送达（部分修复）

官方分享原先先插入 `life_notifications`，再调用出口。任何已有行在下一轮都被当成 sent：发送还没开始时崩溃会丢消息还记成送达；两个实例可以各插一行各发一次；分片送到一半失败后删掉占坑，下一轮把整段再发一遍。`channel=log` 同样把候选标成 sent 并计入 `shares_sent`。

这一轮只改这条路径：

- 迁移 023 给通知行加上 `outcome`、`owner_boot`、`claimed_at`、`confirmed_at`、`detail`，并给 `candidate_id` 加唯一索引。升级前的行按当时能证明的事实回填：`log` 仍是 `logged`；候选已经是 sent 且不是 log 的记成 `delivered`；有占坑但候选还没 sent 的记成 `attempting`，不猜成已送达。009 原文不改。
- 发送权只给插入赢家，或比较并交换赢下「过期的 claimed」和「明确 failed」的那一个。`claimed` 超过 30 秒仍没进入发送，才允许接手，因为这时外部调用还没开始。
- 进入出口之前写成 `attempting`。这个窗口里不重发。超过 15 分钟仍没有确认，候选收成 `delivery_unconfirmed`，通知行保持 `attempting`，不标 sent，不计配额。
- 出口整段明确失败写成 `failed`，候选 deferred，下一轮过了门禁可以重领。
- 第 0 片失败保持普通错误，整段可以重试。后面的片失败带 `life_partial_shard`，写成 `partial`，候选收成 `partial_shard`，同一次调用和下一轮都不再发整段。
- 没有出口时写 `logged`，候选收成 `logged_only`。这不是送达，不增加 `shares_sent`。

没有做，不能写成已关闭：

- 没有真实 QQ / OneBot 送达验收，也没有 soak。`confirmed_at` 只表示出口 Future 返回了 `Ok`，不是平台侧回执。
- `attempting` 超过等待后失败关闭，不带「补发」标记再发。不确定的消息可能没送到，这一轮选择不自动重发。
- 官方 API 超时仍可能发生在服务端已经收下之后。这种错误没有单独的平台回执，整段明确失败的重试沿用原来的有限次数。
- 不要把还不会写 `outcome` 的旧二进制和这一版同时对着同一个库跑。旧进程看到通知行仍会把它当成 sent。
- 真库用例 `share_claim_avoids_double_send_and_keeps_log_distinct` 与 `notification_failure_retry_and_restart_claim_against_real_db` 在树里仍是 `#[ignore]`（本地默认 `cargo test` 不连库），但 2026-12-10 起已接进 `.github/workflows/db-tests.yml`：两条各用一个一次性库（`yq_life_share_claim`、`yq_life_notify_retry`），每次 push / PR 都真跑一遍，验收的是 `life_notifications` 占坑与候选状态在真实事务路径上的行为。CI 绿只代表真库用例通过，**不是**真实 QQ / OneBot 渠道送达验收，也不替代 soak。

本工作区用 Rust 1.100.1 跑过 `cargo fmt --all -- --check`、`cargo clippy --locked -p yq-db -p yq-life -p yq-cli --all-targets -- -D warnings`，以及这三个 crate 的默认测试：yq-db 19 通过，yq-life 114 通过 / 8 忽略，yq-cli 276 通过 / 2 忽略。忽略的真库占坑用例没有跑，这里没有带 pgvector 的 PostgreSQL。

## 2026-12-11 真机部署实测（只记事实，不改任何验收结论）

基线：main `812c670` 源码 → 一台长期在跑的机器（库已在 v11）。日志在
`deploy-logs/2026-12-11/`（`ops/deploy-log-20261211` 分支），步骤整理成 [deploy-runbook.md](deploy-runbook.md)。

确认到的事实：

- 构建：rustc 1.90.0、`CARGO_BUILD_JOBS=1`、release，成功；首轮 45m50s，刷新 mtime 后 22m43s。
- 迁移：v11 → v23，23 条全部 success。
- 服务：official / kenkin / worker 重启后 active，official 连上 QQ 网关、模型就绪。
- Hub：`hub submit --wait` 派发真实任务，执行器 codex-cli 产出文件，任务 `succeeded` / exit 0，`cat` 内容核对一致。

对应的三个坑与修法（已写进 runbook，代码侧也已补）：

- `rsync -a` 保留 mtime → cargo 复用旧 rlib，报 `E0432` / `E0425`。仓库新增 `scripts/rebuild-after-sync.sh`（刷新自研 crate 入口 mtime 后再编译），同步时用 `rsync -a --checksum` 也可以避免。
- `hub submit --wait` 在本进程起执行器，不继承 serve 的 systemd drop-in 环境 → codex 报 `Missing environment variable: YUNQIAGENT_PROVIDER_KEY`。CLI 现在会在提交前就在 stderr 提示，并给出 `systemctl show … -p Environment` 的取法。
- PostgreSQL 数据目录属主 1000:1000（容器内 postgres 为 999）→ `global/pg_filenode.map: Permission denied`，分布式链路整体不可用。属机器侧问题，修复步骤写在 runbook 第七节；修好之前本机 hub 任务不受影响。

这不改变以下结论：DIST-04 仍无跨物理机与真实断电 soak；SEC-04 仍无线上入口验收；
LIFE-01 仍没有平台侧送达回执（网关连上只说明「能发」）；Windows 包仍只有静态检查。
---

## 2026-12-14 serve-api 的可选 TLS（能力清单「日常入口」）

`serve-api` 之前只有回环明文一条路：远程要用就得自己套 SSH 隧道，否则只能拒绝
非回环地址。这一轮补上可选的 TLS，边界保持不变：

- 新增 `--tls-cert <PEM>` / `--tls-key <PEM>`。**两个一起给才启用**，只给一个启动
  即拒绝（静默退回明文是最容易配错的形态）。证书链与私钥在装载时解析并校验匹配，
  文件缺失、格式不对、两者不匹配都在端口起来之前失败。
- **配了 TLS 才允许监听非回环地址**。没配时 `ensure_loopback` 的行为逐字不变。
  对外时令牌仍然必填——TLS 只解决「线上被看」和「手机浏览器拒绝明文」，不是
  免认证。
- 接受循环只多一层握手：握手 10 秒超时（慢连接与扫描器不占任务），并发位满时的
  503 也在握手之后回，客户端不会收到一段明文。处理完连接显式 `shutdown`，TLS 会话
  正常发 `close_notify`。
- 密码学实现显式钉死 `ring`：依赖图里 `aws-lc-rs` 与 `ring` 同时存在（sqlx 与
  hyper 各拉一个），rustls 不会替我们挑默认实现。
- 验证：`cargo test -p yq-cli --bin yunqiagent` = 364 通过 / 4 忽略；新增 5 条用例
  （真实 TLS 握手的 `/healthz` 与 `/v1/chat` 往返、TLS 下仍要令牌、证书文件缺失
  启动失败、坏 PEM 启动失败、非回环地址必须显式允许）；`cargo fmt --all -- --check`
  与 `cargo clippy -p yq-cli --all-targets -- -D warnings` 干净。真库用例与 5 个
  打包目标由 PR 的 CI 实跑。

这仍不改变 DIST-04 / SEC-04 / LIFE-01 的验收结论：TLS 是传输层，不是线上入口
验收，也不是真实渠道送达。

---

## YunqiAgent 3.0.0 发布冲刺升级记录（2026-12-15，`feat/v3.0`）

本节登记 `feat/partner-evolution` → `feat/v3.0` 的全部增量迁移、核心入口、安全加固与实证结果（并在 `3.1.0` 合并上游 `main` 的 `serve-api` / `serve-telegram` / `serve-feishu` / `doctor` 与迁移 `030_life_reminder_claim_and_repeat.sql`）。历史 2.0 台账记录保留原样以供溯源；所有未在真实硬件/线上平台跑通的验收项均保持原状态不变。

### 1. 版本、工具链与迁移（`024`–`029`；`3.1.0` 扩至 `030`）

- **版本号与工作区**：根 `Cargo.toml` 的 `[workspace.package].version` 在 3.0.0 升级为 `3.0.0` 并于双线合并升级为 **`3.1.0`**；`yunqiagent --version`、`yunqiagent-worker --version`、`desktop-stdio` 与 `gateway /health` 均随工作区版本一致。发布工作流 `.github/workflows/release-packs.yml` 已支持 `v3.*` 标签并按是否含 `-` 自动判定正式 Release / `--prerelease`。
- **工具链锁定**：仓库根目录 `rust-toolchain.toml` 锁定 **`rustc 1.90.0`**（附 `rustfmt`、`clippy` 组件），解决新版 LLVM 在 aarch64（树莓派）上的段错误。`yq-plugin --features wasm`（默认关闭）因 `wasmtime 51` 要求 `rustc >= 1.97`，仅在 CI 独立一步临时用 `1.97.0`。
- **纯追加 SQL 迁移（`001`–`029`，`3.1.0` 新增 `030` 共 30 个）**：
  - `024_constrained_delegation.sql`：目标级受约束自主委托策略与审批；
  - `025_experience_quality.sql`：经核验经验的贝叶斯质量分与行为评测运行记录；
  - `026_life_reminders.sql`：定时提醒调度与投递状态；
  - `027_actor_runtime.sql`：双轨扮演人格与表达样本持久化；
  - `028_partner_evolution.sql`：伙伴级全量演进（记忆召回统计分区表外键、冲突自动 `superseded` 与软遗忘冷归档、审计日志、三层伙伴记忆 `memory_anchors`、关系状态、24h 作息直方图 `partner_presence`、主动性决策日志与多端 `partner_outbox`）；
  - `029_compaction_checkpoints.sql`：长上下文压缩检查点持久化与五端跨重启无损重建；
  - `030_life_reminder_claim_and_repeat.sql`（3.1.0 合并上游）：定时提醒 `delivering` 抢占栅栏 + `daily` / `weekdays` / `weekly:1..7` 重复规则。

### 2. 3.0.0 核心新入口与安全加固

- **统一跨端 HTTP + WebSocket 网关（`yunqiagent gateway`）**：
  - 入口：`yunqiagent gateway [--bind <addr>] [--token <token>]`，配置段 `[gateway]`（默认 `bind = "127.0.0.1:7430"`、`auth_token = ""`、`enable_outbox_push = true`）与环境变量 `YQ_GATEWAY_TOKEN`。
  - 端点：REST（`/health`、`/api/v1/status`、`/api/v1/sessions`、`/api/v1/sessions/:id/messages`、`/api/v1/chat`、`/api/v1/audit`、`/api/v1/memory/:id/restore`）+ `/ws` 实时同步与 `partner_outbox` 主动推送。
  - **3.0.0 安全加固**：监听非回环地址且 `auth_token` 为空时 **fail-closed 拒绝启动**；同 `session_id` 并发对话走会话互斥锁返回 HTTP `409 Conflict` / WS `busy`；HTTP 请求头/体 15s 读超时（`408`）与 1 MiB 请求体硬上限（`413`）；所有错误响应统一经过 `yq_redact::redact_secrets` 脱敏。
- **多模态视觉桥接（`[vision]`）**：配置段 `[vision]`（`enabled = false`、`detail = "auto"`、`max_images = 4`），支持 OpenAI Vision `image_url` 与本地图片 base64 编码直传，关闭或模型不支持视觉时自动优雅降级。
- **远程聊天本人分级授权（`[remote_auth]`）**：配置段 `[remote_auth]`（`admin_users`、`readonly_tools`、`confirm_write_tools`、`confirm_ttl_secs = 300`），仅私聊生效（群聊永不自动提权），管理员直通只读工具，写操作通过 `/request-write <tool> <desc>` 签发一次性 `CFM-xxxx` 确认码并回复 `/confirm <code>`（或 `确认 <code>`）核销。
- **上下文压缩引擎 v2（`[compaction]`）**：配置段 `[compaction]` 及 `YQ_AUTO_COMPACT*` 环境变量覆盖；Stage 1 零模型成本 `[OBS_MASKED]` 观测遮罩 + 落盘指针，Stage 2 压缩前记忆外溢 + 六槽位滚动摘要 + 确定性零失败兜底，迁移 `029` 检查点五端跨重启恢复，严守 KV-cache 固定区零污染。
- **systemd 模板防误执行加固（GAP-11）**：`systemd/install-official.sh` 移除全部旧主机硬编码并改为默认 fail-closed（必须显式传入 `--i-understand-override` 才允许写入与操作 systemd，支持 `--dry-run`、全路径参数化、`--user` 与 `--backup-dir`）；补齐 `systemd/yunqiagent-gateway.service` 与 `systemd/yunqiagent-worker.service` 参数化模板（含重启熔断与最小权限建议）并与 `docs/deploy-runbook.md` 对齐。

### 3. 3.0.0 实证结果汇总（2026-12-15）

- **三道工作区门禁（`rustc 1.90.0`）**：
  - `cargo --locked fmt --check`：通过（0 diff）；
  - `cargo clippy --locked --workspace --all-targets -- -D warnings`：通过（0 errors、0 warnings）；
  - `cargo test --workspace --locked --no-fail-fast`：**1208 passed / 0 failed / 41 ignored**（含 1 项 doctest，含 `v3_docs_and_systemd_guard` 5 项守门测试）。
- **独立 PostgreSQL 16.15 + pgvector 0.8.7 隔离真库验证（Batch 3）**：
  - 既有 32 条真库用例（含 `011→029` 升级、并发容量、终态围栏、故障切换、steer 窗口等）+ 新增 `024–029` 伙伴/压缩真库集成测试 8 条（已接入 `.github/workflows/db-tests.yml`），**40 / 40 全部通过**；并借真库测试捕获并修复了 `partner_runtime::build_background_self_note` 3 处生产 SQL Schema 缺陷。
- **打包、短档浸泡与单机断连演练（Batch 4）**：
  - `scripts/package-first-usable.sh --build --target x86_64-unknown-linux-gnu --version 3.0.0` 成功产出 `dist/yunqiagent-3.0.0-linux-x86_64.tar.gz`，10/10 载荷 SHA256 校验通过；
  - `stage3_soak` 短档 `YQ_SOAK_SECONDS=300`（实跑 `304.03s`，61 次观察，`0.00%` 错误率，RSS/FD/PG 连接平稳）；
  - 单机 `stage2_network_smoke.py`、Worker `SIGSTOP`/`SIGCONT` 与 `SIGKILL` 对账演练通过。

### 4. 3.0.0 保持未关闭的诚实边界

- **DIST-04**：300s 短档 soak 与单机断连模拟**不等价于** 2h/6h/24h 正式长档 soak 与双物理机真实掉电验收，条目保持「部分修复 / 未验收」；所有适配器 `replay_capability` 仍为 `unproven`。
- **SEC-05**：`shell_guard.rs` + 工作区边界仍是静态意外拦截而非内核级 OS 沙箱；Windows 侧除 Worker 外仍未覆盖全进程树回收。
- **LIFE-01 / SEC-04**：无真实 QQ / OneBot 平台送达回执与线上入口验收。
- **实验/路线图项（GAP-09 / GAP-10 / GAP-12）**：`yq-plugin` 在 3.0.0 明确作为实验性独立库组件保留（未接入运行时，热插拔延后至 3.1；可选 `wasm` feature 需 `rustc >= 1.97`，与 `rust-toolchain.toml` `1.90.0` 隔离）；**`yq-mcp`（GAP-12）经 B11 正式评估决策不纳入 3.0.0 / 3.0.x，归入 3.1 路线图**（不含 `crates/yq-mcp`、不加载 `mcp_servers.toml`，与 `yq-plugin` 统一在 3.1 扩展运行时满足 `stdio` + `Streamable HTTP`、动态区注入零污染固定区 `SHA256`、`[remote_auth]` 与进程树回收准入条件，详见 `docs/mcp-roadmap.md`）；**Windows 定位为实验性支持**（已于 B7 统一 `yq-distributed::paths` 下的 `HOME` → `USERPROFILE` 配置目录回退顺序，消除 CLI / Worker / Core / Life / Heartbeat 分叉，但 Windows 发布包与 `scripts/quickstart.ps1` 仅做 CI 编译与静态检查，尚未在真实 Windows 宿主跑端到端冒烟，且 Windows Job Object 进程树回收目前仅覆盖 `yunqiagent-worker`）。
