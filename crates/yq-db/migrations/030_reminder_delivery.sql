-- A reminder is complete only when every requested destination has a receipt.
-- NULL means no attempt recorded. Do not invent per-channel receipts for rows
-- delivered by an older binary: its QQ fallback could have been a local write.
ALTER TABLE life_reminders
    ADD COLUMN local_state TEXT CHECK (local_state IN ('attempting', 'delivered', 'failed', 'unconfirmed')),
    ADD COLUMN local_attempt UUID,
    ADD COLUMN local_attempted_at TIMESTAMPTZ,
    ADD COLUMN qq_state TEXT CHECK (qq_state IN ('attempting', 'delivered', 'failed', 'unconfirmed')),
    ADD COLUMN qq_attempt UUID,
    ADD COLUMN qq_attempted_at TIMESTAMPTZ,
    ADD CONSTRAINT life_reminders_local_receipt CHECK (
        (local_state IS NULL OR channel IN ('local', 'both'))
        AND (local_state IS NULL) = (local_attempted_at IS NULL)
        AND (local_state IS NOT DISTINCT FROM 'attempting') = (local_attempt IS NOT NULL)
    ),
    ADD CONSTRAINT life_reminders_qq_receipt CHECK (
        (qq_state IS NULL OR channel IN ('qq', 'both'))
        AND (qq_state IS NULL) = (qq_attempted_at IS NULL)
        AND (qq_state IS NOT DISTINCT FROM 'attempting') = (qq_attempt IS NOT NULL)
    );

-- Only due work competes for the per-tick limit. Receipts and uncertain
-- dispatches must not starve reminders that can actually be delivered.
CREATE INDEX life_reminders_local_due_idx ON life_reminders (due_at, id)
    WHERE status = 'pending' AND channel IN ('local', 'both')
      AND (local_state IS NULL OR local_state = 'failed');
CREATE INDEX life_reminders_qq_due_idx ON life_reminders (due_at, id)
    WHERE status = 'pending' AND channel IN ('qq', 'both')
      AND (qq_state IS NULL OR qq_state = 'failed');

-- Proactive shares use the same receipt-aware adapters. An indeterminate
-- request is neither a confirmed rejection nor a partially acknowledged batch.
ALTER TABLE life_notifications DROP CONSTRAINT life_notifications_outcome_check;
ALTER TABLE life_notifications ADD CONSTRAINT life_notifications_outcome_check
    CHECK (outcome IN ('claimed', 'attempting', 'delivered', 'failed', 'partial', 'logged', 'unconfirmed'));
