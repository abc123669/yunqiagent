# 真机部署手册（2026-12-11 实测版）

这份手册只写**在真机上真的会卡住的地方**。基线是一次完整的生产升级：
2026-12-11 从 GitHub main `812c670` 源码部署到一台长期在跑的机器（数据库已到 v11），
一路升到迁移 v23、三个服务重启、跑通一条真实 Hub 任务。

文中每条结论都标了来源：

- **实测**：2026-12-11 那次部署的日志（`deploy-logs/2026-12-11/`，在 `ops/deploy-log-20261211` 分支）
- **沙箱**：我在没有 Docker / 没有真库的环境里能验证到的程度

想从零开始第一次装上、只想说一句话，先看 [`quickstart.md`](quickstart.md)；
这份手册是「已经有一台在跑的机器，要安全地升上去」的版本。

---

## 一、先做预检（2 分钟）

```bash
# 1. 库活着吗
pg_isready -h 127.0.0.1 -p 5432

# 2. 现在是哪一版迁移（数字对不上不要紧，先记下来）
psql "$DATABASE_URL" -c 'SELECT version, description FROM _sqlx_migrations ORDER BY version'

# 3. 现在跑着什么
systemctl status yunqiagent --no-pager | head -5
systemctl --user status yunqiagent-worker --no-pager | head -5

# 4. 手上的二进制是什么时候编的（比源码旧就是旧的）
ls -l /usr/local/bin/yunqiagent ~/.local/bin/yunqiagent-worker
```

**先把库备份一份**，再动源码：

```bash
pg_dump "$DATABASE_URL" | gzip > ~/yunqiagent-$(date +%F-%H%M).sql.gz
```

实测那次备份是 6.0M，你的库更大就多等一会儿。

## 二、同步源码：小心 `rsync -a` 的 mtime 坑

**这是最容易白等一小时的地方（实测踩过）。**

`rsync -a` 保留 mtime。cargo 只看 mtime 判断要不要重编，于是出现这种错觉：

```
error[E0432]: unresolved import `yq_llm::assemble::build_chat_request_with_context`
error[E0425]: cannot find function `current_time_notice` in crate `yq_core`
```

`yq-cli` 已经是新代码，但 `yq-core` / `yq-llm` 复用了上一版的 rlib——**根因不是上游改坏了 API，是新包没参与编译**。

两种修法，选一种：

```bash
# 修法 A（推荐）：同步时按内容判断，不看时间
rsync -a --checksum --delete upstream/ ./ --exclude target/

# 修法 B：同步完照常 rsync，再用这个脚本把入口文件 mtime 刷新后编译
scripts/rebuild-after-sync.sh
```

`scripts/rebuild-after-sync.sh` 会刷新每个自研 crate 的 `Cargo.toml` / `src/lib.rs` /
`src/main.rs` / `build.rs`，然后 `cargo build --release --locked`；`--debug`、`--dry-run`、
以及要透传给 cargo 的参数（如 `--jobs 1`）都支持。

## 三、编译

```bash
CARGO_BUILD_JOBS=1 scripts/rebuild-after-sync.sh
```

实测数据（一台长期在跑的生产机，`-j1`，release）：

| 轮次 | 结果 | 耗时 |
| --- | --- | --- |
| 首轮（基线 `00b529d`） | 成功 | 45m50s |
| 叠加最新代码后 | **失败**（mtime 坑，见上） | — |
| 刷新 mtime 后 | 成功 | 22m43s |

内存小的机器强烈建议 `-j1`：并行链接会 OOM，报错看着像代码问题，其实是内存。

产物：`target/release/yunqiagent`、`target/release/yunqiagent-worker`。

## 四、迁移：现在会自己报「带没带最新迁移」

```bash
yunqiagent migrate
```

新版本会先打一行内嵌清单，再打库里的实际版本（3.0.0 源码共内嵌 29 个迁移 `v1 → v29`；2026-12-11 那次真机实测基线为 `v11 → v23`）：

```
内嵌迁移: 23 个（v1 → v23，编译期静态嵌入，改名/删文件都会改变这一行）
数据库版本: 11 / 23（落后，本次应补齐），成功记录 11 条
✅ 数据库迁移完成
```

以前只能用 `strings yunqiagent | grep <迁移名>` 猜，而且**经常 grep 出 0**
（字符串被合并/优化掉了），容易误判成「没编进去」。那次部署里
`worker_start_fence`、`world_and_goals` 都 grep 到 0，但迁移其实全部成功应用了 —— 别再用 strings 判断。

看到 `库比二进制新` 这一行，说明你装的是旧二进制，回去重装。

## 五、装机、systemd 标准模板与重启

仓库 `systemd/` 目录已提供 3.0.0 参数化标准单元模板（含重启熔断 `StartLimitIntervalSec=300` / `StartLimitBurst=5` 与最小权限加固，**无任何旧主机硬编码路径**）：

| 模板文件 | 作用域 | 对应入口与用途 |
| --- | --- | --- |
| `systemd/yunqiagent.service` | 系统级 | `yunqiagent serve`（OneBot11 服务） |
| `systemd/yunqiagent-official.service` | 系统级 | `yunqiagent serve-official`（QQ 开放平台官方机器人） |
| `systemd/yunqiagent-kenkin.service` | 系统级 | `yunqiagent serve-kenkin`（Kenkin Chat OneBot v11） |
| `systemd/yunqiagent-gateway.service` | 系统级 | `yunqiagent gateway --bind 127.0.0.1:7430`（3.0 统一跨端 HTTP + WS 网关；非回环强制配置 `YQ_GATEWAY_TOKEN`） |
| `systemd/yunqiagent-worker.service` | 用户级（`--user`） | `yunqiagent-worker run`（分布式执行器，配合 `KillMode=control-group` 清理进程树） |

**已有生产机升级（仅替换二进制，不动现网 unit）**：

```bash
sudo install -m 0755 target/release/yunqiagent /usr/local/bin/yunqiagent
install -m 0755 target/release/yunqiagent-worker ~/.local/bin/yunqiagent-worker

sudo systemctl restart yunqiagent          # 系统级（serve-official / gateway 等）
systemctl --user restart yunqiagent-worker # 用户级 worker
```

**新机首次安装或经人工 diff 审查后更新 unit**：

`systemd/install-official.sh` 已默认 fail-closed 保护：未显式传入 `--i-understand-override` 时拒绝覆写。务必先用 `--dry-run` 预览渲染后的 unit，再决定是否带 `--backup-dir` 与 `--i-understand-override` 执行：

```bash
# 1) 预览渲染结果（零写入、不调 systemctl）
bash systemd/install-official.sh --dry-run \
  --unit-name yunqiagent-gateway.service \
  --service-user <低权限用户名> --home-dir <用户家目录> --workspace-dir <工作区目录>

# 2) 确认无误后带备份与显式确认开关安装
sudo bash systemd/install-official.sh --i-understand-override \
  --unit-name yunqiagent-gateway.service \
  --service-user <低权限用户名> --home-dir <用户家目录> --workspace-dir <工作区目录> \
  --backup-dir /var/backups/yunqiagent-systemd

# 3) 用户级 Worker 安装（同样先 --dry-run，再加 --i-understand-override）
bash systemd/install-official.sh --user --dry-run --unit-name yunqiagent-worker.service
```

重启后确认：

```bash
systemctl is-active yunqiagent
systemctl is-active yunqiagent-gateway     # 若启用了跨端网关
systemctl --user is-active yunqiagent-worker
journalctl -u yunqiagent -n 30 --no-pager
```

## 六、验收：跑一条真实任务

```bash
yunqiagent hub scan
yunqiagent hub submit --executor codex-cli --workspace ~/hub-workspace --wait \
  --goal "在工作区根目录创建 smoke.txt，内容写 hello，然后用 cat 确认并报告绝对路径"
```

要看到的三条铁证：

1. 命令输出里 `"status":"succeeded"`、`"exit_code":0`
2. `hub_tasks` 里这条任务 `status=succeeded`
3. 工作区里的文件真的存在，`cat` 出来的内容对

那次实测：首派失败（缺环境变量，见下）；补上 `YUNQIAGENT_PROVIDER_KEY` 重派后
约 90 秒跑完，状态 `succeeded`、exit 0，文件与 `cat` 输出都对。

## 七、三个真机上才会遇到的坑

### 1. `Missing environment variable: YUNQIAGENT_PROVIDER_KEY`

- **现象**：`hub submit --wait` 提交成功、任务 started，20 秒后 failed，
  事件里是 `codex reported failure before exit: Missing environment variable…`。
- **原因**：`--wait` 是在**你这条一次性命令的进程**里起执行器；serve 由 systemd 拉起，
  它的 drop-in 里的 `Environment=` 不会继承过来。而 `~/.codex/config.toml` 里写的是
  `env_key = "YUNQIAGENT_PROVIDER_KEY"`，变量不在，codex 在真正干活前就退了。
- **怎么办**（两条出路）：

  ```bash
  # 出路 1：把 serve 已经在用的环境变量抓出来，喂给这一条命令
  systemctl show yunqiagent -p Environment | tr ' ' '\n' | grep YUNQIAGENT_PROVIDER_KEY
  export YUNQIAGENT_PROVIDER_KEY=...
  yunqiagent hub submit ... --wait

  # 出路 2：不要 --wait，交给已经在跑的 serve 领取
  yunqiagent hub submit --executor codex-cli --workspace ~/hub-workspace --goal "..."
  ```

  新版 `hub submit --wait` 会在提交**之前**就在 stderr 上提示这件事，不用等执行器失败才发现。

### 2. `global/pg_filenode.map: Permission denied`

- **现象**：master 每 15 秒报 `expired lease sweep failed: could not open file "global/pg_filenode.map": Permission denied`，
  `docker exec … psql` 也连不上；这条链上的分布式 worker 全部不可用。
- **根因**：pgdata 目录属主错配 —— 容器里 postgres 的 uid 是 **999**，而数据目录是 **1000:1000**
  （宿主机挂载的属主被改过；和升级本身无关，那次容器已经跑了 11 天）。
- **修法**（先停容器再改属主）：

  ```bash
  docker stop <pg-container>
  sudo chown -R 999:999 /path/to/pgdata
  docker start <pg-container>
  docker exec <pg-container> psql -U postgres -c 'select 1'
  ```

  改完属主如果还是起不来，看 `docker logs <pg-container>`；实在不行从
  `pg_dump` 备份恢复到一个新卷上，别在坏卷上反复折腾。

  在修好之前：分布式 `enqueue-task` 链路不可用，**本机 hub 任务不受影响**（那次就是这么绕过去的）。

### 3. 编译报 `E0432` / `E0425`，但代码明明是对的

见第二节。99% 是 mtime 复用旧 rlib。`scripts/rebuild-after-sync.sh` 或 `rsync --checksum`。

## 八、这次实测确认了什么、还没确认什么

**已确认（真机，2026-12-11）**

- 源码构建成功（rustc 1.90.0、`-j1`、release）
- 迁移 v11 → v23 全部 success，23 / 23
- 三个服务重启后 active，official 连上 QQ 网关、模型就绪
- `hub submit --wait` 派发真实任务、执行器产出文件、状态 `succeeded`、文件内容核对无误
- 一次失败（缺 provider key）可复现、可由上面的办法解决

**还没确认（需要你那边或更长时间）**

- `DIST-04`：跨**物理机**的分布式任务、真实断电 soak —— 需要两台机器和真的拔电
- `SEC-04`：线上入口的剩余面 —— 需要对外暴露的网络环境
- `LIFE-01`：真实 QQ 消息的**送达回执**（网关连上是「能发」，送达回执是另一件事）
- Windows 包（3.0.0 实验性支持）：CLI/Worker 已统一 `HOME` → `USERPROFILE` 配置回退，但 `quickstart.ps1` 与打包产物只在 CI 编译与静态层面检查过，尚未在真实 Windows 宿主机跑端到端冒烟；Windows 进程树 Job Object 回收目前仅覆盖 `yunqiagent-worker`
- 长时间运行（几天）的内存/连接泄漏

这些会一直挂在 `docs/upgrade-ledger.md` 和 `docs/first-usable.md` 的待办里，不会标成已完成。
