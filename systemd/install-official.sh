#!/usr/bin/env bash
# 安装 yunqiagent 为 systemd 常驻服务
#
# 2026-10-05：用户指出框架一直跑在临时后台进程里（会话结束就没了），
# 需要装成正经服务：开机自启 + 崩溃自动重启。
#
# 幂等：可重复执行（会先停旧服务再装新二进制）。

set -uo pipefail

PROJ=/mnt/kingston-data/yunqiagent-proj
BIN_SRC=/mnt/kingston-data/yunqiagent-target/release/yunqiagent
BIN_DST=/usr/local/bin/yunqiagent
UNIT_SRC=$PROJ/systemd/yunqiagent-official.service
UNIT_DST=/etc/systemd/system/yunqiagent-official.service

echo "════════ 安装 yunqiagent 系统服务 ════════"

# 1) 前置检查
if [ ! -f "$BIN_SRC" ]; then
  echo "❌ 找不到 release 二进制：$BIN_SRC"
  echo "   请先运行：cargo build --release -p yq-cli"
  exit 1
fi
if [ ! -f "$UNIT_SRC" ]; then
  echo "❌ 找不到 unit 文件：$UNIT_SRC"
  exit 1
fi

echo "① 安装二进制"
install -m 755 "$BIN_SRC" "$BIN_DST"
echo "   $BIN_SRC → $BIN_DST"

echo "② 安装 unit"
install -m 644 "$UNIT_SRC" "$UNIT_DST"
echo "   $UNIT_SRC → $UNIT_DST"

echo "③ 重载 systemd"
systemctl daemon-reload
echo "   已 reload"

echo "④ 设置开机自启"
systemctl enable yunqiagent-official.service
echo "   已 enable"

echo "⑤ 启动服务"
systemctl restart yunqiagent-official.service
sleep 6

echo "⑥ 状态"
systemctl --no-pager --lines=5 status yunqiagent-official.service || true

echo ""
echo "════════ 完成 ════════"
echo "查看日志： journalctl -u yunqiagent-official -f"
echo "重启服务： sudo systemctl restart yunqiagent-official"
echo "停止服务： sudo systemctl stop yunqiagent-official"
