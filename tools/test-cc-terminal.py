"""Exercise both native history pickers with a disposable account and a loopback model fixture."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from unittest.mock import patch


class Model(BaseHTTPRequestHandler):
    def log_message(self,*args):
        pass

    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers.get('Content-Length',0))))
        messages = payload.get('messages',[])
        last = json.dumps(messages[-1:] or [],ensure_ascii=False)
        answer = 'Fixture reply'
        for marker, response in [('LegacyHistoryFixture','LegacyAnswerOne'),('LegacySecondQuestion','LegacyAnswerTwo'),
                                 ('OrdinaryTerminalContinuation','TerminalAnswerThree')]:
            if marker in last:
                answer = response
                break
        reply={'id':'msg_fixture','model':'claude-sonnet-4-6','role':'assistant','type':'message',
               'content':[], 'stop_reason':None,'stop_sequence':None,'usage':{'input_tokens':3,'output_tokens':1}}
        if 'count_tokens' in self.path:
            data=b'{"input_tokens":3}'
            content='application/json'
        else:
            if answer == 'TerminalAnswerThree':
                self.server.continuation_messages = messages
            events=[('message_start',{'message':reply}),('content_block_start',{'index':0,'content_block':{'type':'text','text':''}}),
                    ('content_block_delta',{'index':0,'delta':{'type':'text_delta','text':answer}}),
                    ('content_block_stop',{'index':0}),('message_delta',{'delta':{'stop_reason':'end_turn','stop_sequence':None},'usage':{'output_tokens':1}}),
                    ('message_stop',{})]
            data=''.join('event: '+evt+'\ndata: '+json.dumps({'type':evt,**body})+'\n\n' for evt,body in events).encode()
            content='text/event-stream'
        self.send_response(200);self.send_header('Content-Type',content);self.send_header('Content-Length',str(len(data)))
        self.end_headers();self.wfile.write(data)


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--claude',required=True,type=Path)
    parser.add_argument('--terminal',required=True,type=Path)
    args=parser.parse_args()
    sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
    with tempfile.TemporaryDirectory(prefix='cc-picker-test-') as scratch:
        base=Path(scratch)
        project=base/'test project';project.mkdir()
        model=ThreadingHTTPServer(('127.0.0.1',0),Model)
        threading.Thread(target=model.serve_forever,daemon=True).start()
        # No inherited account, key, session, MCP, plugin or user configuration.
        keep={k:os.environ[k] for k in ('PATH','SYSTEMROOT','WINDIR','TMP','TEMP','LANG') if k in os.environ}
        os.environ.clear()
        os.environ.update(keep,HOME=scratch,USERPROFILE=scratch,CLAUDE_CONFIG_DIR=str(base/'.claude'),
            CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC='1',DISABLE_AUTOUPDATER='1',DISABLE_TELEMETRY='1',
            ANTHROPIC_API_KEY='sk-ant-synthetic-cc-fixture',ANTHROPIC_BASE_URL=f'http://127.0.0.1:{model.server_port}',
            ANTHROPIC_MODEL='claude-sonnet-4-6',WEVIA_CLAUDE_STATE=str(base/'state'),
            WEVIA_CLAUDE_CLI=str(args.claude.resolve()),WEVIA_SESSION_PROGRAM=str(args.terminal.resolve()))
        config=base/'.claude';config.mkdir()
        fixture={'hasCompletedOnboarding':True,'theme':'dark','projects':{str(project):{'hasTrustDialogAccepted':True}},
                 'customApiKeyResponses':{'approved':[os.environ['ANTHROPIC_API_KEY'][-20:]],'rejected':[]}}
        for path in (base/'.claude.json',config/'.claude.json'):
            path.write_text(json.dumps(fixture),encoding='utf-8')
        import cc_terminal as cc
        import workbench as wb
        wb.initialize()
        pid=wb.register(str(project))['id']
        keys=[]
        def screen(key):
            frame=cc.rpc('cc-screen',key)
            return re.sub(r'\x1b\[[0-?]*[ -/]*[@-~]', ' ',frame.get('screen',''))
        def wait_for(key,pattern):
            end=time.monotonic()+24
            while time.monotonic()<end:
                value=screen(key)
                if re.search(pattern,value,re.I):return value
                time.sleep(.15)
            raise AssertionError('Missing '+pattern+' on synthetic screen: '+repr(value[-1800:]))
        def start_cli(argv):
            # Use an ordinary CLI environment for the independent terminal picker.
            program=args.claude.resolve()
            if os.name=='posix':
                argv=['-u','CLAUDE_CODE_FORCE_SESSION_PERSISTENCE','-u','WEVIA_CLAUDE_STATE',str(program),*argv]
                program=Path('/usr/bin/env')
            result=cc.rpc('cc-open',uuid.uuid4().hex[:16],{'program':str(program),'cwd':str(project),
                'argv':argv,'rows':35,'cols':110})
            keys.append(result['id'])
            return result['id']
        def text(key,message):
            cc.rpc('cc-write',key,message.encode());time.sleep(.4);cc.rpc('cc-write',key,b'\r')
        def chat(view,message):
            key=view['terminal']
            end=time.monotonic()+10
            while not cc.prompt_ready(cc.rpc('cc-screen',key).get('screen')) and time.monotonic()<end:
                time.sleep(.1)
            receipt=cc.operate(pid,dict(action='message',session=view['session'],terminal=key,text=message))
            assert receipt.get('accepted'), repr(screen(key)[-850:])
        def stop(key):
            if cc.rpc('cc-stop',key).get('ended'):
                return
            text(key,'/exit')
            end=time.monotonic()+8
            while time.monotonic()<end:
                if cc.rpc('cc-screen',key).get('ended'):return
                time.sleep(.1)
            raise AssertionError('Native CLI did not exit: '+screen(key)[-800:])
        try:
            sid=str(uuid.uuid4())
            view=cc.open_session(pid,sid,True,35,110);key=view['terminal'];keys.append(key)
            assert cc.open_session(pid,sid,False,35,110)['terminal']==key
            wait_for(key,r'shortcuts|for commands|what.*work|Claude Code\s+v')
            assert cc.active_cli(sid), 'Live CLI not recognized'
            # Simulate restart after PTY creation, before persisting the RPC reply.
            wb.bridge.save(cc.record(view['route']),{k:view[k] for k in ('route','session','run')})
            row,=cc.running_sessions()
            assert row['terminal']==key
            assert cc.open_session(pid,sid,False,35,110,terminal=key)==view
            chat(view,'WebHistoryFixture')
            wait_for(key,'Fixture reply')
            transcript=next(config.glob('projects/*/'+sid+'.jsonl'))
            end=time.monotonic()+12
            while time.monotonic()<end and 'Fixture reply' not in transcript.read_text():time.sleep(.15)
            assert 'Fixture reply' in transcript.read_text()
            history=cc.chat_page(pid,sid)
            assert {'WebHistoryFixture','Fixture reply'} <= {m['text'] for m in history['messages']}
            activity=Path(view['run'])/'sessions'/sid/'activity.json'
            end=time.monotonic()+8
            while time.monotonic()<end and wb.read(activity,{}).get('event')!='UserPromptSubmit':
                time.sleep(.1)
            assert wb.read(activity,{}).get('session')==sid and wb.read(activity,{})['event']=='UserPromptSubmit'
            cc.hook(Path(view['run']),{'hook_event_name':'StopFailure','error':'rate_limit','session_id':sid})
            with patch('subscription.query') as usage:
                usage.return_value={'usage':{'five_hour':{'utilization':100,'resets_at':time.time()+15}}}
                cc.resume_limit(view['route'],view)
                waiting=wb.read(Path(view['run'])/'waiting.json')
                assert waiting, {name:cc.run_event(view,name) for name in ('activity.json','limit.json')}
                wb.bridge.save(Path(view['run'])/'waiting.json',{**waiting,'after':time.time()-1})
                usage.return_value={'usage':{'five_hour':{'utilization':0},'seven_day':{'utilization':20}}}
                end=time.monotonic()+12
                while time.monotonic()<end and wb.DEFAULT_RESUME_PROMPT not in transcript.read_text():
                    cc.resume_limit(view['route'],view)
                    time.sleep(.15)
            assert wb.DEFAULT_RESUME_PROMPT in transcript.read_text(), (
                cc.bound_foreground(view).get('status'), wb.read(Path(view['run'])/'waiting.json'),
                repr(cc.rpc('cc-screen',key).get('screen','')[-700:]))
            cc.resume_limit(view['route'],view)
            assert wb.read(Path(view['run'])/'handled.json')['id']==waiting['id']
            # Recreate the dashboard monitor without touching a real Webhook or account.
            import dashboard
            import github_events
            repo='fixture/repo'
            cfg=dict(repository_id=123,secret='synthetic',events=['issues'])
            wb.bridge.save(wb.STATE/github_events.CONFIG,{repo:cfg})
            with patch.object(dashboard,'GITHUB_RECEIVER',object()):
                task=dashboard.github_owner_operation('watch',dict(id=pid,session=sid,repo=repo,
                    request_id=uuid.uuid4().hex,event='issues',mode='continuous'))
            delivery=str(uuid.uuid4())
            store=github_events.Store(wb.STATE)
            store.accept(repo,cfg,delivery,'issues',{'action':'opened','issue':{'number':7}})
            end=time.monotonic()+15
            while time.monotonic()<end and store.owner_status(task['id'])['pending']:
                for event in store.native_heads():
                    cc.offer_native_event(store,event)
                store=github_events.Store(wb.STATE)
                time.sleep(.15)
            assert store.owner_status(task['id'])['delivered']==1,store.owner_status(task['id'])
            rows=cc.chat_page(pid,sid)['messages']
            assert sum(m['kind']=='user' and delivery in m['text'] for m in rows)==1
            print('GitHub event reached the original interactive Claude CLI and was logged exactly once.',flush=True)
            stop(key)
            native=start_cli(['--resume'])
            wait_for(native,'WebHistoryFixture|Space to preview')
            cc.rpc('cc-write',native,b'\r');wait_for(native,'Fixture reply')
            try:
                cc.open_session(pid,sid,False,35,110)
            except ValueError as exc:
                assert '另一个 Claude 终端' in str(exc)
            else:
                raise AssertionError('Web opened a second writer for the active CLI session')
            text(native,'TerminalFollowupFixture');wait_for(native,'TerminalFollowupFixture')
            transcript=next(config.glob('projects/*/'+sid+'.jsonl'))
            end=time.monotonic()+12
            while time.monotonic()<end and 'TerminalFollowupFixture' not in transcript.read_text():time.sleep(.15)
            assert 'TerminalFollowupFixture' in transcript.read_text()
            stop(native)
            assert sid in {x['session_id'] for x in wb.sessions.catalog(pid,True)['sessions']}
            again=cc.open_session(pid,sid,False,35,110);keys.append(again['terminal'])
            wait_for(again['terminal'],'TerminalFollowupFixture')
            tail=cc.chat_page(pid,sid,after=history['after'],source=history['source'])
            assert 'TerminalFollowupFixture' in [m['text'] for m in tail['messages']]
            chat(again,'/model')
            wait_for(again['terminal'],r'(select|choose).{0,12}model')
            cc.rpc('cc-write',again['terminal'],b'\x1b')
            followup='网页继续对话\n保留换行'+'长消息测试'*420
            chat(again,followup)
            end=time.monotonic()+12
            while time.monotonic()<end:
                rows=cc.chat_page(pid,sid,after=tail['after'],source=tail['source'])['messages']
                if followup in [m['text'] for m in rows] and rows[-1]['kind']=='assistant':break
                time.sleep(.2)
            assert followup in [m['text'] for m in rows] and rows[-1]['kind']=='assistant',rows
            print('Web -> ordinary CLI picker -> web, same session ID and terminal follow-up: OK',flush=True)
            stop(again['terminal'])
            old=str(uuid.uuid4())
            from remote_session import user_input
            for flag,prompt in [('--session-id','LegacyHistoryFixture'),('--resume','LegacySecondQuestion')]:
                wire=user_input({'id':str(uuid.uuid4()),'text':prompt},{'session_id':old})
                command=[str(args.claude.resolve()),'-p','--input-format','stream-json','--output-format',
                         'stream-json','--verbose','--include-partial-messages','--replay-user-messages',
                         '--permission-prompt-tool','stdio',flag,old]
                subprocess.run(command,cwd=project,input=(json.dumps(wire)+'\n').encode(),
                               stdout=subprocess.PIPE,stderr=subprocess.PIPE,timeout=45,check=True)
            original=next(config.glob('projects/*/'+old+'.jsonl'))
            before=original.read_bytes()
            assert old in {x['session_id'] for x in wb.sessions.catalog(pid,True)['sessions']}
            picker=start_cli(['--resume'])
            wait_for(picker,'Space to preview')
            cc.rpc('cc-write',picker,b'Legacy')
            wait_for(picker,'No sessions match')
            cc.rpc('cc-write',picker,b'\x1b');time.sleep(.2);cc.rpc('cc-write',picker,b'\x1b')
            import cc_history_migration
            staging=base/'staging';staging.mkdir()
            report=cc_history_migration.stage(original,staging)
            assert report['session_id']==old and report['messages']=={'user':2,'assistant':2},report
            assert original.read_bytes()==before
            candidate=(staging/original.name).read_bytes()
            a=before.splitlines(keepends=True);b=candidate.splitlines(keepends=True)
            n=report['changed_line']-1
            assert len(a)==len(b) and a[:n]==b[:n] and a[n+1:]==b[n+1:]
            assert json.loads(b[n])=={**json.loads(a[n]),'entrypoint':'cli'}
            # Only this temporary test account places the staged copy in a native store.
            (staging/original.name).replace(original)
            picker=start_cli(['--resume'])
            wait_for(picker,'Space to preview')
            cc.rpc('cc-write',picker,b'Legacy')
            wait_for(picker,r'❯\s*Legacy(?:HistoryFixture|SecondQuestion)')
            cc.rpc('cc-write',picker,b'\r')
            wait_for(picker,'Space to preview|LegacyAnswerTwo')
            if 'space to preview' in screen(picker).lower():
                cc.rpc('cc-write',picker,b'\r')
            wait_for(picker,'LegacyAnswerTwo')
            assert cc.active_cli(old)
            text(picker,'OrdinaryTerminalContinuation')
            wait_for(picker,'TerminalAnswerThree')
            stop(picker)
            assert original.read_bytes().startswith(candidate)
            new_records=[json.loads(line) for line in original.read_bytes()[len(candidate):].splitlines()]
            assert [(r['type'],r['sessionId']) for r in new_records if r['type'] in ('user','assistant')]==[('user',old),('assistant',old)]
            context=[(r['role'],json.dumps(r['content'],ensure_ascii=False)) for r in model.continuation_messages]
            pos=0
            for role,marker in [('user','LegacyHistoryFixture'),('assistant','LegacyAnswerOne'),('user','LegacySecondQuestion'),
                                ('assistant','LegacyAnswerTwo'),('user','OrdinaryTerminalContinuation')]:
                pos=next(i for i in range(pos,len(context)) if context[i][0]==role and marker in context[i][1])+1
            print('Legacy print transcript: hidden before, selected by ordinary picker after staging; '
                  'original ID, all four original messages and their order verified; third turn appended.',flush=True)
        finally:
            for key in keys:
                try:cc.rpc('cc-stop',key)
                except (ValueError,RuntimeError,OSError):pass
            marker=Path(cc.environment()['WORKBENCH_TERMINAL_HOME'])/'server.pid'
            if marker.exists():os.kill(int(marker.read_text()),signal.SIGTERM)
            model.shutdown();model.server_close()


if __name__=='__main__':
    main()
