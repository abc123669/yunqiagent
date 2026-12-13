-- 旧候选没有来源指纹。新候选在重试和跨唤醒改写时仍只发送同一发现一次。
ALTER TABLE life_share_candidates
    ADD COLUMN evidence_key TEXT,
    ADD COLUMN source_title TEXT,
    ADD COLUMN source_fetched_at TIMESTAMPTZ,
    ADD COLUMN follow_id BIGINT REFERENCES life_interests(id) ON DELETE SET NULL;

-- 已有分片被接收或回执不明时也不能重发。已过期、被用户静音等未发送项可重新评估。
CREATE UNIQUE INDEX life_share_evidence_once
    ON life_share_candidates (evidence_key)
    WHERE evidence_key IS NOT NULL AND
        (status <> 'discarded' OR discard_reason IN ('partial_shard', 'delivery_unconfirmed'));

-- 主动分享的投递配额按实际开始尝试的本地日占用，跨日恢复不挪到今天记账。
ALTER TABLE life_notifications ADD COLUMN attempt_day DATE;
CREATE INDEX life_notification_attempt_day ON life_notifications (attempt_day, outcome)
    WHERE attempt_day IS NOT NULL;
