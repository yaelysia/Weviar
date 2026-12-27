-- Use disjoint ranges. Row -1 holds the part of the billing month before
-- the displayed week. Rows 0..6 are days, even if they cross a month boundary.
-- ?1 remote, ?2 month start, ?3 week start, ?4 last minute (inclusive).
SELECT -1 AS day,
       COALESCE(SUM(CASE direction WHEN 'upload' THEN bytes END), 0),
       COALESCE(SUM(CASE direction WHEN 'download' THEN bytes END), 0)
FROM traffic_minutes WHERE remote=?1 AND minute>=?2 AND minute<?3
UNION ALL
SELECT (minute-?3)/1440,
       COALESCE(SUM(CASE direction WHEN 'upload' THEN bytes END), 0),
       COALESCE(SUM(CASE direction WHEN 'download' THEN bytes END), 0)
FROM traffic_minutes WHERE remote=?1 AND minute BETWEEN ?3 AND ?4
GROUP BY 1;
