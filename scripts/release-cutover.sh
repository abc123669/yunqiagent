#!/usr/bin/env bash
# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
# YunqiAgent 3.0 发布/回滚辅助脚本
#
# 可重复、默认只检查和打印计划。
# 不会把 unit 安装或覆盖到 /etc 或用户 systemd 目录。
# 不会调用 reconcile-task。
# 不会对未声明为隔离的数据库执行迁移或恢复。
#
# 用法：
#   release-cutover.sh preflight
#   release-cutover.sh backup --apply
#   release-cutover.sh isolated-verify --apply
#   release-cutover.sh print-cutover
#   release-cutover.sh print-rollback
#   release-cutover.sh print-rollback --apply   # 仅把升级前快照恢复到隔离库，不切现网
#
# 必要环境变量见 preflight 输出。把本脚本对准真实生产前先停下来。

set -euo pipefail

umask 077

APPLY=0
COMMAND=""
PG_DUMP_BIN="${PG_DUMP_BIN:-pg_dump}"
PG_RESTORE_BIN="${PG_RESTORE_BIN:-pg_restore}"

usage() {
  sed -n '4,22p' "$0" | sed 's/^# \?//'
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    preflight|backup|isolated-verify|print-cutover|print-rollback)
      COMMAND="$1"
      shift
      ;;
    --apply)
      APPLY=1
      shift
      ;;
    -h|--help)
      usage
      ;;
    *)
      echo "未知参数: $1" >&2
      usage
      ;;
  esac
done

[[ -n "$COMMAND" ]] || usage

need_var() {
  local name="$1"
  if [[ -z "${!name:-}" ]]; then
    echo "缺少环境变量 $name" >&2
    return 1
  fi
}

require_isolated_dsn() {
  local url="$1"
  local label="$2"
  case "$url" in
    *localhost*|*127.0.0.1*|*::1*)
      ;;
    *)
      if [[ "${YQ_OPS_ALLOW_NON_LOOPBACK:-}" != "yes" ]]; then
        echo "$label 不是回环地址。隔离演练请使用 127.0.0.1；若确需其它主机，显式设置 YQ_OPS_ALLOW_NON_LOOPBACK=yes，并确认那不是现网主库。" >&2
        return 1
      fi
      ;;
  esac
}

die_if_prod_hint() {
  case "${YQ_OPS_TARGET:-}" in
    isolated|"")
      ;;
    production|prod|live)
      echo "YQ_OPS_TARGET=${YQ_OPS_TARGET}：本脚本拒绝在生产目标上执行。请改用隔离环境，或只运行不带 --apply 的 print-* 子命令。" >&2
      exit 1
      ;;
  esac
}

require_file() {
  local path="$1"
  local label="$2"
  if [[ ! -f "$path" ]]; then
    echo "找不到$label: $path" >&2
    return 1
  fi
}

sha() {
  sha256sum "$1" | awk '{print $1}'
}

print_constraints() {
  cat <<'EOF'
硬性约束（执行前必须确认）：
  1. Master 与 Worker 必须配对切换，回滚也同样配对。非 v3 Worker 在注册时被拒绝，不会进入会收到 RevokeLease 的会话。已经在跑的旧执行器不保证自己停下，先冻结派发，再同时替换两侧二进制。
  2. 不要覆盖现网 systemd unit；不要使用 systemd/install-official.sh 做本次切换。
  3. 迁移是加法（含 022）。回滚是把升级前快照恢复到隔离实例，再用旧二进制验证，而不是 down SQL。
  4. 未证明可重放的任务不要用 reconcile-task --confirmed-safe-to-replay 重新入队；人工清理后提交新任务。
  5. 先不要在真实生产上跑 --apply。
  6. 真实断电和跨机断线仍未验收，不要在操作记录里写成已验收。
EOF
}

cmd_preflight() {
  print_constraints
  echo
  echo "检查构建产物与备份目录约定……"
  local missing=0
  for var in NEW_MASTER_BIN NEW_WORKER_BIN OLD_MASTER_BIN OLD_WORKER_BIN YQ_OPS_BACKUP_DIR; do
    if [[ -z "${!var:-}" ]]; then
      echo "  未设置 $var"
      missing=1
    fi
  done
  if [[ $missing -ne 0 ]]; then
    cat <<'EOF'

请先导出（路径按演练环境填写，不要沿用 install-official.sh 里的硬编码目录）：
  export NEW_MASTER_BIN=/path/to/new/yunqiagent          # 同一提交构建，Master 侧使用
  export NEW_WORKER_BIN=/path/to/new/yunqiagent-worker   # 若与 CLI 同二进制，也请显式指出
  export OLD_MASTER_BIN=/path/to/old/yunqiagent
  export OLD_WORKER_BIN=/path/to/old/yunqiagent-worker
  export YQ_OPS_BACKUP_DIR=/path/to/isolated/backups/run-id
  export YQ_ISOLATED_DATABASE_URL=postgres://yq_test@127.0.0.1:5432/yq_isolated_restore
  # 可选：YQ_BACKUP_DATABASE_URL  仅用于从约定的隔离源库导出；不要指向现网主库
  # 可选：YQ_CONFIG_BACKUP_SOURCES 以空格分隔的配置文件路径（如隔离目录的 config.toml），只做复制备份
  # 可选：YQ_UNIT_BACKUP_SOURCES  以空格分隔的现网 unit 路径，只做复制，不会安装回去
  # 可选：YQ_CLI  用于隔离库 migrate 的新二进制，默认 $NEW_MASTER_BIN
  # 可选：PG_DUMP_BIN / PG_RESTORE_BIN  自定义 pg_dump / pg_restore 命令（如容器包装脚本）
EOF
    return 1
  fi

  require_file "$NEW_MASTER_BIN" "新 Master 二进制"
  require_file "$NEW_WORKER_BIN" "新 Worker 二进制"
  require_file "$OLD_MASTER_BIN" "旧 Master 二进制"
  require_file "$OLD_WORKER_BIN" "旧 Worker 二进制"

  local new_m new_w old_m old_w
  new_m=$(sha "$NEW_MASTER_BIN")
  new_w=$(sha "$NEW_WORKER_BIN")
  old_m=$(sha "$OLD_MASTER_BIN")
  old_w=$(sha "$OLD_WORKER_BIN")
  echo "新 Master  sha256  $new_m  ($NEW_MASTER_BIN)"
  echo "新 Worker  sha256  $new_w  ($NEW_WORKER_BIN)"
  echo "旧 Master  sha256  $old_m  ($OLD_MASTER_BIN)"
  echo "旧 Worker  sha256  $old_w  ($OLD_WORKER_BIN)"

  if [[ "$new_m" == "$old_m" ]]; then
    echo "警告：新、旧 Master 二进制校验和相同，请确认是否指错路径。" >&2
  fi
  if [[ "$new_w" == "$old_w" ]]; then
    echo "警告：新、旧 Worker 二进制校验和相同，请确认是否指错路径。" >&2
  fi
  if [[ "$new_m" == "$new_w" ]]; then
    echo "说明：新 Master 与新 Worker 是同一文件。若实际部署是同一 CLI 二进制的不同子命令，这样可以；若本应是两份构建，请检查。"
  fi

  echo
  echo "preflight 通过。下一步：在隔离环境 backup，再 isolated-verify，然后按 print-cutover 人工切换。"
}

prepare_backup_dir() {
  need_var YQ_OPS_BACKUP_DIR
  mkdir -p "$YQ_OPS_BACKUP_DIR"/{binaries,config,units,db,meta}
  echo "$YQ_OPS_BACKUP_DIR"
}

cmd_backup() {
  die_if_prod_hint
  cmd_preflight
  local dest
  dest=$(prepare_backup_dir)
  local stamp
  stamp=$(date +"%Y-%m-%d %H:%M:%S %z")' (Asia/Shanghai 按主机时区，请核对此值)'

  cat > "$dest/meta/plan.txt" <<EOF
备份计划
时间：$stamp
新 Master：$NEW_MASTER_BIN
新 Worker：$NEW_WORKER_BIN
旧 Master：$OLD_MASTER_BIN
旧 Worker：$OLD_WORKER_BIN
EOF

  if [[ "$APPLY" -ne 1 ]]; then
    echo
    echo "这是 backup 的演练打印。加上 --apply 才会复制二进制/unit，并在设置了 YQ_BACKUP_DATABASE_URL 时对隔离源库做 pg_dump。"
    echo "目标目录：$dest"
    return 0
  fi

  cp -a "$NEW_MASTER_BIN" "$dest/binaries/new-master"
  cp -a "$NEW_WORKER_BIN" "$dest/binaries/new-worker"
  cp -a "$OLD_MASTER_BIN" "$dest/binaries/old-master"
  cp -a "$OLD_WORKER_BIN" "$dest/binaries/old-worker"
  chmod a-w "$dest/binaries/"* || true
  {
    echo "new-master $(sha "$dest/binaries/new-master")"
    echo "new-worker $(sha "$dest/binaries/new-worker")"
    echo "old-master $(sha "$dest/binaries/old-master")"
    echo "old-worker $(sha "$dest/binaries/old-worker")"
  } > "$dest/meta/sha256.txt"

  if [[ -n "${YQ_CONFIG_BACKUP_SOURCES:-}" ]]; then
    local cfg_src
    for cfg_src in $YQ_CONFIG_BACKUP_SOURCES; do
      if [[ ! -f "$cfg_src" ]]; then
        echo "跳过不存在的配置: $cfg_src" >&2
        continue
      fi
      cp -a "$cfg_src" "$dest/config/$(basename "$cfg_src")"
      chmod 600 "$dest/config/$(basename "$cfg_src")" || true
      echo "已备份配置副本: $cfg_src (sha256=$(sha "$dest/config/$(basename "$cfg_src")"))"
    done
  fi

  if [[ -n "${YQ_UNIT_BACKUP_SOURCES:-}" ]]; then
    # 只复制，不安装，不 daemon-reload。
    local src
    for src in $YQ_UNIT_BACKUP_SOURCES; do
      if [[ ! -f "$src" ]]; then
        echo "跳过不存在的 unit: $src" >&2
        continue
      fi
      cp -a "$src" "$dest/units/$(basename "$src")"
      echo "已备份 unit 副本: $src"
    done
  fi

  if [[ -n "${YQ_BACKUP_DATABASE_URL:-}" ]]; then
    require_isolated_dsn "$YQ_BACKUP_DATABASE_URL" "YQ_BACKUP_DATABASE_URL"
    "$PG_DUMP_BIN" --no-owner --format=custom --file="$dest/db/pre-upgrade.dump" "$YQ_BACKUP_DATABASE_URL"
    echo "已写入 $dest/db/pre-upgrade.dump (sha256=$(sha "$dest/db/pre-upgrade.dump"))"
  else
    echo "未设置 YQ_BACKUP_DATABASE_URL，跳过 pg_dump。请另行放入升级前快照到 $dest/db/pre-upgrade.dump"
  fi

  echo "backup 完成：$dest"
}

cmd_isolated_verify() {
  die_if_prod_hint
  need_var YQ_OPS_BACKUP_DIR
  need_var YQ_ISOLATED_DATABASE_URL
  require_isolated_dsn "$YQ_ISOLATED_DATABASE_URL" "YQ_ISOLATED_DATABASE_URL"
  local cli="${YQ_CLI:-${NEW_MASTER_BIN:-}}"
  if [[ -z "$cli" ]]; then
    echo "请设置 YQ_CLI 或 NEW_MASTER_BIN 作为用于 migrate 的新二进制。" >&2
    exit 1
  fi
  require_file "$cli" "migrate 用新二进制"
  local dump="$YQ_OPS_BACKUP_DIR/db/pre-upgrade.dump"
  require_file "$dump" "升级前快照"

  echo "将在隔离库验证：用新二进制应用加法迁移（含 022），并确认流程可重复。"
  echo "隔离连接串主机部分已做回环检查（或已显式放行）。"
  if [[ "$APPLY" -ne 1 ]]; then
    echo "这是 isolated-verify 的演练打印。加上 --apply 才会对隔离库执行 pg_restore 与 yunqiagent migrate。"
    return 0
  fi

  # 只对操作员给出的隔离库动手。现网主库不应出现在这个变量里。
  "$PG_RESTORE_BIN" --clean --if-exists --no-owner --dbname="$YQ_ISOLATED_DATABASE_URL" "$dump"
  DATABASE_URL="$YQ_ISOLATED_DATABASE_URL" "$cli" migrate
  echo "隔离库迁移完成。请接着人工：用旧二进制对同一库试启动（预期因未知迁移版本失败）；再在具备 pgvector 的隔离库补跑 022 真库用例。"
}

cmd_print_cutover() {
  print_constraints
  cat <<'EOF'

配对切换计划（人工执行，本脚本不调用 systemctl，也不覆盖 unit）：

  1) 冻结新的分布任务派发，登记在途 attempt 与工作区。
  2) 确认 backup 与 isolated-verify 已在隔离环境通过。
  3) 确认两侧即将启用的是同一提交的新 Master 与新 Worker 二进制。
  4) 在短窗口内停止 Master 与 Worker 进程，只替换二进制，不安装 unit。
  5) 先启动 Master，确认监听正常后立即启动 Worker。不要留下一侧新、一侧旧的观察期。
  6) 确认旧进程无法注册（协议 v3 拒绝混部）。若仍有旧二进制在跑，先停掉再继续。
  7) 未证明可重放的 recovering 任务：人工清理现场后提交新任务。
     不要执行：
       yunqiagent reconcile-task <uuid> --confirmed-safe-to-replay
     当前适配器对该命令会返回 ReplayNotProven，任务保持 recovering；
     次数用尽时标失败，那不是重放，也不是常规恢复。
  8) 合成数据探针通过后，再启用已授权流程。
  9) 不要把本次切换写成跨机或真实断电已验收。
EOF
}

cmd_print_rollback() {
  die_if_prod_hint
  print_constraints
  cat <<'EOF'

配对回滚计划（人工执行现网切换；本脚本最多只把快照恢复到隔离库）：

  1) 冻结派发，导出或登记升级后新产生的业务记录，它们不在升级前快照里。
  2) Master 与 Worker 一起回到升级前那一对旧二进制，不允许只回一侧。
  3) 把升级前快照恢复到隔离实例，用旧二进制确认可以启动且迁移记录一致。
  4) 抽查通过后再切换到该隔离验证过的数据与二进制。
  5) 不要对已应用 022 的库直接启动旧二进制，不要手写 down SQL。
  6) 回滚后的 recovering 任务同样：人工清理后提交新任务，不要把 reconcile-task 当常规恢复。
EOF

  if [[ "$APPLY" -ne 1 ]]; then
    echo
    echo "未加 --apply：只打印计划。若要对隔离库恢复升级前快照，设置 YQ_OPS_BACKUP_DIR 与 YQ_ISOLATED_DATABASE_URL 后加上 --apply。"
    return 0
  fi

  need_var YQ_OPS_BACKUP_DIR
  need_var YQ_ISOLATED_DATABASE_URL
  require_isolated_dsn "$YQ_ISOLATED_DATABASE_URL" "YQ_ISOLATED_DATABASE_URL"
  local dump="$YQ_OPS_BACKUP_DIR/db/pre-upgrade.dump"
  require_file "$dump" "升级前快照"
  local old_cli="${OLD_MASTER_BIN:-}"
  if [[ -z "$old_cli" ]]; then
    echo "请设置 OLD_MASTER_BIN，回滚验证需要旧二进制。" >&2
    exit 1
  fi
  require_file "$old_cli" "旧 Master 二进制"

  "$PG_RESTORE_BIN" --clean --if-exists --no-owner --dbname="$YQ_ISOLATED_DATABASE_URL" "$dump"
  echo "已将升级前快照恢复到隔离库。请用旧二进制对这个隔离库做启动验证，通过后再考虑人工切换。本脚本不会改现网服务。"
}

case "$COMMAND" in
  preflight) cmd_preflight ;;
  backup) cmd_backup ;;
  isolated-verify) cmd_isolated_verify ;;
  print-cutover) cmd_print_cutover ;;
  print-rollback) cmd_print_rollback ;;
esac
