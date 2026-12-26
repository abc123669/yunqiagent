-- 030_life_reminder_claim_and_repeat.sql —— 到点提醒先抢占再投递 + 重复提醒（每天 / 工作日 / 每周几）
--
-- 说明（v3.1 双线合并）：
--   3.0.0 生产线已占用迁移编号 028（028_partner_evolution.sql）与 029（029_compaction_checkpoints.sql），
--   且已部署数据库在 _sqlx_migrations 中记录了 028/029 的校验和不可变更。
--   因此将上游 main 的三条 life_reminders 增量迁移（原 028_life_reminder_claim.sql、
--   029_life_reminder_repeat.sql、030_life_reminder_weekly.sql）按幂等纯加法顺序合并为 030：
--   1. 加 `claimed_at` 与 `delivering` 中途态及部分索引（并发先抢占、崩溃残局可回收）；
--   2. 加 `repeat_rule` 列并一次性建立含 `daily` / `weekdays` / `weekly:1`..`weekly:7` 的检查约束。
--   对全新库与 3.0.0 升级库最终表结构与约束完全一致，且可幂等重放。

-- ── 1. 先抢占、再投递（原上游 028_life_reminder_claim.sql） ──────
ALTER TABLE life_reminders ADD COLUMN IF NOT EXISTS claimed_at TIMESTAMPTZ;

ALTER TABLE life_reminders DROP CONSTRAINT IF EXISTS life_reminders_status_check;
UPDATE life_reminders SET status = 'pending'
 WHERE status NOT IN ('pending', 'delivering', 'delivered', 'cancelled');
ALTER TABLE life_reminders ADD CONSTRAINT life_reminders_status_check
    CHECK (status IN ('pending', 'delivering', 'delivered', 'cancelled'));

CREATE INDEX IF NOT EXISTS life_reminders_stale_claim_idx
    ON life_reminders (claimed_at ASC)
    WHERE status = 'delivering';

-- ── 2. 重复提醒：每天 / 工作日 / 每周几（原上游 029 + 030） ──────
ALTER TABLE life_reminders ADD COLUMN IF NOT EXISTS repeat_rule TEXT;

ALTER TABLE life_reminders DROP CONSTRAINT IF EXISTS life_reminders_repeat_rule_check;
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
