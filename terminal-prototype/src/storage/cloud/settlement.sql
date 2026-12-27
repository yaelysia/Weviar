-- ?2 is the current log stamp for receipts whose writer can resume.
-- A zero-byte estimate is final only once its billing minute is recorded.
SELECT t.bytes, t.uncertain,
       CASE WHEN (?2 IS NULL OR s.log_stamp IS ?2)
                 AND (t.bytes <> 0 OR NOT t.uncertain OR
                      EXISTS(SELECT 1 FROM traffic_minutes WHERE job=?1))
            THEN t.timed ELSE 0 END AS settled
FROM traffic AS t LEFT JOIN traffic_settlements AS s USING(job)
WHERE t.job=?1 LIMIT 1;
