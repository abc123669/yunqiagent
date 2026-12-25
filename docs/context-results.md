# 上下文与长期记忆 · 实测

全部测试限合成资料和回环服务。携带真实历史的程序请求与真实模型推理分开计。未获得真实缓存计数时只量稳定前缀，未取得供应商用量时只量字符或估算。

## A · 前缀

scripts/context_wire.py 通过真实 serve-api、HttpChat、Agent、PostgreSQL 和本地兼容 HTTP 捕获请求。20 条相同历史，末问相同，仅召回的外壳颜色不同。f12d498 与第一批改动分别有 1 → 21 条共同消息、0 → 20 条共同历史。messages 采用无额外空格、中文不转义的 UTF-8 JSON，最长公共前缀 8398 → 9507 字节。顶层工具一致，固定 system 长度相同。语气与时间在一轮内只生成一次。两次各 5 个请求，回显规则只取到了底座，漏答颜色，两版都失败。旧记录两例也都未找到。测试 turn_anchor_keeps_history_and_tool_pairs_stable 对照图文与连续工具。没有实际 cached_tokens。

