-- Count each job once, using only samples in the requested minute window.
SELECT (
    SELECT COALESCE(SUM(t.uncertain), 0)
    FROM (SELECT DISTINCT job FROM traffic_minutes
          WHERE remote=?1 AND direction=?2 AND minute BETWEEN ?3 AND ?4) AS b
    CROSS JOIN traffic AS t
    WHERE t.job=b.job AND t.remote=?1 AND t.direction=?2 AND t.timed=1
) + (
    -- Older empty receipts without any samples use the original month index.
    SELECT COALESCE(SUM(t.uncertain), 0) FROM traffic AS t
    WHERE t.month=?5 AND t.remote=?1 AND t.direction=?2 AND t.timed=1 AND t.bytes=0
    AND NOT EXISTS(SELECT 1 FROM traffic_minutes AS b
                   WHERE b.job=t.job AND b.remote=t.remote AND b.direction=t.direction)
);
