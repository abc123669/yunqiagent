-- 030_life_reminder_weekly.sql —— 重复提醒补上「每周某一天」
--
-- 029 只认 `daily` / `weekdays` 两档：用户说「每周三提醒我交周报」「每周日给妈妈
-- 打个电话」，工具只能退回「明天一次」，一周后就失效了。这一条把「每周几」加进
-- 同一个 TEXT 列，取值形如 `weekly:3`（周一 = 1 … 周日 = 7，与 ISO-8601 及
-- `chrono::Weekday::number_from_monday` 对齐）。
--
-- 设计取舍：
--   · 纯加法，只放宽检查约束：老行（`NULL` / `daily` / `weekdays`）逐字不动，
--     不需要回填，也不需要改任何查询；
--   · 「下一次时刻」仍由投递方按本地日历从当前 `due_at` 推（见
--     `yq_life::reminders::next_due_after`），库里不存「第几次」，停机一周再开机
--     不会连发补课；
--   · 复用 028 的 `delivering` 抢占栅栏推进同一行，行为与 029 完全一致。
--
-- 约束条件与 `normalize_repeat` 同源：那边只放行 `WEEKLY_RULES` 里的七个字符串，
-- 这里也逐个列出来（PG 的 CHECK 不支持正则之外的「前缀 + 范围」写法，
-- 直接枚举比 `repeat_rule ~ '^weekly:[1-7]$'` 更容易在报错时看懂）。

ALTER TABLE life_reminders DROP CONSTRAINT IF EXISTS life_reminders_repeat_rule_check;

-- 先清掉库里可能存在的、本次不再认可的取值（正常不应该有：029 的约束已经挡住）。
UPDATE life_reminders SET repeat_rule = NULL
 WHERE repeat_rule IS NOT NULL
   AND repeat_rule NOT IN ('daily', 'weekdays',
                           'weekly:1', 'weekly:2', 'weekly:3', 'weekly:4',
                           'weekly:5', 'weekly:6', 'weekly:7');

ALTER TABLE life_reminders ADD CONSTRAINT life_reminders_repeat_rule_check
    CHECK (repeat_rule IS NULL OR repeat_rule IN (
        'daily', 'weekdays',
        'weekly:1', 'weekly:2', 'weekly:3', 'weekly:4',
        'weekly:5', 'weekly:6', 'weekly:7'
    ));

-- 索引不用动：重复提醒推回 `pending` 后与一次性共用 `life_reminders_due_idx`。
