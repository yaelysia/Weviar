"""Run project MCP submissions through the real node/worker and a synthetic model."""
import json
import os
from pathlib import Path
import shutil
import sys
import unittest
import uuid

from tests import wait_for
from tests.test_native_mesh import CatalogNode
from tests.test_native_http import NodeFixture
from wevia_platform import ARCH


APP_SERVER = r'''
import json, re, sys, uuid
from pathlib import Path
root = Path(__file__).parent
if sys.argv[1:] == ['--version']:
    print('codex-cli 1.2.3'); raise SystemExit
assert sys.argv[1:5] == ['app-server','--stdio','--enable','default_mode_request_user_input']
assert sys.argv[5] == '-c' and sys.argv[6].startswith('mcp_servers.wevia={url="http://127.0.0.1:')
thread = None
def emit(value):
    print(json.dumps(value),flush=True)
for line in sys.stdin:
    request = json.loads(line)
    with (root/'requests.jsonl').open('a') as stream:
        print(json.dumps(request),file=stream)
    method = request.get('method')
    if method == 'initialized':
        continue
    if method == 'initialize':
        result = {}
    elif method in ('thread/start','thread/resume','thread/fork'):
        thread = request['params']['threadId'] if method == 'thread/resume' else str(uuid.uuid4())
        result = {'thread':{'id':thread},'runtimeWorkspaceRoots':request['params']['runtimeWorkspaceRoots']}
        if 'approvalsReviewer' in request['params']:
            assert request['params']['sandbox']=='workspace-write'
            assert request['params']['approvalPolicy']=='on-request'
            result.update(approvalsReviewer=request['params']['approvalsReviewer'],approvalPolicy='on-request',sandbox={'type':'workspaceWrite'})
    elif method in ('turn/start','review/start'):
        for context in request['params'].get('additionalContext', {}).values():
            assert re.fullmatch(r'[a-z][a-z0-9_]{0,63}', context['name']), context
        turn = str(uuid.uuid4())
        emit({'id':request['id'],'result':{'turn':{'id':turn}}})
        if request['params'].get('input',[{}])[0].get('text') == 'async question':
            queued = None
            question = {'type':'agentMessage','delivery':'async','id':'prompt','text':'Pick?',
                        'questions':[{'title':'Pick?', 'options':['A','B']},{'title':'Why?','options':None}]}
            for method in ('item/started','item/completed'):
                emit({'method':method, 'params':{'threadId':thread,'turnId':turn,'item':question}})
            continue
        if request['params'].get('input',[{}])[0].get('text') == 'hold turn':
            queued = None
            continue
        emit({'method':'item/completed','params':{'threadId':thread,'turnId':turn,
              'item':{'type':'agentMessage','text':'合成项目结果'}}})
        emit({'method':'turn/completed','params':{'threadId':thread,'turnId':turn,
              'turn':{'id':turn,'status':'completed'}}})
        continue
    elif method == 'thread/prediction/request':
        params = request['params']
        assert params == {'threadId':thread,'sourceTurnId':turn}
        for source, text in [('old','wrong'),(turn,'下一步验证')]:
            emit({'method':'thread/prediction/updated','params':{'threadId':thread,'sourceTurnId':source,
                  'result':{'type':'completed','text':text}}})
        result = {}
    elif method == 'thread/queue/add':
        params = request['params']
        assert params['threadId'] == thread and queued is None
        queued = params['clientUserMessageId']
        result = {'queuedSubmission':{'id':'native-queue-id','clientUserMessageId':queued,'input':params['input']}}
    elif method == 'turn/steer':
        params = request['params']
        assert params['threadId'] == thread and params['expectedTurnId'] == turn
        if params['input'][0]['text'] == 'reject':
            emit({'id':request['id'],'error':{'code':-32602,'message':'fixture rejected'}})
            continue
        emit({'id':request['id'],'result':{'turnId':turn}})
        if params['input'][0]['text'].startswith('Pick?'):
            emit({'method':'item/completed','params':{'threadId':thread,'turnId':turn,'item':question}})
            continue
        emit({'method':'item/completed','params':{'threadId':thread,'turnId':turn,
              'item':{'type':'agentMessage','text':params['input'][0]['text']}}})
        emit({'method':'turn/completed','params':{'threadId':thread,'turn':{'id':turn,'status':'completed'}}})
        if queued:
            turn = str(uuid.uuid4())
            emit({'method':'turn/started','params':{'threadId':thread,'turn':{'id':turn}}})
            emit({'method':'item/started','params':{'threadId':thread,'turnId':turn,
                  'item':{'type':'userMessage','clientId':queued}}})
            queued = None
        continue
    else:
        raise AssertionError(request)
    emit({'id':request['id'],'result':result})
'''


@unittest.skipUnless(sys.platform.startswith('linux'), 'Linux account-local node fixture')
class ProjectAgentMcpTest(unittest.TestCase):
    def project_node(self):
        (node,) = CatalogNode.group(self, 'a')
        node.reap()
        cli = node.home/'codex'
        cli.write_text('#!'+sys.executable+'\n'+APP_SERVER,encoding='utf-8')
        cli.chmod(0o700)
        worker = node.app/'terminal-bin'/ARCH/'workbench'
        worker.parent.mkdir(parents=True)
        native = os.environ.get('WEVIA_TEST_NODE_BINARY')
        shutil.copy2(Path(native).with_name('workbench') if native else
                     Path(__file__).resolve().parents[1]/'terminal-prototype/target/release/workbench',worker)
        node.start_terminal_fixture()
        node.restart()
        self.assertIn('project.agent.mcp.v1',node.mcp('get_device_status',{'device':'local'})['capabilities'])
        node.op('mesh-create')
        created = node.op('project-create',name='合成项目',device_id=node.endpoint,path=str(node.home))
        project_id = created['project_id']
        directory_id = created['directory_id']
        context = node.mcp('call_capability',{'id':'project.workspace.get','arguments':{
            'project_id':project_id,'directory_id':directory_id}})
        directory = next(d for d in context['directories'] if d['id']==directory_id)
        selected = {'project_id':project_id,'directory_id':directory_id,
                    'working_directory':directory['path'],
                    **{key:directory[key] for key in ('member','incarnation')}}
        return node, selected, directory

    def test_next_prompt_uses_the_last_queued_turn_and_never_submits_an_input(self):
        node, selected, _ = self.project_node()
        task = node.mcp('delegate_to_codex',dict(device='local',request_id=uuid.uuid4().hex[:24],
            task='hold turn',weviar_project=selected,skip_git_repo_check=True,prompt_suggestions=True))['task']
        self.addCleanup(node.mcp,'cancel_task',{'task':task})
        def manage(op,**params):
            return node.op('node-manage',endpoint='local',connection=None,
                           operation='codex-task-'+op,params={'id':task['id'],**params})
        def live(previous=None):
            return wait_for(lambda:manage('progress').get('live_input'),
                            lambda s:s and s['turn_id']!=previous,what='等待当前轮')
        def submit(turn,mode,text):
            return manage('input',thread_id=turn['thread_id'],turn_id=turn['turn_id'],
                          request_id=uuid.uuid4().hex[:24],mode=mode,message=text,inline_images=[])
        first = live()
        submit(first,'queue','later')
        submit(first,'steer','finish')
        second = live(first['turn_id'])
        submit(second,'steer','done')
        record = node.await_task(task,interval=.05,terminal=('error','cancelled','unknown'))['record']
        self.assertEqual(record['result']['content'][1]['text'],'done')
        def prediction():
            for path in node.home.rglob('prediction.json'):
                return json.loads(path.read_text())
        value = wait_for(prediction,lambda row:row and row.get('text'),what='收到原生建议')
        self.assertEqual(value,{'turn_id':second['turn_id'],'text':'下一步验证'})
        calls = [json.loads(line) for line in (node.home/'requests.jsonl').read_text().splitlines()]
        self.assertEqual([r['method'] for r in calls if r.get('method','').startswith(('turn/','thread/queue/','thread/prediction/'))],
                         ['turn/start','thread/queue/add','turn/steer','turn/steer','thread/prediction/request'])

    def test_async_question_steers_once_without_blocking_or_reopening(self):
        node, selected, _ = self.project_node()
        task = node.mcp('delegate_to_codex',dict(device='local',request_id=uuid.uuid4().hex[:24],
            task='async question',weviar_project=selected,skip_git_repo_check=True))['task']
        self.addCleanup(node.mcp,'cancel_task',{'task':task})
        def manage(op,**params):
            return node.op('node-manage',endpoint='local',connection=None,
                           operation='codex-task-'+op,params={'id':task['id'],**params})
        row = wait_for(lambda:manage('progress'),lambda r:r.get('live_input',{}).get('prompts'),
                       what='可选提问显示')
        self.assertEqual((row['phase'],row['pending']),('running',[]))
        live = row['live_input']
        group, = live['prompts']
        self.assertEqual(group['questions'][0]['options'],['A','B'])
        target = dict(thread_id=live['thread_id'],turn_id=live['turn_id'])
        answer = dict(**target,request_id=uuid.uuid4().hex[:24],mode='answer',question_id=group['id'],answers=['B','custom'])
        reply = manage('input',**answer)
        self.assertEqual(reply['state'],'steered')
        self.assertEqual(manage('input',**answer),reply)
        self.assertEqual(manage('progress')['live_input']['prompts'],[])
        code,_ = node.raw_action(dict(action='node-manage',endpoint='local',connection=None,
            operation='codex-task-input',params=dict(answer,id=task['id'],request_id=uuid.uuid4().hex[:24])),node.csrf)
        self.assertNotEqual(code,200)
        manage('input',**target,mode='steer',request_id=uuid.uuid4().hex[:24],message='finish',inline_images=[])
        calls = [json.loads(line) for line in (node.home/'requests.jsonl').read_text().splitlines()]
        self.assertEqual([r['params']['input'][0]['text'] for r in calls if r.get('method')=='turn/steer'],
                         ['Pick?\nB\n\nWhy?\ncustom','finish'])

    def test_running_codex_uses_native_queue_and_steers_only_the_expected_turn(self):
        node, selected, _ = self.project_node()
        task = node.mcp('delegate_to_codex',dict(device='local',request_id=uuid.uuid4().hex[:24],
            task='hold turn',weviar_project=selected,skip_git_repo_check=True))['task']
        self.addCleanup(node.mcp,'cancel_task',{'task':task})
        def manage(op,**params):
            return node.op('node-manage',endpoint='local',connection=None,
                           operation='codex-task-'+op,params={'id':task['id'],**params})
        def current(previous=None):
            return wait_for(lambda:manage('progress').get('live_input'),
                lambda s:s and s['turn_id']!=previous,what='原生轮次接受输入')
        def message(live,mode,text):
            return dict(thread_id=live['thread_id'],turn_id=live['turn_id'],request_id=uuid.uuid4().hex[:24],
                        mode=mode,message=text,inline_images=[])
        first=current()
        self.assertEqual(manage('input',**message(first,'steer','reject'))['state'],'rejected')
        later=message(first,'queue','after this turn')
        later['inline_images']=['data:image/png;base64,iVBORw0KGgo=']
        ack=manage('input',**later)
        self.assertEqual(ack['state'],'queued')
        self.assertEqual(manage('input',**later),ack)
        self.assertEqual(current()['queued'],[later['request_id']])
        self.assertEqual(manage('input',**message(first,'steer','now'))['state'],'steered')
        second=current(first['turn_id'])
        self.assertEqual(second['queued'],[])
        self.assertEqual(manage('input-status',thread_id=first['thread_id'],request_id=later['request_id']),ack)
        code,_=node.raw_action(dict(action='node-manage',endpoint='local',connection=None,
            operation='codex-task-input',params=dict(id=task['id'],**message(first,'steer','stale'))),node.csrf)
        self.assertNotEqual(code,200)
        self.assertEqual(manage('input',**message(second,'steer','finish'))['state'],'steered')
        record=node.await_task(task,interval=.05,terminal=('error','cancelled','unknown'))['record']
        self.assertEqual(record['result']['content'][1]['text'],'finish')
        calls=[json.loads(line) for line in (node.home/'requests.jsonl').read_text().splitlines()]
        self.assertEqual([r['method'] for r in calls if r.get('method','').startswith(('turn/','thread/queue/'))],
            ['turn/start','turn/steer','thread/queue/add','turn/steer','turn/steer'])
        queued=next(r['params'] for r in calls if r.get('method')=='thread/queue/add')
        self.assertEqual(queued['input'][-1],{'type':'image','url':later['inline_images'][0]})

    def test_project_codex_start_resume_fork_receipt_and_ui_policy(self):
        node, selected, directory = self.project_node()
        project_id, directory_id = selected['project_id'], selected['directory_id']
        arguments = {'device':'local','request_id':uuid.uuid4().hex[:24],'task':'first turn',
                     'weviar_project':selected,'skip_git_repo_check':True,'model':'fixture-model',
                     'reasoning_effort':'high','web_search':'disabled','output_schema':{'type':'object'}}

        def wait(task):
            return node.await_task(task, interval=.05, terminal=('error','cancelled','unknown'))

        def requests():
            return [json.loads(line) for line in (node.home/'requests.jsonl').read_text().splitlines()]

        def submit(options):
            receipt = node.mcp('delegate_to_codex',options)
            self.addCleanup(node.mcp,'cancel_task',{'task':receipt['task']})
            return receipt['task'],wait(receipt['task'])

        task, first = submit(arguments)
        self.assertEqual(task['owner_device'],node.endpoint)
        self.assertTrue(task['owner_account'])
        self.assertNotIn('connection',task)
        record = first['record']
        self.assertEqual(record['project_binding']['id'],project_id)
        self.assertEqual(record['project_binding']['incarnation'],directory['incarnation'])
        shown=node.op('node-manage',endpoint='local',connection=None,operation='codex-task-progress',params={'id':task['id']})
        self.assertEqual(shown['id'],task['id'])
        self.assertEqual(shown['progress']['partial'],'合成项目结果')
        self.assertNotIn('worker_key',shown)
        started = next(r['params'] for r in requests() if r.get('method')=='thread/start')
        self.assertEqual(started['sandbox'],'read-only')
        self.assertEqual(started['model'],'fixture-model')
        self.assertEqual(started['config']['model_reasoning_effort'],'high')
        turn = next(r['params'] for r in requests() if r.get('method')=='turn/start')
        fragment = turn['additionalContext']['weviar.project']
        self.assertEqual(fragment['kind'],'untrusted')
        self.assertIn(project_id,fragment['value'])
        self.assertEqual(turn['input'],[{'type':'text','text':'first turn'}])
        self.assertEqual(turn['outputSchema'],{'type':'object'})
        self.assertEqual(node.mcp('delegate_to_codex',arguments)['task'],task)
        for key,value in [('write',True),('model','different'),('reasoning_effort','low')]:
            error = node.mcp('delegate_to_codex',{**arguments,key:value},error=True)
            self.assertIn('同一 request_id',error['error'])
        self.assertEqual(sum(r.get('method')=='turn/start' for r in requests()),1)

        for key in ('member','incarnation','working_directory'):
            rejected = {**arguments,'request_id':uuid.uuid4().hex[:24],
                        'weviar_project':{**selected,key:'stale'}}
            self.assertIn('变化',node.mcp('delegate_to_codex',rejected,error=True)['error'])
        for key in ('workspace','worktree','cwd'):
            rejected = {**arguments,'request_id':uuid.uuid4().hex[:24],key:str(node.home)}
            self.assertIn('不能另选',node.mcp('delegate_to_codex',rejected,error=True)['error'])
        rejected = {**arguments,'request_id':uuid.uuid4().hex[:24],'owner_account':'another-account'}
        self.assertIn('账户',node.mcp('delegate_to_codex',rejected,error=True)['error'])

        resumed_task, resumed = submit({**arguments,'request_id':uuid.uuid4().hex[:24],'task':'resume',
            'write':True,'approvals_reviewer':'auto_review',
            'owner_account':task['owner_account'],'session':{'action':'resume','task_id':task['id']}})
        self.assertEqual(next(r['params']['approvalsReviewer'] for r in requests() if r.get('method')=='thread/resume'),'auto_review')
        self.assertEqual([r['params']['additionalContext']['weviar.project'] for r in requests()
                          if r.get('method')=='turn/start'],[fragment,fragment])
        self.assertEqual(resumed['record']['codex_session_id'],record['codex_session_id'])
        image='data:image/png;base64,iVBORw0KGgo='
        fork_task, forked = submit({**arguments,'request_id':uuid.uuid4().hex[:24],'task':'fork','inline_images':[image],
            'session':{'action':'fork','thread_id':record['codex_session_id']}})
        self.assertEqual([r for r in requests() if r.get('method')=='turn/start'][-1]['params']['input'][-1],
                         {'type':'image','url':image})
        self.assertNotEqual(forked['record']['codex_session_id'],record['codex_session_id'])
        direct = {key:value for key,value in arguments.items() if key!='weviar_project'}
        _, continued = submit({**direct,'request_id':uuid.uuid4().hex[:24],'task':'legacy direct resume',
            'session':{'action':'resume','task_id':resumed_task['id']}})
        self.assertEqual(continued['record']['project_binding']['id'],project_id)
        self.assertEqual(continued['record']['codex_session_id'],record['codex_session_id'])
        sessions = node.mcp('list_project_agent_sessions',{'device':'local','project_id':project_id,'agent':'codex'})['sessions']
        self.assertEqual(len(sessions),2)
        self.assertTrue(all(row['task']['owner_account']==task['owner_account'] for row in sessions))
        self.assertTrue(any(row['task']==fork_task for row in sessions))

        # A project may be non-Git, but opening it must not implicitly grant writes.
        ui = node.op('node-manage',endpoint='local',connection=None,operation='project-agent-open',params={
            'project_id':project_id,'agent':'codex','main_directory':directory_id,
            'working_directory':directory['path'],'session':'','task':'UI turn','request_id':uuid.uuid4().hex[:24]})
        ui_task = {**task,'id':ui['record']['id']}
        self.addCleanup(node.mcp,'cancel_task',{'task':ui_task})
        wait(ui_task)
        self.assertEqual([r['params']['sandbox'] for r in requests() if r.get('method')=='thread/start'][-1],'read-only')

        # Replaying a confirmed receipt must not require the project to
        # remain registered, and must never start another native turn.
        before = len(requests())
        node.op('project-remove',project_id=project_id)
        self.assertEqual(node.mcp('delegate_to_codex',arguments)['task'],task)
        self.assertEqual(len(requests()),before)
        error = node.mcp('delegate_to_codex',{**arguments,'request_id':uuid.uuid4().hex[:24]},error=True)
        self.assertIn('项目',error['error'])

    def test_component_session_owner_is_checked_and_not_sent_to_http_backend(self):
        node = NodeFixture()
        node.prepare(self.addCleanup)
        capability = node.serve_agent_component()
        node.activate()
        node.start()
        node.await_get('/api/node-info',200,lambda raw:capability in json.loads(raw)['capabilities'])
        device = node.mcp('get_device_status',{'device':'local'})
        owner = device['ssh_account']
        handle = {'device':'local','owner_account':owner,'id':'target-project','session':'synthetic-session'}
        csrf = json.loads(node.await_get('/api/nodes', 200))['csrf']
        def configure(mode):
            return node.raw_action({'action': 'agent-claude', 'id': 'agent.claude.configure',
                'arguments': {**handle, 'mode': mode, 'model': 'fixture', 'effort': 'low'}}, csrf)
        code,body=configure('plan')
        self.assertEqual(code,200,body)
        self.assertTrue(json.loads(body)['ok'])
        self.assertEqual(configure('bypassPermissions')[0],400)
        result = node.mcp('call_capability',{'id':'agent.claude.runtime_apply','arguments':{
            **handle,'settings':{'model':'fixture','effort':'high'}}})
        self.assertEqual(result['runtime']['applied'],{'model':'fixture','effort':'high'})
        self.assertEqual(node.mcp('list_claude_sessions',{
            key:value for key,value in handle.items() if key!='session'})['sessions'][0]['session_id'],'synthetic-session')
        error = node.mcp('get_claude_session',{**handle,'owner_account':'different'},error=True)
        self.assertIn('账户',error['error'])


if __name__ == '__main__':
    unittest.main()
