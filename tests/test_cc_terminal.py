import json
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path
import unittest
from unittest.mock import patch

import cc_terminal as cc
import dashboard
import github_events
import workbench as wb
import subscription


class InteractiveConsole(unittest.TestCase):
    def test_panel_sessions_reuse_index_and_console_can_force_refresh(self):
        with patch.object(cc.sessions, 'catalog', return_value={'sessions': []}) as index, \
                patch.object(cc.sessions, 'runtimes', return_value=[]):
            cc.catalog('project', refresh=False)
            index.assert_called_once_with('project', refresh=False)
            cc.catalog('project')
            index.assert_called_with('project', refresh=True)

    def test_folder_browser_uses_native_names_and_only_directories(self):
        with tempfile.TemporaryDirectory() as root, patch.object(wb,'NODE_STATE',root):
            folder=Path(root).resolve()
            (folder/'含 空格').mkdir()
            (folder/'notes.txt').touch()
            listing=dashboard.project_folders(str(folder))
            self.assertEqual(listing['folders'],[{'name':'含 空格','path':str(folder/'含 空格')}])
            self.assertEqual(listing['parent'],str(folder.parent))
            with self.assertRaises(ValueError):
                wb.resolve_workspace('.')
            with self.assertRaises(ValueError):
                dashboard.project_folders(str(folder/'notes.txt'))

    def test_native_limit_wait_checks_quota_and_later_user_input(self):
        with tempfile.TemporaryDirectory() as temp:
            run=Path(temp)
            info={'run':temp,'route':'test','session':'original','terminal':'instance','pid':301}
            record=run/'record.json'
            wb.bridge.save(record,info)
            wb.bridge.save(run/'activity.json',{'session':'original','at':1})
            with patch.object(cc,'record',return_value=record),patch.object(wb,'config',return_value={
                    'auto_resume_on_limit':True,'quota_resume_prompt':'继续'}),patch.object(cc,'rpc',return_value={'screen':'─────\n❯\n─────'}) as rpc, \
                    patch.object(cc,'bound_foreground',return_value={'status':'idle'}),patch.object(cc,'transcript',return_value=None), \
                    patch.object(cc,'write_identity',return_value=('original',)),patch.object(cc,'foreground',return_value={'status':'idle'}), \
                    patch.object(subscription,'query') as usage,patch.object(cc.time,'time',return_value=10):
                usage.return_value={'usage':{'five_hour':{'utilization':100,'resets_at':25}}}
                wb.bridge.save(run/'limit.json',{'session':'original','at':2,'id':'first'})
                cc.resume_limit('test',info)
                rpc.assert_not_called()
                wb.bridge.save(run/'input.json',{'at':3})
                cc.resume_limit('test',info)
                self.assertEqual(wb.read(run/'handled.json')['id'],'first')
                wb.bridge.save(run/'limit.json',{'session':'original','at':4,'id':'next'})
                cc.resume_limit('test',info)
                with patch.object(cc.time,'time',return_value=50):
                    usage.return_value={'usage':{'five_hour':{'utilization':0},'seven_day':{'utilization':20}}}
                    cc.resume_limit('test',info)
                    cc.resume_limit('test',info)
                self.assertEqual([c.args[0] for c in rpc.call_args_list],['cc-screen','cc-write'])
                self.assertIn('继续',rpc.call_args.args[2].decode())


class TerminalReattachment(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.workspace = root/'workspace'
        self.workspace.mkdir()
        self.markers = root/'markers'
        self.run = root/'run'
        self.log = root/'native'/'fixture'
        self.log.mkdir(parents=True)
        self.foreground = str(uuid.uuid4())
        self.background = str(uuid.uuid4())
        self.terminal = '1234567890abcdef'
        self.pid = 301
        for context in (
            patch.object(wb, 'STATE', root/'state'), patch.object(wb, 'NODE_STATE', str(root/'state')),
            patch.object(cc, 'marker_dir', return_value=self.markers),
            patch('native_features._transcript_root',return_value=self.log.parent),
            patch.object(cc.wevia_process, 'ensure'), patch('cli_updates.process_stamp', return_value='1234'),
            patch.object(cc, 'terminal_entries', return_value=[{'id':self.terminal,'pid':self.pid}])
        ):
            context.start()
            self.addCleanup(context.stop)
        self.project = wb.register(str(self.workspace))['id']
        self.route = cc.sessions.create(self.project, self.foreground, fresh=False)
        self.other = cc.sessions.create(self.project, self.background, fresh=False)
        self.info = dict(route=self.route, session=self.foreground, run=str(self.run), terminal=self.terminal)
        wb.bridge.save(cc.record(self.route), self.info)
        self.marker(self.pid, self.foreground, 'interactive')
        self.marker(302, self.background, 'bg')

    def marker(self, pid, sid, kind, status='idle', cwd=None):
        wb.bridge.save(self.markers/f'{pid}.json', dict(
            sessionId=sid, pid=pid, procStart=1234, kind=kind, cwd=str(cwd or self.workspace),status=status))

    def append_native(self, text, **extra):
        row=dict(type='user',sessionId=self.foreground,uuid=str(uuid.uuid4()),cwd=str(self.workspace),
                 message={'content':text})
        with (self.log/(self.foreground+'.jsonl')).open('ab') as output:
            output.write((json.dumps({**row,**extra})+'\n').encode())

    def screen(self, op, key, *args):
        self.assertEqual((op,key), ('cc-screen',self.terminal))
        return {'ended':False,'revision':5}

    def reopen(self):
        with patch.object(cc,'rpc',side_effect=self.screen):
            result = cc.open_session(self.project,self.foreground,False,30,100)
            self.assertEqual(result, {**self.info,'pid':self.pid})
            return result

    def test_foreground_owns_binding_even_after_inherited_background_hooks(self):
        for sid in (self.foreground,self.background):
            cc.hook(self.run,dict(hook_event_name='SessionStart',session_id=sid,cwd=str(self.workspace)))
            cc.hook(self.run,dict(hook_event_name='StopFailure',session_id=sid,error='rate_limit'))
        self.assertEqual(cc.run_event(self.info,'activity.json')['session'],self.foreground)
        self.assertEqual(cc.run_event(self.info,'limit.json')['session'],self.foreground)
        self.reopen()
        cc.hook(self.run,dict(hook_event_name='SessionEnd',session_id=self.background))
        self.reopen()
        self.assertFalse(cc.record(self.other).exists())

    def test_recover_pre_upgrade_binding_moved_to_background_job(self):
        misplaced = {**self.info,'route':self.other,'session':self.background}
        wb.bridge.save(cc.record(self.other),misplaced)
        cc.record(self.route).unlink()
        wb.bridge.save(self.run/'activity.json',dict(event='SessionStart',session=self.background))
        wb.bridge.save(self.run/'limit.json',dict(session=self.background,id='background'))
        self.reopen()
        self.assertFalse(cc.record(self.other).exists())
        self.assertEqual(cc.run_event(self.info,'limit.json'),{})
        self.reopen()

    def test_real_resume_in_same_pty_moves_binding_and_rejects_old_input(self):
        self.reopen()
        self.marker(self.pid,self.background,'interactive')
        value=dict(action='write',session=self.foreground,terminal=self.terminal,data='old')
        with patch.object(cc,'rpc',side_effect=self.screen), self.assertRaisesRegex(ValueError,'已切换会话'):
            cc.operate(self.project,value)
        self.assertFalse(cc.record(self.route).exists())
        self.assertEqual(wb.read(cc.record(self.other))['terminal'],self.terminal)

    def test_unrelated_cli_cannot_be_adopted_by_session_id(self):
        cc.record(self.route).unlink()
        self.marker(self.pid,self.background,'interactive')
        self.marker(303,self.foreground,'interactive')
        with self.assertRaisesRegex(ValueError,'另一个 Claude 终端'):
            self.reopen()

    def command(self,action,**values):
        return cc.operate(self.project,dict(action=action,session=self.foreground,terminal=self.terminal,**values))

    def test_stream_requires_original_foreground_even_if_pty_survives_resume(self):
        self.reopen()
        target=dict(session=self.foreground,terminal=self.terminal)
        with patch.object(cc,'rpc',side_effect=self.screen):
            frame,info=cc.stream_start(self.project,target)
            self.assertEqual((frame['session'],info['pid']),(self.foreground,self.pid))
            self.marker(self.pid,self.background,'interactive')
            with self.assertRaises(ValueError):
                cc.stream_start(self.project,target)

    def test_lost_switch_response_can_rediscover_but_never_forward_writes(self):
        self.reopen()
        self.marker(self.pid,self.background,'interactive')
        with patch.object(cc,'rpc',side_effect=self.screen):
            self.command('screen')  # first response lost
            self.assertEqual(self.command('screen')['session'],self.background)
            with self.assertRaisesRegex(ValueError,'终端已更换'):
                self.command('write',data='\r')

    def test_switch_between_prompt_and_paste_or_missing_marker_never_writes(self):
        self.reopen()
        def switch(action,key):
            self.assertEqual(action,'cc-screen')
            self.marker(self.pid,self.background,'interactive')
            return {'screen':'─────\n❯\n─────'}
        with patch.object(cc,'rpc',side_effect=switch) as rpc:
            with self.assertRaises(ValueError):
                self.command('message',text='原会话')
            (self.markers/f'{self.pid}.json').unlink()
            for op in ('write','message','stop'):
                with self.assertRaises(ValueError):
                    self.command(op,data='\r',text='不能提交')
            rpc.assert_called_once()

    def test_partial_paste_never_sends_a_final_enter_after_identity_change(self):
        self.reopen()
        writes=[]
        def send(action,key,data=None):
            if action=='cc-screen':
                return {'screen':'─────\n❯\n─────'}
            writes.append(data)
            self.marker(self.pid,self.background,'interactive')
        with patch.object(cc,'rpc',side_effect=send):
            result=self.command('message',text='字'*3000)
        self.assertTrue(result['partial'])
        self.assertFalse(result['accepted'])
        self.assertEqual(len(writes),1)
        self.assertNotIn(b'\r',writes[0])

    def test_queue_failure_during_second_packet_does_not_retry(self):
        self.reopen()
        with patch.object(cc,'rpc',side_effect=[{'screen':'─────\n❯\n─────'}, {}, RuntimeError('queue full')]) as rpc:
            result=self.command('message',text='x'*5000)
        self.assertTrue(result['partial'])
        self.assertFalse(result['accepted'])
        self.assertEqual([c.args[0] for c in rpc.call_args_list],['cc-screen','cc-write','cc-write'])
        self.assertFalse(any(c.args[2].endswith(b'\r') for c in rpc.call_args_list[1:]))

    def test_unrelated_workspace_or_changed_process_cannot_receive_native_key(self):
        self.reopen()
        with patch.object(cc,'rpc') as rpc:
            self.marker(self.pid,self.foreground,'interactive',cwd=self.workspace.parent)
            with self.assertRaises(ValueError):
                self.command('write',data='\r')
            self.marker(self.pid,self.foreground,'interactive')
            with patch('cli_updates.process_stamp',return_value=None),self.assertRaises(ValueError):
                self.command('write',data='x')
            rpc.assert_not_called()

    def test_managed_input_without_extension_prevents_takeover(self):
        (self.markers/f'{self.pid}.json').unlink()
        identifier = str(uuid.uuid4())
        with patch.dict(cc.os.environ,{'WEVIA_CLAUDE_STATE':str(wb.STATE)}), patch.object(cc.sessions,'catalog',return_value={'sessions':[{'session_id':self.foreground}]}), \
                patch.object(cc,'rpc',return_value={'ended':True}):
            for phase in ('submitted','uncertain'):
                wb.await_input(self.route,{'id':identifier},{'delivery_state':phase,'session_id':self.foreground})
                with self.assertRaisesRegex(ValueError, '交付状态'):
                    cc.open_session(self.project,self.foreground,False,30,100)
        self.assertTrue(wb.confirm_awaiting_input(self.route,identifier,self.foreground))
        self.assertFalse(list(wb.awaiting_inputs(self.route)))

    def test_takeover_rechecks_native_receipts_and_only_releases_reviewed_unknowns(self):
        import activity
        (self.markers/f'{self.pid}.json').unlink()
        sid, identifier = self.foreground, str(uuid.uuid4())
        message = {'id':identifier, 'text':'原指令', 'delivery':'queued'}
        wb.await_input(self.route, message, {'delivery_state':'submitted','session_id':sid})
        status = {'delivery_state':'queued','session_id':sid}
        def take(reviewed):
            return cc.open_session(self.project,sid,False,30,100,reviewed_inputs=reviewed)
        with patch.dict(cc.os.environ,{'WEVIA_CLAUDE_STATE':str(wb.STATE)}), \
                patch.object(cc.sessions,'catalog',return_value={'sessions':[{'session_id':sid}]}), \
                patch.object(cc,'rpc',return_value={'ended':True,'pid':311,'id':'opened'}), \
                patch.object(wb,'rpc',return_value={'messages':{identifier:status}}) as receipts, \
                patch.object(cc,'cli_command',return_value=('claude',[])) as command:
            with self.assertRaisesRegex(ValueError, '交付状态'):
                take([identifier])
            status['delivery_state']='uncertain'
            self.assertEqual(take([])['input_review'],[{'id':identifier,'preview':'原指令','attachments':0}])
            with self.assertRaisesRegex(ValueError,'已变化'):
                take([str(uuid.uuid4())])
            outbox=wb.folder(self.route)/'outbox'/'pending.json'
            wb.bridge.save(outbox, message)
            with self.assertRaisesRegex(ValueError,'交付状态'):
                take([identifier])
            outbox.unlink()
            command.assert_not_called()
            self.assertEqual(take([identifier])['terminal'],'opened')
            self.assertTrue(all(call.args[1]=='message_status' for call in receipts.call_args_list))
        self.assertFalse(list(wb.awaiting_inputs(self.route)))
        self.assertEqual(wb.read(wb.folder(self.route)/'reviewed-cli'/identifier)['message'],message)
        self.assertFalse(activity.with_input_receipts(self.route,[message])[0].get('cli_confirmed'))

    def test_takeover_late_receipt_needs_no_manual_review(self):
        import activity
        sid, identifier = self.foreground, str(uuid.uuid4())
        message = {'id':identifier, 'text':'原指令', 'delivery':'queued'}
        wb.await_input(self.route, message, {'delivery_state':'submitted','session_id':sid})
        status = {'delivery_state':'confirmed','session_id':sid}
        with patch.object(wb,'rpc',return_value={'messages':{identifier:status}}):
            self.assertIsNone(cc.review_stopped_inputs(self.route, sid, []))
        self.assertTrue(activity.with_input_receipts(self.route,[message])[0]['cli_confirmed'])
        self.assertFalse(list(wb.awaiting_inputs(self.route)))

    def test_terminal_upload_keeps_one_copy_and_discards_only_unclaimed_files(self):
        import io, attachments
        args = dict(terminal=self.terminal,session=self.foreground,action='attachment',name='demo file')
        body = b'x'*(1024*1024)
        def upload(length):
            with patch.object(cc,'current_binding',return_value=self.info),patch.object(cc,'write_identity'):
                return cc.operate(self.project,args,upload=(io.BytesIO(body),length))
        with self.assertRaisesRegex(ValueError,'中断'):
            upload(len(body)+1)
        self.assertEqual(list((wb.folder(self.route)/'attachments').iterdir()),[])
        item = upload(len(body))
        root = attachments.path(self.route,item['id'])
        self.assertFalse((root/'data').exists())
        self.assertEqual(attachments.get(self.route,item['id'])[1].read_bytes(),body)
        self.assertTrue(cc.session_files(self.project,self.foreground)[0]['draft'])
        attachments.discard(self.route,item['id'])
        self.assertFalse(root.exists())
        item = upload(len(body))
        attachments.claim_terminal_files(self.route,'@'+json.dumps(item['path']),self.foreground)
        with self.assertRaisesRegex(ValueError,'已用于消息'):
            attachments.discard(self.route,item['id'])

    def test_old_managed_route_uses_the_original_terminal_tree_without_catalog(self):
        tree=self.workspace.parent/'old-tree'
        tree.mkdir()
        wb.bridge.save(cc.record(self.route),dict(self.info,cwd=str(tree)))
        with patch('native_features._project_directories',return_value={tree,self.workspace}):
            self.assertEqual(cc.sessions.native_workspace(self.route),str(tree))
            tree.rmdir()
            with self.assertRaisesRegex(ValueError,'工作树'):
                cc.sessions.native_workspace(self.route)

    def test_worktree_file_suggestions_share_the_verified_launch_directory(self):
        import native_runtime
        tree=self.workspace.parent/'other'
        tree.mkdir()
        for root,name in [(self.workspace,'main'),(tree,'branch')]:
            (root/(name+'.txt')).touch()
            (root/'same.txt').touch()
        (self.markers/f'{self.pid}.json').unlink()
        row={'session_id':self.foreground,'cwd':str(tree)}
        def launch(op,key,data=None):
            if op=='cc-screen':
                return {'ended':True}
            self.assertEqual(data['cwd'],str(tree))
            return dict(id=self.terminal,pid=self.pid)
        with patch.dict(cc.os.environ,{'WEVIA_CLAUDE_STATE':str(wb.STATE)}), \
                patch.object(cc,'rpc',side_effect=launch),patch.object(cc.sessions,'catalog',return_value={'sessions':[row]}), \
                patch.object(cc,'cli_command',return_value=(Path('/synthetic'),[])), \
                patch('native_features._project_directories',return_value={tree,self.workspace}):
            cc.open_session(self.project,self.foreground,False,30,100)
            self.assertCountEqual(native_runtime.file_suggestions(self.route,'')['files'],['branch.txt','same.txt'])
            self.marker(self.pid,self.foreground,'interactive')
            self.assertCountEqual(native_runtime.file_suggestions(self.route,'')['files'],['main.txt','same.txt'])
            self.marker(self.pid,self.foreground,'interactive',cwd=tree.parent)
            with self.assertRaisesRegex(ValueError,'工作树'):
                native_runtime.file_suggestions(self.route,'')

    def park_session(self, *, linked=True, other_cwd=None):
        old=self.log/(self.foreground+'.jsonl')
        new=self.log/(self.background+'.jsonl')
        previous=json.loads(old.read_bytes().splitlines()[-1])
        with old.open('ab') as output:
            output.write((json.dumps(dict(type='continued-in',sessionId=self.foreground,
                continuedInSessionId=self.background))+'\n').encode())
        identity=dict(sessionId=self.background,cwd=str(other_cwd or self.workspace))
        with new.open('w',encoding='utf-8') as output:
            if linked:
                output.write(json.dumps(dict(type='derived-from',**identity,sessions=[
                    dict(type='claude_code_session',via='resume',id=self.foreground)]))+'\n')
            output.write(json.dumps({**previous,**identity})+'\n')
        for pid,key in [(self.pid,'parkedJobId'),(302,'jobId')]:
            path=self.markers/f'{pid}.json'
            wb.bridge.save(path,{**wb.read(path),key:self.background[:8],'status':'busy' if pid==302 else 'idle'})
        return new

    def update_fixture(self):
        self.delivery_fixture(0)
        self.append_native('saved')
        path=self.markers/f'{self.pid}.json'
        wb.bridge.save(path,{**wb.read(path),'version':'2.1.300'})
        node=self.workspace.parent/'node'
        self.update_path=node/'management-jobs/claude-code/status.json'
        wb.bridge.save(self.update_path,dict(action='update',phase='complete',id='fixture',version='2.1.301 (Claude Code)'))
        self.cli=self.workspace.parent/'versions/2.1.301'
        for ctx in (patch.dict(cc.os.environ,WEVIA_NODE_STATE_DIR=str(node)),
                    patch.object(cc,'cli_command',return_value=(self.cli,[]))):
            ctx.start()
            self.addCleanup(ctx.stop)
        return wb.read(cc.record(self.route))

    def test_update_respawns_only_idle_linked_worker_once_and_keeps_watch(self):
        info=self.update_fixture()
        self.park_session()
        child=self.markers/'302.json'
        job=self.background[:8]
        wb.bridge.save(child,{**wb.read(child),'version':'2.1.300'})
        wb.bridge.save(self.markers.parent/'jobs'/job/'state.json',dict(sessionId=self.background))
        with patch.object(cc.subprocess,'run') as respawn:
            cc.apply_cli_update(info,cc.cli_update())
            respawn.assert_not_called()
            wb.bridge.save(child,{**wb.read(child),'status':'idle'})
            job_path=self.markers.parent/'jobs'/job/'state.json'
            wb.bridge.save(job_path,dict(sessionId=self.background,inFlight={'tasks':1,'kinds':['shell']}))
            cc.apply_cli_update(info,cc.cli_update())
            respawn.assert_not_called()
            wb.bridge.save(job_path,dict(sessionId=self.background,inFlight={'tasks':3,'kinds':['mcp_task']}))
            with patch.object(cc,'notification_status',return_value={'pending':1}):
                cc.apply_cli_update(info,cc.cli_update())
            respawn.assert_not_called()
            cc.apply_cli_update(info,cc.cli_update())
            cc.apply_cli_update(info,cc.cli_update())
            respawn.assert_called_once()
            self.assertEqual(respawn.call_args.args[0],[str(self.cli),'respawn',job])
            self.assertEqual(self.sent,[])
            self.assertEqual(cc.notification_status(self.route,self.foreground)['listening'],1)
            self.assertEqual(wb.read(cc.record(self.route)),info)
            wb.bridge.save(child,{**wb.read(child),'version':'2.1.301'})
            self.assertFalse(cc.older_cli(cc.execution_marker(info,cc.foreground(self.pid)),cc.cli_update()))

    def test_update_requires_native_restart_offer_empty_prompt_and_current_receipt(self):
        info=self.update_fixture()
        update=cc.cli_update()
        offer='Update installed · Restart to update'
        with patch.object(cc.sys,'platform','linux'),patch.object(cc,'rpc') as rpc:
            for screen in (offer+'\n─────\n❯\n─────','─────\n❯ draft\n─────\n'+offer):
                rpc.return_value={'screen':screen}
                cc.apply_cli_update(info,update)
            self.assertFalse(any(call.args[0]=='cc-write' for call in rpc.call_args_list))
            rpc.return_value={'screen':'─────\n❯\n─────\n'+offer}
            wb.bridge.save(self.update_path,{**wb.read(self.update_path),'phase':'error'})
            cc.apply_cli_update(info,update)
            self.assertIsNone(cc.cli_update())
            wb.bridge.save(self.update_path,{**wb.read(self.update_path),'phase':'complete'})
            cc.apply_cli_update(info,update)
            cc.apply_cli_update(info,update)
            self.assertEqual([call.args for call in rpc.call_args_list if call.args[0]=='cc-write'],
                             [('cc-write',self.terminal,b'/restart\r')])

    def test_parked_child_opens_original_terminal_and_blocks_duplicate_after_foreground_exit(self):
        info=self.reopen()
        self.append_native('原记录')
        self.park_session()
        with patch.object(cc,'rpc',side_effect=self.screen):
            self.assertEqual(cc.open_session(self.project,self.background,False,30,100),info)
        (self.markers/f'{self.pid}.json').unlink()
        with patch.object(cc,'rpc',return_value={'ended':True}) as rpc, self.assertRaisesRegex(ValueError,'后台续接'):
            cc.open_session(self.project,self.foreground,False,30,100)
        rpc.assert_called_once_with('cc-screen',self.terminal)

    def test_handoff_survives_large_metadata_then_switches_back_in_order(self):
        info=self.reopen()
        self.append_native('前台')
        child=self.park_session()
        child.write_bytes((json.dumps({'padding':'a'*1100000})+'\n').encode()+child.read_bytes())
        before=cc.input_cursor(info)
        self.append_native('改名',type='custom-title',customTitle='x'*150000)
        self.assertEqual(before,cc.input_cursor(info))
        with child.open('ab') as out:
            out.write((json.dumps(dict(sessionId=self.background,type='user',uuid=str(uuid.uuid4()),
                message={'content':'后台'}))+'\n').encode())
        self.assertTrue(cc.input_confirmed(self.route,self.foreground,before,'后台'))
        self.assertEqual(cc.chat_page(self.project,self.foreground,**before)['messages'][0]['text'],'后台')
        cursor=cc.input_cursor(info)
        self.marker(302,self.background,'bg')
        self.assertEqual(len(cc.log_parts(self.project,self.foreground)),1)
        self.marker(self.pid,self.foreground,'interactive')
        self.append_native('返回')
        self.assertTrue(cc.input_confirmed(self.route,self.foreground,cursor,'返回'))
        self.assertEqual([m['text'] for m in cc.chat_page(self.project,self.foreground)['messages']],['前台','后台','返回'])

    def test_queued_human_attachment_confirms_even_across_compaction_and_parked_session(self):
        info=self.reopen()
        self.append_native('同一句话')
        self.park_session()
        cursor=cc.input_cursor(info)
        def append(**fields):
            row=dict(sessionId=self.background,uuid=str(uuid.uuid4()),cwd=str(self.workspace),**fields)
            with (self.log/(self.background+'.jsonl')).open('ab') as stream:
                stream.write((json.dumps(row)+'\n').encode())
        prompt=dict(type='queued_command',commandMode='prompt',humanTurn=True,origin={'kind':'human'},prompt='同一句话')
        append(type='queue-operation',operation='enqueue',content='同一句话')
        append(type='user',isCompactSummary=True,message={'content':'同一句话'})
        append(type='attachment',attachment={**prompt,'origin':{'kind':'task-notification'}})
        append(type='attachment',isSidechain=True,attachment=prompt)
        self.assertFalse(cc.input_confirmed(self.route,self.foreground,cursor,'同一句话'))
        append(type='attachment',renderedRole='system',attachment=prompt)
        self.assertTrue(cc.input_confirmed(self.route,self.foreground,cursor,'同一句话'))
        append(type='attachment',attachment={**prompt,'prompt':[{'type':'text','text':'图片说明'},
            {'type':'image','source':{'media_type':'image/png','data':'AA=='}}]})
        rows=cc.chat_page(self.project,self.foreground,**cursor)['messages']
        self.assertEqual([r['text'] for r in rows],['上下文已压缩','同一句话','图片说明',''])
        self.assertEqual(rows[-1]['native_images'][0]['data'],'AA==')
        self.assertEqual(cc.chat_page(self.project,self.foreground)['messages'][-4:],rows)

    def test_parked_session_keeps_binding_and_confirms_only_new_messages_across_logs(self):
        info=self.reopen()
        self.append_native('与之前完全相同')
        before=cc.input_cursor(info)
        self.park_session()
        def append(text,kind='user'):
            with (self.log/(self.background+'.jsonl')).open('ab') as stream:
                stream.write((json.dumps(dict(type=kind,sessionId=self.background,cwd=str(self.workspace),
                                    uuid=str(uuid.uuid4()),message={'content':text}))+'\n').encode())
        def tail(cursor):
            return cc.chat_page(self.project,self.foreground,**cursor)
        self.assertEqual(tail(before)['messages'],[])
        self.assertFalse(cc.input_confirmed(self.route,self.foreground,before,'与之前完全相同'))
        append('与之前完全相同')
        append('已处理','assistant')
        self.assertTrue(cc.input_confirmed(self.route,self.foreground,before,'与之前完全相同'))
        after=cc.input_cursor(info)
        self.assertTrue(after['source'].startswith(before['source']+'@'))
        self.assertEqual([m['text'] for m in tail(before)['messages']],['与之前完全相同','已处理'])
        self.assertEqual([m['text'] for m in tail({})['messages']],['与之前完全相同','与之前完全相同','已处理'])
        self.assertEqual(tail(after)['messages'],[])
        self.assertFalse(cc.input_confirmed(self.route,self.foreground,after,'与之前完全相同'))
        cc.hook(self.run,dict(hook_event_name='UserPromptSubmit',session_id=self.background))
        self.assertEqual(cc.run_event(info,'activity.json')['session'],self.background)
        frame={'screen':'─────\n❯\n─────'}
        with patch.object(cc,'rpc',return_value=frame):
            with patch.object(cc,'log_parts',side_effect=AssertionError('读屏不应扫描历史')):
                result=cc.operate(self.project,dict(action='screen',terminal=self.terminal,session=self.foreground))
            self.assertEqual((result['session'],result['status']),(self.foreground,'busy'))
            self.assertFalse(cc.automatic_prompt(info,frame))
        self.assertEqual(wb.read(cc.record(self.route)),info)
        self.assertFalse(cc.record(self.other).exists())

    def test_parked_log_pagination_crosses_handoff_and_skips_inherited_history(self):
        for i in range(95):self.append_native(str(i))
        new=self.park_session()
        with new.open('ab') as stream:
            for i in range(95,185):
                stream.write((json.dumps(dict(type='user',sessionId=self.background,cwd=str(self.workspace),
                            uuid=str(uuid.uuid4()),message={'content':str(i)}))+'\n').encode())
        page=cc.chat_page(self.project,self.foreground)
        messages=page['messages']
        while page['before']:
            page=cc.chat_page(self.project,self.foreground,before=page['before'],source=page['source'])
            messages=page['messages']+messages
        self.assertEqual([m['text'] for m in messages],list(map(str,range(185))))

    def test_github_acknowledgement_can_arrive_in_the_parked_log(self):
        store=self.delivery_fixture()
        self.append_native('现有对话')
        self.tick(100)
        new=self.park_session()
        self.tick(110)
        self.assertEqual(store.owner_status(self.watch)['unconfirmed'],1)
        with new.open('ab') as stream:
            stream.write((json.dumps(dict(type='user',sessionId=self.background,cwd=str(self.workspace),
                    uuid=str(uuid.uuid4()),message={'content':self.sent[0]}))+'\n').encode())
        self.tick(120)
        self.tick(180)
        self.assertEqual(store.owner_status(self.watch)['delivered'],1)
        self.assertEqual(len(self.sent),1)
        self.assertEqual(cc.chat_page(self.project,self.foreground)['messages'][-1]['kind'],'github')

    def test_unrelated_job_cannot_supply_status_or_messages_via_one_sided_link(self):
        info=self.reopen()
        self.append_native('原始消息')
        for linked,cwd in [(False,None),(True,self.log)]:
            new=self.park_session(linked=linked,other_cwd=cwd)
            with new.open('a',encoding='utf-8') as stream:
                stream.write(json.dumps(dict(type='user',sessionId=self.background,cwd=str(cwd or self.workspace),
                    uuid=str(uuid.uuid4()),message={'content':'不应显示'}))+'\n')
            page=cc.chat_page(self.project,self.foreground)
            self.assertEqual([m['text'] for m in page['messages']],['原始消息'])
            self.assertEqual(cc.execution_marker(info,cc.foreground(self.pid)),{})

    def test_first_click_after_native_directory_switch_follows_actual_project(self):
        self.reopen()
        home=Path(cc.environment()['WORKBENCH_TERMINAL_HOME'])
        home.mkdir()
        (home/'server.info').touch()
        for registered in (False,True):
            sid=str(uuid.uuid4())
            destination=self.workspace.parent/sid
            destination.mkdir()
            if registered:
                expected=wb.register(str(destination),select=False)['id']
            self.marker(self.pid,sid,'interactive',cwd=destination)
            before=wb.read(wb.STATE/'projects.json')
            row,=cc.running_sessions()
            self.assertEqual(wb.read(wb.STATE/'projects.json'),before)
            self.assertEqual(row['session_id'],sid)
            if registered:self.assertEqual(row['project'],expected)
            with patch.object(cc,'rpc',side_effect=self.screen):
                result=cc.open_session(row['project'],sid,False,30,100,terminal=row['terminal'])
            self.assertEqual(wb.config(result['route'])['workspace'],str(destination))
            self.assertEqual(result['terminal'],self.terminal)
            self.assertEqual(cc.running_sessions()[0]['project'],cc.sessions.project_id(result['route']))

    def test_lost_launch_reply_recovers_only_original_key_and_never_starts_a_second_cli(self):
        intent={k:v for k,v in self.info.items() if k!='terminal'}
        wb.bridge.save(cc.record(self.route),intent)
        with self.assertRaisesRegex(ValueError,'另一个 Claude 终端'):
            self.reopen()
        cc.terminal_entries.return_value[0]['claude_key']=cc.launch_key(self.run)
        self.reopen()
        self.assertEqual(wb.read(cc.record(self.route))['pid'],self.pid)

    def test_expired_running_link_is_not_a_request_to_start_claude(self):
        self.marker(self.pid,self.background,'interactive')
        with patch.object(cc,'rpc',return_value={'ended':True}) as rpc,self.assertRaisesRegex(ValueError,'原终端已结束'):
            cc.open_session(self.project,self.foreground,False,30,100,terminal=self.terminal)
        rpc.assert_called_once_with('cc-screen',self.terminal)

    def test_weekly_limit_waits_for_idle_empty_prompt_and_native_confirmation(self):
        info=self.reopen()
        self.append_native(wb.DEFAULT_RESUME_PROMPT)
        wb.bridge.save(self.run/'activity.json',{'session':self.foreground,'at':1})
        wb.bridge.save(self.run/'limit.json',{'session':self.foreground,'at':2,'id':'weekly'})
        usage={'five_hour':{'utilization':0},'seven_day_sonnet':{'utilization':100,'resets_at':25}}
        frame={'screen':'Do you want to proceed?\n❯ Yes\n  No'}
        def poll():cc.resume_limit(self.route,info)
        with patch.object(subscription,'query',return_value={'usage':usage}),patch.object(cc,'rpc',return_value=frame) as rpc:
            with patch.object(cc.time,'time',return_value=10):poll()
            self.assertEqual(wb.read(self.run/'waiting.json')['after'],40)
            usage.pop('seven_day_sonnet')
            poll()
            rpc.assert_not_called()
            usage['seven_day_sonnet']={'utilization':0}
            poll()
            frame['screen']='─────\n❯ 原草稿\n─────'
            poll()
            self.marker(self.pid,self.foreground,'interactive',status='busy')
            frame['screen']='─────\n❯\n─────'
            poll()
            self.assertFalse(any(c.args[0]=='cc-write' for c in rpc.call_args_list))
            self.marker(self.pid,self.foreground,'interactive')
            poll()
            poll()
            self.assertFalse((self.run/'handled.json').exists())
            self.append_native(wb.DEFAULT_RESUME_PROMPT)
            poll()
            self.assertEqual(wb.read(self.run/'handled.json')['id'],'weekly')
            self.assertEqual(sum(c.args[0]=='cc-write' for c in rpc.call_args_list),1)

    def test_cancel_during_quota_lookup_wins_over_automatic_write(self):
        info=self.reopen()
        wb.bridge.save(self.run/'activity.json',{'session':self.foreground,'at':1})
        wb.bridge.save(self.run/'limit.json',{'session':self.foreground,'at':2,'id':'limited'})
        wb.bridge.save(self.run/'waiting.json',{'id':'limited','after':3})
        def cancel(*args,**kwargs):
            cc.operate(self.project,dict(action='cancel-wait',session=self.foreground,terminal=self.terminal,failure_id='limited'))
            return {'usage':{'five_hour':{'utilization':0}}}
        with patch.object(subscription,'query',side_effect=cancel),patch.object(cc,'rpc') as rpc:
            cc.resume_limit(self.route,info)
            rpc.assert_not_called()

    def test_reset_card_refresh_wakes_wait_before_the_old_weekly_deadline(self):
        info=self.reopen()
        wb.bridge.save(self.run/'activity.json',{'session':self.foreground,'at':1})
        wb.bridge.save(self.run/'limit.json',{'session':self.foreground,'at':2,'id':'limited'})
        wb.bridge.save(self.run/'waiting.json',dict(id='limited',checked=5,after=500,windows=['five_hour','seven_day']))
        snapshot=dict(checked_at=15,usage={'five_hour':{'utilization':2},'seven_day':{'utilization':10}})
        with patch.object(cc.time,'time',return_value=15),patch.object(subscription,'query',return_value=snapshot) as query, \
                patch.object(cc,'rpc',return_value={'screen':'─────\n❯\n─────'}) as rpc,patch.object(dashboard,'STATE',wb.STATE):
            cc.resume_limit(self.route,info)
            query.assert_not_called()
            wb.bridge.save(wb.STATE/'quota.json',dashboard.quota())
            query.assert_called_once_with(wb.STATE,fresh_after=15)
            cc.resume_limit(self.route,info)
            self.assertEqual([c.args[0] for c in rpc.call_args_list],['cc-screen','cc-write'])

    def test_native_watch_waits_for_the_bound_prompt_and_log_across_restart(self):
        self.reopen()
        cfg={'repository_id':321,'events':['issues'],'secret':'fixture'}
        wb.bridge.save(wb.STATE/github_events.CONFIG,{'test/repo':cfg})
        args=dict(id=self.project,session=self.foreground,request_id='c'*32,
                  repo='test/repo',event='issues',mode='continuous')
        with patch.object(dashboard,'GITHUB_RECEIVER',object()):
            task=dashboard.github_owner_operation('watch',args)['id']
            with self.assertRaisesRegex(ValueError,'当前项目找不到'):
                dashboard.github_owner_operation('watch',{**args,'session':str(uuid.uuid4()),'request_id':'a'*32})
        store=github_events.Store(wb.STATE)
        for index in [1,2]:
            store.accept('test/repo',cfg,str(uuid.uuid4()),'issues',{'action':'opened','issue':{'number':index}})
        def offer():
            for row in store.native_heads():cc.offer_native_event(store,row)
        frame={'screen':'─────\n❯\n─────'}
        writes=[]
        def rpc(action,key,data=None):
            self.assertEqual(key,self.terminal)
            if action=='cc-screen':return frame
            self.assertEqual(action,'cc-write')
            writes.append(data.decode().removeprefix('\x1b[200~').removesuffix('\x1b[201~\r'))
            raise RuntimeError('lost acknowledgement')
        with patch.object(cc,'rpc',side_effect=rpc):
            self.marker(self.pid,self.background,'interactive')
            offer()
            self.marker(self.pid,self.foreground,'interactive')
            wb.bridge.save(self.run/'limit.json',dict(id='quota',session=self.foreground))
            offer()
            wb.bridge.save(self.run/'handled.json',dict(id='quota'))
            frame['screen']='─────\n❯ draft\n─────'
            offer()
            self.assertEqual(writes,[])
            frame['screen']='─────\n❯\n─────'
            with self.assertRaisesRegex(RuntimeError,'lost acknowledgement'):offer()
            store=github_events.Store(wb.STATE)
            # Both events were waiting for this prompt, so one message has them.
            self.assertEqual(store.owner_status(task)['unconfirmed'],2)
            self.assertIsNone(store.claim(self.route,self.foreground))
            self.append_native(writes[0],type='assistant')
            self.append_native(writes[0],isSidechain=True)
            offer()
            self.assertEqual(store.owner_status(task)['delivered'],0)
            self.append_native(writes[0])
            offer()
            self.assertEqual(store.owner_status(task)['delivered'],2)
            store.accept('test/repo',cfg,str(uuid.uuid4()),'issues',{'action':'opened','issue':{'number':3}})
            stale,=store.native_heads()
            store.owner_cancel(task)
            cc.offer_native_event(store,stale)
            self.assertEqual(len(writes),1)
            notice,=json.loads(writes[0].split('\n',1)[1])['notices']
            self.assertEqual([event['issue']['number'] for event in notice['events']],[1,2])

    def test_cli_only_history_can_subscribe_without_a_console_or_running_terminal(self):
        sid=str(uuid.uuid4())
        log=self.log/(sid+'.jsonl')
        row=dict(type='user',sessionId=sid,uuid=str(uuid.uuid4()),cwd=str(self.workspace),message={'content':'来自命令行'})
        original=(json.dumps(row)+'\n').encode()
        log.write_bytes(original)
        cfg={'repository_id':321,'events':['issues'],'secret':'fixture'}
        wb.bridge.save(wb.STATE/github_events.CONFIG,{'example/project':cfg})
        args=dict(id=self.project,session=sid,request_id='1'*32,repo='example/project',event='issues',mode='continuous')
        store=github_events.Store(wb.STATE)
        other=self.workspace.parent/'different'
        other.mkdir()
        wrong=wb.register(str(other))['id']
        with patch.object(dashboard,'GITHUB_RECEIVER',object()),patch.object(cc,'rpc') as rpc, \
                patch.object(wb,'start_remote') as start:
            with self.assertRaisesRegex(ValueError,'当前项目找不到'):
                dashboard.github_owner_operation('watch',{**args,'id':wrong})
            self.assertIsNone(cc.sessions.runtime(wrong,sid))
            self.assertIsNone(cc.sessions.runtime(self.project,sid))
            task=dashboard.github_owner_operation('watch',args)
            self.assertEqual(task['session_id'],sid)
            self.assertEqual(dashboard.github_owner_operation('watch',args)['id'],task['id'])
            self.assertEqual(store.owner_list()['total'],1)
            route=cc.sessions.runtime(self.project,sid)
            self.assertEqual(wb.state(route)['phase'],'stopped')
            self.assertFalse(cc.record(route).exists())
            store.accept('example/project',cfg,str(uuid.uuid4()),'issues',{'action':'opened'})
            self.tick(100)
            self.assertEqual(store.owner_status(task['id'])['pending'],1)
            self.assertEqual(log.read_bytes(),original)
            start.assert_not_called()
            rpc.assert_not_called()
        self.marker(self.pid,sid,'interactive')
        wb.bridge.save(cc.record(route),{**self.info,'route':route,'session':sid,'pid':self.pid})
        with patch.object(cc,'rpc',return_value={'screen':'─────\n❯\n─────'}) as rpc:
            self.tick(102)
            self.tick(103)
            self.assertEqual(sum(c.args[0]=='cc-write' for c in rpc.call_args_list),1)

    def test_parked_watch_uses_only_verified_parent_and_confirms_on_child_log(self):
        store=self.delivery_fixture(0)
        self.append_native('前台')
        child=self.park_session()
        args=dict(id=self.project,session=self.background,request_id='2'*32,repo='example/project',event='issues',mode='continuous')
        with patch.object(dashboard,'GITHUB_RECEIVER',object()):
            task=dashboard.github_owner_operation('watch',args)
        self.assertEqual((task['route_id'],task['session_id']),(self.other,self.background))
        self.assertEqual(cc.notification_status(self.route,self.foreground)['listening'],2)
        store.owner_cancel(self.watch)
        cfg=store.config(args['repo'])
        store.accept(args['repo'],cfg,str(uuid.uuid4()),'issues',{'action':'opened'})
        self.tick(100)  # busy child
        marker=self.markers/'302.json'
        idle={**wb.read(marker),'status':'idle'}
        wb.bridge.save(marker,{**idle,'jobId':'unrelated'})
        self.tick(102)
        self.assertEqual(self.sent,[])
        self.assertEqual(cc.notification_status(self.route,self.foreground)['listening'],0)
        wb.bridge.save(marker,idle)
        # Claude can return to the foreground between lookup and submission.
        parent=self.markers/f'{self.pid}.json'
        parked=wb.read(parent)
        def switch_before_claim(info):
            self.marker(self.pid,self.foreground,'interactive')
            return True
        with patch.object(cc,'notification_ready',side_effect=switch_before_claim),self.assertRaisesRegex(ValueError,'后台会话已变化'):
            self.tick(103)
        self.assertEqual(self.sent,[])
        self.assertEqual(store.owner_status(task['id'])['unconfirmed'],0)
        wb.bridge.save(parent,parked)
        self.tick(103)
        self.assertEqual(len(self.sent),1)
        self.assertFalse(cc.record(self.other).exists())
        self.assertEqual(wb.read(cc.record(self.route))['session'],self.foreground)
        with child.open('ab') as stream:
            stream.write((json.dumps(dict(type='user',sessionId=self.background,cwd=str(self.workspace),
                uuid=str(uuid.uuid4()),message={'content':self.sent[0]}))+'\n').encode())
        self.tick(104)
        self.assertEqual(store.owner_status(task['id'])['delivered'],1)
        self.assertEqual(len(self.sent),1)

    def test_two_watch_ids_share_one_pty_and_review_stays_on_original_watch(self):
        store=self.delivery_fixture(0)
        self.append_native('前台')
        self.park_session()
        marker=self.markers/'302.json'
        wb.bridge.save(marker,{**wb.read(marker),'status':'idle'})
        repo='example/project'
        child=store.submit(self.other,self.background,dict(repo=repo,event='issues',mode='continuous'))['taskId']
        store.accept(repo,store.config(repo),str(uuid.uuid4()),'issues',{'action':'opened'})
        self.tick(100)
        self.assertEqual(len(self.sent),1)
        self.tick(161)
        self.tick(162)
        self.assertEqual(len(self.sent),2)
        self.tick(224)
        status=cc.notification_status(self.route,self.foreground)
        self.assertEqual(status['count'],2)
        entry,=store.notification_status(self.other,self.background)['reviews']
        self.assertIn(entry,status['reviews'])
        self.assertEqual(self.review(entry,'skip'),'skipped')
        self.assertEqual(store.owner_status(child)['skipped'],1)
        self.assertEqual(store.owner_status(self.watch)['needs_review'],1)

    def test_stopped_registered_session_keeps_watch_and_receipts_when_parked_later(self):
        store=self.delivery_fixture(0)
        store.owner_cancel(self.watch)
        (self.markers/'302.json').unlink()
        repo='example/project'
        args=dict(id=self.project,session=self.background,request_id='4'*32,repo=repo,event='issues',mode='continuous')
        with patch.object(dashboard,'GITHUB_RECEIVER',object()):
            task=dashboard.github_owner_operation('watch',args)
        store.accept(repo,store.config(repo),str(uuid.uuid4()),'issues',{'action':'opened'})
        self.tick(100)
        self.assertEqual(store.owner_status(task['id'])['pending'],1)
        event=store.claim(self.other,self.background)
        self.append_native('前台')
        self.marker(302,self.background,'bg')
        self.park_session()
        with patch.object(dashboard,'GITHUB_RECEIVER',None),patch.object(dashboard,'ensure_github_receiver') as start:
            self.assertEqual(dashboard.github_owner_operation('watch',args)['id'],task['id'])
            start.assert_not_called()
        key=github_events.message_id(event)
        with patch('remote_session.session_paths',return_value=(None,None,self.run)), \
                patch('remote_session.alive',return_value=False),patch.object(wb,'rpc') as rpc:
            rpc.return_value={'messages':{key:{'delivery_state':'confirmed','session_id':self.background}}}
            self.tick(105)
            rpc.assert_called_once_with(self.other,'message_status',ids=[key])
        self.assertEqual(store.owner_status(task['id'])['delivered'],1)
        self.assertEqual(self.sent,[])

    def delivery_fixture(self, count=1):
        self.reopen()
        cfg={'repository_id':321,'events':['issues'],'secret':'fixture'}
        wb.bridge.save(wb.STATE/github_events.CONFIG,{'example/project':cfg})
        store=github_events.Store(wb.STATE)
        self.watch=store.submit(self.route,self.foreground,dict(repo='example/project',event='issues',mode='continuous'))['taskId']
        self.arrive(*range(1,count+1))
        self.sent=[]
        def rpc(action,key,data=None):
            self.assertEqual(key,self.terminal)
            if action=='cc-screen':return {'screen':'─────\n❯\n─────'}
            self.assertEqual(action,'cc-write')
            self.sent.append(data.decode().removeprefix('\x1b[200~').removesuffix('\x1b[201~\r'))
        mock=patch.object(cc,'rpc',side_effect=rpc)
        mock.start()
        self.addCleanup(mock.stop)
        return store

    def arrive(self, *numbers):
        store=github_events.Store(wb.STATE)
        for number in numbers:
            store.accept('example/project',store.config('example/project'),str(uuid.uuid4()),'issues',
                         {'action':'opened','issue':{'number':number}})

    def tick(self, when):
        with patch.object(cc.time,'time',return_value=when):
            store=github_events.Store(wb.STATE)
            for row in store.native_heads():cc.offer_native_event(store,row)

    def review(self, entry, decision):
        return cc.operate(self.project,dict(action='review-notification',session=self.foreground,
            terminal=self.terminal,sequence=entry['sequence'],attempt=entry['attempt'],decision=decision))['status']

    def test_quota_attempt_no_receipt_unblocks_and_stale_cancel_cannot_cancel_next(self):
        store=self.delivery_fixture()
        info=wb.read(cc.record(self.route))
        wb.bridge.save(self.run/'limit.json',dict(id='first',session=self.foreground,at=1))
        wb.bridge.save(self.run/'waiting.json',dict(id='first',after=2,prompt='继续',cursor=cc.input_cursor(info),attempted_at=3))
        self.tick(50)
        self.assertEqual(self.sent,[])
        with patch.object(cc.time,'time',return_value=65):
            cc.resume_limit(self.route,info)
        frame=self.command('screen')
        self.assertTrue(frame['quota_review'])
        self.tick(66)
        self.assertEqual(len(self.sent),1)
        self.append_native(self.sent[0])
        self.tick(67)
        self.arrive(2)
        wb.bridge.save(self.run/'limit.json',dict(id='second',session=self.foreground,at=68))
        wb.bridge.save(self.run/'waiting.json',dict(id='second',after=69,prompt='继续',cursor=cc.input_cursor(info),attempted_at=69))
        with self.assertRaisesRegex(ValueError,'已变化'):
            self.command('cancel-wait',failure_id=frame['quota_id'])
        self.assertEqual(self.command('screen')['quota_id'],'second')
        wb.bridge.save(self.run/'input.json',{'at':70})
        with patch.object(cc.time,'time',return_value=71):
            cc.resume_limit(self.route,info)
        self.tick(72)
        self.assertEqual(len(self.sent),2)
        self.assertEqual(store.owner_status(self.watch)['delivered'],1)

    def test_malformed_log_does_not_hide_receipt_and_retry_rechecks_before_writing(self):
        store=self.delivery_fixture()
        self.tick(100)
        self.arrive(2)
        self.append_native('',message={'content':[None]})
        self.append_native(self.sent[0])
        with patch('sys.stderr') as err:
            self.tick(101)
            self.assertIn(self.foreground[:8],str(err.write.call_args_list))
        self.tick(102)
        self.tick(170)
        review,=store.notification_status(self.route,self.foreground)['reviews']
        def arrival(info):
            self.append_native(self.sent[1])
            return True
        with patch.object(cc,'notification_ready',side_effect=arrival):
            self.assertEqual(self.review(review,'retry'),'sent')
        self.assertEqual(len(self.sent),2)
        self.assertEqual(store.owner_status(self.watch)['delivered'],2)

    def test_managed_claim_requires_original_receipt_and_does_not_replay(self):
        store=self.delivery_fixture(0)
        with patch('remote_session.session_paths',return_value=(None,None,self.run)), \
                patch('remote_session.alive',return_value=False),patch.object(wb,'rpc') as rpc:
            for i in range(2):
                self.arrive(i+1)
                event=store.claim(self.route,self.foreground)
                key=github_events.message_id(event)
                receipt={'delivery_state':'confirmed','session_id':self.foreground if not i else self.background}
                rpc.return_value={'messages':{key:receipt}}
                self.tick(100+i)
                rpc.assert_called_with(self.route,'message_status',ids=[key])
        self.assertEqual(self.sent,[])
        self.assertEqual(store.owner_status(self.watch)['delivered'],1)
        self.assertEqual(store.notification_status(self.route,self.foreground)['count'],1)
        self.arrive(3)
        self.tick(103)
        self.assertEqual(len(self.sent),1)
        self.assertEqual(json.loads(self.sent[0].split('\n',1)[1])['issue']['number'],3)

    def test_monitor_continues_past_an_unexpected_row_failure(self):
        callbacks={}
        def thread(target,name,daemon):
            callbacks[name]=target
            return unittest.mock.Mock()
        with patch.object(cc.threading,'Thread',side_effect=thread):
            cc.monitor()
        class EndPoll(BaseException):
            pass
        with patch.object(github_events.Store,'native_heads',return_value=[{'seq':1},{'seq':2}]), \
                patch.object(cc,'offer_native_event',side_effect=[AttributeError('private'),None]) as offer, \
                patch.object(cc.time,'sleep',side_effect=EndPoll),patch('sys.stderr') as err, self.assertRaises(EndPoll):
            callbacks['claude-terminal-github']()
        self.assertEqual(offer.call_args.args[1]['seq'],2)
        self.assertIn('#1',str(err.write.call_args_list))
        self.assertNotIn('private',str(err.write.call_args_list))

    def test_oversize_legacy_watch_can_be_skipped_and_expiry_remains_visible(self):
        store=self.delivery_fixture()
        with self.assertRaisesRegex(ValueError,'过长'):
            store.submit(self.route,self.foreground,dict(repo='example/project',event='issues',purpose='字'*50000))
        with store.connection(write=True) as db:
            db.execute('UPDATE github_watches SET purpose=?,deadline=1 WHERE id=?',('字'*50000,self.watch))
        self.tick(101)
        status=store.notification_status(self.route,self.foreground)
        self.assertTrue(status['expired_at'])
        self.assertEqual(status['pending'],0)
        self.assertIn('过长',status['reviews'][0]['reason'])
        self.assertEqual(self.review(status['reviews'][0],'skip'),'skipped')
        self.assertEqual(self.sent,[])

    def test_timeout_frees_next_event_and_late_receipt_clears_review_without_replay(self):
        store=self.delivery_fixture()
        self.tick(100)
        self.arrive(2)
        self.tick(159)
        self.assertEqual(store.owner_status(self.watch)['unconfirmed'],1)
        self.assertEqual(len(self.sent),1)
        self.tick(160)
        self.tick(161)
        self.assertEqual(len(self.sent),2)
        self.assertEqual([json.loads(t.split('\n',1)[1])['issue']['number'] for t in self.sent],[1,2])
        self.append_native(self.sent[1])
        self.tick(162)
        status=store.notification_status(self.route,self.foreground)
        self.assertEqual((status['pending'],status['count'],status['listening']),(0,1,1))
        self.assertEqual(store.notification_status(self.route,self.background)['count'],0)
        self.append_native(self.sent[0])
        self.tick(170)
        self.assertEqual(store.owner_status(self.watch)['delivered'],2)
        self.assertEqual(store.notification_status(self.route,self.foreground)['count'],0)
        self.assertEqual(len(self.sent),2)

    def test_manual_retry_is_bound_to_one_attempt_and_rechecks_late_delivery(self):
        store=self.delivery_fixture()
        self.tick(100)
        self.tick(160)
        entry,=store.notification_status(self.route,self.foreground)['reviews']
        with self.assertRaises(ValueError):
            store.review_entry(self.route,self.background,entry['sequence'],entry['attempt'])
        self.marker(self.pid,self.foreground,'interactive',status='busy')
        with self.assertRaisesRegex(ValueError,'空闲'):self.review(entry,'retry')
        self.marker(self.pid,self.foreground,'interactive')
        with patch.object(cc.time,'time',return_value=200):
            self.assertEqual(self.review(entry,'retry'),'unconfirmed')
        self.tick(260)
        with self.assertRaisesRegex(ValueError,'状态已变化'):self.review(entry,'retry')
        current,=store.notification_status(self.route,self.foreground)['reviews']
        self.append_native(self.sent[0])
        self.assertEqual(self.review(current,'retry'),'sent')
        self.assertEqual(self.sent,[self.sent[0]]*2)

    def test_combined_notice_is_retried_and_confirmed_as_the_same_message(self):
        store=self.delivery_fixture(2)
        self.tick(100)
        self.tick(160)
        entry,=store.notification_status(self.route,self.foreground)['reviews']
        self.assertEqual(entry['merged'],1)
        self.arrive(3)
        with patch.object(cc.time,'time',return_value=200):
            self.assertEqual(self.review(entry,'retry'),'unconfirmed')
        self.assertEqual(self.sent,[self.sent[0]]*2)
        self.append_native(self.sent[1])
        self.tick(201)
        self.tick(202)
        record=store.owner_status(self.watch)
        self.assertEqual((record['delivered'],record['unconfirmed'],len(self.sent)),(2,1,3))
        rows=[row for _,rows in cc._forward_rows(cc.log_parts(self.route,self.foreground),0) for row in rows]
        self.assertEqual(rows[-1]['kind'],'github')

    def test_task_notice_reaches_a_session_known_only_by_its_log(self):
        store=self.delivery_fixture(0)
        sid=str(uuid.uuid4())
        (self.log/(sid+'.jsonl')).write_text(json.dumps(dict(type='user',sessionId=sid,uuid=str(uuid.uuid4()),
            cwd=str(self.workspace),message={'content':'命令行会话'}))+'\n',encoding='utf-8')
        for invalid in (str(uuid.uuid4()),'not-a-session',None):
            with self.subTest(invalid=invalid),self.assertRaises(ValueError):
                dashboard.github_owner_operation('task_session',{'session':invalid})
        self.assertEqual(dashboard.github_owner_operation('task_session',{'session':sid}),{'session':sid})
        route=cc.sessions.runtime(self.project,sid)
        event={'task':{'kind':'command','id':'e'*32},'command':'make test','phase':'complete','exit_code':0,'seconds':61}
        for _ in range(2):  # the node repeats a submission whose answer was lost
            dashboard.github_owner_operation('task_notice',{'session':sid,'note':'继续发布','event':event})
        self.tick(100)
        self.assertEqual(self.sent,[])
        self.marker(self.pid,sid,'interactive')
        wb.bridge.save(cc.record(route),{**self.info,'route':route,'session':sid,'pid':self.pid})
        self.tick(101)
        notice=json.loads(self.sent[0].split('\n',1)[1])
        self.assertEqual((notice['note'],notice['seconds'],notice['task']['id']),('继续发布',61,'e'*32))
        self.assertEqual(len([row for row in store.native_heads() if row['session']==sid]),1)

    def test_skip_only_one_review_and_cancel_invalidates_remaining_actions(self):
        store=self.delivery_fixture()
        self.tick(100)
        self.arrive(2)
        self.tick(160)
        first,=store.notification_status(self.route,self.foreground)['reviews']
        self.assertEqual(self.review(first,'check'),'review')
        self.assertEqual(self.review(first,'skip'),'skipped')
        self.tick(161)
        self.tick(222)
        second,=store.notification_status(self.route,self.foreground)['reviews']
        store.owner_cancel(self.watch)
        with self.assertRaises(ValueError):self.review(second,'retry')
        self.assertEqual([e['delivery_state'] for e in store.owner_events(self.watch)['events']],['skipped','cancelled'])
        self.assertEqual(len(self.sent),2)

    def test_running_list_uses_the_real_terminal_and_foreground_session(self):
        with patch.object(cc,'rpc') as rpc:
            self.assertEqual(cc.running_sessions(),[])
            home=Path(cc.environment()['WORKBENCH_TERMINAL_HOME'])
            home.mkdir()
            (home/'server.info').touch()
            self.marker(self.pid,self.background,'interactive')
            rows=cc.running_sessions()
            self.assertEqual([(row['project'],row['session_id']) for row in rows],[(self.project,self.background)])
            cc.terminal_entries.return_value=[]
            self.assertEqual(cc.running_sessions(),[])
            rpc.assert_not_called()

    def test_chat_follows_native_log_across_pages_partial_writes_and_replacement(self):
        import native_features
        store = self.workspace.parent/'paged-native'
        folder = store/'fixture'
        folder.mkdir(parents=True)
        transcript = folder/(self.foreground+'.jsonl')
        def message(index, **extra):
            record = dict(type='user',sessionId=self.foreground,uuid=str(index),cwd=str(self.workspace),
                          message={'content':f'中文 {index}'})
            return (json.dumps({**record,**extra},ensure_ascii=False)+'\n').encode()
        def page(**options):
            return cc.chat_page(self.project,self.foreground,**options)
        with patch.object(native_features,'_transcript_root',return_value=store):
            transcript.write_bytes(b''.join(message(i) for i in range(100))+
                                   message(100, isSidechain=True)+message(101, sessionId=self.background)+
                                   message(102, type='assistant',message={'content':[{'type':'text','text':'长'*40000}]})+
                                   message(103)[:-1])
            last=page()
            self.assertEqual(len(last['messages']),80)
            self.assertEqual(last['messages'][-1]['text'],'长'*40000)
            first=page(before=last['before'],source=last['source'])
            self.assertEqual(first['before'],0)
            self.assertEqual([m['text'] for m in (first['messages']+last['messages'])[:-1]],
                             [f'中文 {i}' for i in range(100)])
            with transcript.open('ab') as stream:stream.write(b'\n')
            tail=page(after=last['after'],source=last['source'])
            self.assertEqual([m['text'] for m in tail['messages']],['中文 103'])
            transcript.write_bytes(message(104))
            replaced=page(after=tail['after'],source=tail['source'])
            self.assertTrue(replaced['reset'])
            self.assertEqual(replaced['messages'][0]['text'],'中文 104')
            transcript.write_bytes(message(105,cwd=str(store)))
            self.assertEqual(page()['messages'],[])

    def test_chat_partial_tail_on_exact_block_boundary_and_same_size_replacement(self):
        import os
        path = self.log / (self.foreground + '.jsonl')
        self.append_native('已收到')
        prefix = path.read_bytes().rstrip(b'\r\n') + b'\r\n'
        tail = b'{"padding":"' + b'x' * (2 * 65536 - len(b'{"padding":"'))
        path.write_bytes(prefix + tail)
        page = cc.chat_page(self.project, self.foreground)
        self.assertEqual(page['after'], len(prefix))
        self.assertEqual([m['text'] for m in page['messages']], ['已收到'])
        cursor = {'source':page['source'], 'after':page['after']}
        self.assertEqual(cc.chat_page(self.project, self.foreground, **cursor)['after'], len(prefix))
        with path.open('ab') as output:
            output.write(b'"}\n')
        text = '后续' * 20000
        self.append_native(text)
        follow = cc.chat_page(self.project, self.foreground, **cursor)
        self.assertEqual(follow['after'], path.stat().st_size)
        self.assertEqual([m['text'] for m in follow['messages']], [text])
        self.assertTrue(cc.input_confirmed(self.project, self.foreground, cursor, text))

        # A different project may replace the log without changing its length or mtime.
        stamp = path.stat().st_mtime_ns
        other = path.with_suffix('.new')
        other.write_bytes(path.read_bytes().replace(b'workspace', b'elsewhere'))
        os.utime(other, ns=(stamp, stamp))
        other.replace(path)
        self.assertEqual(cc.chat_page(self.project, self.foreground)['messages'], [])

    def test_inline_suggestion_at_empty_cursor_allows_chat_and_idle_github_delivery(self):
        store=self.delivery_fixture(1)
        # Full frame from a named session: absolute jumps, a dim suggestion,
        # an MCP footer and the final cursor restore before input-mode flags.
        frame={'screen':('先前的回复\x1b[18;41H✔ done\r\n\x1b[38;5;244m──────── 示例 ─\r\n'
                         '\x1b[m❯\xa0\x1b[2m继续\r\n\x1b[38;5;244;22m──────────────'
                         '\x1b[22;3H\x1b[38;5;220m⏵⏵ auto mode on · 3 MCP tasks'
                         '\x1b[20;3H\x1b[m\x1b>\x1b[?1l\x1b[?2004h\x1b[?1003h\x1b[?1006h')}
        original=cc.rpc
        def rpc(action,key,data=None):
            if action=='cc-screen':
                return dict(frame)
            return original(action,key,data)
        with patch.object(cc,'rpc',side_effect=rpc):
            self.assertTrue(self.command('screen')['prompt_ready'])
            with patch.object(cc.time,'time',return_value=100):
                self.assertTrue(self.command('message',text='我自己输入的文字')['accepted'])
            self.assertEqual(self.sent,['我自己输入的文字'])
            self.tick(102)
            self.assertEqual(len(self.sent),2)
            self.assertIn(self.watch,self.sent[1])
            self.assertEqual(store.owner_status(self.watch)['unconfirmed'],1)

    def test_inline_suggestion_requires_the_input_start_and_no_draft_or_approval(self):
        info=self.reopen()
        template='\x1b[6;1H─────\r\n❯ {}\r\n─────\x1b[10;1H{}\x1b[{}H\x1b[m'
        hint='\x1b[2m下一步'
        self.assertTrue(cc.prompt_ready(template.format('\x1b[2mnext step','','7;3')))
        for text,footer,cursor in [
            (hint,'','7;5'),(hint,'','6;3'),(hint,'Enter to confirm','7;3'),
            (hint,'Esc to cancel','7;3'),('真实草稿','','7;3'),
            ('已输入'+hint,'','7;3'),(hint+'\x1b[22m已有内容','','7;3'),
        ]:
            frame={'screen':template.format(text,footer,cursor)}
            with self.subTest(text=text,footer=footer,cursor=cursor),patch.object(cc,'rpc',return_value=frame) as rpc:
                self.assertFalse(cc.automatic_prompt(info,frame))
                self.assertFalse(self.command('message',text='保留草稿')['accepted'])
                rpc.assert_called_once_with('cc-screen',self.terminal)

    def test_native_housekeeping_is_not_human_chat_or_a_delivery_receipt(self):
        self.append_native('真实文字')
        first=cc.chat_page(self.project,self.foreground)
        cursor={'source':first['source'],'after':first['after']}
        self.append_native('内部压缩内容',isCompactSummary=True,isVisibleInTranscriptOnly=True)
        self.append_native('<command-name>/model</command-name><command-message>model</command-message><command-args></command-args>')
        self.append_native('<local-command-stdout>Set model to \x60Opus 5.6\x60 and saved as your default for new sessions</local-command-stdout>')
        self.append_native('<task-notification><task-id>x</task-id><status>completed</status><result>secret</result></task-notification>',origin={'kind':'task-notification'})
        self.append_native('<task-notification><summary>cannot follow</summary></task-notification>',origin={'kind':'task-notification'})
        quote='<task-notification><task-id>sample</task-id></task-notification>'
        self.append_native(quote,origin={'kind':'human'})
        rows=cc.chat_page(self.project,self.foreground,**cursor)['messages']
        self.assertEqual([(r['kind'],r['text']) for r in rows],[
            ('notice','上下文已压缩'),('notice','模型已切换为 Opus 5.6'),
            ('notice','暂时无法跟踪后台任务，Claude 会继续检查'),('user',quote)])
        self.assertEqual(cc.chat_page(self.project,self.foreground)['messages'][1:],rows)
        self.assertFalse(cc.input_confirmed(self.project,self.foreground,cursor,'内部压缩内容'))

    def test_native_write_returns_first_paint_and_never_retries_input_on_preview_failure(self):
        self.reopen()
        with patch.object(cc,'rpc',side_effect=[{'accepted':True},{'screen':None},
                {'revision':8,'screen':'Select model'},{'accepted':True},RuntimeError('lost preview')]) as rpc:
            result=self.command('write',data='\x1b[A',preview=7)
            self.assertEqual(result['preview']['revision'],8)
            self.assertEqual(self.command('write',data='\r',preview=8),{'accepted':True})
            self.assertEqual([c.args[2] for c in rpc.call_args_list if c.args[0]=='cc-write'],[b'\x1b[A',b'\r'])

    def test_chat_submits_one_paste_only_at_an_empty_native_prompt(self):
        self.info=self.reopen()
        frame={'screen':'提示\x1b[9;1H─────\r\n❯\xa0\x1b[7m \r\n─────\x1b[12;3H? for shortcuts'}
        with patch.object(cc,'rpc',return_value=frame) as rpc:
            self.assertTrue(cc.submit_message(self.info,'你好\n第二行')['accepted'])
            self.assertEqual(rpc.call_args.args,('cc-write',self.terminal,'\x1b[200~你好\n第二行\x1b[201~\r'.encode()))
            frame['screen']='UserPromptSubmit operation blocked by hook\x1b[9;1H──────── 监听 GitHub ─\r\n❯\r\n──────────────────\r\n⏵⏵ auto mode on · 3 MCP tasks'
            self.assertTrue(cc.submit_message(self.info,'继续')['accepted'])
            frame['screen']='─────\r\n❯\xa0\x1b[2mTry "edit a file"\r\n─────'
            self.assertTrue(cc.submit_message(self.info,'继续')['accepted'])
            for screen in ('Allow once?\n❯ Yes\n  No','─────\r\n❯ 未发出的内容\r\n─────','Select model',
                           '─────\n❯ Try "edit a file"\n─────','─────\n❯ \x1b[2m真实草稿\n─────',
                           '─────\r\n❯ \r\n─────\r\nEnter to confirm'):
                frame['screen']=screen
                rpc.reset_mock()
                self.assertFalse(cc.submit_message(self.info,'继续')['accepted'])
                rpc.assert_called_once_with('cc-screen',self.terminal)
            with self.assertRaises(ValueError):
                cc.submit_message(self.info,'中止粘贴\x1b[201~\r')

    def test_project_hook_updates_context_and_rejects_changed_dirs(self):
        import cc_hook, weviar_project_session as projects
        self.run.mkdir()
        wb.bridge.save(self.run/'project.json', dict(session=self.foreground, binding={}, extra=[], app=str(wb.ROOT)))
        context=dict(working_directory=str(self.workspace),project={'name':'新的摘要'},directories=[])
        with patch.object(projects,'current',return_value=context), patch('builtins.print') as emit, patch.object(sys,'path',sys.path[:]):
            cc_hook.project_context(self.run,self.foreground)
            self.assertIn('新的摘要',json.loads(emit.call_args.args[0])['hookSpecificOutput']['additionalContext'])
            context['directories'].append(dict(path=str(self.run),access='local',native_available=True))
            cc_hook.project_context(self.run,self.foreground)
            self.assertEqual(json.loads(emit.call_args.args[0])['decision'],'block')

    def test_project_hook_blocks_a_broken_definition_or_incomplete_response(self):
        from http.client import IncompleteRead
        import cc_hook, weviar_project_session as projects
        self.run.mkdir()
        settings=self.run/'project.json'
        wb.bridge.save(settings, dict(session=self.foreground, binding={}, extra=[], app=str(wb.ROOT)))
        with patch.object(projects,'current',side_effect=IncompleteRead(b'')), patch('builtins.print') as emit, patch.object(sys,'path',sys.path[:]):
            cc_hook.project_context(self.run,self.foreground)
            self.assertEqual(json.loads(emit.call_args.args[0])['decision'],'block')
            settings.write_text('{')
            cc_hook.project_context(self.run,self.foreground)
            self.assertEqual(emit.call_count,2)
            self.assertEqual(json.loads(emit.call_args.args[0])['decision'],'block')

    def test_hook_copied_to_session_state_runs_without_the_installation(self):
        self.run.mkdir()
        settings = cc.hook_settings(self.run)
        script = self.run / 'hook.py'
        command = settings['hooks']['UserPromptSubmit'][0]['hooks'][0]['command']
        self.assertIn(str(script), command)
        for event, name, sid in (('UserPromptSubmit', 'activity.json', self.foreground),
                                 ('StopFailure', 'limit.json', self.background)):
            payload = {'session_id':sid,'hook_event_name':event,'error':'rate_limit'}
            subprocess.run([sys.executable,'-I','-B',str(script),'hook',str(self.run)], cwd=self.run,
                           input=json.dumps(payload), text=True, check=True, timeout=10)
            self.assertEqual(cc.run_event({'run':str(self.run),'session':sid},name)['session'], sid)
        self.assertFalse((self.run/'sessions'/self.foreground/'limit.json').exists())
