-- review 既是远端调用前的持久化标记，也是回执不明时的人工核对队列。
ALTER TABLE life_reminders DROP CONSTRAINT life_reminders_status_check;
ALTER TABLE life_reminders ADD CONSTRAINT life_reminders_status_check
 CHECK (status IN ('pending','delivering','delivered','cancelled','review'));
-- 旧版无法证明已抢占的远端消息还没有发出。
UPDATE life_reminders SET status='review'
 WHERE status='delivering' AND channel IN ('qq','both');
