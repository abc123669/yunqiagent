#!/usr/bin/env bash
# 同步源码后强制重编 —— 专治 `rsync -a` 保留 mtime 导致 cargo 复用旧 rlib。
#
# 症状（2026-12-11 真机部署实测，白等一轮 45 分钟）：
#   源码已经换成新的，yq-cli 里写着 `use yq_llm::assemble::build_chat_request_with_context`，
#   但 yq-core / yq-llm 还是上一版的 rlib，于是报
#     E0432 unresolved import ... build_chat_request_with_context
#     E0425 cannot find function `current_time_notice` in crate `yq_core`
#   看起来像「上游把 API 改坏了」，其实是根本没重编。
#
# 原因：`rsync -a` 保留 mtime，cargo 只按 mtime 判断要不要重编。
#
# 修法：把每个自研 crate 的入口文件（lib.rs / main.rs / build.rs）和 Cargo.toml
# 的 mtime 刷新一遍，再照常编译。等价于 `rsync -a --checksum`，但不用改你的同步脚本。
#
# 用法：
#   scripts/rebuild-after-sync.sh                # release 构建（默认）
#   scripts/rebuild-after-sync.sh --debug        # debug 构建
#   scripts/rebuild-after-sync.sh --dry-run      # 只列出会 touch 哪些文件
#   CARGO_TARGET_DIR=/mnt/big/target scripts/rebuild-after-sync.sh
#
# 其它参数原样传给 cargo（例如 --jobs 1）。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

mode="release"
dry_run=0
cargo_args=()
for arg in "$@"; do
    case "$arg" in
        --debug) mode="debug" ;;
        --release) mode="release" ;;
        --dry-run) dry_run=1 ;;
        *) cargo_args+=("$arg") ;;
    esac
done

# 自研 crate 的入口文件。第三方依赖没有这个问题（它们不会用 rsync 覆盖）。
mapfile -t entries < <(
    {
        printf '%s\n' Cargo.toml Cargo.lock
        for crate in crates/*/; do
            [ -f "${crate}Cargo.toml" ] && printf '%s\n' "${crate}Cargo.toml"
            for name in lib.rs main.rs build.rs; do
                [ -f "${crate}src/${name}" ] && printf '%s\n' "${crate}src/${name}"
            done
        done
    } | sort -u
)

if [ "${#entries[@]}" -eq 0 ]; then
    echo "在 $ROOT 没找到 crate 入口文件；请在仓库根目录运行。" >&2
    exit 1
fi

if [ "$dry_run" -eq 1 ]; then
    printf '会刷新 mtime：%s\n' "${entries[@]}"
    exit 0
fi

touch "${entries[@]}"
echo "已刷新 ${#entries[@]} 个入口文件的 mtime（强制重编 yq-* crate）。"

build_flags=(build --locked)
if [ "$mode" = "release" ]; then
    build_flags+=(--release)
fi

# This helper belongs to the existing service deployment runbook. A bare
# workspace build now means personal mode; do not silently omit Master/Worker.
selected=0
for arg in "${cargo_args[@]}"; do
    case "$arg" in
        -p|-p?*|--package|--package=*|--workspace|--all|--manifest-path|--manifest-path=*) selected=1 ;;
    esac
done
if [[ "$selected" == 0 ]]; then
    cargo_args=(-p yq-cli -p yq-worker "${cargo_args[@]}")
fi

echo "+ cargo ${build_flags[*]} ${cargo_args[*]:-}"
exec cargo "${build_flags[@]}" "${cargo_args[@]:-}"
