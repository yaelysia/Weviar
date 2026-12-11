import json
import tempfile
import uuid
from pathlib import Path
import unittest
from unittest.mock import patch

import cc_terminal as cc
import dashboard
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
                    'auto_resume_on_limit':True,'quota_resume_prompt':'继续'}),patch.object(cc,'rpc',return_value={}) as rpc, \
                    patch.object(cc,'foreground',return_value={'sessionId':'original'}), \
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
        self.foreground = str(uuid.uuid4())
        self.background = str(uuid.uuid4())
        self.terminal = '1234567890abcdef'
        self.pid = 301
        for context in (
            patch.object(wb, 'STATE', root/'state'), patch.object(wb, 'NODE_STATE', str(root/'state')),
            patch.object(cc, 'marker_dir', return_value=self.markers),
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

    def marker(self, pid, sid, kind):
        wb.bridge.save(self.markers/f'{pid}.json', dict(
            sessionId=sid, pid=pid, procStart=1234, kind=kind, cwd=str(self.workspace)))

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
        store = self.workspace.parent/'native'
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

    def test_chat_submits_one_paste_only_at_an_empty_native_prompt(self):
        frame={'screen':'提示\x1b[9;1H─────\r\n❯\xa0\x1b[7m \r\n─────\x1b[12;3H? for shortcuts'}
        with patch.object(cc,'rpc',return_value=frame) as rpc:
            self.assertTrue(cc.submit_message(self.info,'你好\n第二行')['accepted'])
            self.assertEqual(rpc.call_args.args,('cc-write',self.terminal,'\x1b[200~你好\n第二行\x1b[201~\r'.encode()))
            for screen in ('Allow once?\n❯ Yes\n  No','─────\r\n❯ 未发出的内容\r\n─────','Select model',
                           '─────\r\n❯ \r\n─────\r\nEnter to confirm'):
                frame['screen']=screen
                rpc.reset_mock()
                self.assertFalse(cc.submit_message(self.info,'继续')['accepted'])
                rpc.assert_called_once_with('cc-screen',self.terminal)
            with self.assertRaises(ValueError):
                cc.submit_message(self.info,'中止粘贴\x1b[201~\r')
