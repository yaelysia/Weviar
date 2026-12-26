import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import usage_ledger as ledger


class UsageLedgerCheck(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory();self.root=Path(self.temp.name)
        self.logs=self.root/'projects';self.logs.mkdir();self.path=self.logs/'session.jsonl'
        self.db=self.root/'cache'/'counts.sqlite';self.now=ledger.timestamp('2026-11-11T03:00:00Z')
        self.quota={'usage':{'seven_day':{'utilization':84,'resets_at':'2026-11-11T09:00:00Z'}}}

    def tearDown(self):self.temp.cleanup()

    def row(self,id='msg1',stamp='2026-11-11T02:00:00Z',**usage):
        return {'type':'assistant','timestamp':stamp,'message':{'id':id,'model':'fixture-model','usage':usage},'uuid':'block-'+id}

    def write(self,*rows):self.path.write_text(''.join(json.dumps(row)+'\n' for row in rows))
    def scan(self):return ledger.scan(self.logs,self.db,self.quota,self.now)
    def period(self,value,key='cycle'):return next(row for row in value['periods'] if row['id']==key)

    def test_duplicate_content_blocks_and_forks_count_once_with_latest_usage(self):
        first=self.row(input_tokens=2,cache_creation_input_tokens=3,cache_read_input_tokens=100,output_tokens=4)
        last=self.row(input_tokens=2,cache_creation_input_tokens=3,cache_read_input_tokens=100,output_tokens=8,
            output_tokens_details={'thinking_tokens':5},cache_creation={'ephemeral_1h_input_tokens':3})
        self.write(first,last);(self.logs/'fork.jsonl').write_text(json.dumps(last)+'\n')
        value=self.scan();period=self.period(value)
        self.assertEqual(period['messages'],1);self.assertEqual(period['total_tokens'],113)
        self.assertEqual(period['output_tokens'],8)
        second=self.scan();self.assertEqual(second['bytes_read'],0);self.assertEqual(self.period(second),period)
        self.assertNotIn('msg1',json.dumps(value));self.assertEqual(self.db.stat().st_mode&0o777,0o600)

    def test_bad_identifier_does_not_hide_adjacent_rows_or_break_resume(self):
        malformed=self.row('bad',input_tokens=99)
        malformed['message']['id']=['bad']
        self.write(self.row('before',input_tokens=1),malformed,self.row('after',input_tokens=2))
        report=self.scan()
        self.assertEqual(report['invalid_lines'],1)
        self.assertEqual(self.period(report)['total_tokens'],3)
        self.assertEqual(self.scan()['bytes_read'],0)

    def test_switching_config_isolates_ledger_and_metadata(self):
        import cli_updates, model_catalog, subscription, workbench
        paths=set()
        with patch.object(workbench, 'NODE_STATE', True):
            for index in (1,2,1):
                config=self.root/str(index)
                logs=config/'projects'
                logs.mkdir(parents=True,exist_ok=True)
                (logs/'s.jsonl').write_text(json.dumps(self.row(str(index),input_tokens=index))+'\n')
                (config/'settings.json').write_text(json.dumps(dict(model=str(index),autoUpdatesChannel='stable')))
                with patch.dict('os.environ', CLAUDE_CONFIG_DIR=str(config)):
                    self.assertTrue(model_catalog.settings_changed(0))
                    self.assertEqual(cli_updates.model_settings()['model'],str(index))
                    self.assertEqual(cli_updates.channel_for(self.root),'stable')
                    paths.add(subscription.cache_path(self.root))
                    self.assertEqual(self.period(ledger.scan(logs,self.db,self.quota,self.now))['total_tokens'],index)
        self.assertEqual(len(paths),2)

    def test_partial_append_is_retried_and_file_replacement_detected(self):
        raw=json.dumps(self.row(input_tokens=1,output_tokens=5));self.path.write_text(raw[:40])
        self.assertEqual(self.period(self.scan())['total_tokens'],0)
        with self.path.open('a') as out:out.write(raw[40:]+'\n')
        self.assertEqual(self.period(self.scan())['total_tokens'],6)
        # Same inode, truncated and regrown past the previous byte offset.
        replacement=self.row('msg2',input_tokens=100,output_tokens=300)
        replacement['ignored_padding']='x'*500
        self.write(replacement)
        self.assertEqual(self.period(self.scan())['total_tokens'],406)

    def test_periods_use_shanghai_boundaries_and_subscription_cycle(self):
        self.write(self.row('sun','2026-11-08T16:01:00Z',input_tokens=10),
            self.row('mon','2026-11-08T15:59:00Z',input_tokens=20),
            self.row('earlier','2026-11-04T08:59:59Z',input_tokens=40),
            self.row('today','2026-11-10T16:00:00Z',input_tokens=5))
        value=self.scan()
        self.assertEqual(self.period(value)['total_tokens'],35)
        self.assertEqual(self.period(value,'week')['total_tokens'],15)
        self.assertEqual(self.period(value,'today')['total_tokens'],5)
        self.assertFalse(self.period(value)['partial_coverage'])

    def test_invalid_rows_and_external_symlinks_are_not_collected(self):
        self.write(self.row(input_tokens=1),self.row('invalid',input_tokens='bad'),{'type':'user','message':{'usage':{'input_tokens':100}}})
        outside=self.root/'outside.jsonl';outside.write_text(json.dumps(self.row('outside',input_tokens=500))+'\n')
        (self.logs/'link.jsonl').symlink_to(outside)
        value=self.scan();self.assertEqual(value['files'],1);self.assertEqual(value['invalid_lines'],1)
        self.assertEqual(self.period(value)['total_tokens'],1);self.assertTrue(self.period(value)['partial_coverage'])

    def test_overlapping_periods_count_midnight_once_and_preserve_model_totals(self):
        self.now = ledger.timestamp('2026-11-08T16:00:00Z')  # Monday midnight in Shanghai
        self.quota['usage']['seven_day']['resets_at'] = '2026-11-15T16:00:00Z'
        other = self.row('second', '2026-11-08T16:00:00Z', output_tokens=7)
        other['message']['model'] = 'another'
        self.write(self.row('oldest','2026-11-01T16:00:00Z',input_tokens=11),
                   self.row('sunday','2026-11-08T15:59:59.999999Z',input_tokens=3),
                   self.row('monday','2026-11-08T16:00:00Z',input_tokens=5), other,
                   self.row('future','2026-11-08T16:00:00.000001Z',input_tokens=100))
        value = self.scan()
        for key in ('cycle','week','today'):
            period = self.period(value, key)
            self.assertEqual((period['messages'], period['total_tokens']), (2,12))
            self.assertEqual([(m['model'],m['total_tokens']) for m in period['models']],
                             [('another',7), ('fixture-model',5)])
        week = self.period(value, 'seven_days')
        self.assertEqual([(d['day'],d['total_tokens']) for d in week['days']],
                         [('2026-11-02',11), ('2026-11-08',3), ('2026-11-09',12)])

    def test_sum_larger_than_sqlite_integer_keeps_exact_counts(self):
        self.write(self.row('one', input_tokens=2**62), self.row('two', input_tokens=2**62+1))
        period = self.period(self.scan())
        self.assertEqual((period['messages'], period['total_tokens']), (2, 2**63+1))

    def test_refresh_is_async_and_keeps_last_report_on_transport_failure(self):
        import threading
        from tests import test_dashboard as fixtures
        import workbench as wb
        fixture=fixtures.WorkbenchCheck();fixture.setUp();ready=threading.Event();release=threading.Event()
        def fail(args,cwd=None,data=None,stdout=None,timeout=None,env=None):
            self.assertIn('source',json.loads(data));ready.set();release.wait(3);raise RuntimeError('SSH unavailable')
        old={'checked_at':'fixture','periods':[]}
        try:
            wb.bridge.save(wb.STATE/'usage-ledger.json',{'report':old})
            with patch('subscription.query',return_value=self.quota),patch('bridge.command',side_effect=fail):
                ledger.refresh();self.assertTrue(ready.wait(2));self.assertTrue(ledger.cached()['refreshing'])
                ledger.refresh();release.set()
                for _ in range(100):
                    if not ledger.RUNNING:break
                    threading.Event().wait(.01)
            self.assertFalse(ledger.cached()['refreshing']);self.assertEqual(ledger.cached()['report'],old)
            self.assertIn('SSH unavailable',ledger.cached()['error'])
        finally:release.set();fixture.tearDown()

    def test_interrupted_scan_does_not_leave_refresh_button_disabled(self):
        from tests import test_dashboard as fixtures
        import workbench as wb
        fixture=fixtures.WorkbenchCheck();fixture.setUp()
        try:
            wb.bridge.save(wb.STATE/'usage-ledger.json',{'refreshing':True,'pid':99999999,'process_stamp':'lost','report':{'old':True}})
            value=ledger.cached();self.assertFalse(value['refreshing']);self.assertEqual(value['report'],{'old':True})
        finally:fixture.tearDown()


if __name__=='__main__':unittest.main()
