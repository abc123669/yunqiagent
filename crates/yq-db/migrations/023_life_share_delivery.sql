-- 023_life_share_delivery.sql —— LIFE-01：把分享占坑和对外确认分开。
--
-- 009 的 life_notifications 在插入时就写 sent_at，代码又把「有这一行」当成已经送达。
-- 多实例可以各插一行然后各发一次；进程停在占坑和平台确认之间时，下一轮会把
-- 没送出去的候选标成 sent。分片只送出前半段时，删掉占坑再整段重试会把前半段再发一遍。
-- channel='log' 也会走同一条 sent 记账。
--
-- 本迁移只加列和约束，不改 009，也不改写候选的 status：
--   outcome      claimed / attempting / delivered / failed / partial / logged
--   owner_boot   占坑进程。0 表示这条行是升级前留下的，不是某个仍在运行的新进程。
--   claimed_at   最近一次占坑时刻。升级前的行用原来的 sent_at，避免看起来像刚占的。
--   confirmed_at 只有 outcome=delivered 才填。日志意图保持 NULL。
--   detail       失败或分片中断的短说明。
--
-- 升级前已有的行按当时能证明的事实回填，不把缺确认的行猜成 delivered：
--   channel=log              → logged（只是意图，即使候选已经被旧代码标成 sent）
--   候选已经是 sent 且不是 log → delivered
--   其余有占坑但候选还没 sent → attempting（不确定窗口，失败关闭，不自动重发）
--
-- 同一候选只留 id 最小的那一行，再加唯一索引。这是并发占坑的栅栏。
-- 不要同时跑还不会写 outcome 的旧二进制：旧进程仍会把「有行」当成 sent。

ALTER TABLE life_notifications
    ADD COLUMN IF NOT EXISTS outcome TEXT NOT NULL DEFAULT 'claimed',
    ADD COLUMN IF NOT EXISTS owner_boot BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS claimed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    ADD COLUMN IF NOT EXISTS confirmed_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS detail TEXT;

UPDATE life_notifications
SET claimed_at = sent_at;

UPDATE life_notifications AS n
SET outcome = CASE
    WHEN n.channel = 'log' THEN 'logged'
    WHEN c.status = 'sent' THEN 'delivered'
    ELSE 'attempting'
END
FROM life_share_candidates AS c
WHERE c.id = n.candidate_id;

UPDATE life_notifications AS n
SET outcome = CASE
    WHEN n.channel = 'log' THEN 'logged'
    ELSE 'attempting'
END
WHERE n.candidate_id IS NULL
   OR NOT EXISTS (
       SELECT 1
       FROM life_share_candidates AS c
       WHERE c.id = n.candidate_id
   );

UPDATE life_notifications
SET confirmed_at = sent_at
WHERE outcome = 'delivered'
  AND confirmed_at IS NULL;

DELETE FROM life_notifications AS a
USING life_notifications AS b
WHERE a.candidate_id IS NOT NULL
  AND a.candidate_id = b.candidate_id
  AND a.id > b.id;

ALTER TABLE life_notifications
    DROP CONSTRAINT IF EXISTS life_notifications_outcome_check;

ALTER TABLE life_notifications
    ADD CONSTRAINT life_notifications_outcome_check
    CHECK (outcome IN ('claimed', 'attempting', 'delivered', 'failed', 'partial', 'logged'));

CREATE UNIQUE INDEX IF NOT EXISTS life_notifications_candidate_uidx
    ON life_notifications (candidate_id);
