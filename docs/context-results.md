# 上下文与长期记忆 · 实测

全部测试限合成资料和回环服务。携带真实历史的程序请求与真实模型推理分开计。未获得真实缓存计数时只量稳定前缀，未取得供应商用量时只量字符或估算。

## A · 前缀

scripts/context_wire.py 通过真实 serve-api、HttpChat、Agent、PostgreSQL 和本地兼容 HTTP 捕获请求。20 条相同历史，末问相同，仅召回的外壳颜色不同。f12d498 与第一批改动分别有 1 → 21 条共同消息、0 → 20 条共同历史。messages 采用无额外空格、中文不转义的 UTF-8 JSON，最长公共前缀 8398 → 9507 字节。顶层工具一致，固定 system 长度相同。语气与时间在一轮内只生成一次。两次各 5 个请求，回显规则只取到了底座，漏答颜色，两版都失败。旧记录两例也都未找到。测试 turn_anchor_keeps_history_and_tool_pairs_stable 对照图文与连续工具。没有实际 cached_tokens。


## B · 有效窗口

scripts/context_watermarks.py 固定种子模拟三种输入预算、每档 3600 轮。高/低 65/45、76/50、82/58、88/65、92/80 的压缩次数依次 1050、765、650、546、573，短引用仍在尾区约 71%、74%、77%、79%、81%。取本组最少压缩的 88/65。模拟不含实际推理，极端样本超过输入上限，实装另有硬保护。测试 context_caps 覆盖部署冲突、仅输入上限、未知回退及不合法比例。模型服务的 /models 只读同名条目，缓存 15 分钟；模型和端点改变时重算。YQ_CONTEXT_DISCOVERY=off 可禁探测。YQ_MODEL_LIMITS 为按模型名或 base_url#模型名的 JSON 对象，支持 context_window、max_input_tokens、max_output_tokens。全局 YQ_CONTEXT_WINDOW、YQ_MAX_INPUT_TOKENS、YQ_MAX_OUTPUT_TOKENS 取交集。未识别时按 32768 总窗口估算，输出预留不超过总长 1/4。独立输入上限不再扣输出，保留约 5% 余量。YQ_CONTEXT_HIGH_PERCENT、YQ_CONTEXT_LOW_PERCENT 可覆盖。旧 YQ_AUTO_COMPACT_*_TOKENS 作为上限。诊断过滤 context budget，字符估算不等于供应商账单。


## C · 提示与压缩质量

after_c.json 对照相同回环服务，首条系统提示 4953 → 4618 字符，保留配置人格和工具定义，去掉陪伴入口的 Worker 主机操作职责。压缩提示改为来源、事实、计划和变化约束，后台 planner 仍按 JSON 输出。五轮回显未变化，不能据此宣称语气改善。context_rejects_fact_drift_across_repeated_epochs 用 3 组数字、例外和承诺原话，四轮分别喂入错误语义结果与确定性提取；错误摘要触发退回，原话逐项保留。规则仅能标记字面关键句遗漏、陌生数字和部分无据完成表达，并非语义证明。

