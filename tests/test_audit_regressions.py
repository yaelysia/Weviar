"""Regression checks for interrupted publication and cross-module state."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import json
import subprocess
import sys
import threading
import unittest
import uuid
from unittest.mock import patch

import activity
import attachments
import bridge
import cache_manager
import fixed_data
import git_history
import live_updates
import mutagen_backend
import native_runtime
import project_context
import project_sync
import remote_session
import sync_merge
from tests import test_dashboard as fixtures
import workbench as wb


class AuditRecoveryCheck(unittest.TestCase):
    def setUp(self):
        self.fixture = fixtures.WorkbenchCheck()
        self.fixture.setUp()
        self.addCleanup(self.fixture.tearDown)
        self.project = self.fixture.project_id
        self.base = self.fixture.base

    def test_first_publication_is_serialized_and_retry_uses_fresh_files(self):
        workspace = self.base/'new-project'
        workspace.mkdir()
        file = workspace/'obsolete'
        file.write_text('first attempt')
        project = wb.register(str(workspace))['id']
        uploads = []
        first_entered = threading.Event()
        release = threading.Event()
        def upload(source, *args, **options):
            if not options.get('delete'):return
            uploads.append(set(bridge.manifest(Path(source))))
            if len(uploads) == 1:raise OSError('temporary disconnect')
            first_entered.set()
            self.assertTrue(release.wait(3))
        with patch.object(wb,'rpc',return_value={}), patch.object(bridge,'transfer',side_effect=upload):
            with self.assertRaises(OSError):wb.prepare(project)
            file.unlink()
            (workspace/'current').write_text('new attempt')
            with ThreadPoolExecutor(2) as pool:
                first = pool.submit(wb.prepare,project)
                self.assertTrue(first_entered.wait(3))
                second = pool.submit(wb.prepare,project)
                release.set()
                first.result(5)
                second.result(5)
        self.assertEqual(uploads,[{'obsolete'},{'current'}])
        self.assertEqual(set(bridge.manifest(wb.baseline_path(project))),{'current'})

    def test_new_source_in_snapshot_invalidates_successful_command(self):
        with patch.object(wb,'rpc',side_effect=self.fixture.capture), patch.object(bridge,'transfer',side_effect=self.fixture.transfer):
            job = self.fixture.legacy_job({'argv':[sys.executable,'-c',"open('src/new.py','w').close()"]})
            wb.validate_job(self.project,job['id'])
        status = wb.read(wb.job_path(self.project,job['id'])/'status.json')
        self.assertEqual(status['status'],'failed')
        self.assertIn('Source changed',status['error'])

    def test_new_ignored_outputs_are_allowed_and_captured_ignored_inputs_protected(self):
        workspace=self.fixture.workspace
        git_history.run(workspace,'init','-q')
        (workspace/'.gitignore').write_text('report.txt\ncaptured.txt\n')
        (workspace/'captured.txt').write_text('original')
        config={'verify_snapshot_tree':True,'data_paths':[],'include_paths':[],'reference_files':{},
                'checks':[[sys.executable,'-c',"open('report.txt','w').close()"]]}
        result=bridge.run_tests(config,workspace,self.base,1,lambda:False)
        self.assertEqual(result[0]['returncode'],0)
        config['checks']=[[sys.executable,'-c',"open('captured.txt','w').close()"]]
        with self.assertRaisesRegex(RuntimeError,'Source changed'):
            bridge.run_tests(config,workspace,self.base,2,lambda:False)

    def test_answer_can_be_retried_after_each_persistence_boundary(self):
        control=self.base/'control'
        (control/'requests').mkdir(parents=True)
        remote_session.save(control/'session.json',{'generation':'g','api_version':2})
        for fail_at in ('native-inbox','requests'):
            rid='question-'+fail_at
            path=remote_session.native_request_path(control,rid)
            remote_session.save(path,{'id':rid,'generation':'g','status':'pending'})
            request={'root':'fixture','op':'native_response','id':str(uuid.uuid4()),'request_id':rid,'response':{'choice':1}}
            original=remote_session.save
            def interrupt(target,value):
                if target.parent.name==fail_at:raise OSError('interrupted')
                original(target,value)
            with patch.object(remote_session,'session_paths',return_value=(self.base,self.fixture.cloud,control)), patch.object(remote_session,'alive',return_value=True):
                with patch.object(remote_session,'save',side_effect=interrupt),self.assertRaises(OSError):
                    remote_session.dispatch(request)
                first=remote_session.dispatch(request)
                second=remote_session.dispatch({**request,'id':str(uuid.uuid4())})
                self.assertEqual(first,second)
                self.assertEqual(wb.read(path)['status'],'answered')
        self.assertEqual(len(list((control/'native-inbox').glob('*.json'))),2)

    def test_failed_initial_connection_retries_original_message(self):
        with patch.object(wb,'ensure_watch'):
            message=wb.send(self.project,'retry safely')
        frame={'state':{'phase':'stopped'},'alive':False,'offset':0,'eof':True,'chunk':'eJwDAAAAAAE=','stderr':''}
        with patch.object(wb,'start_remote',side_effect=[subprocess.SubprocessError('offline'),{}]) as start, patch.object(wb,'ensure_tunnel'), patch.object(wb,'rpc',side_effect=[{'queued':True},frame]) as rpc:
            wb.watch(self.project)
        self.assertEqual(start.call_count,2)
        self.assertEqual(rpc.call_args_list[0].kwargs['message']['id'],message['id'])
        self.assertIn(message['id'],wb.overview(self.project)['awaiting_cli_ids'])
        self.assertNotIn('last_delivered_at',wb.state(self.project))
        # The CLI names its session before echoing input. Only that session can confirm it.
        events=[{'type':'system','subtype':'init','session_id':'fixture-session'},
                {'type':'user','uuid':message['id'],'session_id':'fixture-session','message':{'content':'retry safely'}}]
        (wb.folder(self.project)/'stream.jsonl').write_text(''.join(json.dumps(event)+'\n' for event in events))
        wb.parse_stream(self.project)
        self.assertEqual(wb.state(self.project)['last_delivered_message_id'],message['id'])
        self.assertEqual(wb.overview(self.project)['awaiting_cli_ids'],[])

    def test_replayed_stream_batch_keeps_concurrent_human_rows(self):
        source=wb.folder(self.project)/'stream.jsonl'
        source.write_text(json.dumps({'type':'assistant','message':{'content':[{'type':'text','text':'one'},{'type':'text','text':'two'}]}})+'\n')
        with patch.object(wb,'update_state',side_effect=OSError('checkpoint interrupted')),self.assertRaises(OSError):
            wb.parse_stream(self.project)
        wb.append(self.project,'user','intervening message')
        wb.parse_stream(self.project)
        self.assertEqual([r['text'] for r in wb.messages(self.project)],['one','two','intervening message'])

    def test_previous_process_settings_are_discarded(self):
        wb.update_state(self.project,native={'generation':'first'})
        def replacement(*args):
            wb.update_state(self.project,native={'generation':'second'})
            return {'applied':{'model':'stale'}}
        with patch.object(native_runtime,'control',side_effect=replacement),self.assertRaisesRegex(ValueError,'进程已变化'):
            native_runtime.settings(self.project)
        self.assertNotEqual(wb.state(self.project).get('model'),'stale')
        self.assertFalse((wb.folder(self.project)/'runtime.json').exists())

    def test_moved_project_does_not_block_registration_or_accept_blank_path(self):
        self.fixture.workspace.rename(self.base/'moved')
        other=self.base/'another'
        other.mkdir()
        self.assertNotEqual(wb.register(str(other))['id'],self.project)
        with self.assertRaises(ValueError):wb.register('  ')

    def test_git_snapshot_preserves_hash_algorithm_and_detached_head(self):
        for fmt in ('sha1','sha256'):
            root=self.base/fmt
            repo=root/'source'
            snapshot=root/'snapshot'
            cache=root/'cache'
            for p in (repo,snapshot,cache):p.mkdir(parents=True)
            git_history.run(repo,'init','--object-format='+fmt)
            git_history.run(repo,'-c','user.email=test@example.invalid','-c','user.name=Test','commit','--allow-empty','-m','test')
            head=git_history.output(repo,'rev-parse','HEAD')
            project_context.restore_snapshot_git(repo,snapshot,cache,{'head':head,'branch':None})
            self.assertEqual(git_history.output(snapshot,'rev-parse','--show-object-format'),fmt)
            self.assertEqual(git_history.output(snapshot,'rev-parse','HEAD'),head)
            self.assertEqual(git_history.output(snapshot,'rev-parse','--abbrev-ref','HEAD'),'HEAD')

    def test_git_alignment_uses_path_attributes(self):
        repo=self.fixture.workspace
        git_history.run(repo,'init')
        (repo/'.gitattributes').write_text('*.txt text eol=crlf\n')
        file=repo/'src/value.txt'
        def commit():
            git_history.run(repo,'add','.')
            git_history.run(repo,'-c','user.email=test@example.invalid','-c','user.name=T','commit','-m','test')
            return git_history.output(repo,'rev-parse','HEAD')
        first=commit()
        file.write_bytes(b'next\r\n')
        second=commit()
        git_history.run(repo,'checkout','--detach',first)
        file.write_bytes(b'next\r\n')
        self.assertEqual(git_history.check_synced_files(repo,git_history.describe(repo),second),1)

    def test_task_runs_use_creation_order(self):
        with activity.database(self.project) as db:
            for run in ('z-old','a-new'):
                activity.observe(db,{'type':'system','subtype':'task_started','session_id':'s','task_id':'t','run_id':run})
            activity.observe(db,{'type':'system','subtype':'task_notification','session_id':'s','task_id':'t','status':'failed'})
        row=activity.snapshot(self.project,'s')['tasks'][0]
        self.assertEqual((row['run_id'],row['status']),('a-new','failed'))

    def test_paging_terminal_history_fetches_the_native_output_only_once(self):
        calls=[]
        text='长🙂'*42000
        def fetch():
            calls.append(True)
            return {'name':'Read','output':text,'status':'completed'}
        expected=json.dumps(text,ensure_ascii=False,indent=2)
        first=activity.historical_tool(self.project,'session','tool',0,fetch)
        last=activity.historical_tool(self.project,'session','tool',79000,fetch)
        self.assertEqual(first['output'],expected[:16000])
        self.assertEqual(last['output'],expected[79000:])
        self.assertTrue(last['eof'])
        self.assertEqual(len(calls),1)

    def test_legacy_local_tool_output_converts_once_and_remains_pageable(self):
        text='中文🙂'*17000
        with activity.database(self.project) as db:
            db.execute('INSERT INTO tools(session,id,output) VALUES (?,?,?)',('s','t',json.dumps({'content':text})))
        page=activity.tool(self.project,'t','s',offset=15999,max_chars=10)
        self.assertEqual(page['output'],text[15999:16009])
        with activity.database(self.project) as db:
            self.assertIsNone(db.execute("SELECT output FROM tools WHERE id='t'").fetchone()[0])
            self.assertEqual(db.execute('SELECT COUNT(*) FROM output_pages').fetchone()[0],4)

    def test_live_message_retry_reuses_id_and_stores_attachment_bytes_once(self):
        from unittest.mock import Mock
        control=self.base/'message-control'
        image=attachments.upload(self.project,'a.png','iVBORw0KGgo=')
        item=attachments.wire(self.project,{'id':str(uuid.uuid4()),'text':'see image','attachments':[image]})
        feed=Mock()
        feed.status={'rpc_api_version':7}
        feed.frames.empty.return_value=True
        feed.roundtrip.side_effect=lambda request,timeout:remote_session.dispatch({'root':'fixture',**request})
        with patch.object(remote_session,'root_paths',return_value=(self.base,self.fixture.cloud,control)), patch.object(live_updates,'control_channel',return_value=feed), patch.object(bridge,'command') as ssh:
            for _ in range(2):self.assertTrue(wb.rpc(self.project,'message',message=item)['queued'])
            ssh.assert_not_called()
        files=list((control/'inbox').glob('*.json'))
        self.assertEqual(len(files),1)
        stored=wb.read(files[0])
        self.assertNotIn('attachments',stored)
        self.assertEqual(stored['content'][1]['source']['data'],item['attachments'][0]['data'])

    def test_project_views_recover_interrupted_usage_scan(self):
        for read in (lambda:wb.overview(self.project),lambda:live_updates.ProjectView(self.project).refresh()[1]):
            bridge.save(wb.STATE/'usage-ledger.json',{'refreshing':True,'pid':99999999,'process_stamp':'dead'})
            self.assertFalse(read()['usage_ledger']['refreshing'])

    def test_empty_data_directories_invalidate_cache_and_snapshot(self):
        root=self.fixture.workspace
        data=root/'data'
        data.mkdir()
        first,_=fixed_data.cached_copy(data,self.base/'cache')
        config={'data_paths':['data'],'include_paths':['data'],'reference_files':{}}
        before=bridge.manifest_for_inputs(config,root)
        (data/'empty').mkdir()
        next_copy,_=fixed_data.cached_copy(data,self.base/'cache')
        self.assertNotEqual(first,next_copy)
        self.assertTrue((next_copy/'empty').is_dir())
        self.assertNotEqual(before,bridge.manifest_for_inputs(config,root))

    def test_superseded_git_previews_are_reclaimable(self):
        with patch.object(wb,'rpc',return_value={'state':{'available':False}}):
            plans=[sync_merge.prepare_git(self.project) for _ in range(3)]
        report=cache_manager.inventory(self.project)
        clean={Path(r['path']).name for r in report['entries'] if r['cleanable']}
        self.assertEqual([p['id'] in clean for p in plans],[True,True,False])

    def test_generic_throttle_does_not_reuse_a_previous_window(self):
        self.fixture.limit_fixture()
        with patch.object(wb,'ensure_watch'):wb.send(self.project,'new task')
        with (wb.folder(self.project)/'stream.jsonl').open('a') as stream:
            stream.write(json.dumps({'type':'result','is_error':True,'api_error_status':429})+'\n')
        wb.parse_stream(self.project)
        self.assertIsNone(wb.state(self.project)['quota_wait'])

    def test_monitor_replaces_dead_thread_and_validates_mutagen_configuration(self):
        bridge.save(wb.STATE/'mutagen.json',{'binary':sys.executable})
        with self.assertRaisesRegex(RuntimeError,'remote_agent'):mutagen_backend.settings()
        with patch.object(project_sync,'CONTROLLERS',{}), patch.object(project_sync.Coordinator,'run') as run:
            first=project_sync.wake(self.project)
            first.thread.join(2)
            second=project_sync.wake(self.project)
            second.thread.join(2)
        self.assertIsNot(first,second)
        self.assertEqual(run.call_count,2)
