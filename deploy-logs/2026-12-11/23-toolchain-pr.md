# PR #119：锁定 rust 1.90.0（2026-12-12）

## 背景
树莓派 rustup `stable` 自动升到 1.99.1，其内置 LLVM 在 arm64 上必 SIGSEGV（连 hello world 都段错误），
导致 v2.0 编译连续失败 3 次，极易误判为代码/磁盘问题。

## 方案
新增 `rust-toolchain.toml`：`channel = "1.90.0"`、`profile = "minimal"`。
分支 `chore/rust-toolchain-190`（基于含 #118 的最新 main）→ PR #119 → 已合并。

## 验证（真实执行）
- 树莓派 aarch64：`RUSTUP_TOOLCHAIN=1.90.0-aarch64-unknown-linux-gnu` 全量编译 34m14s，exit 0
- mc99 x86_64：`1.90.0-x86_64-unknown-linux-gnu` 增量编译 2m22s，Finished（证明锁版不影响生产端）
- 1.99.1 最小复现：`fn main(){}` 编译即 SIGSEGV

## 结果
- main HEAD = `121df5762c`
- URL: https://github.com/abc123669/yunqiagent/pull/119
- 之后所有机器签出该仓库会自动使用 1.90.0，无需再手动设 RUSTUP_TOOLCHAIN。
