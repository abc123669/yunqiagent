-- People can describe the same place, habit or interest years apart. Local
-- reflection proposes one possible link. Only the owner may confirm it.
-- No shadow quotes, embeddings, inferred diagnoses or hidden narratives.
CREATE TABLE companion_unfold (
    turn_no BIGINT PRIMARY KEY REFERENCES companion_events(turn_no) ON DELETE CASCADE
);
CREATE TABLE companion_veiled (
    turn_no BIGINT PRIMARY KEY REFERENCES companion_events(turn_no) ON DELETE CASCADE,
    hidden_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE companion_bridges (
    id BIGSERIAL PRIMARY KEY,
    earlier BIGINT NOT NULL REFERENCES companion_events(turn_no) ON DELETE CASCADE,
    later BIGINT NOT NULL UNIQUE REFERENCES companion_events(turn_no) ON DELETE CASCADE,
    CHECK (earlier < later),
    state TEXT NOT NULL DEFAULT 'proposed' CHECK (state IN ('proposed','kept','dismissed')),
    proposed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_at TIMESTAMPTZ
);
CREATE INDEX companion_bridge_earlier ON companion_bridges(earlier) WHERE state='kept';
CREATE INDEX companion_bridge_proposals ON companion_bridges(id DESC) WHERE state='proposed';
CREATE INDEX companion_episode_date ON companion_events(noticed_at DESC,turn_no DESC) WHERE lane='episode';

CREATE FUNCTION companion_new_episode() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO companion_unfold VALUES(NEW.turn_no);
    RETURN NEW;
END $$;
CREATE TRIGGER companion_queue_episode AFTER INSERT ON companion_events
    FOR EACH ROW WHEN (NEW.lane='episode') EXECUTE FUNCTION companion_new_episode();
INSERT INTO companion_unfold SELECT turn_no FROM companion_events WHERE lane='episode'
    ORDER BY turn_no DESC LIMIT 64;

CREATE VIEW companion_moments AS
SELECT s.* FROM companion_sources s
WHERE s.lane='episode'
  AND NOT EXISTS(SELECT FROM companion_veiled v WHERE v.turn_no=s.turn_no)
  AND NOT EXISTS(SELECT FROM companion_muted m WHERE strpos(lower(s.quote),m.topic)>0);

CREATE VIEW companion_threads AS
SELECT b.id,b.state,b.proposed_at,b.decided_at,
       a.turn_no AS earlier,a.noticed_at AS earlier_at,a.quote AS earlier_quote,
       z.turn_no AS later,z.noticed_at AS later_at,z.quote AS later_quote
FROM companion_bridges b
CROSS JOIN LATERAL (SELECT * FROM companion_moments WHERE turn_no=b.earlier LIMIT 1) a
CROSS JOIN LATERAL (SELECT * FROM companion_moments WHERE turn_no=b.later LIMIT 1) z
WHERE b.state<>'dismissed';
