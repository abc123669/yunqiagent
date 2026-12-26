# Homecoming III RC3a 接续簿

从 f82db5a 继续，运行时代码 1274ca748b5ba85018bd01855d77e081e06a7bb6。分支 feat/homecoming-iii-rc3。原 RC3 包在 I:/yunqi-iii/delivery，保持不动。RC3a 在 I:/yunqi-iii/audit/delivery。工作树 E:/dsh-x/outputs/yunqi-rc3。正式程序 SHA-256 为 732a7e8e40d219ed50435c3ff8d5b6203451646b5691436fc0a594f0aea438e2。

## 追踪状态

- 已实现并接入。0969577 写入来源、会话调度、上下文和通道整合，d4a9e6c 修复命令路径保守检查的 Perl 误判，1274ca7 补入口许可、图片缓存和回归。审计 47 条逐项状态、代码位置、反证和局限保留在 rc3a-audit.md。原滑动窗口、迁移和历史回执均包含在提交历史里。
- 已自动化验证。最终 workspace 默认回归通过；忽略项中另跑 17 个 CLI、4 个记忆、3 个迁移 PG 案例。脚本 rc3a_epoch.py、rc3a_qq_ack.py、rc3a_rules.py、rc3a_scale.py、rc3a_concurrency.py、rc3-migration.py、rc3_onebot.py、rc3_desktop.py 复核入口。首次迁移比较失败的原因与调整记录在 rc3a-migration.md。旧的非法 Life 模式测试与安全目标冲突，更新为必须保护性暂停。没有删除旧 SQL 或重写迁移校验。
- 已有真实模型样本。两个本机模型做 OneBot 与计量对照，4B 做飞书合成私聊回环和滚动压缩。证据包内 real1274ca7.json、holdout.json、summary.json 保留原始对话、提示和结果，holdout 是 RC3 开发时自建对话，与独立团队封存集无关。其他受控响应必须标注程序测试。
- 正在观察。原 RC3 及 RC3a 各有独立驻留。RC3a 自 2026-12-26 13:36:50 +08:00 起，目标 86400 秒；在 2026-12-27 13:36:50 之前不可能通过全天验证。实时核验文件 I:/yunqi-iii/soak/rc3a-live.json，原始资料 I:/yunqi-iii/soak/resident-1274ca7。RC3 的同名文件为 rc3-release-live.json 和 resident-e099ad8。不要相加，核对心跳时间、哈希、过程缺口、内存和连接趋势。
- 证据不足。4B 依然会改变否定和例外、选错指代、将条件建议说成确定顺序。可信确认的范围仍窄。双端授权可撤销，已进入提供商的请求无法撤回。PG 源头链覆盖有来源的记录；历史孤立行、未知转述、个人备份、外部平台和文件检查点不能承诺全部遗忘。大量命中和多年图库仍需压测。
- 外部验收未完成。真实平台、硬件受限 Linux 主机、生产规模迁移、真实商业强模型、多机 Worker 断联、真实用户长期盲评。没有发送真实消息、替换生产机器人或合并 main。
- 后续优先。本次程序冻结后再由独立审计方交叉验证。重点用未知案例核对模型自证行为、易混对象、遗漏例外、并发更正、新旧执行器混跑和待确认副作用。不要使用开发侧模型回答作为标准答案重新调参。

## 复核

从源码目录运行以下命令即可读取驻留数据，不会操作生产。核验器返回 2 为仍在观察，1 为需调查，0 只代表连续性达标。若报告文件更新时间远落后于当前时间，请重新运行，不要照抄上一次计算的 stale 值。

    python scripts/rc3-soak-review.py I:/yunqi-iii/soak/resident-1274ca7 I:/yunqi-iii/1274ca7.exe

其他实验优先使用新的测试目录和全新回环集群。PGHOST 固定为 127.0.0.1，配置 PGPORT、PGUSER、PGPASSWORD、HC_DISPOSABLE=yes。Python 需 psycopg 3、websockets 和 psutil。配合 rc2_lab_build.py 使用独立回环二进制，不要替换正式二进制。rc3a_summary.py 的第一个参数为 cargo build -p yq-core --example measure_summary --locked 编译的程序，第二个是新的结果文件。不要混用不同工作树的 Cargo target。私有 env.ps1、数据库凭据、真实聊天和临时集群均不打包。
