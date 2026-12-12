# PR #118 合并 + 账号交接（2026-12-12）

## 结果
- 新 GitHub 专属密钥已由云栖提供，写入 `~/.secrets/github-token.sh`（chmod 600），验证通过：login=abc123669 (yq123)
- 用该密钥创建 PR **#118**（feat/agy-executor-v2 → main），mergeable=true
- **已合并（squash）**：main HEAD = `165bf6f65d`
- URL: https://github.com/abc123669/yunqiagent/pull/118

## 说明
- main 有分支保护，禁止直推 → 必须走 PR 流程
- 旧 token 已失效（401 Bad credentials），由新 token 取代
- 云栖授权 Hermes agent 管理该 GitHub 账号

## 最终一致性
- mc99 分布式（master+worker）：`releases/core-v2-main-agy-1212/` = 该代码
- 树莓派 serve-official/kenkin/worker：同代码（1.90.0 编译）
- 生产两端与 main 一致
