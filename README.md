# YunqiAgent

一个长期陪伴型的 Rust Agent。把个人记忆和生活循环放在本机；需要远程交互、授权核验或分布式任务时再启动完整服务。

## 个人模式（默认）

需要 Rust 工具链和 C 编译器。**不需要 PostgreSQL、Docker、向量服务或 Worker。**

```sh
cargo build --locked
cargo run --locked -- --profile yunqi mem add "周六去宁波看展"
cargo run --locked -- --profile yunqi mem list
```

设好自己的 OpenAI 兼容模型 API 地址与名称（`YQ_LLM_BASE_URL`、`YQ_LLM_MODEL`，如需鉴权再配置 `YQ_LLM_API_KEY`），便可运行：

```sh
cargo run --locked -- --profile yunqi repl
```

个人模式支持保存、查找和遗忘明确的事实、会话重开、有来源的本地定时回顾、对回顾反馈、经批准且可核验的本地资料报告。普通聊天不能自行执行系统命令，也不连接旧的 Worker 集群。使用 [个人版手册](docs/personal-mode.md) 了解模型调用、授权、SQLite 数据文件、备份和回滚。

## 完整服务模式

```sh
cargo build --locked -p yq-cli -p yq-worker
cargo run --locked -p yq-cli -- --help
```

完整服务保留 PostgreSQL/pgvector、TUI、Hub、Master/Worker、QQ/Telegram/飞书、目标与事实的授权核验，以及执行回执。个人与完整模式**不是同一个数据库**；没有自动导入旧数据或重放任务。完整 CLI 也可通过功能开关调用相同个人入口：`cargo run --locked -p yq-cli --features sqlite -- local --help`。

- [完整服务安装及配置](docs/first-usable.md)
- [运行及部署手册](docs/deploy-runbook.md)
- [发布和回滚](docs/release-rollback.md)

## 实测与开发

[本轮工程治理与验收](docs/engineering-quality.md)列出已执行的质量契约和修复。

[第一轮轻量化实测](docs/slim-audit.md) 包含钉死的提交、原始构建数据、模型 loopback 和数据库验收。它是有版本的测量记录，并不宣称每个后续版本重新执行了其中的所有实验。实时能力以命令、测试和 CI 为准；历史 [升级台账](docs/upgrade-ledger.md) 保留当时的结果。

```sh
bash scripts/quality.sh
bash verify_phase1.sh personal
PG_BINDIR=/path/to/postgresql/bin bash verify_phase1.sh full
```

完整测试需要 PostgreSQL/pgvector 工具，创建独立测试库；**不要在生产库上验收**。源码修改与贡献见 [CONTRIBUTING.md](CONTRIBUTING.md)。

Licensed under either MIT or Apache-2.0.
