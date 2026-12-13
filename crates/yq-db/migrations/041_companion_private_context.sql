-- Muting a topic also covers its verified alternate names. Reuse the same
-- rule for legacy snippets, the diary, welcome hints and resumed chat.
CREATE VIEW companion_quiet_topics AS
SELECT topic FROM companion_muted
UNION
SELECT h.topic FROM companion_heads h
CROSS JOIN LATERAL (
    SELECT target FROM companion_sources WHERE turn_no=h.turn_no LIMIT 1
) a JOIN companion_muted m ON m.topic=a.target
WHERE h.lane='alias';

CREATE OR REPLACE VIEW companion_moments AS
SELECT s.* FROM companion_sources s
WHERE s.lane='episode'
  AND NOT EXISTS(SELECT FROM companion_veiled v WHERE v.turn_no=s.turn_no)
  AND NOT EXISTS(SELECT FROM companion_quiet_topics m WHERE strpos(lower(s.quote),m.topic)>0);
