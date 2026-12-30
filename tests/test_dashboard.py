"""Runnable project/MCP checks. Uses synthetic processes, never calls Claude."""
import json
import io
import os
import queue
from contextlib import ExitStack, contextmanager, redirect_stdout
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import bridge
import dashboard as ui
import remote_session as rs
import workbench as wb
import project_context
import verification
import uuid
import live_updates as live
import sync_merge as sync
import git_history
from tests import wait_for as poll
from tests.ports import http_server

REAL_REMOTE_FOLLOW = live.RemoteFollow


META = {'io.modelcontextprotocol/protocolVersion': ui.PROTOCOL,
        'io.modelcontextprotocol/clientCapabilities': {'extensions': {ui.TASKS: {}}}}


CONSOLE_AUTH = {'X-Wevia-Console': 'fixture-console-credential'}


def console_server():
    return http_server(ui.Handler, credential=CONSOLE_AUTH['X-Wevia-Console'])


def write_headers(base):
    return {**CONSOLE_AUTH, 'X-Workspace-Token': ui.CSRF, 'Origin': base.replace('http:', 'https:')}


@contextmanager
def cli_process(program, *args):
    """Keep the platform's actual process owner, but never launch an installed CLI."""
    target = 'wevia_windows_job.JobProcess' if os.name == 'nt' else 'subprocess.Popen'
    if os.name == 'nt':
        from wevia_windows_job import JobProcess as launch
    else:
        launch = subprocess.Popen

    def start(argv, **options):
        if program is None:
            return SimpleNamespace(pid=999999, stdin=io.BytesIO(), poll=lambda:0, returncode=0, close_job=lambda:None)
        return launch([sys.executable, '-u', '-c', program, *args], **options)

    with patch.dict(os.environ, WEVIA_CLAUDE_CLI='fixture-only-no-fallback'), patch(target, side_effect=start) as calls:
        yield calls


@contextmanager
def running_worker(control, program):
    """The caller sets up the workspace and the launch record before any input can be read."""
    errors = []

    def run():
        try:
            rs.worker(control/'launch.json')
        except BaseException as error:
            errors.append(error)

    with cli_process(program) as calls:
        thread = threading.Thread(target=run)
        thread.start()
        try:
            yield thread, calls
        finally:
            (control/'stop').touch()
            thread.join(12)
            if thread.is_alive():
                raise AssertionError('worker did not stop')
            if errors:
                raise errors[0]


class Workbench:
    """一个测试独享的协作台，所有临时目录和替换按获取顺序的逆序释放。"""
    def open(self, stack):
        self.stack = stack
        self.base = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='project-workbench-check-')))
        self.override(wb, 'STATE', self.base / 'state')
        self.override(wb, 'WATCH_EVENTS', {})
        self.override(wb, 'QUOTA_CHECKERS', {})

        class FakeFollow:
            def __init__(self, project_id, offset, wake):self.project_id=project_id;self.offset=offset
            def next(self, timeout=.25):
                value=wb.rpc(self.project_id,'poll',offset=self.offset)
                self.offset=value['offset'];return value
            def close(self):pass
        self.override(live, 'RemoteFollow', FakeFollow)
        (wb.STATE / 'projects').mkdir(parents=True)
        bridge.save(wb.STATE / 'projects.json', {'projects': [], 'selected': None})
        self.workspace = self.base / 'source'
        (self.workspace / 'src').mkdir(parents=True)
        (self.workspace / 'tests').mkdir()
        (self.workspace / 'src/value.txt').write_text('local')
        (self.workspace / 'tests/check.py').write_text(
            "from pathlib import Path\nassert Path('src/value.txt').read_text() == 'v1'\nprint('SNAPSHOT_OK')\n")
        self.project_id = wb.register(str(self.workspace))['id']
        self.cloud = self.base / 'cloud'
        shutil.copytree(self.workspace, self.cloud)
        (self.cloud / 'src/value.txt').write_text('v1')
        c = wb.config(self.project_id)
        c.update(include_paths=['src', 'tests'], automatic_sync=False)
        wb.save_config(self.project_id, c)
        wb.update_state(self.project_id, prepared=True)
        shutil.copytree(self.workspace, wb.folder(self.project_id) / 'baseline')
        return self

    def override(self, *args, **kwargs):
        return self.stack.enter_context(patch.object(*args, **kwargs))

    @contextmanager
    def local_transfers(self):
        with patch.object(wb, 'rpc', side_effect=self.capture), \
                patch.object(bridge, 'transfer', side_effect=self.transfer) as transfer:
            yield transfer

    def capture(self, project_id, op, **values):
        if op=='git_sync_action':return git_history.action(self.cloud,values['action'],values.get('expected'),values.get('target'),values.get('allow_unrelated',False),values.get('object_format'),values.get('import_refs'))
        if op == 'sync_apply':
            with patch.object(rs, 'root_paths', return_value=(self.base, self.cloud, self.base / 'control')):
                return rs.dispatch({'root': str(self.base), 'op': op, **values})
        if op == 'release':
            return {'released':True}
        if op != 'capture':
            raise AssertionError(f'意外的协作台操作 {op}')
        target = self.base / values['snapshot']
        shutil.copytree(self.cloud, target)
        git=git_history.describe(self.cloud) if (self.cloud/'.git').exists() else {'available':False,'nested':False,'reason':'No Git in fixture'}
        return {'path': str(target), 'files': 2,'git_state':git}

    def transfer(self, source, destination, host, *args, **kwargs):
        source = Path(source.removeprefix('workbench-vps:').rstrip('/'))
        destination = Path(destination.rstrip('/'))
        if source.is_file():
            destination.parent.mkdir(parents=True,exist_ok=True)
            shutil.copy2(source,destination);return
        if kwargs.get('delete') and destination.exists():
            shutil.rmtree(destination)
        shutil.copytree(source, destination, dirs_exist_ok=True)

    def legacy_job(self, arguments=None, route=None, capture=None):
        """Write the on-disk request of a validation accepted before retirement."""
        route = route or self.project_id
        c = {**wb.config(route), 'test_timeout_seconds': 1800,
             'validation_python': sys.executable, 'validation_env': {}}
        check = verification.stored_check(c, arguments if arguments is not None else {
            'name': '快照检查', 'argv': [sys.executable, '-B', 'tests/check.py'],
        })
        job_id = 'j_' + uuid.uuid4().hex[:24]
        path = wb.runtime_folder(route) / 'validations' / job_id
        path.mkdir(parents=True)
        session = wb.state(route)
        worktree = check.get('worktree')
        snapshot = (capture or self.capture)(route, 'capture', snapshot=job_id, data_paths=c['data_paths'],
                                             **({'worktree': worktree} if worktree else {}))
        stamp = wb.now()
        job = {'id': job_id, 'name': check['name'], 'status': 'working', 'stage': 'queued',
               'created_at': stamp, 'updated_at': stamp, 'session_id': session.get('session_id'),
               'route_id': route, 'project_id': wb.sessions.project_id(route)}
        bridge.save(path / 'status.json', job)
        bridge.save(path / 'request.json', {'config': c, 'check': check, 'capture': snapshot,
                                            'remote_project': worktree or session['remote_root'] + '/project'})
        wb.mark_validation_snapshot(route, path)
        return job

    def fixed_data_fixture(self):
        data=self.workspace/'fixed-data';(data/'Config').mkdir(parents=True)
        (data/'Config/input.json').write_text('{"value":42}\n')
        c=wb.config(self.project_id);c['data_paths']=['fixed-data'];wb.save_config(self.project_id,c)
        return data

    def limit_fixture(self, window='five_hour', status='rejected'):
        events=[{'type':'rate_limit_event','rate_limit_info':{'status':status,'rateLimitType':window,'resetsAt':1300,'isUsingOverage':False}},
                {'type':'assistant',**({'error':'rate_limit'} if status=='rejected' else {}),'message':{'content':[{'type':'text','text':'limit reached'}]}},
                {'type':'result','uuid':'quota-terminal','is_error':False}]
        wb.update_state(self.project_id,parsed_offset=0,quota_error_seen=False,quota_wait=None,last_rate_limit=None)
        (wb.folder(self.project_id)/'stream.jsonl').write_text(''.join(json.dumps(e)+'\n' for e in events))
        with patch.object(wb.time,'time',return_value=1000):wb.parse_stream(self.project_id)

    def merge_inputs(self, path, base, local, cloud):
        for root, data in ((wb.baseline_path(self.project_id), base), (self.workspace, local), (self.cloud, cloud)):
            file = root / path
            if data is None:
                file.unlink(missing_ok=True)
            else:
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(data.encode() if isinstance(data, str) else data)
                file.chmod(0o644)


def resources(case):
    stack = ExitStack()
    case.addCleanup(stack.close)
    return stack


def workbench(case):
    return Workbench().open(resources(case))


class ProjectCase(unittest.TestCase):
    def setUp(self):
        self.fixture = workbench(self)
        self.project = self.fixture.project_id


class SyncCase(ProjectCase):
    def setUp(self):
        super().setUp()
        self.local, self.cloud = self.fixture.workspace, self.fixture.cloud
        self.fixture.stack.enter_context(self.fixture.local_transfers())


class WorkbenchCheck(Workbench, unittest.TestCase):
    def setUp(self):
        self.open(resources(self))

    def rpc(self, method, **params):
        return ui.rpc_response(self.project_id, {'jsonrpc':'2.0','id':1,'method':method,
                                                  'params':{'_meta':META,**params}})

    def test_project_identity_settings_and_message_queue(self):
        self.assertEqual(wb.register(str(self.workspace))['id'], self.project_id)
        self.assertEqual(len(wb.projects()), 1)
        c = wb.config(self.project_id)
        c['system_prompt'] = 'custom project instructions'
        self.assertEqual(wb.save_config(self.project_id,c)['system_prompt'],c['system_prompt'])
        self.assertNotIn('max_rounds',c)
        with patch.object(wb,'ensure_watch') as watch:
            message = wb.send(self.project_id,'继续完善项目')
            watch.assert_called_once_with(self.project_id)
        queued = wb.read(wb.folder(self.project_id)/'outbox'/(message['id']+'.json'))
        self.assertEqual(queued['text'],'继续完善项目')
        self.assertEqual(wb.state(self.project_id)['phase'],'queued')
        self.assertIn(message['id'],wb.overview(self.project_id)['pending_message_ids'])
        c['system_prompt']=''
        self.assertEqual(wb.save_config(self.project_id,c)['system_prompt'],'')

    def test_message_tail_reads_recent_complete_unicode_records_without_scanning_history(self):
        records=[{'id':str(i),'kind':'assistant','text':'中文🙂'*20} for i in range(4000)]
        path=wb.folder(self.project_id)/'messages.jsonl'
        path.write_text(''.join(json.dumps(row,ensure_ascii=False)+'\n' for row in records))
        original=Path.open;bytes_read=[]
        class Tracked:
            def __init__(self,file):self.file=file
            def __getattr__(self,name):return getattr(self.file,name)
            def __enter__(self):return self
            def __exit__(self,*args):self.file.close()
            def read(self,*args):
                data=self.file.read(*args);bytes_read.append(len(data));return data
        def opened(file,*args,**kwargs):
            handle=original(file,*args,**kwargs)
            return Tracked(handle) if file==path else handle
        with patch.object(Path,'open',autospec=True,side_effect=opened):
            self.assertEqual(wb.messages(self.project_id),records[-200:])
        self.assertLess(sum(bytes_read),path.stat().st_size//2)
        long={'id':'long','text':'中文🙂'*50000}
        with path.open('a') as out:out.write(json.dumps(long,ensure_ascii=False))
        self.assertEqual(wb.messages(self.project_id,3),records[-2:]+[long])
        with path.open('a') as out:out.write('\n{"partial":')
        self.assertEqual(wb.messages(self.project_id,3),records[-2:]+[long])

    def test_job_cache_observes_atomic_replacements_and_does_not_share_mutable_results(self):
        job=wb.runtime_folder(self.project_id)/'validations'/('j_'+'a'*24);job.mkdir(parents=True)
        value={'id':job.name,'created_at':wb.now(),'status':'working','name':'first'}
        bridge.save(job/'status.json',value);wb._cached_json.cache_clear()
        first=wb.jobs(self.project_id);first[0]['name']='caller edit'
        self.assertEqual(wb.jobs(self.project_id)[0]['name'],'first')
        self.assertGreater(wb._cached_json.cache_info().hits,0)
        value.update(status='completed',name='new result');bridge.save(job/'status.json',value)
        self.assertEqual(wb.jobs(self.project_id)[0]['name'],'new result')

    def test_stream_token_deltas_commit_once_and_partial_lines_resume_without_duplication(self):
        path=wb.folder(self.project_id)/'stream.jsonl'
        event={'type':'stream_event','event':{'type':'content_block_delta','delta':{'type':'text_delta','text':'中🙂'}}}
        raw=(json.dumps(event)+'\n').encode()
        path.write_bytes(raw*200+raw[:30])
        writes=[];original=bridge.save
        def save(file,value):
            if file.name=='state.json':writes.append(1)
            return original(file,value)
        with patch.object(bridge,'save',side_effect=save):
            wb.parse_stream(self.project_id)
            self.assertEqual(len(writes),1)
            wb.parse_stream(self.project_id);self.assertEqual(len(writes),1)
            with path.open('ab') as out:out.write(raw[30:])
            wb.parse_stream(self.project_id);self.assertEqual(len(writes),2)
        self.assertEqual(wb.state(self.project_id)['partial_text'],'中🙂'*201)

    def test_remote_follow_pushes_new_bytes_and_resumes_exact_offsets(self):
        import base64,zlib
        control=self.base/'follow-control';control.mkdir()
        bridge.save(control/'session.json',{'phase':'idle','session_id':'same-session','api_version':2,'generation':'same-worker'})
        original=(control/'session.json').read_bytes();frames=queue.Queue();stop=threading.Event();errors=[]
        def run():
            try:rs.follow({'root':'fixture','offset':0},stop.is_set,lambda kind,value:frames.put((kind,value)))
            except BaseException as error:errors.append(error)
        with patch.object(rs,'root_paths',return_value=(self.base,self.cloud,control)),patch.object(rs,'alive',return_value=True):
            thread=threading.Thread(target=run);thread.start()
            try:
                kind,value=frames.get(timeout=2);self.assertEqual(kind,'status');self.assertEqual(value['offset'],0)
                raw='中文🙂\n'.encode();offset=0;received=b''
                for part in (raw[:2],raw[2:]):
                    started=time.monotonic()
                    with (control/'stream.jsonl').open('ab') as log:log.write(part)
                    kind,value=frames.get(timeout=2)
                    self.assertLess(time.monotonic()-started,1)
                    chunk=zlib.decompress(base64.b64decode(value['chunk']));received+=chunk
                    self.assertEqual(value['offset'],offset+len(chunk));offset=value['offset']
                self.assertEqual(received,raw)
                self.assertEqual((control/'session.json').read_bytes(),original)
            finally:
                stop.set();thread.join(2)
        self.assertFalse(thread.is_alive());self.assertEqual(errors,[])
        self.assertEqual(rs.log_chunk(control,offset)['offset'],offset)
        self.assertEqual(zlib.decompress(base64.b64decode(rs.log_chunk(control, 0)['chunk'])), raw)

    def test_remote_feed_transport_reads_frames_without_invoking_claude(self):
        import base64,zlib
        first={'state':{'phase':'idle'},'alive':True,'native':{},'stderr':'','offset':0,'chunk':base64.b64encode(zlib.compress(b'')).decode(),'eof':True}
        raw='原样🙂\n'.encode();data={'offset':len(raw),'chunk':base64.b64encode(zlib.compress(raw)).decode(),'eof':True}
        program="import json,sys;json.loads(sys.stdin.readline());"+';'.join('print('+repr(json.dumps(frame))+',flush=True)' for frame in ({'type':'status','value':first},{'type':'data','value':data}))
        original=subprocess.Popen;commands=[]
        def fake(argv,**kwargs):commands.append(argv);return original([sys.executable,'-u','-c',program],**kwargs)
        with patch.object(live.subprocess,'Popen',side_effect=fake):
            feed=REAL_REMOTE_FOLLOW(self.project_id,0,threading.Event())
            try:
                self.assertTrue(feed.next(3)['alive'])
                value=feed.next(3);self.assertEqual(zlib.decompress(base64.b64decode(value['chunk'])),raw)
                self.assertEqual(value['offset'],len(raw))
            finally:feed.close()
        self.assertEqual(len(commands),1);self.assertIn('python3 -u -c',commands[0][-1])
        self.assertNotIn('/root/.local/bin/claude',' '.join(commands[0]))

    def test_large_output_is_bounded_and_reconnects_at_exact_partial_record_offset(self):
        import base64,zlib,os
        control=self.base/'large-follow';control.mkdir()
        bridge.save(control/'session.json',{'phase':'idle','session_id':'same','api_version':2})
        raw=(json.dumps({'type':'user','message':{'content':base64.b64encode(os.urandom(220000)).decode()}})+'\n').encode()
        (control/'stream.jsonl').write_bytes(raw)
        original=(control/'session.json').read_bytes();frames=[]
        def receive(kind,value):frames.append(value)
        with patch.object(rs,'root_paths',return_value=(self.base,self.cloud,control)),patch.object(rs,'alive',return_value=True):
            rs.follow({'root':'fixture','offset':0},stopping=lambda:len(frames)>=2,on_frame=receive)
            first=b''.join(zlib.decompress(base64.b64decode(frame['chunk'])) for frame in frames)
            self.assertEqual(len(first),128*1024);self.assertNotIn(b'\n',first)
            offset=frames[-1]['offset'];frames=[]
            rs.follow({'root':'fixture','offset':offset},stopping=lambda:bool(frames and frames[-1]['eof']),on_frame=receive)
            rest=b''.join(zlib.decompress(base64.b64decode(frame['chunk'])) for frame in frames)
        self.assertTrue(all(len(zlib.decompress(base64.b64decode(frame['chunk'])))<=64*1024 for frame in frames))
        self.assertEqual(first+rest,raw);self.assertEqual(frames[-1]['offset'],len(raw))
        self.assertEqual((control/'session.json').read_bytes(),original)

        # The same cursor can resume on the node, without packaging SSH sources or starting a reader.
        wb.update_state(self.project_id, stream_offset=len(first))
        with patch.object(wb, 'NODE_STATE', str(wb.STATE)), patch.object(rs, 'root_paths', return_value=(self.base,self.cloud,control)), \
                patch.object(live, 'worker_sources', side_effect=AssertionError), patch.object(rs, 'alive', return_value=True):
            reader = live.subscribe(self.project_id, wb.state(self.project_id), threading.Event())
            pages = [next(reader) for _ in frames]
            reader.close()
        self.assertEqual(b''.join(page['chunk'] for page in pages), rest)
        self.assertEqual(pages[-1]['offset'], len(raw))
        self.assertEqual(pages[-1]['state']['session_id'], 'same')

    def test_follow_reconnect_uses_persisted_offset_without_duplicate_messages(self):
        import base64,zlib
        first=(json.dumps({'type':'assistant','message':{'content':[{'type':'text','text':'一次'}]}})+'\n').encode()
        last=(json.dumps({'type':'result','usage':{'output_tokens':1}})+'\n').encode()
        def frame(data,offset,alive):return {'state':{'phase':'idle' if alive else 'stopped'},'alive':alive,'native':{},'stderr':'','offset':offset,'chunk':base64.b64encode(zlib.compress(data)).decode(),'eof':True}
        replies=[frame(first,len(first),True),subprocess.SubprocessError('connection lost'),frame(last,len(first+last),False)]
        wb.WATCH_EVENTS[self.project_id]=Mock()
        with patch.object(wb,'rpc',side_effect=replies) as rpc,patch.object(wb,'ensure_tunnel'):
            wb.watch(self.project_id)
        self.assertEqual([c.kwargs['offset'] for c in rpc.call_args_list],[0,len(first),len(first)])
        self.assertEqual((wb.folder(self.project_id)/'stream.jsonl').read_bytes(),first+last)
        self.assertEqual(sum(row['text']=='一次' for row in wb.messages(self.project_id)),1)

    def test_sse_stream_pushes_deltas_and_reconciles_external_job_results(self):
        with console_server() as base, urlopen(Request(
                base + '/api/events?id=' + self.project_id, headers=CONSOLE_AUTH), timeout=4) as response:
            def event():
                kind=None;value=None
                while True:
                    line=response.readline().decode().rstrip('\n')
                    if not line:return kind,value
                    if line.startswith('event: '):kind=line[7:]
                    if line.startswith('data: '):value=json.loads(line[6:])
            kind,value=event();self.assertEqual(kind,'snapshot');self.assertEqual(value['csrf'],ui.CSRF)
            started=time.monotonic();wb.update_state(self.project_id,partial_text='即时输出🙂')
            kind,value=event();self.assertEqual(kind,'update')
            self.assertEqual(value['state_update']['set']['partial_text'],'即时输出🙂')
            self.assertLess(time.monotonic()-started,1.2)
            self.assertNotIn('config',value)
            wb.append(self.project_id,'assistant','完整回复')
            kind,value=event();self.assertEqual(value['messages'][-1]['text'],'完整回复')
            job=wb.runtime_folder(self.project_id)/'validations'/('j_'+'b'*24);job.mkdir(parents=True)
            bridge.save(job/'status.json',{'id':job.name,'created_at':wb.now(),'status':'completed','name':'external result','result':{'large':'not in overview'}})
            kind,value=event();self.assertEqual(value['jobs'][0]['name'],'external result')
            self.assertNotIn('result',value['jobs'][0])

    def test_rpc_has_deadline_and_retries_preserve_message_identity(self):
        with patch.object(bridge,'command',side_effect=subprocess.TimeoutExpired(['ssh'],30)) as command:
            with self.assertRaisesRegex(subprocess.SubprocessError,'请求超时'):
                wb.rpc(self.project_id,'poll',offset=0)
            self.assertEqual(command.call_args.kwargs['timeout'],30)
        with patch.object(wb,'ensure_watch'):
            message=wb.send(self.project_id,'queued instruction')
        import base64,zlib
        replies=[subprocess.SubprocessError('transport timeout'),{'queued':True},
            {'state':{'phase':'stopped'},'alive':False,'offset':0,'eof':True,
             'chunk':base64.b64encode(zlib.compress(b'')).decode(),'stderr':''}]
        with patch.object(wb,'start_remote'),patch.object(wb,'ensure_tunnel'),\
             patch.object(wb.time,'sleep'),patch.object(wb,'rpc',side_effect=replies) as remote:
            wb.watch(self.project_id)
        self.assertEqual([call.kwargs['message']['id'] for call in remote.call_args_list if call.args[1]=='message'],[message['id'],message['id']])
        self.assertEqual(wb.overview(self.project_id)['pending_message_ids'],[])
        self.assertEqual(wb.state(self.project_id)['last_queued_message_id'],message['id'])
        self.assertIn(message['id'], wb.overview(self.project_id)['awaiting_cli_ids'])

    def test_message_mode_defaults_to_steering_and_is_fixed_at_send_time(self):
        c=wb.config(self.project_id)
        self.assertEqual(c['message_mode'],'steer')
        c.pop('message_mode')
        self.assertEqual(wb.validate_config(c)['message_mode'],'steer')
        c['message_mode']='queue';wb.save_config(self.project_id,c)
        with patch.object(wb,'ensure_watch'):
            queued=wb.send(self.project_id,'下一个任务')
            steering=wb.send(self.project_id,'当前任务补充要求','steer')
            with self.assertRaisesRegex(ValueError,'发送方式'):wb.send(self.project_id,'invalid','interrupt')
        self.assertEqual(queued['message_mode'],'queue')
        self.assertEqual(steering['message_mode'],'steer')
        self.assertEqual(wb.config(self.project_id)['message_mode'],'queue')
        c['message_mode']='steer';wb.save_config(self.project_id,c)
        path=wb.folder(self.project_id)/'outbox'/(queued['id']+'.json')
        self.assertEqual(wb.read(path)['message_mode'],'queue')
        c['message_mode']='invalid'
        with self.assertRaisesRegex(ValueError,'发送方式'):wb.save_config(self.project_id,c)

    def test_native_priority_routes_through_running_v2_worker_without_restart(self):
        control=self.base/'priority-control';control.mkdir()
        state={'api_version':2,'initialized':True,'generation':'same-worker','session_id':'same-session'}
        bridge.save(control/'session.json',state)
        with patch.object(rs,'root_paths',return_value=(self.base,self.cloud,control)),patch.object(rs.subprocess,'Popen') as launch:
            for number,mode,priority in ((1,'steer','next'),(2,'queue','later')):
                message={'id':'00000000-0000-4000-8000-%012d'%number,'text':'same content','message_mode':mode}
                request={'root':'fixture','op':'message','message':message}
                rs.dispatch(dict(request));rs.dispatch(dict(request))
                name=message['id']+'.json'
                queued=wb.read(control/'inbox'/name)
                self.assertNotIn('generation',queued)
                wire=rs.user_input(queued,state)
                self.assertEqual(wire['priority'],priority)
                self.assertEqual(wire['origin'],{'kind':'human'})
                self.assertEqual(wire['uuid'],message['id'])
                self.assertEqual(wire['session_id'],'same-session')
                self.assertEqual(wire['message']['content'],'same content')
                (control/'sent').mkdir(exist_ok=True)
                (control/'inbox'/name).rename(control/'sent'/name)
                rs.dispatch(dict(request));self.assertFalse((control/'inbox'/name).exists())
            launch.assert_not_called()
        self.assertEqual(rs.user_input({'id':'x','text':'continue','origin':'quota_resume'},state)['priority'],'next')
        self.assertNotIn('origin',rs.user_input({'id':'x','text':'continue','origin':'quota_resume'},state))

    def test_remote_inbox_deduplicates_retried_delivery(self):
        control=self.base/'dedupe-control';control.mkdir();(control/'sent').mkdir()
        message={'id':'00000000-0000-4000-8000-000000000001','text':'once'}
        with patch.object(rs,'root_paths',return_value=(self.base,self.cloud,control)):
            request={'root':'fixture','op':'message','message':message}
            rs.dispatch(dict(request));rs.dispatch(dict(request))
            inbox=control/'inbox';self.assertEqual(len(list(inbox.glob('*.json'))),1)
            item=next(inbox.glob('*.json'));item.rename(control/'sent'/item.name)
            rs.dispatch(dict(request));self.assertEqual(list(inbox.glob('*.json')),[])

    def test_saved_legacy_task_can_finish_and_return_its_result(self):
        job = self.legacy_job()
        task = self.rpc('tasks/get', taskId=job['id'])['result']
        self.assertEqual(task['status'], 'working')
        (self.cloud / 'src/value.txt').write_text('v2')
        with self.local_transfers():
            wb.validate_job(self.project_id,task['taskId'])
        result = self.rpc('tasks/get',taskId=task['taskId'])['result']
        self.assertEqual(result['status'],'completed')
        payload = json.loads(result['result']['content'][0]['text'])
        self.assertTrue(payload['passed'])
        self.assertEqual(payload['snapshot_id'],task['taskId'])
        self.assertIn('SNAPSHOT_OK',payload['log'])
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'local')
        self.assertEqual((self.cloud/'src/value.txt').read_text(),'v2')

    def test_codex_mcp_delegates_to_registered_project_and_returns_native_output(self):
        route = wb.sessions.create(self.project_id)
        cli = self.base / 'codex'
        cli.write_text(f'#!{sys.executable}\n' + r'''
import json, sys, uuid
from pathlib import Path
archive_dir = Path(__file__).with_name("fixture-archive")
if sys.argv[1:2] == ["archive"]:
    archive_dir.mkdir(exist_ok=True)
    (archive_dir / sys.argv[2]).touch()
    sys.exit(0)
if sys.argv[1:3] == ["debug", "models"]:
    print(json.dumps({"models": [{"slug":"fake-sol","visibility":"list","supported_reasoning_levels":[{"effort":"medium"}]},
                                {"slug":"hidden","visibility":"hide"}]}))
    sys.exit(0)
assert sys.argv[1:] == ["app-server", "--stdio", "--enable", "default_mode_request_user_input"]
thread = str(uuid.uuid4())
turn = "fixture-turn"
params_used = {}
def send(data):
    print(json.dumps(data, ensure_ascii=False), flush=True)
def emit(method, **params):
    send({"method":method, "params":{"threadId":thread, "turnId":turn, **params}})
def finish(status="completed", error=None):
    if status == "completed":
        emit("item/completed", item={"type":"agentMessage","text":json.dumps(params_used, ensure_ascii=False)})
        emit("thread/tokenUsage/updated", tokenUsage={"total":{"inputTokens":12}})
    emit("turn/completed", turn={"id":turn, "status":status, "items":[], "error":error})
for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    params = message.get("params", {})
    if method == "initialize":
        assert params["capabilities"]["experimentalApi"]
        send({"id":message["id"], "result":{}})
    elif method == "initialized":
        continue
    elif method == "thread/unarchive":
        (archive_dir / params["threadId"]).unlink()
        send({"id":message["id"], "result":{}})
    elif method and method.startswith("thread/"):
        params_used.update(thread_method=method, thread_params=params)
        if method in ("thread/resume", "thread/fork"):
            source = params["threadId"]
            if (archive_dir / source).is_file():
                send({"id":message["id"], "error":{"message":f"session {source} is archived."}})
                continue
            if method == "thread/resume":
                thread = source
        send({"id":message["id"],"result":{"thread":{"id":thread}}})
        emit("thread/started", thread={"id":thread})
    elif method in ("turn/start","review/start"):
        prompt = params.get("input",[{}])[0].get("text","")
        params_used.update(prompt=prompt, turn_params=params, turn_method=method)
        send({"id":message["id"],"result":{"turn":{"id":turn}}})
        if prompt == "等待取消":
            Path(params_used["thread_params"]["cwd"]).with_name("codex-started").touch()
        elif prompt == "退出失败":
            finish("failed", {"message":"native turn failed"})
        elif prompt in ("原生提问", "连续提问"):
            send({"id":150, "method":"item/tool/requestUserInput",
                  "params":{"threadId":thread,"turnId":turn,"itemId":"ask","isBlocking":True,
                    "questions":[{"id":"scope","header":"范围","question":"选择验证范围","isOther":False,
                     "options":[{"label":"小范围","description":"只验证改动"},{"label":"完整","description":"全部验证"}]}]}})
        else:
            finish()
    elif message.get("id") == 150:
        params_used["native_answer"] = message["result"]["answers"]
        emit("serverRequest/resolved", requestId=150)
        if params_used["prompt"] == "连续提问":
            send({"id":151, "method":"item/tool/requestUserInput",
                  "params":{"threadId":thread,"turnId":turn,"itemId":"ask-again","isBlocking":True,
                    "questions":[{"id":"format","header":"格式","question":"最终报告用什么格式？"}]}})
        else:
            finish()
    elif message.get("id") == 151:
        params_used["second_answer"] = message["result"]["answers"]
        finish()
''', encoding='utf-8')
        cli.chmod(0o700)
        def rpc(method, route_id=route, **params):
            return ui.rpc_response(route_id, {'jsonrpc':'2.0','id':1,'method':method,'params':{**params,'_meta':META}})
        def wait(task_id):
            return poll(lambda: rpc('tasks/get', taskId=task_id)['result'],
                        lambda row: row['status'] != 'working', seconds=10, what='Codex task finished')
        tool = next(tool for tool in rpc('tools/list')['result']['tools'] if tool['name'] == 'delegate_to_codex')
        self.assertIn({'required': ['task']}, tool['inputSchema']['anyOf'])
        for bad in ({'task': ' '}, {'task': 'valid', 'project': '/tmp'}, {'task': 'valid', 'write': 'true'}):
            value = rpc('tools/call', name=tool['name'], arguments=bad)
            self.assertEqual(value['error']['code'], -32602)
        environment = {'PATH': str(self.base) + os.pathsep + os.environ['PATH']}
        with patch.dict(os.environ, environment):
            subprocess.run(['git','-C',str(self.workspace),'init','-q'], check=True)
            subprocess.run(['git','-C',str(self.workspace),'-c','user.name=Fixture','-c','user.email=fixture@example.invalid',
                            'commit','-qm','initialize','--allow-empty'], check=True)
            prompt = '请核对当前项目\n`$HOME` 保留原文 🌱'
            ticket = rpc('tools/call', name=tool['name'], arguments={'task': prompt})['result']
            self.assertEqual(ticket['resultType'], 'task')
            self.assertEqual(rpc('tasks/get', self.project_id, taskId=ticket['taskId'])['error']['code'], -32602)
            result = wait(ticket['taskId'])['result']
            self.assertFalse(result['isError'])
            summary = json.loads(result['content'][0]['text'])
            self.assertEqual(summary['project'], self.project_id)
            self.assertEqual(summary['usage'], {'input_tokens': 12})
            self.assertTrue(summary['resumable'])
            archive_dir = self.base / 'fixture-archive'
            original = summary['codex_session_id']
            self.assertTrue((archive_dir / original).is_file())
            output = json.loads(result['content'][1]['text'])
            self.assertEqual(output['prompt'], prompt)
            self.assertEqual(output['thread_params']['cwd'], str(self.workspace))
            self.assertEqual(output['thread_params']['sandbox'], 'read-only')
            self.assertEqual(output['thread_params']['approvalPolicy'], 'never')
            self.assertNotIn('model', output['thread_params'])
            page = rpc('tools/call', name='get_codex_output', arguments={'task_id':ticket['taskId'], 'stream':'events'})['result']
            self.assertIn('thread/started', json.loads(page['content'][0]['text'])['text'])
            self.assertEqual(rpc('tools/call', self.project_id, name='get_codex_output',
                                 arguments={'task_id':ticket['taskId']})['error']['code'], -32602)

            continuation = {'task': '继续查找原因', 'session': {'action': 'resume', 'task_id': ticket['taskId']}}
            result = wait(rpc('tools/call', name=tool['name'], arguments=continuation)['result']['taskId'])['result']
            output = json.loads(result['content'][1]['text'])
            self.assertEqual(output['thread_method'], 'thread/resume')
            self.assertEqual(output['thread_params']['threadId'], summary['codex_session_id'])
            self.assertTrue((archive_dir / original).is_file())
            continuation['session']['action'] = 'fork'
            result = wait(rpc('tools/call', name=tool['name'], arguments=continuation)['result']['taskId'])['result']
            output = json.loads(result['content'][1]['text'])
            self.assertEqual(output['thread_method'], 'thread/fork')
            self.assertEqual(output['thread_params']['threadId'], summary['codex_session_id'])
            forked = json.loads(result['content'][0]['text'])['codex_session_id']
            self.assertNotEqual(forked, original)
            self.assertTrue((archive_dir / original).is_file())
            self.assertTrue((archive_dir / forked).is_file())

            models = rpc('tools/call', name='list_codex_models')['result']
            self.assertEqual([m['slug'] for m in json.loads(models['content'][0]['text'])['models']], ['fake-sol'])

            checkout = self.base/'linked worktree'
            subprocess.run(['git','-C',str(self.workspace),'worktree','add','-qb','feature',str(checkout)], check=True)
            (checkout/'sub').mkdir()
            (checkout/'sub'/'image.png').write_bytes(b'fixture')
            arguments = {'task': '读取所选工作树中的图片', 'model': 'fake-sol', 'reasoning_effort': 'high',
                         'worktree': str(checkout), 'cwd': 'sub', 'web_search': 'cached', 'ephemeral': True,
                         'images': ['sub/image.png'], 'output_schema': {'type': 'object', 'properties': {}},
                         'expect_head': subprocess.check_output(['git','-C',str(checkout),'rev-parse','--short','HEAD'],text=True).strip()}
            ticket = rpc('tools/call', name=tool['name'], arguments=arguments)['result']
            result = wait(ticket['taskId'])['result']
            self.assertFalse(json.loads(result['content'][0]['text'])['resumable'])
            self.assertFalse((archive_dir / json.loads(result['content'][0]['text'])['codex_session_id']).exists())
            output = json.loads(result['content'][1]['text'])
            self.assertEqual(output['thread_params']['cwd'], str(checkout/'sub'))
            self.assertEqual(output['thread_params']['sandbox'], 'read-only')
            self.assertEqual(output['thread_params']['model'], 'fake-sol')
            self.assertEqual(output['thread_params']['config'], {'web_search':'cached', 'model_reasoning_effort':'high'})
            self.assertTrue(output['thread_params']['ephemeral'])
            self.assertEqual(output['turn_params']['input'][1], {'type':'localImage','path':str(checkout/'sub'/'image.png')})
            self.assertEqual(output['turn_params']['outputSchema'], arguments['output_schema'])
            self.assertEqual(rpc('tools/call', name=tool['name'], arguments={'task':'follow up',
                'session':{'task_id':ticket['taskId'],'action':'resume'}})['error']['code'], -32602)
            self.assertEqual(rpc('tools/call', name=tool['name'], arguments={'task':'outside',
                'worktree':str(self.base)})['error']['code'], -32602)
            self.assertEqual(rpc('tools/call', name=tool['name'], arguments={'task':'outside',
                'images':[str(cli)]})['error']['code'], -32602)

            ticket = rpc('tools/call', name=tool['name'], arguments={'review': {'target': 'base', 'ref': 'master'}})['result']
            result = json.loads(wait(ticket['taskId'])['result']['content'][1]['text'])
            self.assertEqual(result['turn_method'], 'review/start')
            self.assertEqual(result['turn_params']['target'], {'type':'baseBranch','branch':'master'})
            self.assertEqual(result['prompt'], '')

            ticket = rpc('tools/call', name=tool['name'], arguments={'task': '修改配置', 'write': True})['result']
            output = json.loads(wait(ticket['taskId'])['result']['content'][1]['text'])
            self.assertEqual(output['thread_params']['sandbox'], 'workspace-write')
            self.assertNotIn('approvalPolicy', output['thread_params'])
            self.assertNotIn('approvalsReviewer', output['thread_params'])

            ticket = rpc('tools/call', name=tool['name'], arguments={'task': '退出失败'})['result']
            result = wait(ticket['taskId'])['result']
            self.assertTrue(result['isError'])
            failed = json.loads(result['content'][0]['text'])
            self.assertEqual(failed['exit_code'], 1)
            self.assertTrue((archive_dir / failed['codex_session_id']).is_file())
            self.assertIn('native turn failed', result['content'][1]['text'])

            for channel in ('mcp', 'dashboard', 'cancel'):
                with self.subTest(channel=channel):
                    prompt = '连续提问' if channel == 'mcp' else '原生提问'
                    job = rpc('tools/call', name=tool['name'], arguments={'task':prompt})['result']['taskId']
                    try:
                        notice = json.loads(wait(job)['result']['content'][0]['text'])
                        self.assertEqual(notice['state'], 'question')
                        self.assertEqual(notice['task_id'], job)
                        question = notice['request_id']
                        self.assertEqual([row['label'] for row in notice['questions'][0]['options']], ['小范围','完整'])
                        self.assertEqual(ui.codex_tasks.status(route, job)['status'], 'working')
                        view = ui.session_service.view(self.project_id, wb.state(route)['session_id'])
                        self.assertEqual(view['codex_questions'][0]['id'], question)
                        self.assertEqual(ui.codex_tasks.questions_for(self.project_id), [])
                        if channel == 'cancel':
                            rpc('tasks/cancel', taskId=job)
                            status = poll(lambda: ui.codex_tasks.status(route, job)['status'],
                                          lambda state: state != 'working', seconds=5, what='Codex task cancellation')
                            self.assertEqual(status, 'cancelled')
                            self.assertEqual(ui.codex_tasks.questions_for(route), [])
                            task = ui.codex_tasks.path(route, job)
                            events = [json.loads(line) for line in (task / 'events.jsonl').read_text().splitlines()]
                            started = next(event for event in events if event.get('method') == 'thread/started')
                            self.assertTrue((archive_dir / started['params']['thread']['id']).is_file())
                            continue
                        args = {'task_id':job,'request_id':question,'answers':{'scope':'小范围'}}
                        if channel == 'mcp':
                            self.assertEqual(rpc('tools/call', self.project_id, name='answer_codex_question',
                                                 arguments=args)['error']['code'], -32602)
                            invalid = rpc('tools/call', name='answer_codex_question',
                                          arguments={**args,'answers':{'scope':'未知选项'}})
                            self.assertEqual(invalid['error']['code'], -32602)
                        else:
                            ui.codex_tasks.answer(route, job, question, {'scope':'小范围'})
                        first = rpc('tools/call', name='answer_codex_question', arguments=args)['result']
                        self.assertEqual(first['resultType'], 'task')
                        self.assertEqual(rpc('tools/call', name='answer_codex_question',
                                             arguments=args)['result']['taskId'], first['taskId'])
                        next_ticket = first['taskId']
                        if channel == 'mcp':
                            second = json.loads(wait(next_ticket)['result']['content'][0]['text'])
                            self.assertEqual(second['state'], 'question')
                            self.assertNotEqual(second['request_id'], question)
                            self.assertEqual(json.loads(wait(job)['result']['content'][0]['text']), notice)
                            result = rpc('tools/call', name='answer_codex_question', arguments={
                                'task_id':job,'request_id':second['request_id'],'answers':{'format':'Markdown'}})
                            next_ticket = result['result']['taskId']
                        result = json.loads(wait(next_ticket)['result']['content'][1]['text'])
                        self.assertEqual(result['native_answer'], {'scope':{'answers':['小范围']}})
                        if channel == 'mcp':
                            self.assertEqual(result['second_answer'], {'format':{'answers':['Markdown']}})
                    finally:
                        rpc('tasks/cancel', taskId=job)
                    self.assertEqual(ui.codex_tasks.questions_for(route), [])

            ticket = rpc('tools/call', name=tool['name'], arguments={'task': '等待取消'})['result']
            try:
                poll((self.base / 'codex-started').exists, seconds=5, what='Codex task started')
                self.assertEqual(rpc('tasks/get', taskId=ticket['taskId'])['result']['status'], 'working')
            finally:
                self.assertEqual(rpc('tasks/cancel', taskId=ticket['taskId'])['result']['resultType'], 'complete')
            self.assertEqual(wait(ticket['taskId'])['status'], 'cancelled')

            provider = os.environ.get('WORKBENCH_TEST_NODE_CLI')
            if provider:
                receiver = self.base / '接单设备'
                workspace = receiver / 'target project'
                (workspace / 'src').mkdir(parents=True)
                endpoint = 'a' * 64
                state = receiver / 'peer state'
                agent_bin = state / 'agent-bin'
                agent_bin.mkdir(parents=True)
                sender = agent_bin / 'workbench'
                shutil.copy2(provider, sender)
                index = state / 'agent-devices.tsv'
                index.write_text(f'{endpoint}\tfixture\tTest node\tlinux\tagent.codex.delegate\n')
                (state / f'peer-{endpoint}-fixture.conf').touch()
                ssh = self.base / 'ssh'
                ssh.write_text(f'#!{sys.executable}\n' + r'''
import os, shlex, sys
command = shlex.split(sys.argv[-1])
assert command[0] == "exec"
assert command[2] == "codex-provider"
provider = os.environ["WORKBENCH_TEST_NODE_CLI"]
os.execv(provider, [provider, *command[2:]])
''', encoding='utf-8')
                ssh.chmod(0o700)
                with patch.dict(os.environ, {'WORKBENCH_NODE_CLI': str(sender), 'WORKBENCH_CODEX': str(cli)}):
                    discovery = rpc('tools/call', name='list_codex_devices')['result']
                    self.assertEqual(json.loads(discovery['content'][0]['text'])['devices'],
                                     [{'id': endpoint, 'name': 'Test node', 'platform': 'linux'}])
                    remote = {'device': 'Test node', 'workspace': str(workspace), 'cwd': 'src',
                              'skip_git_repo_check': True, 'task': '原生提问'}
                    job = rpc('tools/call', name=tool['name'], arguments=remote)['result']['taskId']
                    try:
                        notice = json.loads(wait(job)['result']['content'][0]['text'])
                        self.assertEqual(notice['state'], 'question')
                        reply = rpc('tools/call', name='answer_codex_question', arguments={
                            'task_id':job,'request_id':notice['request_id'],'answers':{'scope':'小范围'}})['result']
                        result = wait(reply['taskId'])['result']
                        data, output = [json.loads(part['text']) for part in result['content']]
                        self.assertEqual(data['execution_device'], {'id':endpoint,'account':'fixture','name':'Test node'})
                        self.assertEqual(data['cwd'], str(workspace / 'src'))
                        self.assertEqual(output['thread_params']['cwd'], str(workspace / 'src'))
                        self.assertEqual(output['native_answer'], {'scope':{'answers':['小范围']}})
                        self.assertTrue((archive_dir / data['codex_session_id']).is_file())
                    finally:
                        rpc('tasks/cancel', taskId=job)

                    resume = {'task':'继续','session':{'task_id':job,'action':'resume'}}
                    result = wait(rpc('tools/call', name=tool['name'], arguments=resume)['result']['taskId'])['result']
                    self.assertEqual(json.loads(result['content'][1]['text'])['thread_params']['threadId'],
                                     data['codex_session_id'])
                    model_result = rpc('tools/call', name='list_codex_models', arguments={'device':'Test node'})['result']
                    self.assertEqual([m['slug'] for m in json.loads(model_result['content'][0]['text'])['models']], ['fake-sol'])
                    refused = rpc('tools/call', name=tool['name'], arguments={**remote, 'cwd': '..'})['result']['taskId']
                    self.assertIn('inside the selected worktree', wait(refused)['error']['message'])
                    index.write_text(f'{endpoint}\tanother\tTest node\tlinux\tagent.codex.delegate\n')
                    refused = rpc('tools/call', name=tool['name'], arguments={**resume, 'device':'Test node'})
                    self.assertIn('原任务', refused['error']['message'])

    def test_retired_validation_is_absent_from_discovery_and_cannot_start_work(self):
        discovery = self.rpc('server/discover')['result']
        self.assertIn(ui.TASKS, discovery['capabilities']['extensions'])
        self.assertNotIn('run_tests', discovery['instructions'])
        tools = self.rpc('tools/list')['result']['tools']
        self.assertTrue({'run_tests', 'get_test_output'}.isdisjoint(tool['name'] for tool in tools))
        with patch.object(wb, 'rpc') as remote, patch.object(wb.subprocess, 'Popen') as runner:
            for name in ('run_tests', 'get_test_output'):
                response = self.rpc('tools/call', name=name, arguments={'suite': 'component'})
                self.assertEqual(response['error']['code'], -32602)
                self.assertIn('已退役', response['error']['message'])
            remote.assert_not_called()
            runner.assert_not_called()
        self.assertEqual(wb.jobs(self.project_id), [])

    def test_codex_task_still_requires_the_task_extension(self):
        params = {'name': 'delegate_to_codex', 'arguments': {'task': 'probe'}, '_meta': {}}
        request = {'jsonrpc': '2.0', 'id': 2, 'method': 'tools/call', 'params': params}
        self.assertEqual(ui.rpc_response(self.project_id, request)['error']['code'], -32022)
        params['_meta'] = {**META, 'io.modelcontextprotocol/clientCapabilities': {}}
        self.assertEqual(ui.rpc_response(self.project_id, request)['error']['code'], -32021)

    def test_legacy_validation_config_does_not_block_settings_save(self):
        stored = wb.folder(self.project_id) / 'config.json'
        config = wb.read(stored)
        bridge.save(stored, {**config, 'checks': [], 'validation_python': '/removed/interpreter',
                             'validation_budget': {'enabled': True}})
        active = wb.settings_snapshot(self.project_id)['config']
        self.assertFalse(set(active) & wb.LEGACY_VALIDATION_SETTINGS)
        wb.save_config(self.project_id, {**active, 'name': 'updated'})
        self.assertEqual(wb.read(stored)['name'], 'updated')

    def test_new_projects_inherit_native_model_effort_without_changing_existing_choices(self):
        self.assertEqual((wb.config(self.project_id)['model'],wb.config(self.project_id)['effort']),('',''))
        config=wb.config(self.project_id);config.update(model='chosen-alias',effort='high');wb.save_config(self.project_id,config)
        self.assertEqual(wb.register(str(self.workspace))['config']['model'],'chosen-alias')
        with patch.object(wb,'prepare'),patch.object(wb,'ensure_tunnel'),patch.object(wb,'rpc',return_value={'started':True}) as rpc:
            wb.start_remote(self.project_id)
        self.assertEqual((rpc.call_args.kwargs['model'],rpc.call_args.kwargs['effort']),('chosen-alias','high'))

    def custom_job(self, arguments):
        job_id = self.legacy_job(arguments)['id']
        with self.local_transfers():
            wb.validate_job(self.project_id, job_id)
        status = wb.read(wb.job_path(self.project_id, job_id) / 'status.json')
        self.assertEqual(status['status'], 'completed', status)
        return job_id, json.loads(status['result']['content'][0]['text'])

    def test_custom_stdin_env_and_full_unicode_output(self):
        request={'name':'临时探针','argv':['{python}','-'],'env':{'EXPECTED':'v1'},
                 'stdin':"import os\nfrom pathlib import Path\nassert Path('src/value.txt').read_text()==os.environ['EXPECTED']\nassert Path(os.environ['WORKBENCH_SNAPSHOT_ROOT']).resolve()==Path.cwd()\nprint('探针通过🙂')\nprint('甲'*10000)\n"}
        job,payload=self.custom_job(request)
        self.assertTrue(payload['passed']);self.assertTrue(payload['log_truncated'])
        self.assertEqual(payload['argv'][0],sys.executable)
        self.assertTrue(wb.test_details(self.project_id,job)['execution']['stdin_sha256'])
        offset=0;text=''
        while True:
            page=wb.test_output(self.project_id,job,offset=offset,max_bytes=4096)
            text+=page['text'];offset=page['next_offset']
            if page['eof']:break
        self.assertIn('探针通过🙂',text);self.assertEqual(text.count('甲'),10000);self.assertNotIn('\ufffd',text)
        self.assertEqual((self.workspace/'src/value.txt').read_text(),'local')

    def test_project_executable_and_cwd_are_from_snapshot(self):
        for root,word in [(self.workspace,'OLD'),(self.cloud,'SNAPSHOT')]:
            (root/'scripts').mkdir()
            script=root/'scripts/probe.sh';script.write_text('#!/bin/sh\nprintf '+word+'\\n\n');script.chmod(0o755)
        job,payload=self.custom_job({'argv':['./probe.sh'],'cwd':'scripts','name':'脚本路径验证'})
        self.assertTrue(payload['passed']);self.assertIn('SNAPSHOT',payload['log']);self.assertNotIn('OLD',payload['log'])
        self.assertIn('/snapshot/scripts/',payload['argv'][0])
        self.assertEqual(wb.test_details(self.project_id,job)['execution']['cwd'],str(wb.job_path(self.project_id,job)/'snapshot/scripts'))

    def test_custom_absolute_cloud_path_maps_to_the_same_snapshot(self):
        remote=wb.state(self.project_id)['remote_root']+'/project'
        _,payload=self.custom_job({'argv':['python',remote+'/tests/check.py'],'name':'绝对路径转换'})
        self.assertTrue(payload['passed']);self.assertIn('/snapshot/tests/check.py',payload['argv'][1])

    def test_legacy_worktree_snapshot_preserves_its_fixed_data_commit(self):
        def git(path, *args):
            return subprocess.check_output(['git', '-C', str(path), *args], text=True).strip()

        def commit(path, message):
            git(path, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                'commit', '-m', message)
            return git(path, 'rev-parse', 'HEAD')

        data = self.fixed_data_fixture()
        git(data, 'init')
        git(data, 'add', '.')
        data_head = commit(data, 'fixed input')
        c = wb.config(self.project_id)
        c['source_commit'] = 'a'*40
        wb.save_config(self.project_id, c)
        git(self.cloud, 'init', '-b', 'main')
        git(self.cloud, 'add', '.')
        git(self.cloud, 'update-index', '--add', '--cacheinfo', '160000,' + data_head + ',fixed-data')
        commit(self.cloud, 'main')

        selected = self.base / 'wt feature'
        git(self.cloud, 'worktree', 'add', '-b', 'feature', str(selected))
        (selected / 'committed').write_text('selected commit')
        git(selected, 'add', 'committed')
        head = commit(selected, 'worktree commit')
        (selected / 'src/value.txt').write_text('uncommitted edit')
        (selected / 'tests/probe.py').write_text(
            "import os, subprocess\nfrom pathlib import Path\n"
            "assert Path(os.environ['INPUT']).read_text() == 'uncommitted edit'\n"
            "assert Path('fixed-data/Config/input.json').is_file()\n"
            f"assert subprocess.check_output(['git','rev-parse','HEAD'], text=True).strip() == {head!r}\n"
            "assert subprocess.check_output(['git','branch','--show-current'], text=True).strip() == 'feature'\n"
            "print('WORKTREE_OK')\n")
        control = self.base / 'control'
        wb.update_state(self.project_id, remote_root=str(self.base))

        def remote(project, op, **values):
            with patch.object(rs, 'root_paths', return_value=(self.base, self.cloud, control)):
                return rs.dispatch({'root':str(self.base), 'op':op, **values})

        with patch.object(wb, 'rpc', side_effect=remote), patch.object(bridge, 'transfer', side_effect=self.transfer):
            job = self.legacy_job({'worktree': str(selected), 'argv': ['{python}', str(selected/'tests/probe.py')],
                                   'env': {'INPUT': str(selected/'src/value.txt')}}, capture=remote)['id']
            (selected / 'src/value.txt').write_text('next edit')
            wb.validate_job(self.project_id, job)

        task = self.rpc('tasks/get', taskId=job)['result']
        self.assertEqual(task['status'], 'completed', task)
        result = json.loads(task['result']['content'][0]['text'])
        self.assertTrue(result['passed'], result['log'])
        self.assertIn('WORKTREE_OK', result['log'])
        self.assertEqual(result['source'], {'worktree':str(selected),'branch':'feature',
                          'commit':head,'data_commits':{'fixed-data':data_head}})
        self.assertEqual(wb.test_details(self.project_id, job)['source'], result['source'])
        self.assertEqual((self.cloud/'src/value.txt').read_text(), 'v1')

    def test_fixed_data_stays_inside_snapshot_after_resolve(self):
        data=self.fixed_data_fixture()
        request={'argv':['{python}','-'],'stdin':
            "from pathlib import Path\n"
            "root=Path.cwd()/'fixed-data'\n"
            "path=(root/'Config/input.json').resolve()\n"
            "assert path.relative_to(root).as_posix()=='Config/input.json'\n"
            "assert not root.is_symlink()\n"
            "assert path.read_text()=='{\"value\":42}\\n'\n"
            "print('CANONICAL_DATA_PATH_OK')\n"}
        job,result=self.custom_job(request)
        target=wb.job_path(self.project_id,job)/'snapshot/fixed-data/Config/input.json'
        self.assertTrue(result['passed']);self.assertIn('CANONICAL_DATA_PATH_OK',result['log'])
        self.assertNotEqual(target.stat().st_ino,(data/'Config/input.json').stat().st_ino)
        target.write_text('changed snapshot copy')
        self.assertEqual((data/'Config/input.json').read_text(),'{"value":42}\n')

    def test_fixed_data_changes_during_validation_reject_results_without_touching_source(self):
        data=self.fixed_data_fixture()
        request={'argv':['{python}','-c',"from pathlib import Path;Path('fixed-data/Config/input.json').write_text('changed')"]}
        job = self.legacy_job(request)
        with self.local_transfers():
            wb.validate_job(self.project_id,job['id'])
        result=wb.read(wb.job_path(self.project_id,job['id'])/'status.json')
        self.assertEqual(result['status'],'failed');self.assertIn('Source changed during validation',result['error'])
        self.assertEqual((data/'Config/input.json').read_text(),'{"value":42}\n')

    def test_custom_request_preserves_snapshot_while_cloud_changes(self):
        arguments={'argv':['{python}','-'],'stdin':"from pathlib import Path\nassert Path('src/value.txt').read_text()=='v1'\n"}
        job = self.legacy_job(arguments)
        arguments['stdin']='raise RuntimeError("changed request")'
        (self.cloud/'src/value.txt').write_text('v2')
        with self.local_transfers():wb.validate_job(self.project_id,job['id'])
        self.assertTrue(wb.read(wb.job_path(self.project_id,job['id'])/'status.json')['passed'])

    def test_custom_timeout_returns_output_and_exit_code(self):
        _,payload=self.custom_job({'argv':['{python}','-u','-c','import time;print("started",flush=True);time.sleep(20)'],'timeout_seconds':1})
        self.assertFalse(payload['passed']);self.assertTrue(payload['timed_out']);self.assertEqual(payload['exit_code'],124)
        self.assertIn('started',payload['log'])

    def test_saved_arguments_preserve_empty_values(self):
        _,payload=self.custom_job({'argv':['{python}','-c','import sys;assert sys.argv[1]==""','']})
        self.assertTrue(payload['passed'])

    def test_independent_snapshots_execute_concurrently_and_reuse_download_cache(self):
        shared=self.base/'starts';shared.mkdir()
        program=("import os,time\nfrom pathlib import Path\np=Path("+repr(str(shared))+")\n"
                 "(p/os.environ['WORKBENCH_JOB_ID']).touch()\n"
                 "end=time.monotonic()+4\n"
                 "while len(list(p.iterdir()))<2 and time.monotonic()<end:time.sleep(.02)\n"
                 "assert len(list(p.iterdir()))==2,'Independent snapshots were serialized'\n")
        jobs=[self.legacy_job({'argv':['{python}','-'],'stdin':program}) for _ in range(2)]
        with self.local_transfers():
            threads=[threading.Thread(target=wb.validate_job,args=(self.project_id,j['id'])) for j in jobs]
            for thread in threads:thread.start()
            for thread in threads:thread.join(timeout=8)
        for job in jobs:
            status=wb.read(wb.job_path(self.project_id,job['id'])/'status.json')
            self.assertTrue(status.get('passed'),status)
        self.assertEqual((wb.runtime_folder(self.project_id)/'source-cache/src/value.txt').read_text(),'v1')
        self.assertNotEqual(wb.job_path(self.project_id,jobs[0]['id']).parent,wb.folder(self.project_id)/'validations')

    def test_git_context_keeps_cloud_changes_and_loads_project_configuration(self):
        def git(*args):return subprocess.run(['git','-C',str(self.workspace),*args],capture_output=True,text=True,check=True).stdout.strip()
        git('init','-b','main')
        (self.workspace/'AGENTS.md').write_text('Project rules.')
        for root in (self.cloud,wb.folder(self.project_id)/'baseline'):
            (root/'AGENTS.md').write_text('Project rules.');(root/'CLAUDE.md').write_text('Project rules.')
            (root/'src/value.txt').chmod(0o777);(root/'tests/check.py').chmod(0o777)
        (self.cloud/'tests/check.py').chmod(0o700)
        (self.workspace/'.claude/rules').mkdir(parents=True)
        (self.workspace/'.claude/rules/format.md').write_text('Use the project formatter.')
        git('add','.');git('-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-m','fixture baseline')
        git('remote','add','origin','https://fixture:private@example.invalid/repo.git')
        control=self.base/'context-control';control.mkdir()
        def remote(project_id,op,**values):
            with patch.object(rs,'root_paths',return_value=(self.base,self.cloud,control)):
                if op=='git_context':shutil.copy2(wb.runtime_folder(self.project_id)/'uploaded.bundle',control/'project.bundle')
                return rs.dispatch({'root':'fixture','op':op,**values})
        def transfer(source,destination,host,**values):
            if source.endswith('.bundle'):
                shutil.copy2(source,wb.runtime_folder(self.project_id)/'uploaded.bundle')
            elif '/control/context-' in destination:self.transfer(source,str(control/destination.split('/control/',1)[1].strip('/')),host,**values)
            else:self.transfer(source,str(self.cloud),host,**values)
        with patch.object(wb,'rpc',side_effect=remote),patch.object(bridge,'transfer',side_effect=transfer):
            result=wb.sync_context(self.project_id)
        self.assertTrue(result['git']);self.assertEqual(result['head'],git('rev-parse','HEAD'))
        self.assertEqual((self.cloud/'src/value.txt').read_text(),'v1')
        self.assertEqual((self.cloud/'src/value.txt').stat().st_mode&0o777,0o644)
        self.assertEqual((self.cloud/'tests/check.py').stat().st_mode&0o777,0o700)
        self.assertTrue((self.cloud/'.claude/rules/format.md').is_file())
        self.assertEqual((self.cloud/'CLAUDE.md').read_text(),'@AGENTS.md\n')
        self.assertFalse((self.workspace/'CLAUDE.md').exists())
        self.assertNotIn('private',(self.cloud/'.git/config').read_text())
        diff=subprocess.run(['git','-C',str(self.cloud),'diff','--','src/value.txt'],capture_output=True,text=True,check=True).stdout
        self.assertIn('+v1',diff)
        (self.workspace/'.claude/rules/format.md').write_text('Updated local rule.')
        with patch.object(wb,'rpc',side_effect=remote),patch.object(bridge,'transfer',side_effect=transfer):
            wb.sync_context(self.project_id)
        self.assertEqual((self.cloud/'.claude/rules/format.md').read_text(),'Updated local rule.')
        (self.workspace/'.claude/rules/format.md').write_text('Another local rule.')
        (self.cloud/'.claude/rules/format.md').write_text('Independent cloud edit.')
        with patch.object(wb,'rpc',side_effect=remote),patch.object(bridge,'transfer',side_effect=transfer):
            with self.assertRaisesRegex(ValueError,'先合并'):wb.sync_context(self.project_id)
        self.assertEqual((self.cloud/'.claude/rules/format.md').read_text(),'Independent cloud edit.')

    def test_verification_git_context_reuses_objects_and_keeps_snapshot_changes(self):
        def git(path,*args):return subprocess.run(['git','-C',str(path),*args],capture_output=True,text=True,check=True).stdout.strip()
        git(self.workspace,'init','-b','main');git(self.workspace,'add','.')
        git(self.workspace,'-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-m','source')
        original=git(self.workspace,'rev-parse','HEAD')
        snapshot=self.base/'git-snapshot';shutil.copytree(self.cloud,snapshot)
        runtime=wb.runtime_folder(self.project_id)
        project_context.restore_snapshot_git(str(self.workspace),snapshot,runtime,{'head':original,'branch':'main'})
        self.assertEqual(git(snapshot,'rev-parse','HEAD'),original)
        self.assertIn('+v1',git(snapshot,'diff','--','src/value.txt'))
        git(snapshot,'add','.');git(snapshot,'-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-m','cloud commit')
        new=git(snapshot,'rev-parse','HEAD')
        control=self.base/'git-control';control.mkdir()
        with patch.object(rs,'root_paths',return_value=(self.base,snapshot,control)):
            pack=rs.dispatch({'root':'fixture','op':'git_objects','head':new})
        other=self.base/'git-snapshot-2';shutil.copytree(self.cloud,other)
        project_context.restore_snapshot_git(str(self.workspace),other,runtime,{'head':new,'branch':'main'},Path(pack['path']))
        self.assertEqual(git(other,'rev-parse','HEAD'),new)
        self.assertEqual(git(self.workspace,'rev-parse','HEAD'),original)
        self.assertEqual((other/'src/value.txt').read_text(),'v1')

    def test_quota_warning_and_weekly_limit_do_not_schedule_five_hour_resume(self):
        self.limit_fixture(status='allowed_warning')
        self.assertFalse(wb.state(self.project_id).get('quota_wait'))
        self.assertIsInstance(wb.state(self.project_id)['last_rate_limit_at'],str)
        self.assertEqual(wb.state(self.project_id)['phase'],'idle')
        self.limit_fixture(window='seven_day')
        self.assertFalse(wb.state(self.project_id).get('quota_wait'))
        self.assertEqual(wb.state(self.project_id)['phase'],'attention')

    def test_quota_wait_survives_reload_and_queues_only_one_resume(self):
        self.limit_fixture()
        self.assertEqual(wb.state(self.project_id)['phase'],'quota_wait')
        self.assertEqual(wb.state(self.project_id)['quota_wait']['next_check_at'],1315)
        with patch.object(wb,'ensure_watch') as restore:wb.restore_watchers();restore.assert_called_once_with(self.project_id)
        with patch.object(wb.time,'time',return_value=1310),patch.object(wb.subscription,'query') as query:
            wb.resume_quota_if_ready(self.project_id);query.assert_not_called()
        recovered={'usage':{'five_hour':{'utilization':0},'seven_day':{'utilization':10}}}
        with patch.object(wb.time,'time',return_value=1316),patch.object(wb.subscription,'query',return_value=recovered) as query:
            wb.resume_quota_if_ready(self.project_id);wb.resume_quota_if_ready(self.project_id)
            query.assert_called_once()
        queue=list((wb.folder(self.project_id)/'outbox').glob('*.json'))
        self.assertEqual(len(queue),1)
        self.assertEqual(wb.read(queue[0])['origin'],'quota_resume')
        self.assertIsNone(wb.state(self.project_id)['quota_wait'])

    def test_quota_weekly_block_and_lookup_failure_back_off_without_model_requests(self):
        self.limit_fixture()
        weekly={'usage':{'five_hour':{'utilization':0},'seven_day':{'utilization':100,'resets_at':1700}}}
        with patch.object(wb.time,'time',return_value=1316),patch.object(wb.subscription,'query',return_value=weekly):
            wb.resume_quota_if_ready(self.project_id)
        self.assertEqual(wb.state(self.project_id)['quota_wait']['next_check_at'],1715)
        with patch.object(wb.time,'time',return_value=1720),patch.object(wb.subscription,'query',side_effect=RuntimeError('offline')):
            wb.resume_quota_if_ready(self.project_id)
        self.assertEqual(wb.state(self.project_id)['quota_wait']['next_check_at'],2020)
        self.assertEqual(wb.overview(self.project_id)['pending_message_ids'],[])

    def test_quota_disable_cancel_and_stop_prevent_unwanted_resume(self):
        self.limit_fixture()
        c=wb.config(self.project_id);c['auto_resume_on_limit']=False;wb.save_config(self.project_id,c)
        with patch.object(wb.time,'time',return_value=2000),patch.object(wb.subscription,'query') as query:
            wb.resume_quota_if_ready(self.project_id);query.assert_not_called()
        self.assertEqual(wb.state(self.project_id)['phase'],'quota_paused')
        c['auto_resume_on_limit']=True;wb.save_config(self.project_id,c)
        wb.cancel_quota_resume(self.project_id)
        with patch.object(wb.time,'time',return_value=2000),patch.object(wb.subscription,'query') as query:
            wb.resume_quota_if_ready(self.project_id);query.assert_not_called()
        with patch.object(wb,'rpc'):wb.stop(self.project_id)
        self.assertIsNone(wb.state(self.project_id)['quota_wait'])
        self.assertEqual(wb.state(self.project_id)['phase'],'stopping')

    def test_manual_message_bypasses_quota_wait_without_usage_query(self):
        import base64,zlib
        for enabled,cancelled in ((True,False),(False,False),(True,True)):
            self.limit_fixture()
            c=wb.config(self.project_id);c['auto_resume_on_limit']=enabled;wb.save_config(self.project_id,c)
            if cancelled:wb.cancel_quota_resume(self.project_id)
            with patch.object(wb,'ensure_watch'):
                message=wb.send(self.project_id,'  原样发送\n'+('长文本🙂'*25001)+'\n')
            self.assertIsNone(wb.state(self.project_id)['quota_wait'])
            dead={'state':{'phase':'stopped'},'alive':False,'offset':0,'eof':True,
                  'chunk':base64.b64encode(zlib.compress(b'')).decode(),'stderr':''}
            with patch.object(wb,'start_remote'),patch.object(wb,'rpc',side_effect=[{'queued':True},dead]) as remote,\
                 patch.object(wb.subscription,'query',side_effect=AssertionError('manual delivery queried usage')) as query:
                wb.watch(self.project_id)
                query.assert_not_called()
            self.assertEqual(remote.call_args_list[0].args[1],'message')
            self.assertEqual(remote.call_args_list[0].kwargs['message']['text'],message['text'])
            self.assertTrue(message['text'].startswith('  '));self.assertTrue(message['text'].endswith('\n'))
            self.assertEqual(wb.overview(self.project_id)['pending_message_ids'],[])
            self.assertFalse(any(m.get('origin')=='quota_resume' for m in wb.messages(self.project_id)))

    def test_old_queued_manual_message_ignores_persisted_quota_wait(self):
        self.limit_fixture()
        with patch.object(wb,'ensure_watch'):message=wb.send(self.project_id,'new instructions')
        self.limit_fixture()
        c=wb.config(self.project_id);c['auto_resume_on_limit']=False;wb.save_config(self.project_id,c)
        import base64,zlib
        dead={'state':{'phase':'stopped'},'alive':False,'offset':0,'eof':True,
              'chunk':base64.b64encode(zlib.compress(b'')).decode(),'stderr':''}
        with patch.object(wb,'start_remote'),patch.object(wb,'rpc',side_effect=[{'queued':True},dead]) as remote,\
             patch.object(wb.subscription,'query') as query:
            wb.watch(self.project_id);query.assert_not_called()
        self.assertEqual(remote.call_args_list[0].kwargs['message']['id'],message['id'])
        self.assertIsNone(wb.state(self.project_id)['quota_wait'])

    def test_manual_delivery_proceeds_during_slow_auto_query_and_discards_late_results(self):
        import base64,zlib
        for reply in ({'usage':{'five_hour':{'utilization':0}}},
                      {'usage':{'five_hour':{'utilization':100}}},RuntimeError('offline')):
            with self.subTest(reply=reply):
                self.limit_fixture()
                entered=threading.Event();release=threading.Event()
                def query(*args,**kwargs):
                    entered.set()
                    if not release.wait(5):raise TimeoutError('test release missing')
                    if isinstance(reply,Exception):raise reply
                    return reply
                with patch.object(wb.time,'time',return_value=1316),patch.object(wb.subscription,'query',side_effect=query):
                    wb.check_quota_in_background(self.project_id)
                    checker=wb.QUOTA_CHECKERS[self.project_id]
                    try:
                        self.assertTrue(entered.wait(2))
                        with patch.object(wb,'ensure_watch'):message=wb.send(self.project_id,'手动消息')
                        dead={'state':{'phase':'stopped'},'alive':False,'offset':0,'eof':True,
                              'chunk':base64.b64encode(zlib.compress(b'')).decode(),'stderr':''}
                        with patch.object(wb,'start_remote'),patch.object(wb,'rpc',side_effect=[{'queued':True},dead]) as remote:
                            wb.watch(self.project_id)
                        self.assertTrue(checker.is_alive(),'delivery waited for subscription query')
                        self.assertEqual(remote.call_args_list[0].kwargs['message']['id'],message['id'])
                    finally:
                        release.set();checker.join(3)
                    self.assertFalse(checker.is_alive())
                self.assertIsNone(wb.state(self.project_id)['quota_wait'])
                self.assertFalse(any(m.get('origin')=='quota_resume' for m in wb.messages(self.project_id)))

    def test_ordinary_cli_error_is_not_a_new_quota_rejection(self):
        self.limit_fixture()
        with patch.object(wb,'ensure_watch'):wb.send(self.project_id,'手动重试')
        with (wb.folder(self.project_id)/'stream.jsonl').open('a') as log:
            log.write(json.dumps({'type':'result','is_error':True,'result':'Tool execution failed'})+'\n')
        wb.parse_stream(self.project_id)
        with patch.object(wb.subscription,'query') as query:
            wb.resume_quota_if_ready(self.project_id)
            query.assert_not_called()
        self.assertIsNone(wb.state(self.project_id)['quota_wait'])
        self.assertEqual(wb.state(self.project_id)['phase'],'attention')
        self.assertEqual(wb.state(self.project_id)['error'],'Tool execution failed')

    def test_native_progress_cancels_duplicate_auto_continuation(self):
        self.limit_fixture()
        with (wb.folder(self.project_id)/'stream.jsonl').open('a') as log:
            log.write(json.dumps({'type':'stream_event','event':{'type':'message_start'}})+'\n')
        wb.parse_stream(self.project_id)
        with patch.object(wb.subscription,'query') as query:
            wb.resume_quota_if_ready(self.project_id);query.assert_not_called()
        self.assertIsNone(wb.state(self.project_id)['quota_wait'])

    def test_service_upgrade_adopts_recorded_terminal_limit(self):
        self.limit_fixture()
        path=wb.folder(self.project_id)/'stream.jsonl'
        events=[json.loads(line) for line in path.read_text().splitlines()]
        events[-1]['is_error']=True;events[-1]['api_error_status']=429
        path.write_text(''.join(json.dumps(e)+'\n' for e in events))
        wb.update_state(self.project_id,phase='attention',quota_wait=None,last_rate_limit=None)
        with patch.object(wb,'ensure_watch') as watch,patch.object(wb,'ensure_tunnel') as tunnel,patch.object(wb.time,'time',return_value=1000):
            wb.restore_watchers();watch.assert_called_once_with(self.project_id)
            tunnel.assert_called_once_with()
        self.assertEqual(wb.state(self.project_id)['quota_wait']['id'],'quota-terminal')

    def test_quota_resume_restarts_dead_cli_before_delivering(self):
        self.limit_fixture()
        import base64,zlib
        dead={'state':{'phase':'stopped'},'alive':False,'offset':wb.state(self.project_id)['parsed_offset'],'eof':True,
              'chunk':base64.b64encode(zlib.compress(b'')).decode(),'stderr':''}
        wb.update_state(self.project_id,stream_offset=dead['offset'])
        recovered={'usage':{'five_hour':{'utilization':0},'seven_day':{'utilization':10}}}
        with patch.object(wb.time,'time',return_value=1316),\
             patch.object(wb,'check_quota_in_background',side_effect=wb.resume_quota_if_ready),\
             patch.object(wb.subscription,'query',return_value=recovered),patch.object(wb,'start_remote') as start,\
             patch.object(wb,'rpc',side_effect=[dead,{'queued':True},dead]):
            wb.watch(self.project_id)
        start.assert_called_once_with(self.project_id)
        self.assertEqual(wb.overview(self.project_id)['pending_message_ids'],[])
        self.assertIsNone(wb.state(self.project_id)['quota_wait'])

    def test_apply_checks_real_folder_conflicts_without_blocking_diff_view(self):
        with self.local_transfers():
            self.assertEqual(wb.refresh_changes(self.project_id),['src/value.txt'])
            self.assertEqual(wb.apply_changes(self.project_id),['src/value.txt'])
            self.assertEqual((self.workspace/'src/value.txt').read_text(),'v1')
            (self.cloud/'src/value.txt').write_text('v3')
            (self.workspace/'src/value.txt').write_text('local edit')
            self.assertEqual(wb.refresh_changes(self.project_id),['src/value.txt'])
            with self.assertRaisesRegex(ValueError,'存在同步冲突'):
                wb.apply_changes(self.project_id)
            self.assertEqual((self.workspace/'src/value.txt').read_text(),'local edit')

    def test_sync_preview_auto_merge_includes_local_only_edits_in_shared_baseline(self):
        path = 'src/notes.md'
        base = 'title\n\none\ntwo\nthree\n\nend\n'
        self.merge_inputs(path, base, base.replace('title', '本机标题'), base.replace('end', '云端进度'))
        self.merge_inputs('src/local-only.md', 'old\n', 'local only\n', 'old\n')
        with self.local_transfers(), patch.object(wb, 'ensure_watch') as watch:
            plan = sync.prepare(self.project_id)
            row = next(r for r in plan['files'] if r['path'] == path)
            self.assertEqual(row['resolution'], 'auto'); self.assertTrue(row['resolved'])
            preview = sync.detail(self.project_id, plan['id'], path)
            self.assertIn('本机标题', preview['versions']['result']['text'])
            self.assertIn('云端进度', preview['versions']['result']['text'])
            self.assertNotIn('云端进度', (self.workspace/path).read_text())
            self.assertNotIn('本机标题', (self.cloud/path).read_text())
            applied = sync.apply(self.project_id, plan['id'], plan['revision'])
            self.assertEqual(applied['status'], 'applied')
            self.assertEqual((self.workspace/path).read_bytes(), (self.cloud/path).read_bytes())
            self.assertEqual((self.workspace/path).read_bytes(), (wb.baseline_path(self.project_id)/path).read_bytes())
            self.assertEqual((self.workspace/'src/local-only.md').read_text(), 'local only\n')
            self.assertEqual((wb.baseline_path(self.project_id)/'src/local-only.md').read_text(), 'local only\n')
            self.assertEqual((self.cloud/'src/local-only.md').read_text(), 'local only\n')
            self.assertEqual(wb.refresh_changes(self.project_id), [])
            self.assertEqual(sync.apply(self.project_id, plan['id'], plan['revision'])['status'], 'applied')
            watch.assert_not_called()

    def test_sync_preview_reuses_last_cloud_tree_without_changing_common_baseline(self):
        with self.local_transfers() as transfer:
            old=sync.prepare(self.project_id)
            self.assertEqual(transfer.call_args.kwargs['copy_dest'],wb.baseline_path(self.project_id))
            reference=sync.load(self.project_id,old['id'])[0]/'cloud'
            before=bridge.manifest(wb.baseline_path(self.project_id))
            next_plan=sync.prepare(self.project_id)
            self.assertEqual(transfer.call_args.kwargs['copy_dest'],reference)
        self.assertEqual(bridge.manifest(wb.baseline_path(self.project_id)),before)
        self.assertEqual(old['files'],next_plan['files'])

    def test_sync_preview_transfer_failure_keeps_previous_plan_and_releases_snapshot(self):
        with self.local_transfers():old=sync.prepare(self.project_id)
        before=bridge.manifest(wb.baseline_path(self.project_id))
        with patch.object(wb,'rpc',side_effect=self.capture) as rpc,patch.object(bridge,'transfer',side_effect=RuntimeError('connection lost')):
            with self.assertRaisesRegex(RuntimeError,'connection lost'):sync.prepare(self.project_id)
        self.assertEqual([c.args[1] for c in rpc.call_args_list],['capture','release'])
        self.assertEqual(sync.current(self.project_id)['id'],old['id'])
        self.assertEqual(bridge.manifest(wb.baseline_path(self.project_id)),before)
        self.assertEqual(len(list((wb.runtime_folder(self.project_id)/'sync-plans').iterdir())),1)

    def test_sync_refresh_failure_releases_snapshot_and_reports_transport_reason(self):
        with patch.object(wb,'rpc',side_effect=self.capture) as rpc,patch.object(bridge,'transfer',side_effect=RuntimeError('connection lost')):
            with self.assertRaisesRegex(RuntimeError,'connection lost'):wb.refresh_changes(self.project_id)
        self.assertEqual([c.args[1] for c in rpc.call_args_list],['capture','release'])
        error=subprocess.CalledProcessError(12,['rsync'],stderr=b'connection unexpectedly closed')
        with patch.object(bridge,'command',side_effect=error):
            with self.assertRaisesRegex(RuntimeError,'rsync 退出码 12.*connection unexpectedly closed'):
                bridge.transfer('source','target','workbench-vps')

    def test_rsync_cached_reference_still_checks_same_size_same_time_edits(self):
        import os
        cache=self.base/'copy-reference';cache.mkdir()
        (cache/'value').write_text('old');(self.cloud/'value').write_text('new')
        os.utime(self.cloud/'value',ns=((cache/'value').stat().st_atime_ns,(cache/'value').stat().st_mtime_ns))
        destination=self.base/'download';destination.mkdir()
        bridge.transfer(str(self.cloud)+'/',str(destination)+'/', 'unused',copy_dest=cache)
        self.assertEqual((destination/'value').read_text(),'new')
        self.assertEqual((cache/'value').read_text(),'old')

    def test_sync_retries_only_transport_disconnect_on_the_same_frozen_snapshot(self):
        attempts=[]
        def download(*args,**values):
            attempts.append(args[0])
            if len(attempts)==1:
                raise RuntimeError('SSH disconnected') from subprocess.CalledProcessError(12,['rsync'])
            return self.transfer(*args,**values)
        with patch.object(wb,'rpc',side_effect=self.capture) as rpc,patch.object(bridge,'transfer',side_effect=download):
            plan=sync.prepare(self.project_id)
        self.assertEqual(plan['status'],'review')
        self.assertEqual(len(attempts),2);self.assertEqual(attempts[0],attempts[1])
        self.assertEqual([c.args[1] for c in rpc.call_args_list],['capture','release'])
        for code in (23,30):
            error=RuntimeError('not retryable');error.__cause__=subprocess.CalledProcessError(code,['rsync'])
            with patch.object(bridge,'transfer',side_effect=error) as transfer:
                with self.assertRaises(RuntimeError):sync.transfer_snapshot(wb.config(self.project_id),{'path':'snapshot'},self.base/'download')
            self.assertEqual(transfer.call_count,1)

    def test_large_preview_skips_full_read_and_diff_is_requested_explicitly(self):
        path = 'src/doc.md'
        self.merge_inputs(path, 'base\n', 'local\n', 'cloud\n')
        with patch.object(wb,'rpc',side_effect=self.capture), patch.object(bridge,'transfer',side_effect=self.transfer):
            plan = sync.prepare(self.project_id)
            root, _ = sync.load(self.project_id,plan['id'])
            (root/'local'/path).write_bytes(b'a' * (sync.PREVIEW_BYTES + 1))
            with patch.object(sync.difflib,'unified_diff',side_effect=AssertionError):
                view = sync.detail(self.project_id,plan['id'],path)
            self.assertTrue(view['versions']['local']['limited'])
            self.assertIsNone(view['versions']['local']['text'])
            self.assertNotIn('diffs',view)
            diffs = sync.detail(self.project_id,plan['id'],path,include_diffs=True)['diffs']
            self.assertIn('略过',diffs['local'])
            self.assertIn('+cloud',diffs['cloud'])

    def test_sync_conflict_editor_preserves_saved_results_when_rescanned(self):
        path = 'src/doc.md'
        self.merge_inputs(path, 'base\n', '本机修改\n', '云端修改\n')
        with self.local_transfers():
            plan = sync.prepare(self.project_id)
            detail = sync.detail(self.project_id, plan['id'], path)
            self.assertEqual(plan['unresolved'], 1)
            self.assertIn('<<<<<<< WORKBENCH_LOCAL', detail['versions']['result']['text'])
            with self.assertRaisesRegex(ValueError, '未解决'):
                sync.apply(self.project_id, plan['id'], plan['revision'])
            plan = sync.current(self.project_id)
            with self.assertRaisesRegex(ValueError, '冲突标记'):
                sync.resolve(self.project_id, plan['id'], plan['revision'], path, 'manual', detail['versions']['result']['text'])
            old_revision = plan['revision']
            plan = sync.resolve(self.project_id, plan['id'], old_revision, path, 'manual', '本机修改\n云端修改🙂\n')
            with self.assertRaisesRegex(ValueError, '预览已被更新'):
                sync.resolve(self.project_id, plan['id'], old_revision, path, 'cloud')
            rescanned = sync.prepare(self.project_id)
            self.assertEqual(rescanned['unresolved'], 0)
            self.assertEqual(sync.detail(self.project_id, rescanned['id'], path)['versions']['result']['text'], '本机修改\n云端修改🙂\n')
            sync.apply(self.project_id, rescanned['id'], rescanned['revision'])
            self.assertEqual((self.workspace/path).read_text(), '本机修改\n云端修改🙂\n')

    def test_sync_add_delete_binary_and_executable_resolution(self):
        self.merge_inputs('src/new.txt', None, None, 'new\n')
        self.merge_inputs('src/deleted.txt', 'old\n', 'old\n', None)
        self.merge_inputs('src/delete-conflict.txt', 'base\n', 'local kept\n', None)
        self.merge_inputs('src/binary.bin', b'\0base', b'\0local', b'\0cloud')
        self.merge_inputs('src/script.sh', 'echo base\n', 'echo base\n', 'echo cloud\n')
        (self.workspace/'src/script.sh').chmod(0o755)
        with self.local_transfers():
            plan = sync.prepare(self.project_id)
            self.assertEqual(plan['unresolved'], 2)
            self.assertTrue(sync.detail(self.project_id, plan['id'], 'src/binary.bin')['versions']['local']['binary'])
            plan = sync.resolve(self.project_id, plan['id'], plan['revision'], 'src/binary.bin', 'local')
            plan = sync.resolve(self.project_id, plan['id'], plan['revision'], 'src/delete-conflict.txt', 'local')
            sync.apply(self.project_id, plan['id'], plan['revision'])
            for root in (self.workspace, self.cloud, wb.baseline_path(self.project_id)):
                self.assertEqual((root/'src/new.txt').read_text(), 'new\n')
                self.assertFalse((root/'src/deleted.txt').exists())
                self.assertEqual((root/'src/delete-conflict.txt').read_text(), 'local kept\n')
                self.assertEqual((root/'src/binary.bin').read_bytes(), b'\0local')
                self.assertTrue((root/'src/script.sh').stat().st_mode & 0o111)

    def test_sync_refuses_stale_local_cloud_and_baseline_before_applying(self):
        self.merge_inputs('src/doc.md', 'base\n', 'local\n', 'cloud\n')
        with self.local_transfers():
            for location, message in ((self.workspace, '本机文件'), (self.cloud, '云端文件'), (wb.baseline_path(self.project_id), '同步基线')):
                plan = sync.prepare(self.project_id)
                plan = sync.resolve(self.project_id, plan['id'], plan['revision'], 'src/doc.md', 'manual', 'merged\n')
                old = (location/'src/doc.md').read_bytes()
                (location/'src/doc.md').write_text('newer edit\n')
                local_before = (self.workspace/'src/doc.md').read_bytes()
                cloud_before = (self.cloud/'src/doc.md').read_bytes()
                with self.assertRaisesRegex(ValueError, message):
                    sync.apply(self.project_id, plan['id'], plan['revision'])
                self.assertEqual((self.workspace/'src/doc.md').read_bytes(), local_before)
                self.assertEqual((self.cloud/'src/doc.md').read_bytes(), cloud_before)
                (location/'src/doc.md').write_bytes(old)

    def test_sync_rechecks_local_after_remote_roundtrip_and_recovers_by_rescanning(self):
        self.merge_inputs('src/doc.md', 'base\n', 'local\n', 'cloud\n')
        def rpc(project_id, op, **values):
            result = self.capture(project_id, op, **values)
            if op == 'sync_apply':
                (self.workspace/'src/doc.md').write_text('concurrent local edit\n')
            return result
        with patch.object(wb, 'rpc', side_effect=rpc), patch.object(bridge, 'transfer', side_effect=self.transfer):
            plan = sync.prepare(self.project_id)
            plan = sync.resolve(self.project_id, plan['id'], plan['revision'], 'src/doc.md', 'manual', 'merged\n')
            with self.assertRaisesRegex(ValueError, '合并结果已写入云端'):
                sync.apply(self.project_id, plan['id'], plan['revision'])
            self.assertEqual((self.workspace/'src/doc.md').read_text(), 'concurrent local edit\n')
            self.assertEqual((self.cloud/'src/doc.md').read_text(), 'merged\n')
        with self.local_transfers():
            plan = sync.prepare(self.project_id)
            plan = sync.resolve(self.project_id, plan['id'], plan['revision'], 'src/doc.md', 'local')
            sync.apply(self.project_id, plan['id'], plan['revision'])
            self.assertEqual((self.cloud/'src/doc.md').read_text(), 'concurrent local edit\n')

    def test_sync_remote_compares_all_files_and_retries_after_lost_response(self):
        self.merge_inputs('src/doc.md', 'base\n', 'local\n', 'cloud\n')
        lost = True
        def rpc(project_id, op, **values):
            nonlocal lost
            result = self.capture(project_id, op, **values)
            if op == 'sync_apply' and lost:
                lost = False
                raise subprocess.SubprocessError('lost reply')
            return result
        with patch.object(wb, 'rpc', side_effect=rpc), patch.object(bridge, 'transfer', side_effect=self.transfer):
            plan = sync.prepare(self.project_id)
            plan = sync.resolve(self.project_id, plan['id'], plan['revision'], 'src/doc.md', 'manual', 'merged\n')
            with self.assertRaisesRegex(ValueError, 'lost reply'):
                sync.apply(self.project_id, plan['id'], plan['revision'])
            plan = sync.current(self.project_id)
            sync.apply(self.project_id, plan['id'], plan['revision'])
            self.assertEqual((self.workspace/'src/doc.md').read_text(), 'merged\n')

    def test_sync_rejects_symlinks_and_non_preview_paths(self):
        with self.local_transfers():
            plan = sync.prepare(self.project_id)
            with self.assertRaisesRegex(ValueError, '不在这份'):
                sync.detail(self.project_id, plan['id'], '../../secret')
            (self.workspace/'src/value.txt').unlink()
            (self.workspace/'src/value.txt').symlink_to(self.cloud/'src/value.txt')
            with self.assertRaisesRegex(ValueError, '符号链接'):
                sync.apply(self.project_id, plan['id'], plan['revision'])

    def test_sync_http_preview_resolve_apply_and_push_metadata(self):
        self.merge_inputs('src/doc.md', 'base\n', 'local\n', 'cloud\n')
        with console_server() as base:
            headers = write_headers(base)
            def call(path, value=None):
                body = json.dumps(value).encode() if value is not None else None
                with urlopen(Request(base + path, data=body, headers=headers), timeout=5) as response:
                    return json.load(response)
            with self.local_transfers():
                view = live.ProjectView(self.project_id); view.refresh()
                plan = call('/api/sync-prepare', {'id': self.project_id})['plan']
                self.assertEqual(view.refresh()[1]['sync']['id'], plan['id'])
                self.assertEqual(call('/api/sync-plan?id=' + self.project_id)['plan']['unresolved'], 1)
                detail = call('/api/sync-file?id=' + self.project_id + '&plan=' + plan['id'] + '&path=src/doc.md')
                self.assertEqual(detail['versions']['local']['text'], 'local\n')
                plan = call('/api/sync-resolve', {'id': self.project_id, 'plan': plan['id'], 'revision': plan['revision'],
                    'path': 'src/doc.md', 'choice': 'manual', 'text': 'merged\n'})['plan']
                self.assertEqual((self.workspace/'src/doc.md').read_text(), 'local\n')
                result = call('/api/apply', {'id': self.project_id, 'plan': plan['id'], 'revision': plan['revision']})
                self.assertEqual(result['plan']['status'], 'applied')
                self.assertEqual((self.workspace/'src/doc.md').read_text(), 'merged\n')
                self.assertEqual((self.cloud/'src/doc.md').read_text(), 'merged\n')
                self.assertEqual(wb.overview(self.project_id)['sync']['status'], 'applied')

    def test_cancelled_legacy_job_does_not_run_test(self):
        job = self.legacy_job()
        self.rpc('tasks/cancel',taskId=job['id'])
        with patch.object(wb,'rpc',side_effect=self.capture),patch.object(bridge,'transfer') as transfer:
            wb.validate_job(self.project_id,job['id'])
            transfer.assert_not_called()
        self.assertEqual(wb.task(self.project_id,job['id'])['status'],'cancelled')

    def test_configured_test_files_can_be_modified_and_synced(self):
        (self.cloud/'tests/check.py').write_text('print("updated test")\n')
        with self.local_transfers():
            self.assertIn('tests/check.py',wb.refresh_changes(self.project_id))
            wb.apply_changes(self.project_id)
        self.assertEqual((self.workspace/'tests/check.py').read_text(),'print("updated test")\n')
        self.assertNotIn('editable_roots',wb.config(self.project_id))

    def test_log_is_drained_after_cli_exit(self):
        wb.update_state(self.project_id,phase='error',error='SSH poll 失败，退出码 1：')
        first=(json.dumps({'type':'assistant','message':{'content':[{'type':'text','text':'已完成'}]}})+'\n').encode()
        last=(json.dumps({'type':'result','session_id':'fixture','usage':{'output_tokens':7}})+'\n').encode()
        import base64,zlib
        replies=[{'state':{'phase':'stopped'},'alive':False,'offset':len(first),'eof':False,
                  'chunk':base64.b64encode(zlib.compress(first)).decode(),'stderr':''},
                 {'state':{'phase':'stopped'},'alive':False,'offset':len(first+last),'eof':True,
                  'chunk':base64.b64encode(zlib.compress(last)).decode(),'stderr':''}]
        with patch.object(wb,'rpc',side_effect=replies) as remote:
            wb.watch(self.project_id)
            self.assertEqual(remote.call_count,2)
        self.assertEqual(wb.state(self.project_id)['last_usage']['output_tokens'],7)
        self.assertIsNone(wb.state(self.project_id)['error'])
        self.assertEqual((wb.folder(self.project_id)/'stream.jsonl').read_bytes(),first+last)

    def test_http_authorization_and_project_endpoints(self):
        with console_server() as base:
            def request(path,body=None,headers=None):
                data=None if body is None else json.dumps(body).encode()
                try:
                    with urlopen(Request(base+path,data=data,headers={**CONSOLE_AUTH, **(headers or {})}),timeout=5) as response:
                        return response.status,json.load(response)
                except HTTPError as error:
                    if error.code==304:return 304,{'headers':dict(error.headers),'body':error.read()}
                    return error.code,json.load(error)
            self.assertEqual(request('/api/projects',headers={'X-Wevia-Console':''})[0],403)
            self.assertEqual(request('/api/projects')[1]['projects'][0]['id'],self.project_id)
            for asset, kind in (('native-commands.zh-CN.js','application/javascript'),('slash-commands.js','application/javascript'),('slash-commands.css','text/css')):
                with urlopen(Request(base+'/assets/'+asset,headers=CONSOLE_AUTH),timeout=5) as response:
                    self.assertTrue(response.headers['Content-Type'].startswith(kind))
                    self.assertTrue(response.read())
            self.assertEqual(request('/api/project?id='+self.project_id)[0],200)
            with urlopen(Request(base+'/api/project?id='+self.project_id,headers=CONSOLE_AUTH),timeout=5) as response:
                tag=response.headers['ETag'];response.read()
            wb.update_state(self.project_id,last_poll_at='2026-11-09T06:00:00+00:00')
            code,cached=request('/api/project?id='+self.project_id,headers={'If-None-Match':tag})
            self.assertEqual(code,304);self.assertEqual(cached['body'],b'')
            self.assertEqual(cached['headers']['X-Workbench-Poll-At'],'2026-11-09T06:00:00+00:00')
            wb.append(self.project_id,'event','new activity')
            self.assertEqual(request('/api/project?id='+self.project_id,headers={'If-None-Match':tag})[0],200)
            self.assertEqual(request('/api/message',{'id':self.project_id,'text':'x'})[0],403)
            headers={'X-Workspace-Token':ui.CSRF,'Origin':base.replace('http:','https:')}
            with patch.object(wb, 'NODE_STATE', str(wb.STATE)):
                code, project = request('/api/projects', {'workspace':str(self.cloud), 'select':False}, headers)
                self.assertEqual(code, 200)
                self.assertNotEqual(project['id'], self.project_id)
                self.assertEqual(wb.read(wb.STATE / 'projects.json')['selected'], self.project_id)
            settings=request('/api/settings?id='+self.project_id)[1]
            self.assertIsInstance(settings['revision'],str)
            changed={**settings['config'],'name':'saved project'}
            # JSON numbers in a browser would round nanosecond revisions here.
            wire=json.loads(json.dumps({'revision':settings['revision']}),parse_int=float)['revision']
            response=request('/api/settings',{'id':self.project_id,'revision':wire,'config':changed},headers)
            self.assertEqual(response[0],200)
            self.assertEqual(response[1]['config']['name'],'saved project')
            self.assertEqual(request('/api/settings',{'id':self.project_id,'revision':wire,'config':settings['config']},headers)[0],409)
            self.assertEqual(wb.config(self.project_id)['name'],'saved project')
            body={'id':self.project_id,'request':{'name':'界面探针','argv':['{python}','-V']}}
            for endpoint in ('/api/test', '/api/test-plan'):
                self.assertEqual(request(endpoint,body,headers)[0],404)
            self.assertEqual(wb.jobs(self.project_id), [])
            job=self.legacy_job(body['request'])
            (wb.job_path(self.project_id,job['id'])/'round-1-check-1.log').write_text('历史验证日志')
            query='id='+self.project_id+'&job='+job['id']
            self.assertEqual(request('/api/test-output?'+query)[1]['text'],'历史验证日志')
            self.assertIn('界面探针',request('/api/artifact?'+query+'&kind=request')[1]['text'])
            with patch.object(wb,'rpc',return_value={'queued':True,'id':'control-id'}) as rpc,patch.object(wb,'ensure_watch'):
                self.assertEqual(request('/api/native-control',{'id':self.project_id,'request':{'subtype':'interrupt'}},headers)[0],200)
                self.assertEqual(rpc.call_args.kwargs['request']['subtype'],'interrupt')
                self.assertEqual(request('/api/native-response',{'id':self.project_id,'request_id':'native-question','response':{'behavior':'allow','updatedInput':{'answers':{'Q':'A'}}}},headers)[0],200)
                self.assertEqual(rpc.call_args.kwargs['response']['updatedInput']['answers'],{'Q':'A'})
            with patch.object(wb,'ensure_watch') as watch:
                text='  '+('中文🙂'*100001)+'\n'
                self.assertGreater(len(json.dumps({'text':text}).encode()),1024*1024)
                code,reply=request('/api/message',{'id':self.project_id,'text':text,'message_mode':'queue'},headers)
                self.assertEqual(code,200)
                self.assertEqual(reply['text'],text)
                self.assertEqual(reply['message_mode'],'queue')
                watch.assert_called_once_with(self.project_id)
            mcp='/mcp/'+self.project_id
            body={'jsonrpc':'2.0','id':3,'method':'server/discover','params':{'_meta':META}}
            self.assertEqual(request(mcp,body)[0],404)
            self.assertEqual(request('/api/artifact?id='+self.project_id+'&kind=../../private')[0],400)
            with http_server(ui.MCPHandler) as base:
                self.assertEqual(request('/api/projects')[0],405)
                self.assertEqual(request('/api/message',{},headers)[0],404)
                self.assertEqual(request(mcp,body)[0],401)
                auth={'Authorization':'Bearer '+wb.token(self.project_id)}
                self.assertEqual(request(mcp,body,auth)[1]['result']['supportedVersions'],[ui.PROTOCOL])
                self.assertEqual(request(mcp,body,{**auth,'Origin':'https://example.com'})[0],403)

    def test_native_worker_keeps_input_open_between_messages(self):
        project=self.base/'remote-project';control=self.base/'remote-control'
        project.mkdir();(project/'src').mkdir();(project/'tests').mkdir();control.mkdir();(control/'inbox').mkdir()
        cfg={'root':'fixture','model':'claude-opus-5-5','effort':'medium','session_id':None,
             'system_prompt':'use native terminal',
             'mcp_url':'http://127.0.0.1:1/mcp/fixture','mcp_token':'fixture-token','tmux_session':'fixture'}
        bridge.save(control/'launch.json', cfg)
        program=("import json,sys\nfor line in sys.stdin:\n e=json.loads(line)\n"
                 " if e['type']=='control_request':print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':e['request_id'],'response':{'commands':[]}}}),flush=True)\n"
                 " else:print(json.dumps({'type':'result','result':e['message']['content'],'test_priority':e.get('priority'),'test_origin':e.get('origin')}),flush=True)\n")
        with patch.object(rs, 'root_paths', return_value=(self.base, project, control)), \
                running_worker(control, program) as (thread, calls):
            for index in range(2):
                identifier=('00000000-0000-4000-8000-%012d'%index)
                bridge.save(control/'inbox'/(identifier+'.json'),{'id':identifier,'text':'message '+str(index)})
                stream = control/'stream.jsonl'
                poll(lambda: stream.exists() and f'message {index}' in stream.read_text(),
                     seconds=6, what=f'persistent worker input {index}')
                self.assertTrue(thread.is_alive())
            calls.assert_called_once()
            args = calls.call_args.args[0]
            results=[json.loads(line) for line in (control/'stream.jsonl').read_text().splitlines() if json.loads(line).get('type')=='result']
            self.assertEqual([row['test_priority'] for row in results],['next','next'])
            self.assertTrue(all(row['test_origin']=={'kind':'human'} for row in results))
            self.assertIn('stream-json',args)
            self.assertNotIn('--json-schema',args)
            self.assertNotIn('mcp__*',args)
            self.assertEqual(args[args.index('--permission-prompt-tool')+1],'stdio')
            self.assertEqual((control/'system.md').read_text(),'use native terminal')
            self.assertNotIn('--settings',args)
            self.assertNotIn('--permission-mode',args)
            for option in ('--restricted','--tools','--allowedTools','--disallowedTools','--strict-mcp-config'):
                self.assertNotIn(option,args)

    def test_prompt_suggestion_comes_from_supported_cli_and_expires_on_new_input(self):
        with patch.object(rs.shutil,'which',return_value='claude'), patch.object(rs.subprocess,'run') as probe:
            probe.return_value=SimpleNamespace(returncode=0,stdout=b'  --prompt-suggestions    Suggest next prompt')
            self.assertTrue(rs._prompt_suggestions_supported('claude',{}))
            self.assertFalse(rs._prompt_suggestions_supported('claude',{'CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION':'false'}))
            probe.return_value.stdout=b'--print'
            self.assertFalse(rs._prompt_suggestions_supported('claude',{}))
            probe.side_effect=subprocess.TimeoutExpired('claude',4)
            self.assertFalse(rs._prompt_suggestions_supported('claude',{}))
        control=self.base/'suggestion'
        control.mkdir()
        state={'control_offset':0,'phase':'working','session_id':'s','generation':'g','pending_requests':{}}
        def emit(**event):
            with (control/'stream.jsonl').open('a',encoding='utf8') as stream:
                print(json.dumps(event),file=stream)
            rs.read_native_output(control,state)
            return rs.native_status(control,state)['suggestion']
        self.assertIsNone(emit(type='prompt_suggestion',session_id='s',suggestion='early'))
        emit(type='result',uuid='first',session_id='s',is_error=False)
        self.assertIsNone(emit(type='prompt_suggestion',session_id='another',suggestion='private'))
        self.assertEqual(emit(type='prompt_suggestion',session_id='s',suggestion='  next  '),
                         {'turn_id':'first','text':'next'})
        self.assertIsNone(emit(type='stream_event',event={'type':'message_start'}))
        emit(type='result',uuid='failed',is_error=True)
        self.assertIsNone(emit(type='prompt_suggestion',session_id='s',suggestion='wrong'))

    def test_native_questions_plan_permissions_and_interrupt_use_control_protocol(self):
        project=self.base/'native-project';control=self.base/'native-control'
        project.mkdir();control.mkdir();(control/'inbox').mkdir()
        (project/'CLAUDE.md').write_text('Rules loaded by Claude, not copied into the system prompt.')
        cfg={'root':'fixture','model':'','effort':'','session_id':None,'system_prompt':'',
             'mcp_url':'http://127.0.0.1:1/mcp/fixture','mcp_token':'fixture','tmux_session':'fixture'}
        bridge.save(control/'launch.json', cfg)
        program="""import json,sys
for line in sys.stdin:
 e=json.loads(line)
 if e['type']=='control_request':
  print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':e['request_id'],'response':{'commands':[{'name':'compact','description':'Compact context'}]}}}),flush=True)
 elif e['type']=='user':
  tool=e['message']['content']
  print(json.dumps({'type':'control_request','request_id':tool,'request':{'subtype':'can_use_tool','tool_name':tool,'input':{'questions':[{'question':'Choose?','options':[{'label':'A'},{'label':'B'}]}]} if tool=='AskUserQuestion' else {'plan':'Plan text'} if tool=='ExitPlanMode' else {'command':'echo 42'}}}),flush=True)
 else:print(json.dumps({'type':'result','result':e['response']['response']}),flush=True)
"""
        def wait_state(ready):
            # Windows can briefly deny a read during replacement. Assert on
            # the snapshot that satisfied the predicate, without a second read.
            return poll(lambda: wb.read(control/'session.json', {}), ready,
                        seconds=6, interval=.03, what='native protocol event')

        with patch.object(rs, 'root_paths', return_value=(self.base, project, control)), \
                patch.object(rs, 'alive', return_value=True), running_worker(control, program) as (_, calls):
            initial = wait_state(lambda state: state.get('initialized'))
            pid = initial['cli_pid']
            self.assertNotIn('--append-system-prompt-file',calls.call_args.args[0])
            self.assertEqual((control/'system.md').read_text(),'')
            self.assertEqual(initial['commands'][0]['name'],'compact')
            for tool in ('AskUserQuestion','ExitPlanMode','Bash'):
                identifier=str(__import__('uuid').uuid4())
                rs.dispatch({'root':'fixture','op':'message','message':{'id':identifier,'text':tool}})
                wait_state(lambda state: state.get('phase') == 'waiting_input'
                           and tool in state.get('pending_requests', {}))
                response={'behavior':'allow','updatedInput':{'answers':{'Choose?':'B'}}} if tool=='AskUserQuestion' else {'behavior':'allow','updatedInput':{'plan':'Plan text'}} if tool=='ExitPlanMode' else {'behavior':'deny','message':'User declined'}
                with self.assertRaisesRegex(ValueError,'已重启'):
                    rs.dispatch({'root':'fixture','op':'native_response','id':str(__import__('uuid').uuid4()),
                                 'expected_generation':'expired','request_id':tool,'response':response})
                rs.dispatch({'root':'fixture','op':'native_response','id':str(__import__('uuid').uuid4()),
                             'expected_generation':initial['generation'],'request_id':tool,'response':response})
                state = wait_state(lambda state: state.get('phase') == 'idle')
                self.assertEqual(rs.native_status(control,state)['requests'],[])
            for request in ({'subtype':'set_permission_mode','mode':'plan'},{'subtype':'interrupt'}):
                identifier=str(__import__('uuid').uuid4())
                rs.dispatch({'root':'fixture','op':'native_control','id':identifier,'request':request})
                state = wait_state(lambda state: state.get('last_control_result',{}).get('id') == identifier)
            self.assertEqual(state['cli_pid'],pid);self.assertEqual(state['permission_mode'],'plan')
            log=(control/'stream.jsonl').read_text()
            self.assertIn('"Choose?": "B"',log);self.assertIn('User declined',log)
            with self.assertRaisesRegex(ValueError,'已结束'):
                rs.dispatch({'root':'fixture','op':'native_response','id':str(__import__('uuid').uuid4()),'request_id':'Bash','response':{}})


class QuotaCheck(unittest.TestCase):
    def test_windows_launcher_uses_independent_windows_supervisor(self):
        import os
        with patch.dict(os.environ,{'WSL_DISTRO_NAME':'Ubuntu-22.04'}),patch('pathlib.Path.is_file',return_value=True),\
             patch.object(ui.subprocess,'run',side_effect=[SimpleNamespace(stdout='C:\\work area\\claude'),SimpleNamespace(returncode=0)]) as run,\
             patch.object(ui.subprocess,'Popen') as detached:
            ui.launch_server()
        detached.assert_not_called()
        command=run.call_args_list[1].args[0][-1]
        self.assertIn('workbench-service.ps1',command)
        self.assertIn('-Action Start',command)
        self.assertIn("-Distribution 'Ubuntu-22.04'",command)
        self.assertNotIn('Start-Process',command)

    def test_expired_access_token_refreshes_with_official_cli(self):
        opener=SimpleNamespace(open=Mock(side_effect=[
            HTTPError('https://api.anthropic.com/api/oauth/usage',401,'expired',{},io.BytesIO()),
            io.BytesIO(json.dumps({'five_hour':{'utilization':26},'seven_day':{'utilization':5}}).encode())]))
        output=io.StringIO()
        with patch('pathlib.Path.read_text',side_effect=[json.dumps({'claudeAiOauth':{'accessToken':v}}) for v in ('old','new')]),\
             patch('urllib.request.build_opener',return_value=opener),\
             patch('subprocess.run',return_value=SimpleNamespace(returncode=0)) as refresh,redirect_stdout(output):
            exec(ui.USAGE_QUERY,{})
        self.assertEqual(refresh.call_args.args[0],[str(Path.home()/'.local/bin/claude'),'auth','status'])
        self.assertEqual([c.args[0].get_header('Authorization') for c in opener.open.call_args_list],['Bearer old','Bearer new'])
        self.assertEqual(json.loads(output.getvalue())['usage']['five_hour']['utilization'],26)

    def test_rate_limit_does_not_refresh_or_loop(self):
        opener=SimpleNamespace(open=Mock(side_effect=HTTPError('https://api.anthropic.com/api/oauth/usage',429,'limited',{},io.BytesIO())))
        output=io.StringIO()
        with patch('pathlib.Path.read_text',return_value=json.dumps({'claudeAiOauth':{'accessToken':'fixture'}})),\
             patch('urllib.request.build_opener',return_value=opener),patch('subprocess.run') as refresh,redirect_stdout(output):
            with self.assertRaises(SystemExit):exec(ui.USAGE_QUERY,{})
        refresh.assert_not_called()
        self.assertEqual(opener.open.call_count,1)
        self.assertEqual(json.loads(output.getvalue())['http_status'],429)

    def test_remote_query_error_is_readable_and_preserves_cache(self):
        with tempfile.TemporaryDirectory() as directory:
            cache=Path(directory)/'quota.json'
            cache.write_text('{"checked_at":"old","usage":{}}')
            import os
            os.utime(cache,(0,0))
            error=subprocess.CalledProcessError(1,['ssh'],output=b'{"error":"Login expired","http_status":401}')
            with patch.object(ui,'STATE',Path(directory)),patch.object(bridge,'command',side_effect=error):
                with self.assertRaisesRegex(RuntimeError,'Login expired.*HTTP 401'):ui.quota()
            self.assertEqual(json.loads(cache.read_text())['checked_at'],'old')


if __name__=='__main__':
    unittest.main(verbosity=2)
