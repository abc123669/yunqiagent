-- 028_life_reminder_claim.sql —— 到点提醒「先抢占、再投递」
--
-- 026 的投递是「先投、后标 delivered」，两个入口同时 flush（REPL 每轮、
-- TUI 30 秒轮询、`yq notices --watch`、心迹 LifeLoop、serve 常驻 tick）
-- 会各自读到同一批 pending，于是同一条提醒被投两次、三次：用户看到重复
-- 通知，库里却只记一次送达（后写者的条件 UPDATE 只影响一行）。
--
-- 这里加一个 `delivering` 中途态：投递之前先用条件 UPDATE 抢占
-- （`WHERE status = 'pending'`，只有一个赢家），抢到的那一方投递，
-- 成功转 `delivered`、失败退回 `pending`。
-- `claimed_at` 用来识别「抢到了却撞上进程崩溃」的残局：
-- 超过 STALE_CLAIM_SECS 仍是 `delivering` 的，下一轮 flush 放回 `pending`，
-- 提醒不会因为一次断电就永远消失。

ALTER TABLE life_reminders ADD COLUMN IF NOT EXISTS claimed_at TIMESTAMPTZ;

-- 026 里 status 的检查约束是随列内联建的，名字由 Postgres 生成。
-- 重建一次，把 `delivering` 纳入合法值（旧值先归一回 pending，避免脏数据卡住重建）。
ALTER TABLE life_reminders DROP CONSTRAINT IF EXISTS life_reminders_status_check;
UPDATE life_reminders SET status = 'pending'
 WHERE status NOT IN ('pending', 'delivered', 'cancelled');
ALTER TABLE life_reminders ADD CONSTRAINT life_reminders_status_check
    CHECK (status IN ('pending', 'delivering', 'delivered', 'cancelled'));

-- 找回残局时只扫「投递中」，部分索引让这条 UPDATE 不碰整表。
CREATE INDEX IF NOT EXISTS life_reminders_stale_claim_idx
    ON life_reminders (claimed_at ASC)
    WHERE status = 'delivering';
