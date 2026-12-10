"""Indexed uncertainty counts retain the old persisted-receipt semantics."""
from contextlib import closing
from pathlib import Path
import tempfile
import unittest

import wevia_cloud as cloud


class LedgerQueryTest(unittest.TestCase):
    def test_window_queries_preserve_shared_jobs_and_empty_legacy_cases(self):
        with tempfile.TemporaryDirectory() as temp, closing(cloud.Ledger(Path(temp)).open()) as db:
            for remote in ('a', 'b'):
                for direction in ('upload', 'download'):
                    for n in range(64):
                        db.execute('INSERT INTO traffic VALUES(?,?,?,?,?,?,?)',
                                   (str(n), remote, direction, '2026-12' if n & 8 else '2026-11',
                                    7 if n & 4 else 0, (n >> 1) & 1, n & 1))
                        db.executemany('INSERT INTO traffic_minutes VALUES(?,?,?,?,?)',
                                       [(str(n), remote, direction, minute, 3)
                                        for minute in ((), (9,), (10, 11), (8, 10, 20))[n // 16]])
            for remote in ('a', 'b', 'absent'):
                for direction in ('upload', 'download'):
                    for first, last in ((0,8), (9,9), (9,11), (10,10), (10,20), (21,30), (20,10)):
                        for month in ('2026-11', '2026-12'):
                            previous = db.execute('''SELECT COALESCE(SUM(t.uncertain),0) FROM traffic t
                                WHERE t.remote=? AND t.direction=? AND t.timed=1 AND (
                                  EXISTS(SELECT 1 FROM traffic_minutes b WHERE b.job=t.job AND b.remote=t.remote
                                    AND b.direction=t.direction AND b.minute BETWEEN ? AND ?)
                                  OR(t.bytes=0 AND t.month=? AND NOT EXISTS(SELECT 1 FROM traffic_minutes b
                                    WHERE b.job=t.job AND b.remote=t.remote AND b.direction=t.direction)))''',
                                (remote,direction,first,last,month)).fetchone()[0]
                            with self.subTest(remote=remote,direction=direction,first=first,last=last,month=month):
                                self.assertEqual(cloud.timed_uncertain(db,remote,direction,first,last,month), previous)


if __name__ == '__main__':
    unittest.main()
