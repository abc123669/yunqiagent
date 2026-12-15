#!/usr/bin/env bash
# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
# YunqiAgent 3.0 参数化 systemd 安装脚本（默认 fail-closed 保护）
#
# 安全约定：
#   1. 本脚本默认拒绝执行任何覆写操作；必须显式传入 `--i-understand-override`
#      才会写入二进制/unit 并执行 systemctl 操作。
#   2. 生产现网切换仍推荐先用 `scripts/release-cutover.sh` 做隔离验证与备份，
#      并用 `--dry-run` 预览渲染后的 unit 内容，再决定是否人工安装。
#   3. 所有路径、服务名与运行用户均完全参数化，不含任何旧主机硬编码路径。

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

CONFIRM_OVERRIDE=0
DRY_RUN=0
USER_MODE=0
NO_RESTART=0
STATUS_WAIT="${YQ_STATUS_WAIT:-2}"

UNIT_NAME="${YQ_UNIT_NAME:-yunqiagent-official.service}"
BIN_SRC="${YQ_BIN_SRC:-}"
BIN_DST="${YQ_BIN_DST:-}"
UNIT_SRC="${YQ_UNIT_SRC:-}"
UNIT_DST="${YQ_UNIT_DST:-}"
BACKUP_DIR="${YQ_BACKUP_DIR:-}"

SERVICE_USER="${YQ_SERVICE_USER:-}"
SERVICE_GROUP="${YQ_SERVICE_GROUP:-}"
HOME_DIR="${YQ_HOME_DIR:-}"
WORKSPACE_DIR="${YQ_WORKSPACE_DIR:-}"

usage() {
  cat <<'EOF'
用法：
  systemd/install-official.sh [选项] --i-understand-override
  systemd/install-official.sh [选项] --dry-run

安全开关：
  --i-understand-override   显式确认覆盖目标二进制/unit 并操作 systemd（未传入时拒绝执行）
  --dry-run                 仅做路径校验与模板渲染预览，不写入文件、不调用 systemctl
  --no-restart              仅安装文件并 daemon-reload，不执行 enable/restart
  -h, --help                显示本帮助并退出

路径与单元参数（亦可通过同名 YQ_* 环境变量提供）：
  --unit-name <name>        目标 unit 名称（默认：yunqiagent-official.service）
                            支持：yunqiagent.service / yunqiagent-official.service /
                                 yunqiagent-kenkin.service / yunqiagent-gateway.service /
                                 yunqiagent-worker.service
  --user                    使用用户级 systemd（systemctl --user，适用于 yunqiagent-worker.service）
  --bin-src <path>          待安装二进制源路径（默认：<repo>/target/release/yunqiagent 或 yunqiagent-worker）
  --bin-dst <path>          目标二进制安装路径（系统级默认 /usr/local/bin/<bin>，--user 默认 ~/.local/bin/<bin>）
  --unit-src <path>         unit 模板源路径（默认：<repo>/systemd/<unit-name>）
  --unit-dst <path>         unit 安装目标路径（系统级默认 /etc/systemd/system/<unit-name>）
  --backup-dir <dir>        若目标 unit 已存在，覆盖前先备份一份只读副本到此目录
  --status-wait <secs>      重启后等待多少秒再查状态（默认：2，可设 0）

模板占位符替换参数（渲染 @YQ_*@ 占位符）：
  --service-user <user>     替换 @YQ_USER@（系统级服务运行的低权限 Linux 用户名）
  --service-group <group>   替换 @YQ_GROUP@（默认同 --service-user）
  --home-dir <dir>          替换 @YQ_HOME@（运行用户家目录，存放 .yunqiagent/config.toml）
  --workspace-dir <dir>     替换 @YQ_WORKSPACE@（受限工作区目录，默认 <home-dir>/hub-workspace）

示例（先预演，再确认安装 gateway 系统级服务）：
  bash systemd/install-official.sh --dry-run \
    --unit-name yunqiagent-gateway.service \
    --service-user yunqi --home-dir /home/yunqi --workspace-dir /home/yunqi/hub-workspace

  sudo bash systemd/install-official.sh --i-understand-override \
    --unit-name yunqiagent-gateway.service \
    --service-user yunqi --home-dir /home/yunqi --workspace-dir /home/yunqi/hub-workspace \
    --backup-dir /var/backups/yunqiagent-systemd
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --i-understand-override)
      CONFIRM_OVERRIDE=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --user)
      USER_MODE=1
      shift
      ;;
    --no-restart)
      NO_RESTART=1
      shift
      ;;
    --unit-name)
      UNIT_NAME="${2:?--unit-name 需要参数}"
      shift 2
      ;;
    --bin-src)
      BIN_SRC="${2:?--bin-src 需要参数}"
      shift 2
      ;;
    --bin-dst)
      BIN_DST="${2:?--bin-dst 需要参数}"
      shift 2
      ;;
    --unit-src)
      UNIT_SRC="${2:?--unit-src 需要参数}"
      shift 2
      ;;
    --unit-dst)
      UNIT_DST="${2:?--unit-dst 需要参数}"
      shift 2
      ;;
    --backup-dir)
      BACKUP_DIR="${2:?--backup-dir 需要参数}"
      shift 2
      ;;
    --service-user)
      SERVICE_USER="${2:?--service-user 需要参数}"
      shift 2
      ;;
    --service-group)
      SERVICE_GROUP="${2:?--service-group 需要参数}"
      shift 2
      ;;
    --home-dir)
      HOME_DIR="${2:?--home-dir 需要参数}"
      shift 2
      ;;
    --workspace-dir)
      WORKSPACE_DIR="${2:?--workspace-dir 需要参数}"
      shift 2
      ;;
    --status-wait)
      STATUS_WAIT="${2:?--status-wait 需要参数}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "❌ 未知参数：$1（查看用法请运行 --help）" >&2
      exit 2
      ;;
  esac
done

# 默认 fail-closed：非 --dry-run 时必须显式传入 --i-understand-override
if [[ "$DRY_RUN" -ne 1 && "$CONFIRM_OVERRIDE" -ne 1 ]]; then
  cat >&2 <<'EOF'
❌ 安全拒绝执行：本脚本会覆盖目标二进制与 systemd unit 并可能重启服务。
   为防止误执行破坏现网 systemd 配置，必须显式传入：
     --i-understand-override
   建议先使用 `--dry-run` 预览路径与渲染结果，或查看 `--help` 获取全部参数化选项。
EOF
  exit 2
fi

# 根据目标单元自动推导默认二进制名与路径（不写死任何主机私有路径）
DEFAULT_BIN_NAME="yunqiagent"
if [[ "$UNIT_NAME" == *"worker"* ]]; then
  DEFAULT_BIN_NAME="yunqiagent-worker"
fi

if [[ -z "$BIN_SRC" ]]; then
  BIN_SRC="${REPO_ROOT}/target/release/${DEFAULT_BIN_NAME}"
fi

if [[ -z "$BIN_DST" ]]; then
  if [[ "$USER_MODE" -eq 1 ]]; then
    BIN_DST="${HOME}/.local/bin/${DEFAULT_BIN_NAME}"
  else
    BIN_DST="/usr/local/bin/${DEFAULT_BIN_NAME}"
  fi
fi

if [[ -z "$UNIT_SRC" ]]; then
  UNIT_SRC="${REPO_ROOT}/systemd/${UNIT_NAME}"
fi

if [[ -z "$UNIT_DST" ]]; then
  if [[ "$USER_MODE" -eq 1 ]]; then
    UNIT_DST="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user/${UNIT_NAME}"
  else
    UNIT_DST="/etc/systemd/system/${UNIT_NAME}"
  fi
fi

if [[ -z "$SERVICE_GROUP" && -n "$SERVICE_USER" ]]; then
  SERVICE_GROUP="$SERVICE_USER"
fi

if [[ -z "$WORKSPACE_DIR" && -n "$HOME_DIR" ]]; then
  WORKSPACE_DIR="${HOME_DIR}/hub-workspace"
fi

# 1) 前置检查
if [[ ! -f "$BIN_SRC" ]]; then
  echo "❌ 找不到待安装二进制：$BIN_SRC" >&2
  echo "   请先编译或通过 --bin-src 指定路径，例如：cargo build --release --locked -p yq-cli -p yq-worker" >&2
  exit 1
fi

if [[ ! -f "$UNIT_SRC" ]]; then
  echo "❌ 找不到 unit 模板文件：$UNIT_SRC" >&2
  exit 1
fi

# 2) 渲染模板中的 @YQ_*@ 占位符（纯 Bash 字符串替换，避免 sed 分隔符转义坑）
RENDERED_TMP="$(mktemp)"
trap 'rm -f "$RENDERED_TMP"' EXIT

while IFS= read -r line || [[ -n "$line" ]]; do
  line="${line//@YQ_BIN@/${BIN_DST}}"
  if [[ -n "$SERVICE_USER" ]]; then
    line="${line//@YQ_USER@/${SERVICE_USER}}"
  fi
  if [[ -n "$SERVICE_GROUP" ]]; then
    line="${line//@YQ_GROUP@/${SERVICE_GROUP}}"
  fi
  if [[ -n "$HOME_DIR" ]]; then
    line="${line//@YQ_HOME@/${HOME_DIR}}"
  fi
  if [[ -n "$WORKSPACE_DIR" ]]; then
    line="${line//@YQ_WORKSPACE@/${WORKSPACE_DIR}}"
  fi
  printf '%s\n' "$line" >> "$RENDERED_TMP"
done < "$UNIT_SRC"

# fail-closed：检查是否仍有未替换的 @YQ_*@ 占位符
if grep -q '@YQ_[A-Z_]*@' "$RENDERED_TMP"; then
  echo "❌ 渲染后的 unit 模板仍残留未替换的占位符：" >&2
  grep -n '@YQ_[A-Z_]*@' "$RENDERED_TMP" >&2
  echo "   请补全 --service-user / --service-group / --home-dir / --workspace-dir 参数。" >&2
  exit 2
fi

SYSTEMCTL_ARGS=()
if [[ "$USER_MODE" -eq 1 ]]; then
  SYSTEMCTL_ARGS+=(--user)
fi

echo "════════ YunqiAgent 3.0 systemd 安装计划 ════════"
echo "  模式       : $( [[ "$DRY_RUN" -eq 1 ]] && echo 'DRY-RUN（只预览，零写入）' || echo 'APPLY（已确认 --i-understand-override）' )"
echo "  作用域     : $( [[ "$USER_MODE" -eq 1 ]] && echo '用户级 (systemctl --user)' || echo '系统级 (systemctl)' )"
echo "  Unit 名称  : ${UNIT_NAME}"
echo "  二进制源   : ${BIN_SRC}"
echo "  二进制目标 : ${BIN_DST}"
echo "  模板源     : ${UNIT_SRC}"
echo "  Unit 目标  : ${UNIT_DST}"
if [[ -n "$BACKUP_DIR" ]]; then
  echo "  备份目录   : ${BACKUP_DIR}"
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
  echo ""
  echo "── 渲染后 unit 预览 ──"
  cat "$RENDERED_TMP"
  echo "── DRY-RUN 结束（未写入任何文件，未调用 systemctl）──"
  exit 0
fi

# 3) 若目标 unit 已存在且指定了备份目录，先做只读备份
if [[ -f "$UNIT_DST" && -n "$BACKUP_DIR" ]]; then
  mkdir -p "$BACKUP_DIR"
  STAMP="$(date +%Y%m%d-%H%M%S)"
  BACKUP_FILE="${BACKUP_DIR}/${UNIT_NAME}.${STAMP}.bak"
  install -m 444 "$UNIT_DST" "$BACKUP_FILE"
  echo "① 已备份原 unit → ${BACKUP_FILE}"
fi

echo "② 安装二进制"
mkdir -p "$(dirname "$BIN_DST")"
install -m 755 "$BIN_SRC" "$BIN_DST"
echo "   ${BIN_SRC} → ${BIN_DST}"

echo "③ 安装渲染后的 unit"
mkdir -p "$(dirname "$UNIT_DST")"
install -m 644 "$RENDERED_TMP" "$UNIT_DST"
echo "   ${UNIT_SRC} → ${UNIT_DST}"

echo "④ 重载 systemd"
systemctl "${SYSTEMCTL_ARGS[@]}" daemon-reload
echo "   已 daemon-reload"

if [[ "$NO_RESTART" -eq 1 ]]; then
  echo "⑤ 已指定 --no-restart，跳过 enable 与 restart"
else
  echo "⑤ 设置开机自启并重启服务"
  systemctl "${SYSTEMCTL_ARGS[@]}" enable "$UNIT_NAME"
  systemctl "${SYSTEMCTL_ARGS[@]}" restart "$UNIT_NAME"
  if [[ "$STATUS_WAIT" =~ ^[0-9]+$ && "$STATUS_WAIT" -gt 0 ]]; then
    sleep "$STATUS_WAIT"
  fi
  echo "⑥ 状态检查"
  systemctl "${SYSTEMCTL_ARGS[@]}" --no-pager --lines=5 status "$UNIT_NAME" || true
fi

echo ""
echo "════════ 完成 ════════"
if [[ "$USER_MODE" -eq 1 ]]; then
  echo "查看日志： journalctl --user -u ${UNIT_NAME} -f"
  echo "重启服务： systemctl --user restart ${UNIT_NAME}"
  echo "停止服务： systemctl --user stop ${UNIT_NAME}"
else
  echo "查看日志： journalctl -u ${UNIT_NAME} -f"
  echo "重启服务： sudo systemctl restart ${UNIT_NAME}"
  echo "停止服务： sudo systemctl stop ${UNIT_NAME}"
fi
