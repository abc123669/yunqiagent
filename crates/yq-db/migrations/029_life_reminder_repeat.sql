-- 029_life_reminder_repeat.sql —— 重复提醒（每天 / 每个工作日）
--
-- 026 的提醒是「一次性」的：响一次就进 `delivered`，明天要响得再设一遍。
-- 用户说的是「每天早上九点提醒我吃药」「每个工作日九点半提醒我开会」，
-- 而工具只能把「明天九点」落地一次 —— 这是能力清单里「重复提醒」那一条。
--
-- 设计取舍：
--   · 纯加法，老行 `repeat_rule IS NULL` = 一次性，行为与 026 逐字一致；
--   · 规则只存语义（`daily` / `weekdays`），**下一次时刻**由投递方按本地日历
--     从当前 `due_at` 推，库里不存「第几次」—— 停机关掉一周再开机，
--     不会连发七条补课，只从最近的一次未来时刻接着响；
--   · 复用 028 的 `delivering` 抢占栅栏：投递成功后把同一行推向下一次并退回
--     `pending`，条件 UPDATE 仍是 `status = 'delivering'`，所以并发下也不会
--     有第二个入口把同一条重复投一遍。

ALTER TABLE life_reminders ADD COLUMN IF NOT EXISTS repeat_rule TEXT;

-- 与 026 / 028 一样：检查约束重建一次，把合法值收敛到两档语义。
ALTER TABLE life_reminders DROP CONSTRAINT IF EXISTS life_reminders_repeat_rule_check;
UPDATE life_reminders SET repeat_rule = NULL
 WHERE repeat_rule IS NOT NULL AND repeat_rule NOT IN ('daily', 'weekdays');
ALTER TABLE life_reminders ADD CONSTRAINT life_reminders_repeat_rule_check
    CHECK (repeat_rule IS NULL OR repeat_rule IN ('daily', 'weekdays'));

-- 重复提醒的「到点索引」与一次性共用 `life_reminders_due_idx`（status = 'pending'），
-- 推回 pending 后立刻能被下一轮 flush 扫到，不需要另建索引。
