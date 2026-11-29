#!/usr/bin/env bash
# yunqiagent 阶段一~四验收脚本
#
# 凭据不再硬编码：优先读 ~/.yunqiagent/config.toml，其次环境变量。
set -uo pipefail

export RUSTUP_HOME=${RUSTUP_HOME:-/mnt/kingston-data/rustup}
export CARGO_HOME=${CARGO_HOME:-/mnt/kingston-data/cargo}
export PATH="$CARGO_HOME/bin:$PATH"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/mnt/kingston-data/yunqiagent-target}
export http_proxy=${http_proxy:-http://127.0.0.1:10810}
export https_proxy=${https_proxy:-http://127.0.0.1:10810}
# 内网 LLM 网关直连，绕过代理
export NO_PROXY="192.168.0.99,127.0.0.1,localhost"
export no_proxy="$NO_PROXY"

# DATABASE_URL 从环境变量读取；未提供时提示
if [ -z "${DATABASE_URL:-}" ]; then
  echo "⚠️  未设置 DATABASE_URL。请先执行："
  echo "     export DATABASE_URL=\"postgres://<用户名>:<密码>@127.0.0.1:5432/yunqiagent\""
  echo "   或先运行 yunqiagent config --init 生成 ~/.yunqiagent/config.toml"
fi

PROJ=$(cd "$(dirname "$0")" && pwd)
cd "$PROJ"

echo "======== 1) 文件清单 ========"
find crates -type f -name "*.rs" | sort
echo "（共 $(find crates -name '*.rs' | wc -l) 个 .rs 文件）"

echo ""
echo "======== 2) cargo check ========"
cargo check --workspace 2>&1 | tail -8

echo ""
echo "======== 3) 全量测试 ========"
cargo test --workspace 2>&1 | grep -E "^test result|Running" | head -30

echo ""
echo "======== 4) 运行 migrate ========"
cargo run -q -p yq-cli -- migrate 2>&1 | tail -5

echo ""
echo "======== 5) 表结构核对 ========"
sudo docker exec yunqiagent-pg psql -U yunqi -d yunqiagent -c "\dt" 2>&1 || \
  echo "（跳过：需要 sudo 或容器未运行）"

echo ""
echo "======== 6) 记忆写入/读取 ========"
cargo run -q -p yq-cli -- mem add user "大导演喜欢戏剧化的回答" 2>&1 | tail -2
cargo run -q -p yq-cli -- mem list --limit 5 2>&1 | tail -8

echo ""
echo "======== 7) KV-cache 前缀 SHA256 ========"
cargo run -q -p yq-cli -- --debug-cache-prefix repl </dev/null 2>&1 | grep "cache-prefix" || true

echo ""
echo "验收完成。"
