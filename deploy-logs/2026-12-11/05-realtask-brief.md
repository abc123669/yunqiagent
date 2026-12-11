# 真实任务：升级后 yunqiagent 委派能力验证

目的：证明 v2.0 部署后，bot 能真实拉起执行器完成任务并产出文件。

## 执行
1. `yunqiagent hub scan`（刷新执行器表）
2. `yunqiagent hub submit --executor hermes --workspace /home/yq/hub-workspace --wait \
   --goal "在工作区根目录创建 smoke-2026-12-11.txt，内容写：yunqiagent v2.0 deploy smoke test OK。创建后报告文件绝对路径。"`
3. 记录返回的 task id / 状态 / summary

## 验收（铁证）
- `hub_tasks` 里该任务 status=succeeded
- 工作树 `/home/yq/hub-workspace/smoke-2026-12-11.txt` 真实存在且内容正确（`cat` 出来）

## 备注
- 若 hermes 执行器不可用，改用 codex-cli；两者都不可用则记录失败原因（这也是日志素材）。
