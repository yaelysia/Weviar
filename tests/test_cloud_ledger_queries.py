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

    def test_clock_rollback_within_one_billing_minute_preserves_the_daily_limit(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            now = 1798276632
            row = dict(id='read', phase='complete', created=now + 1.6, cloud_month='2026-12',
                       source={'source': 'remote/a'}, cloud_bytes=7)
            ledger = cloud.Ledger(root)
            ledger.save('a', {**cloud.default_policy(), 'download_day_limit': 7})
            ledger.summary(['a'], [row], root, now)
            with self.assertRaisesRegex(ValueError, '今日下载流量额度已用完'):
                cloud.Ledger(root).prepare([('a', 'download')], [], root, now, ['copy', '--'], {})

    def test_recovered_writer_does_not_double_bill_and_tail_is_settled_once(self):
        import json
        from datetime import datetime, timezone
        with tempfile.TemporaryDirectory() as temp:
            root=Path(temp)
            job=root/'tail'; job.mkdir()
            now=datetime(2026,12,10,12,tzinfo=timezone.utc).timestamp()
            row=dict(id='tail',phase='error',created=now-60,cloud_month='2026-12',lifetime_version=1,
                     failure={'code':'interrupted'},destination={'source':'remote/a'})
            log=job/'transfer.log'
            def sample(count):
                with log.open('a') as out:
                    out.write(json.dumps({'time':'2026-12-10T12:00:00Z','stats':{'bytes':count}})+'\n')
            ledger=cloud.Ledger(root)
            sample(10)
            self.assertEqual(ledger.summary(['a'],[row],root,now)['remotes'][0]['usage']['upload']['bytes'],10)
            sample(35)
            active={**row,'phase':'running','lifecycle':'recovering'}
            current=ledger.summary(['a'],[active],root,now)['remotes'][0]['usage']['upload']
            self.assertEqual(current['bytes'],35)
            self.assertEqual(current['active'],35)
            self.assertEqual(current['uncertain'],1)
            sample(55)
            for _ in range(2):
                finished=ledger.summary(['a'],[row],root,now)['remotes'][0]['usage']['upload']
                self.assertEqual(finished['bytes'],55)
                self.assertEqual(finished['uncertain'],1)
            self.assertEqual(cloud.Ledger(root).summary(['a'],[],root,now)['remotes'][0]['usage']['upload']['bytes'],55)


if __name__ == '__main__':
    unittest.main()
