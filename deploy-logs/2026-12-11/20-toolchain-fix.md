# 树莓派编译失败真凶 + 修复（2026-12-11 夜）

## 症状
树莓派上 `cargo build --release` 反复在同一处崩溃：
```
rustc ... build_script_build ... proc-macro2-1.0.107/build.rs ... (signal: 11, SIGSEGV)
BUILD_EXIT=101
```
-j2 / -j1 都一样；清理 target 中 proc-macro2 产物后仍崩。

## 定位
手动最小复现：
```
rustc /tmp/t.rs   # 内容仅 fn main(){println!("hi");}
→ error: rustc interrupted by SIGSEGV, printing backtrace
  libLLVM.so.23.1-rust-1.99.1-stable(llvm::extractFromBranchWeightMD...)
```
连 hello world 都崩 → **不是代码/产物问题，是工具链问题**。

## 真凶
rustup 的 `stable-aarch64-unknown-linux-gnu` 已被升到 **rustc 1.99.1 (2026-10-13)**，其内置 LLVM 在 arm64 上必 SIGSEGV。
而本次部署最初的成功编译用的是 **rustc 1.90.0**（就是 22m43s 那次）。

```
$ rustup toolchain list
stable-aarch64-unknown-linux-gnu (active, default)   ← 坏的 1.99.1
1.90.0-aarch64-unknown-linux-gnu                      ← 好的
```

## 修复
用 1.90.0 重编：
```
RUSTUP_HOME=/mnt/kingston-data/rustup CARGO_HOME=/mnt/kingston-data/cargo \
RUSTUP_TOOLCHAIN=1.90.0-aarch64-unknown-linux-gnu \
cargo build --release -j1 --bin yunqiagent --bin yunqiagent-worker
```
验证：`RUSTUP_TOOLCHAIN=1.90.0… rustc --version` → 1.90.0；hello world 正常输出。

## 教训（给后续维护）
arm64 上不要盲目 `rustup update`：新版 LLVM 可能在树莓派上段错误，且症状表现为"编译任意 crate 都崩"。
锁版更稳：在项目里加 `rust-toolchain.toml` 固定 `channel = "1.90.0"`。
