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
            cc.operate(self.project,dict(action='cancel-wait',session=self.foreground,terminal=self.terminal))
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
            with self.assertRaisesRegex(ValueError,'打开原会话'):
                dashboard.github_owner_operation('watch',{**args,'session':self.background,'request_id':'a'*32})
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
            self.assertEqual(store.owner_status(task)['unconfirmed'],1)
            self.assertIsNone(store.claim(self.route,self.foreground))
            self.append_native(writes[0],type='assistant')
            self.append_native(writes[0],isSidechain=True)
            offer()
            self.assertEqual(store.owner_status(task)['delivered'],0)
            self.append_native(writes[0])
            offer()
            self.assertEqual(store.owner_status(task)['delivered'],1)
            stale,=store.native_heads()
            store.owner_cancel(task)
            cc.offer_native_event(store,stale)
            self.assertEqual(len(writes),1)
            self.assertEqual(json.loads(writes[0].split('\n',1)[1])['issue']['number'],1)

    def delivery_fixture(self, count=1):
        self.reopen()
        cfg={'repository_id':321,'events':['issues'],'secret':'fixture'}
        wb.bridge.save(wb.STATE/github_events.CONFIG,{'example/project':cfg})
        store=github_events.Store(wb.STATE)
        self.watch=store.submit(self.route,self.foreground,dict(repo='example/project',event='issues',mode='continuous'))['taskId']
        for i in range(count):
            store.accept('example/project',cfg,str(uuid.uuid4()),'issues',{'action':'opened','issue':{'number':i+1}})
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

    def tick(self, when):
        with patch.object(cc.time,'time',return_value=when):
            store=github_events.Store(wb.STATE)
            for row in store.native_heads():cc.offer_native_event(store,row)

    def review(self, entry, decision):
        return cc.operate(self.project,dict(action='review-notification',session=self.foreground,
            terminal=self.terminal,sequence=entry['sequence'],attempt=entry['attempt'],decision=decision))['status']

    def test_timeout_frees_next_event_and_late_receipt_clears_review_without_replay(self):
        store=self.delivery_fixture(2)
        self.tick(100)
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

    def test_skip_only_one_review_and_cancel_invalidates_remaining_actions(self):
        store=self.delivery_fixture(2)
        self.tick(100)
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

    def test_chat_submits_one_paste_only_at_an_empty_native_prompt(self):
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
