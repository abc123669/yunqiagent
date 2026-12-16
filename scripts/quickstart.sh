#!/usr/bin/env bash
# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
# yunqiagent 一条命令开始对话。
#
# 做四件事：找到二进制 → 起一个只监听 127.0.0.1 的 Postgres（Docker，带 pgvector）
# → 跑数据库迁移 → 问你要模型 API 信息，然后进 REPL（或 --tui）。
#
# 不写 ~/.yunqiagent/config.toml，配置全部通过环境变量传给这一次进程：
# DATABASE_URL / YQ_LLM_BASE_URL / YQ_LLM_API_KEY / YQ_LLM_MODEL。
# 想把这套固定下来，再用 `yunqiagent config --init` 生成配置文件自己填。
#
# 用法：
#   bash scripts/quickstart.sh                 起库（Docker）+ 迁移 + REPL
#   bash scripts/quickstart.sh --tui           同上，进全屏 TUI
#   bash scripts/quickstart.sh --no-db         已有 Postgres，直接用 DATABASE_URL
#   bash scripts/quickstart.sh --no-migrate    跳过迁移（库已经是最新的）
#   bash scripts/quickstart.sh --print-only    只打印将要执行的步骤，不连网、不起容器
#
# 环境变量：
#   YQ                  二进制路径；默认依次找 ./yunqiagent、./target/release/yunqiagent、
#                       ./target/debug/yunqiagent
#   POSTGRES_PASSWORD   容器口令；容器已存在时复用容器里的口令，其次随机生成
#   POSTGRES_PORT       宿主机端口，默认 5432
#   DATABASE_URL        已有数据库连接串（配合 --no-db）
#   YQ_LLM_BASE_URL     OpenAI 兼容地址，如 https://api.deepseek.com/v1
#   YQ_LLM_MODEL        模型名，默认 deepseek-chat
#   YQ_LLM_API_KEY      模型令牌；不给会在终端里问（输入不回显）
#
# 退出码：0 正常；1 环境不满足（没有 docker / 没有二进制 / 数据库连不上）；130 Ctrl-C。

set -euo pipefail

CONTAINER="${YQ_PG_CONTAINER:-yunqiagent-pg}"
IMAGE="${YQ_PG_IMAGE:-pgvector/pgvector:pg17}"
VOLUME="${YQ_PG_VOLUME:-yunqiagent-pgdata}"
PORT="${POSTGRES_PORT:-5432}"
PG_USER="${POSTGRES_USER:-yunqi}"
PG_DB="${POSTGRES_DB:-yunqiagent}"

MODE="repl"
USE_DB=1
MIGRATE=1
PRINT_ONLY=0

for arg in "$@"; do
  case "$arg" in
    --tui) MODE="tui" ;;
    --no-db) USE_DB=0 ;;
    --no-migrate) MIGRATE=0 ;;
    --print-only) PRINT_ONLY=1 ;;
    -h | --help)
      sed -n '2,32p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "未知参数: $arg（可用: --tui --no-db --no-migrate --print-only --help）" >&2
      exit 1
      ;;
  esac
done

say() { printf '%s\n' "$*"; }
step() { printf '\n==> %s\n' "$*"; }
die() {
  printf '\n[失败] %s\n' "$*" >&2
  exit 1
}

# ── 1. 找二进制 ────────────────────────────────────────────────
find_binary() {
  if [[ -n "${YQ:-}" ]]; then
    [[ -x "$YQ" ]] || die "YQ=$YQ 不是一个可执行文件"
    printf '%s' "$YQ"
    return
  fi
  local candidate
  for candidate in ./yunqiagent ./target/release/yunqiagent ./target/debug/yunqiagent; do
    if [[ -x "$candidate" ]]; then
      printf '%s' "$candidate"
      return
    fi
  done
  die "找不到 yunqiagent 可执行文件。解压发布包后在本目录运行，或用 YQ=/path/to/yunqiagent 指定。"
}

YQ_BIN="$(find_binary)"
step "二进制：$YQ_BIN"

# ── 2. 数据库 ──────────────────────────────────────────────────
random_password() {
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 12
  else
    LC_ALL=C tr -dc 'a-f0-9' </dev/urandom | head -c 24
  fi
}

existing_container_password() {
  docker inspect "$CONTAINER" >/dev/null 2>&1 || return 1
  docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$CONTAINER" 2>/dev/null |
    sed -n 's/^POSTGRES_PASSWORD=//p' | head -n 1
}

container_running() {
  [[ "$(docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null || echo false)" == "true" ]]
}

setup_db() {
  if [[ $USE_DB -eq 0 ]]; then
    [[ -n "${DATABASE_URL:-}" ]] || die "用了 --no-db，但没有 DATABASE_URL。请 export DATABASE_URL=postgres://用户:口令@主机:端口/库名"
    say "数据库：复用 DATABASE_URL"
    return
  fi

  command -v docker >/dev/null 2>&1 ||
    die "没有找到 docker。两条路：装 Docker Desktop / Engine 后重跑，或自己准备带 pgvector 的 PostgreSQL 并用 --no-db + DATABASE_URL 指过去。"
  docker info >/dev/null 2>&1 ||
    die "docker 命令在，但守护进程没有响应。先启动 Docker Desktop（或 sudo systemctl start docker），确认 docker ps 能跑通。"

  local password=""
  if password="$(existing_container_password)" && [[ -n "$password" ]]; then
    say "数据库：复用已有容器 $CONTAINER"
  else
    password="${POSTGRES_PASSWORD:-$(random_password)}"
    if [[ ! "$password" =~ ^[A-Za-z0-9]+$ ]]; then
      die "POSTGRES_PASSWORD 只支持字母和数字（连接串里不做转义）。"
    fi
    say "数据库：启动容器 $CONTAINER（镜像 $IMAGE，只监听 127.0.0.1:$PORT）"
    docker run -d --name "$CONTAINER" --restart unless-stopped \
      -e "POSTGRES_USER=$PG_USER" -e "POSTGRES_PASSWORD=$password" -e "POSTGRES_DB=$PG_DB" \
      -p "127.0.0.1:$PORT:5432" \
      -v "$VOLUME:/var/lib/postgresql/data" \
      "$IMAGE" postgres \
      -c shared_buffers=64MB -c work_mem=2MB -c max_connections=20 >/dev/null ||
      die "docker run 失败。看 docker logs $CONTAINER 里的原因（端口被占、镜像拉不下来最常见）。"
  fi

  DATABASE_URL="postgres://$PG_USER:$password@127.0.0.1:$PORT/$PG_DB"
  export DATABASE_URL

  step "等数据库就绪（最多 90 秒）"
  local waited=0
  until docker exec "$CONTAINER" pg_isready -U "$PG_USER" -d "$PG_DB" >/dev/null 2>&1; do
    waited=$((waited + 1))
    if [[ $waited -ge 90 ]]; then
      die "数据库 90 秒还没就绪。看 docker logs --tail 50 $CONTAINER。"
    fi
    sleep 1
  done
  say "数据库就绪：127.0.0.1:$PORT/$PG_DB"
}

# ── 3. 模型配置 ────────────────────────────────────────────────
setup_llm() {
  if [[ -z "${YQ_LLM_BASE_URL:-}" ]]; then
    printf '模型地址（OpenAI 兼容，例：https://api.deepseek.com/v1）: '
    read -r YQ_LLM_BASE_URL
  fi
  if [[ -z "${YQ_LLM_MODEL:-}" ]]; then
    printf '模型名（回车用 deepseek-chat）: '
    read -r YQ_LLM_MODEL
    YQ_LLM_MODEL="${YQ_LLM_MODEL:-deepseek-chat}"
  fi
  if [[ -z "${YQ_LLM_API_KEY:-}" ]]; then
    printf '模型令牌（输入不回显）: '
    read -rs YQ_LLM_API_KEY
    printf '\n'
  fi
  [[ -n "$YQ_LLM_BASE_URL" ]] || die "模型地址不能为空。"
  [[ -n "$YQ_LLM_API_KEY" ]] || die "模型令牌不能为空。"
  export YQ_LLM_BASE_URL YQ_LLM_MODEL YQ_LLM_API_KEY
  say "模型：$YQ_LLM_MODEL @ $YQ_LLM_BASE_URL"
}

# ── 4. 打印计划 ────────────────────────────────────────────────
if [[ $PRINT_ONLY -eq 1 ]]; then
  step "将要执行的步骤（--print-only，不真的执行）"
  if [[ $USE_DB -eq 1 ]]; then
    say "docker run -d --name $CONTAINER -e POSTGRES_USER=$PG_USER -e POSTGRES_PASSWORD=*** -e POSTGRES_DB=$PG_DB -p 127.0.0.1:$PORT:5432 -v $VOLUME:/var/lib/postgresql/data $IMAGE postgres"
    say "docker exec $CONTAINER pg_isready -U $PG_USER -d $PG_DB   # 轮询到就绪"
    say "export DATABASE_URL=postgres://$PG_USER:***@127.0.0.1:$PORT/$PG_DB"
  else
    say "export DATABASE_URL=<你给的值>"
  fi
  say "export YQ_LLM_BASE_URL=<地址> YQ_LLM_MODEL=<模型> YQ_LLM_API_KEY=***"
  [[ $MIGRATE -eq 1 ]] && say "$YQ_BIN migrate"
  say "$YQ_BIN $MODE"
  exit 0
fi

setup_db
setup_llm

# ── 5. 迁移 ────────────────────────────────────────────────────
if [[ $MIGRATE -eq 1 ]]; then
  step "数据库迁移"
  "$YQ_BIN" migrate || die "迁移失败。没有 vector 扩展时 001 会失败——换带 pgvector 的库（镜像 pgvector/pgvector:pg17 自带）。"
fi

# ── 6. 开始对话 ────────────────────────────────────────────────
say "提示：生活系统 [life] 默认关闭（enabled = false，无后台唤醒/费用、无遥测）。"
say "     如需固定配置与开启主动陪伴：先运行 $YQ_BIN config --init，再运行 $YQ_BIN life enable（随时可 $YQ_BIN life disable 关闭）。"
step "进入 $MODE（Ctrl-D 或 /exit 退出）"
exec "$YQ_BIN" "$MODE"
