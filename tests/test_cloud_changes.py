"""Read-only, debounced cloud refreshes without replacing merge previews."""
import json
import unittest
from unittest.mock import patch

import bridge
import cloud_changes as cloud
import sync_merge as sync
import sync_tasks as tasks
from tests import test_dashboard as fixtures
import workbench as wb


class CloudChangesCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id
        self.rpc=patch.object(wb,'rpc',side_effect=self.fixture.capture);self.rpc.start()
        self.transfer=patch.object(bridge,'transfer',side_effect=self.fixture.transfer);self.transfer.start()
        self.spawn=patch.object(tasks,'spawn');self.spawn.start()

    def tearDown(self):self.spawn.stop();self.transfer.stop();self.rpc.stop();self.fixture.tearDown()

    def signal(self):
        value=cloud.dirty(self.project);cloud.update(self.project,not_before=0);return value['generation']

    def test_turn_signals_coalesce_without_editing_files_or_starting_claude(self):
        self.signal();generation=self.signal();before=bridge.manifest(self.fixture.workspace)
        cloud.refresh_pending();task=tasks.latest(self.project)
        self.assertTrue(task['automatic']);self.assertEqual(task['kind'],'refresh')
        cloud.refresh_pending();self.assertEqual(tasks.latest(self.project)['id'],task['id'])
        tasks.run(self.project,task['id'])
        self.assertEqual(cloud.status(self.project)['checked_generation'],generation)
        self.assertEqual(bridge.manifest(self.fixture.workspace),before)
        self.assertEqual(wb.read(wb.folder(self.project)/'changes.json'),['src/value.txt'])

    def test_signal_during_capture_is_not_lost_by_refresh_completion(self):
        first=self.signal();cloud.refresh_pending();task=tasks.latest(self.project)
        second=self.signal();tasks.run(self.project,task['id'])
        self.assertEqual(cloud.status(self.project)['generation'],second)
        self.assertEqual(cloud.status(self.project)['checked_generation'],first)
        cloud.refresh_pending();next_task=tasks.latest(self.project);self.assertNotEqual(next_task['id'],task['id'])
        tasks.run(self.project,next_task['id']);self.assertEqual(cloud.status(self.project)['checked_generation'],second)

    def test_background_refresh_never_replaces_saved_merge_preview(self):
        self.fixture.merge_inputs('src/doc.md','base\n','local\n','cloud\n')
        plan=sync.prepare(self.project);plan=sync.resolve(self.project,plan['id'],plan['revision'],'src/doc.md','manual','saved merge\n')
        (self.fixture.cloud/'src/doc.md').write_text('new cloud activity\n')
        self.signal();cloud.refresh_pending();task=tasks.latest(self.project);tasks.run(self.project,task['id'])
        self.assertEqual(sync.current(self.project)['revision'],plan['revision'])
        self.assertEqual(sync.detail(self.project,plan['id'],'src/doc.md')['versions']['result']['text'],'saved merge\n')
        self.assertNotEqual(cloud.status(self.project)['version'],plan['cloud_version'])

    def test_disabled_refresh_and_failure_backoff_preserve_last_results(self):
        config=wb.config(self.project);config['auto_refresh_cloud']=False;wb.save_config(self.project,config)
        self.signal();cloud.refresh_pending();self.assertIsNone(tasks.latest(self.project))
        config['auto_refresh_cloud']=True;wb.save_config(self.project,config)
        previous=wb.read(wb.folder(self.project)/'changes.json',[])
        cloud.refresh_pending();task=tasks.latest(self.project)
        with patch.object(bridge,'transfer',side_effect=RuntimeError('network unavailable')):tasks.run(self.project,task['id'])
        self.assertEqual(wb.read(wb.folder(self.project)/'changes.json',[]),previous)
        self.assertIn('network unavailable',cloud.status(self.project)['error'])
        cloud.refresh_pending();self.assertEqual(tasks.latest(self.project)['id'],task['id'])

    def test_stream_replay_does_not_schedule_duplicate_turn_notifications(self):
        (wb.folder(self.project)/'stream.jsonl').write_text(json.dumps({'type':'result','session_id':'fixture-session','usage':{},'is_error':False})+'\n')
        wb.parse_stream(self.project);generation=cloud.status(self.project)['generation']
        wb.parse_stream(self.project);self.assertEqual(cloud.status(self.project)['generation'],generation)


if __name__=='__main__':unittest.main()
