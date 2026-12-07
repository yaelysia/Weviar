"""Publication protocol tests with real trees, merge-file and kernel locks."""
from pathlib import Path
import io
import json
import shutil
import subprocess
import threading
import unittest
from unittest.mock import Mock,patch

import bridge
import git_history
import project_sync as ps
import sync_runtime as remote
import remote_session
from tests import test_dashboard as fixtures
import workbench as wb


class AutomaticSyncCheck(unittest.TestCase):
    def setUp(self):
        fixtures.WorkbenchCheck.setUp(self)
        c=wb.config(self.project_id);c['automatic_sync']=True;wb.save_config(self.project_id,c)
        self.control=self.base/'control';self.control.mkdir()
        self.cache=self.base/'remote-cache'
        self.location_patch=patch.object(remote,'locations',return_value=(self.control,self.cache));self.location_patch.start()
        # The protocol uses project/root; maintain the fixture's real cloud tree.
        self.remote_root=self.base/'remote';self.remote_root.mkdir();shutil.move(str(self.cloud),self.remote_root/'project');self.cloud=self.remote_root/'project'
        self.transport=self.base/'transport'
        for name in ('incoming','outgoing'):(self.transport/name).mkdir(parents=True)
        self.coordinator=ps.Coordinator(self.project_id)
        self.coordinator.call=lambda op,**args:remote.dispatch(self.remote_root,{'op':'project_sync_'+op,**args})
        self.sessions_patch=patch.object(ps.mutagen_backend,'sessions',return_value=(self.transport,['up','down']));self.sessions_patch.start()
        def flush(name,revision=None):
            source,dest=(self.transport/'outgoing',self.cache/'incoming') if name=='up' else (self.cache/'outgoing',self.transport/'incoming')
            # Mutagen one-way replica mirrors deletions and file/directory transitions.
            shutil.rmtree(dest)
            shutil.copytree(source,dest)
        self.flush_patch=patch.object(ps.mutagen_backend,'flush',side_effect=flush);self.flush_patch.start()

    def tearDown(self):
        for _,handle in list(remote.LEASES.values()):handle.close()
        remote.LEASES.clear()
        self.flush_patch.stop();self.sessions_patch.stop();self.location_patch.stop()
        fixtures.WorkbenchCheck.tearDown(self)

    def test_sync_before_only_releases_messages_present_at_scan_start(self):
        self.coordinator.cycle()
        original = self.coordinator.call
        def send_during_apply(op, **values):
            if op == 'apply' and not (self.workspace/'src/late.py').exists():
                (self.workspace/'src/late.py').write_text('late input')
                with patch.object(wb, 'ensure_watch'), patch.object(ps, 'wake'):
                    self.message = wb.send(self.project_id, 'read late.py', sync_before=True)
            return original(op, **values)
        self.coordinator.call = send_during_apply
        (self.workspace/'src/value.txt').write_text('start publication')
        self.coordinator.cycle()
        path = wb.folder(self.project_id)/'outbox'/(self.message['id']+'.json')
        self.assertTrue(wb.read(path)['sync_before'])
        self.assertFalse((self.cloud/'src/late.py').exists())
        self.coordinator.cycle()
        self.assertEqual((self.cloud/'src/late.py').read_text(),'late input')
        self.assertFalse(wb.read(path)['sync_before'])

    def test_paused_sync_keeps_explicit_barrier(self):
        cfg=wb.config(self.project_id)
        wb.save_config(self.project_id,{**cfg,'automatic_sync':False})
        with patch.object(wb,'ensure_watch'):
            item=wb.send(self.project_id,'wait',sync_before=True)
        self.coordinator.cycle()
        self.assertTrue(wb.read(wb.folder(self.project_id)/'outbox'/(item['id']+'.json'))['sync_before'])

    def test_same_path_can_switch_file_and_directory_in_both_directions(self):
        self.coordinator.cycle()
        for source,dest in ((self.cloud,self.workspace),(self.workspace,self.cloud)):
            file=source/'src/value.txt'
            file.unlink()
            (file/'nested').mkdir(parents=True)
            (file/'nested'/'value').write_text('child')
            self.coordinator.cycle()
            self.assertEqual((dest/'src/value.txt/nested/value').read_text(),'child')
            shutil.rmtree(file)
            file.write_text('file again')
            self.coordinator.cycle()
            self.assertEqual((dest/'src/value.txt').read_text(),'file again')

    def test_shape_conflict_preserves_both_sides_and_publishes_unrelated_files(self):
        self.coordinator.cycle()
        local=self.workspace/'src/value.txt'
        remote=self.cloud/'src/value.txt'
        local.write_text('keep local edit')
        remote.unlink()
        remote.mkdir()
        (remote/'new').write_text('keep cloud edit')
        (self.cloud/'src/other').write_text('independent')
        self.coordinator.cycle()
        self.assertEqual(local.read_text(),'keep local edit')
        self.assertEqual((remote/'new').read_text(),'keep cloud edit')
        self.assertEqual((self.workspace/'src/other').read_text(),'independent')
        self.assertTrue(all(row['resolution']=='structure' for row in ps.status(self.project_id)['pending']))

    def test_new_cloud_ignored_files_remain_local_to_cloud(self):
        self.git_ignores('build/')
        git_history.run(self.cloud,'init','-q')
        (self.cloud/'.gitignore').write_text('build/\n')
        (self.cloud/'build').mkdir()
        (self.cloud/'build/log').write_text('generated')
        with patch.object(self.coordinator,'follow_git'):
            self.coordinator.cycle()
        self.assertFalse((self.workspace/'build').exists())

    def test_local_addition_compares_existing_ignored_cloud_file(self):
        path = 'src/new.txt'
        git_history.run(self.cloud, 'init', '-q')
        (self.cloud / '.git/info/exclude').write_text(path + '\n')
        (self.cloud / path).write_text('cloud draft')
        (self.workspace / path).write_text('local draft')
        with patch.object(self.coordinator, 'follow_git'):
            self.coordinator.cycle()
        self.assertEqual(ps.status(self.project_id)['phase'], 'conflict')
        self.assertEqual((self.cloud / path).read_text(), 'cloud draft')
        self.assertEqual((self.workspace / path).read_text(), 'local draft')

    def test_cloud_publish_checks_bytes_copied_from_transport(self):
        path = 'src/value.txt'
        target = self.cloud / path
        incoming = self.cache / 'incoming' / path
        incoming.parent.mkdir(parents=True)
        incoming.write_text('accepted bytes')
        row = {'path': path, 'cloud': remote.fingerprint(target), 'result': remote.fingerprint(incoming)}
        original_copy = shutil.copy2
        def changed_copy(source, destination):
            incoming.write_text('next transfer')
            return original_copy(source, destination)
        lease = remote.begin(self.remote_root, files_only=True)['lease']
        try:
            with patch.object(shutil, 'copy2', side_effect=changed_copy), self.assertRaisesRegex(ValueError, '增量文件已变化'):
                remote.apply(self.remote_root, lease, [row])
        finally:
            remote.end(self.remote_root, lease)
        self.assertEqual(remote.fingerprint(target), row['cloud'])

    def test_gitlinks_are_not_ordinary_source_files(self):
        self.git_ignores('build/')
        p=self.workspace/'sub'
        p.mkdir()
        git_history.run(p,'init')
        git_history.run(p,'-c','user.name=T','-c','user.email=t@example.invalid','commit','--allow-empty','-m','fixture')
        git_history.run(self.workspace,'add','sub')
        self.assertNotIn('sub',wb.local_files(self.workspace,['.']))

    def test_download_upload_and_persistent_history(self):
        self.coordinator.cycle()
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'v1')
        (self.workspace/'src/value.txt').write_text('saved locally')
        self.coordinator.cycle()
        self.assertEqual((self.cloud/'src/value.txt').read_text(),'saved locally')
        self.coordinator.cycle()
        state=ps.status(self.project_id)
        self.assertEqual(state['phase'],'synced');self.assertEqual(state['pending'],[])
        self.assertEqual(len(state['history']),2)

    def test_active_turn_does_not_block_file_download_or_upload(self):
        lease=remote.TurnLease(self.remote_root);self.assertTrue(lease.acquire())
        try:
            self.coordinator.cycle()
            self.assertEqual(ps.status(self.project_id)['phase'],'synced')
            self.assertEqual((self.workspace/'src/value.txt').read_text(),'v1')
            (self.workspace/'src/value.txt').write_text('local save during a turn')
            self.coordinator.cycle()
            self.assertEqual((self.cloud/'src/value.txt').read_text(),'local save during a turn')
        finally:lease.close()

    def test_conflict_does_not_block_unrelated_files(self):
        (self.workspace/'src/value.txt').write_text('local change')
        (self.cloud/'src/value.txt').write_text('cloud change')
        (self.cloud/'src/other.txt').write_text('independent')
        self.coordinator.cycle()
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'local change')
        self.assertEqual((self.workspace/'src/other.txt').read_text(),'independent')
        self.assertEqual(ps.status(self.project_id)['conflicts'],1)
        plan=wb.sync_merge.current(self.project_id)
        wb.sync_merge.resolve(self.project_id,plan['id'],plan['revision'],'src/value.txt','cloud')
        self.coordinator.cycle()
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'cloud change')

    def test_delete_modify_needs_confirmation(self):
        (self.workspace/'src/value.txt').unlink()
        self.coordinator.cycle()
        self.assertFalse((self.workspace/'src/value.txt').exists())
        self.assertEqual(ps.status(self.project_id)['phase'],'conflict')

    def test_clean_text_merge(self):
        for root in (self.workspace,self.cloud,wb.baseline_path(self.project_id)):(root/'src/value.txt').write_text('one\ntwo\nthree\n')
        (self.workspace/'src/value.txt').write_text('local\ntwo\nthree\n')
        (self.cloud/'src/value.txt').write_text('one\ntwo\ncloud\n')
        self.coordinator.cycle()
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'local\ntwo\ncloud\n')
        self.assertEqual(bridge.fingerprint(self.workspace/'src/value.txt'),bridge.fingerprint(self.cloud/'src/value.txt'))

    def test_receipt_recovery_preserves_later_edits(self):
        original=self.coordinator.call
        def fail(op,**values):
            if op=='receipt':raise subprocess.SubprocessError('disconnect')
            return original(op,**values)
        self.coordinator.call=fail
        with self.assertRaises(subprocess.SubprocessError):self.coordinator.cycle()
        (self.workspace/'src/value.txt').write_text('later local edit')
        (self.cloud/'src/new.txt').write_text('later cloud edit')
        self.coordinator.call=original
        self.coordinator.cycle()
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'later local edit')
        self.assertEqual((self.cloud/'src/value.txt').read_text(),'later local edit')
        self.assertEqual((self.workspace/'src/new.txt').read_text(),'later cloud edit')

    def test_stale_cloud_transaction_replans_after_error_crosses_ssh(self):
        original = self.coordinator.call
        cloud_file = self.cloud/'src/value.txt'
        def fail_first_write(op, **values):
            if op=='apply':
                cloud_file.write_text('new cloud edit')
            return original(op,**values)
        self.coordinator.call = fail_first_write
        with self.assertRaisesRegex(ValueError,'云端出现新修改'):
            self.coordinator.cycle()
        journal = wb.folder(self.project_id)/'sync-transaction.json'
        self.assertTrue(journal.exists())
        feed = fixtures.REAL_REMOTE_FOLLOW.__new__(fixtures.REAL_REMOTE_FOLLOW)
        feed.pending = {}
        feed.pending_lock = threading.Lock()
        feed.write_lock = threading.Lock()
        feed.closed = threading.Event()
        feed.process = Mock()
        feed.process.poll.return_value = None
        def write(payload):
            def receive(kind, value):
                if kind=='rpc':
                    request = feed.pending[value['request_id']]
                    if 'chunk' in value:
                        import base64,zlib
                        value['result'] = json.loads(zlib.decompress(base64.b64decode(value['chunk'])))
                    request['value'] = value
                    request['ready'].set()
            remote_session.follow({'root':str(self.base),'control_only':True},
                                  on_frame=receive,request_stream=io.StringIO(payload.decode()))
        feed.process.stdin.write.side_effect = write
        def through_ssh(op, **values):
            if op=='apply':
                return feed.roundtrip({'op':'project_sync_apply',**values})
            return original(op,**values)
        self.coordinator.call = through_ssh
        dispatch = remote_session.dispatch
        def route(request):
            if request['op']=='project_sync_apply':
                return original('apply',lease=request['lease'],files=request['files'])
            return dispatch(request)
        with patch.object(remote_session,'root_paths',return_value=(self.base,self.cloud,self.control)),\
             patch.object(remote_session,'dispatch',side_effect=route):
            self.coordinator.cycle()
        self.assertFalse(journal.exists())
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'new cloud edit')
        self.assertEqual(ps.status(self.project_id)['phase'],'synced')

    def test_disconnected_lease_cannot_publish(self):
        gate=self.coordinator.call('begin');self.coordinator.call('end',lease=gate['lease'])
        with self.assertRaisesRegex(ValueError,'重新核对'):self.coordinator.call('apply',lease=gate['lease'],files=[])

    def test_manual_git_guard_uses_existing_idle_lease_and_rejects_expired_lease(self):
        git_history.run(self.cloud,'init','-q')
        def call(controller,op,**values):return remote.dispatch(self.remote_root,{'op':'project_sync_'+op,**values})
        turn=remote.TurnLease(self.remote_root)
        try:
            with patch.object(ps.Coordinator,'call',call):
                with ps.git_guard(self.project_id) as (controller,lease):
                    self.assertFalse(turn.acquire())
                    self.assertTrue(controller.call('git',lease=lease,action='describe')['state']['available'])
                self.assertTrue(turn.acquire())
                with self.assertRaisesRegex(ValueError,'重新核对'):
                    controller.call('git',lease=lease,action='describe')
                with self.assertRaisesRegex(ValueError,'正在使用项目'):
                    with ps.git_guard(self.project_id):self.fail('must wait for active turn')
        finally:turn.close()

    def test_paused_git_never_exchanges_refs(self):
        config = wb.config(self.project_id)
        wb.save_config(self.project_id, {**config, 'auto_git': False})
        with patch.object(git_history, 'exchange') as exchange:
            self.coordinator.follow_git({'available': True}, lease='test', local={'available': True})
        exchange.assert_not_called()
        self.assertEqual(ps.status(self.project_id)['git']['phase'], 'paused')

    def test_native_git_conflict_is_preserved_until_abort_without_blocking_repair_messages(self):
        self.coordinator.cycle()
        git_history.run(self.cloud,'init','-q','-b','master')
        git_history.run(self.cloud,'config','user.name','Fixture')
        git_history.run(self.cloud,'config','user.email','fixture@example.invalid')
        def commit():
            git_history.run(self.cloud,'add','--all');git_history.run(self.cloud,'commit','-qm','fixture')
        commit();git_history.run(self.cloud,'checkout','-qb','other')
        (self.cloud/'src/value.txt').write_text('other branch\n');commit()
        git_history.run(self.cloud,'checkout','-q','master')
        (self.cloud/'src/value.txt').write_text('master branch\n');commit()
        self.assertNotEqual(git_history.run(self.cloud,'merge','other',check=False).returncode,0)
        before_cloud=(self.cloud/'src/value.txt').read_bytes();before_local=(self.workspace/'src/value.txt').read_bytes()
        with patch.object(wb,'ensure_watch'),patch.object(ps,'wake'):
            normal=wb.send(self.project_id,'repair Git conflict')
            explicit=wb.send(self.project_id,'wait for synchronized files',sync_before=True)
            self.coordinator.cycle()
            self.assertFalse(wb.read(wb.folder(self.project_id)/'outbox'/(normal['id']+'.json'))['sync_before'])
            self.assertTrue(wb.read(wb.folder(self.project_id)/'outbox'/(explicit['id']+'.json'))['sync_before'])
        self.assertEqual(ps.status(self.project_id)['phase'],'git_operation')
        self.assertEqual((self.cloud/'src/value.txt').read_bytes(),before_cloud)
        self.assertEqual((self.workspace/'src/value.txt').read_bytes(),before_local)
        git_history.run(self.cloud,'merge','--abort');self.coordinator.cycle()
        self.assertEqual(ps.status(self.project_id)['phase'],'synced')
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'master branch\n')

    def test_exclusive_publication_blocks_new_native_turn(self):
        gate=self.coordinator.call('begin');lease=remote.TurnLease(self.remote_root)
        try:
            self.assertFalse(lease.acquire())
            self.coordinator.call('end',lease=gate['lease'])
            self.assertTrue(lease.acquire())
        finally:lease.close()

    def test_normal_send_is_immediate_and_sync_before_send_is_explicit(self):
        with patch.object(wb,'ensure_watch'),patch.object(ps,'wake'):
            first=wb.send(self.project_id,'work after sync')
            path=wb.folder(self.project_id)/'outbox'/(first['id']+'.json')
            self.assertFalse(wb.read(path)['sync_before'])
            explicit=wb.send(self.project_id,'synchronize first',sync_before=True)
            explicit_path=path.parent/(explicit['id']+'.json')
            self.assertTrue(wb.read(explicit_path)['sync_before'])
            self.coordinator.cycle()
            self.assertFalse(wb.read(explicit_path)['sync_before'])
            wb.update_state(self.project_id,phase='working')
            second=wb.send(self.project_id,'steer now',message_mode='steer')
            value=wb.read(path.parent/(second['id']+'.json'))
            self.assertFalse(value['sync_before']);self.assertEqual(value['message_mode'],'steer')

    def test_second_session_can_send_while_another_turn_and_file_sync_are_active(self):
        import sessions
        turn=remote.TurnLease(self.remote_root);self.assertTrue(turn.acquire())
        route=sessions.create(self.project_id)
        gate=self.coordinator.call('begin',files_only=True)
        try:
            self.assertFalse(gate['busy'])
            with patch.object(wb,'ensure_watch'),patch.object(ps,'wake'):
                message=wb.send(route,'another session')
                self.assertFalse(wb.read(wb.folder(route)/'outbox'/(message['id']+'.json'))['sync_before'])
            another=remote.TurnLease(self.remote_root)
            try:self.assertTrue(another.acquire())
            finally:another.close()
        finally:self.coordinator.call('end',lease=gate['lease']);turn.close()

    def test_file_publication_and_git_are_serialized_without_blocking_new_turns(self):
        files=self.coordinator.call('begin',files_only=True)
        try:
            self.assertTrue(self.coordinator.call('begin')['busy'])
            self.assertTrue(self.coordinator.call('begin',files_only=True)['busy'])
            with self.assertRaisesRegex(ValueError,'Git 操作'):
                self.coordinator.call('git',lease=files['lease'],action='describe')
        finally:self.coordinator.call('end',lease=files['lease'])
        git=self.coordinator.call('begin')
        try:self.assertTrue(self.coordinator.call('begin',files_only=True)['busy'])
        finally:self.coordinator.call('end',lease=git['lease'])

    def test_explicit_sync_barrier_releases_during_other_active_turn(self):
        turn=remote.TurnLease(self.remote_root);self.assertTrue(turn.acquire())
        try:
            with patch.object(wb,'ensure_watch'),patch.object(ps,'wake'):
                message=wb.send(self.project_id,'use synchronized code',sync_before=True)
            path=wb.folder(self.project_id)/'outbox'/(message['id']+'.json')
            self.assertTrue(wb.read(path)['sync_before'])
            self.coordinator.cycle()
            self.assertFalse(wb.read(path)['sync_before'])
        finally:turn.close()

    def test_new_cloud_edit_during_transfer_is_preserved_for_replanning(self):
        self.coordinator.cycle()
        (self.workspace/'src/value.txt').write_text('local edit')
        original=self.coordinator.call
        def call(op,**values):
            if op=='apply':(self.cloud/'src/value.txt').write_text('new active cloud edit')
            return original(op,**values)
        self.coordinator.call=call
        with self.assertRaisesRegex(ValueError,'云端出现新修改'):self.coordinator.cycle()
        self.assertEqual((self.cloud/'src/value.txt').read_text(),'new active cloud edit')
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'local edit')

    def test_local_save_during_copy_is_not_replaced_by_download(self):
        copy=shutil.copy2
        def copying(source,destination,*args,**kwargs):
            result=copy(source,destination,*args,**kwargs)
            if Path(destination).parent==self.workspace/'src':
                (self.workspace/'src/value.txt').write_text('saved while download was being copied')
            return result
        with patch.object(ps.shutil,'copy2',side_effect=copying):
            with self.assertRaisesRegex(ValueError,'本地出现新修改'):self.coordinator.cycle()
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'saved while download was being copied')

    def test_new_local_edit_after_scan_is_replanned(self):
        original=self.coordinator.call
        changed=False
        def call(op,**values):
            nonlocal changed
            if op=='begin' and not changed:
                changed=True;(self.workspace/'src/value.txt').write_text('newer local edit')
            return original(op,**values)
        self.coordinator.call=call
        with self.assertRaisesRegex(ValueError,'本地出现新修改'):self.coordinator.cycle()
        self.coordinator.call=original;self.coordinator.cycle()
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'newer local edit')

    def test_generated_agents_import_can_receive_cloud_rule_updates(self):
        c=wb.config(self.project_id);c['include_paths']=['.'];wb.save_config(self.project_id,c)
        baseline=wb.baseline_path(self.project_id)
        for root in (self.workspace,self.cloud,baseline):(root/'AGENTS.md').write_text('rules\n')
        (baseline/'CLAUDE.md').write_text('@AGENTS.md\n')
        (self.cloud/'CLAUDE.md').write_text('updated cloud rules\n')
        self.coordinator.cycle()
        self.assertEqual((self.workspace/'CLAUDE.md').read_text(),'updated cloud rules\n')

    def test_tasks_outside_vps_working_tree_do_not_hold_project_writer_lease(self):
        tools={};active=set()
        remote_session.workspace_background_event({'type':'assistant','message':{'content':[
            {'type':'tool_use','id':'codex','name':'mcp__workbench__delegate_to_codex'},
            {'type':'tool_use','id':'answer','name':'mcp__workbench__answer_codex_question'},
            {'type':'tool_use','id':'shell','name':'Bash'}]}},tools,active)
        for task,tool in [('codex-job','codex'),('answer-job','answer'),('shell-job','shell')]:
            remote_session.workspace_background_event({'type':'system','subtype':'task_started','task_id':task,'tool_use_id':tool},tools,active)
        self.assertEqual(active,{'shell-job'})
        remote_session.workspace_background_event({'type':'system','subtype':'task_notification','task_id':'shell-job'},tools,active)
        self.assertEqual(active,set())

    def test_idle_migration_waits_for_native_background_writer(self):
        lease=remote.TurnLease(self.remote_root);self.assertTrue(lease.acquire())
        try:
            self.assertEqual(remote_session.reload_idle(self.remote_root,self.cloud,self.control,{}),{'busy':True})
            self.assertFalse((self.control/'stop').exists())
        finally:lease.close()

    def git_ignores(self,pattern):
        bridge.command(['git','init','-q',str(self.workspace)])
        config=wb.config(self.project_id);config['include_paths']=['.'];wb.save_config(self.project_id,config)
        (self.workspace/'.gitignore').write_text(pattern+'\n')

    def test_git_ignore_does_not_turn_existing_managed_file_into_a_deletion(self):
        self.git_ignores('src/ignored.txt')
        for root in (self.workspace,self.cloud,wb.baseline_path(self.project_id)):(root/'src/ignored.txt').write_text('keep existing bytes')
        self.coordinator.cycle()
        for root in (self.workspace,self.cloud,wb.baseline_path(self.project_id)):
            self.assertEqual((root/'src/ignored.txt').read_text(),'keep existing bytes')
        self.assertEqual(ps.status(self.project_id)['phase'],'synced')

    def test_new_ignored_local_file_is_not_discovered_or_uploaded(self):
        self.git_ignores('src/ignored.txt')
        (self.workspace/'src/ignored.txt').write_text('not managed')
        self.coordinator.cycle()
        self.assertFalse((self.cloud/'src/ignored.txt').exists())

    def test_cloud_addition_compares_existing_ignored_local_bytes(self):
        self.git_ignores('src/ignored.txt')
        (self.workspace/'src/ignored.txt').write_text('local bytes')
        (self.cloud/'src/ignored.txt').write_text('different cloud bytes')
        self.coordinator.cycle()
        self.assertEqual((self.workspace/'src/ignored.txt').read_text(),'local bytes')
        self.assertEqual((self.cloud/'src/ignored.txt').read_text(),'different cloud bytes')
        self.assertEqual(ps.status(self.project_id)['phase'],'conflict')
