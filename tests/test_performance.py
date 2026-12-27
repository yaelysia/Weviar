"""Offline regressions for shared views, streaming deltas and isolated data reuse."""
from contextlib import ExitStack
import json
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import bridge
import fixed_data
import live_updates as live
from tests import test_dashboard as fixtures
import workbench as wb


def overlay_available():
    if not shutil.which('unshare') or not shutil.which('mount'):
        return False
    # Probe the actual mount operation; user namespaces alone are insufficient.
    with tempfile.TemporaryDirectory(prefix='workbench-overlay-') as directory:
        for name in ('lower', 'upper', 'work', 'merged'):
            (Path(directory)/name).mkdir()
        try:
            result = subprocess.run(['unshare', '-Urm', '--', 'sh', '-c',
                'mount -t overlay overlay -o "lowerdir=$1/lower,upperdir=$1/upper,workdir=$1/work" "$1/merged"',
                'sh', directory], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=10)
        except (OSError, subprocess.SubprocessError):return False
        return result.returncode == 0


def overlay_checks(directory):
    root = Path(directory)
    source = root/'source'; source.mkdir()
    (source/'data').write_text('source content')
    cache = root/'cache'
    with fixed_data.mounted(source, root/'one', cache) as one:
        with patch.object(bridge, 'fingerprint', wraps=bridge.fingerprint) as fingerprint:
            assert fixed_data.changes(one) == {}
            assert fingerprint.call_count == 0
        with fixed_data.mounted(source, root/'two', cache) as two:
            assert one['lower'] == two['lower']
            assert (root/'one/data').resolve().relative_to(root).as_posix() == 'one/data'
            (root/'one/data').write_text('isolated write')
            assert fixed_data.changes(one)
            assert (root/'two/data').read_text() == 'source content'
            assert not fixed_data.changes(two)
            (root/'one/data').write_text('source content')
            assert not fixed_data.changes(one), 'Identical content is still an unchanged input'
            (root/'one/data').unlink()
            assert fixed_data.changes(one) == {'data': 'deleted'}
            (root/'two/added').write_text('new')
            assert 'added' in fixed_data.changes(two)
        assert (source/'data').read_text() == 'source content'
    (source/'data').write_text('updated input')
    with fixed_data.mounted(source, root/'three', cache) as three:
        assert three['lower'] != one['lower']
        assert (root/'three/data').read_text() == 'updated input'
        assert not fixed_data.changes(three)
    assert not list(root.glob('.data-view-*')), 'Views clean up their private upper/work directories'


def overlay_job_checks():
    with ExitStack() as stack:
        fixture = fixtures.Workbench().open(stack)
        source=fixture.fixed_data_fixture()/'Config/input.json'
        for script,passed in [
            ("from pathlib import Path;p=Path('fixed-data/Config/input.json');assert p.resolve().is_relative_to(Path.cwd());assert p.read_text()=='{\"value\":42}\\n';print('OVERLAY_JOB_OK')",True),
            ("from pathlib import Path;Path('fixed-data/Config/input.json').write_text('changed')",False)]:
            job=fixture.legacy_job({'argv':['{python}','-c',script]})
            with fixture.local_transfers():
                wb.validate_job(fixture.project_id,job['id'],data_overlay=True)
            result=wb.read(wb.job_path(fixture.project_id,job['id'])/'status.json')
            assert result['status']==('completed' if passed else 'failed'),result
            if not passed:assert 'Source changed during validation' in result['error']
            assert source.read_text()=='{"value":42}\n'


class DataPerformanceCheck(unittest.TestCase):
    def test_real_overlay_isolation_cache_invalidation_and_cleanup(self):
        if not overlay_available():self.skipTest('OverlayFS is unavailable on this host')
        with tempfile.TemporaryDirectory(prefix='workbench-overlay-check-') as directory:
            result = subprocess.run(['unshare','-Urm','--',sys.executable,'-B','-c',
                'from tests.test_performance import overlay_checks,overlay_job_checks;import sys;overlay_checks(sys.argv[1]);overlay_job_checks()',directory],
                capture_output=True,text=True,timeout=20)
            self.assertEqual(result.returncode,0,result.stdout+result.stderr)
            # A separate mount namespace never leaves live mounts on the host.
            self.assertNotIn(directory,Path('/proc/self/mountinfo').read_text())


class ViewPerformanceCheck(fixtures.ProjectCase):
    def test_shared_refresh_and_per_connection_snapshot(self):
        one,two=live.ProjectView(self.project),live.ProjectView(self.project)
        self.assertIs(one.source,two.source)
        with patch.object(one.source,'_read',wraps=one.source._read) as read:
            self.assertEqual(one.refresh()[0],'snapshot')
            self.assertEqual(two.refresh()[0],'snapshot')
            self.assertEqual(read.call_count,1)
        wb.update_state(self.project,partial_text='中文🙂')
        one.refresh();two.refresh()
        wb.update_state(self.project,partial_text='中文🙂增量')
        frame=one.refresh()[1]
        self.assertEqual(frame['partial_append'],{'offset':4,'text':'增量'})
        self.assertNotIn('partial_text',frame.get('state_update',{}).get('set',{}))
        self.assertEqual(two.refresh()[1]['partial_append'],frame['partial_append'])
        fresh=live.ProjectView(self.project).refresh()
        self.assertEqual(fresh[1]['state']['partial_text'],'中文🙂增量')
        wb.update_state(self.project,partial_text='重写')
        self.assertEqual(one.refresh()[1]['state_update']['set']['partial_text'],'重写')
        wb.update_state(self.project,partial_text='')
        self.assertEqual(one.refresh()[1]['state_update']['set']['partial_text'],'')

    def test_failed_refresh_retries_state_and_messages_before_advancing_the_shared_view(self):
        view = live.ProjectView(self.project)
        view.refresh()
        wb.update_state(self.project, partial_text='继续')
        message = wb.append(self.project, 'assistant', '新消息')
        bridge.save(wb.folder(self.project) / 'activity-stamp.json', {'revision': 2})
        with patch('activity.snapshot', side_effect=OSError('read interrupted')):
            with self.assertRaisesRegex(OSError, 'interrupted'):
                view.refresh()
        kind, update = view.refresh()
        self.assertEqual(kind, 'update')
        self.assertEqual(update['state_update']['set']['partial_text'], '继续')
        self.assertEqual(update['messages'][-1], message)
        self.assertEqual(view.refresh(), (None, None))

    def test_message_delta_handles_rolling_window_receipts_rewrites_and_old_clients(self):
        path = wb.folder(self.project) / 'messages.jsonl'
        initial = [{'id': str(i), 'kind': 'assistant', 'text': '回答🙂'} for i in range(200)]
        path.write_text(''.join(json.dumps(row) + '\n' for row in initial), encoding='utf-8')
        view = live.ProjectView(self.project, message_deltas=True)
        old_client = live.ProjectView(self.project)
        self.assertEqual(view.refresh()[1]['messages'], initial)
        old_client.refresh()
        appended = wb.append(self.project, 'assistant', '下一条🙂')
        update = view.refresh()[1]
        self.assertNotIn('messages', update)
        self.assertEqual(update['messages_append'], {'length': 200, 'drop': 1, 'after': '199', 'rows': [appended]})
        full = initial[1:] + [appended]
        self.assertEqual(old_client.refresh()[1]['messages'], full)
        self.assertEqual(live.ProjectView(self.project, message_deltas=True).refresh()[1]['messages'], full)

        full.append({'id': 'later', 'kind': 'assistant', 'text': '收到'})
        # Amend a row that will remain visible as the window advances.
        full[5] = {**full[5], 'cli_confirmed': True}
        path.write_text(''.join(json.dumps(row) + '\n' for row in full), encoding='utf-8')
        live.notify(self.project)
        self.assertEqual(view.refresh()[1]['messages'], full[-200:])
        path.write_text(json.dumps({'id':'new-log', 'kind':'event', 'text':'重新开始'})+'\n', encoding='utf-8')
        live.notify(self.project)
        self.assertEqual(view.refresh()[1]['messages'][0]['id'], 'new-log')

    def test_settings_cache_is_defensive_and_tracks_atomic_file_updates(self):
        original=wb.config(self.project)
        wb.config(self.project)['model']='mutated-copy'
        self.assertEqual(wb.config(self.project)['model'],original['model'])
        updated={**original,'name':'外部更新'}
        bridge.save(wb.folder(self.project)/'config.json',updated)
        self.assertEqual(wb.config(self.project)['name'],'外部更新')
        with wb.read_scope(),patch.object(Path,'stat',autospec=True,side_effect=Path.stat) as stat:
            wb.config(self.project);count=stat.call_count
            wb.config(self.project)
            self.assertEqual(stat.call_count,count,'A refresh shares repeated path metadata lookups')


if __name__=='__main__':unittest.main()
