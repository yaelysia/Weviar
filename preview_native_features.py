"""Disposable UI preview with synthetic native events. Never invokes a model or SSH."""
import json
import signal
import time
import uuid
from unittest.mock import patch

import activity
import bridge
import dashboard as ui
from tests import test_dashboard as fixtures
import workbench as wb


def main():
    fixture = fixtures.WorkbenchCheck()
    fixture.setUp()
    project = fixture.project_id
    fixture.merge_inputs('src/CODEX_HANDOFF.md','old handoff\n','local handoff edit\n','old handoff\n')
    fixture.merge_inputs('src/docs/notes.md','old closure\n','local closure edit\n','old closure\n')
    sid, historical = str(uuid.uuid4()), str(uuid.uuid4())
    message = str(uuid.uuid4())
    saved = [
        {'session_id': sid, 'custom_title': '原生功能预览', 'summary': '原生功能预览', 'last_modified': 1794182400000, 'git_branch': 'main'},
        {'session_id': historical, 'custom_title': '历史会话示例', 'summary': '历史会话示例', 'last_modified': 1794096000000},
    ]
    histories = {historical: [{'type': 'user', 'uuid': str(uuid.uuid4()), 'session_id': historical,
                             'message': {'content': '这是历史消息，浏览不会启动模型。'}},
                            {'type': 'assistant', 'uuid': str(uuid.uuid4()), 'session_id': historical,
                             'message': {'content': [{'type': 'text', 'text': '**历史回复**\n\n支持改名与分叉。'}]}}]}
    wb.update_state(project, session_id=sid, phase='idle', cli_alive=True, connected=True,
                    native={'api_version': 2, 'permission_mode': 'auto'})
    wb.append(project, 'user', '查看工具执行与后台任务。', native_uuid=message)
    wb.append(project, 'assistant', '已完成 **代码修改**。验证任务正在后台执行。\n\n- 可以查看 Edit 的原文与新文本\n- 可以浏览历史，并从任意消息分叉', native_uuid=str(uuid.uuid4()))
    wb.append(project, 'tool', 'Edit · src/value.py', tool_use_id='tool-edit', native_uuid=str(uuid.uuid4()))
    stream = wb.folder(project) / 'stream.jsonl'
    def emit(event):
        with stream.open('a') as out:
            out.write(json.dumps({'session_id': sid, **event}, ensure_ascii=False)+'\n')
        activity.scan(project)
    emit({'type':'system','subtype':'init','claude_code_version':'2.1.319','skills':['preview-skill'],'plugins':[{'name':'preview-plugin','version':'1.0','path':'builtin'}]})
    emit({'type':'control_response','response':{'subtype':'success','response':{'models':[
        {'value':'default','resolvedModel':'claude-opus-5-5','displayName':'Default (recommended)','supportsEffort':True,'supportedEffortLevels':['low','medium','high','xhigh','max']},
        {'value':'opus','resolvedModel':'claude-opus-5-5','displayName':'Opus 5.5','supportsEffort':True,'supportedEffortLevels':['medium','high']},
        {'value':'haiku','resolvedModel':'claude-haiku-5-5','displayName':'Haiku 5.5','supportsEffort':True,'supportedEffortLevels':['low','medium']},
        {'value':'sonnet','resolvedModel':'claude-sonnet-5-5','displayName':'Sonnet 5.5','supportsEffort':True,'supportedEffortLevels':['medium','high']}],
        'commands':[{'name':'compact','description':'Compact conversation'}]}}})
    emit({'type': 'assistant', 'uuid': str(uuid.uuid4()), 'message': {'model': 'claude-opus-5-5',
          'usage': {'input_tokens': 500, 'cache_read_input_tokens': 22000}, 'content': [
          {'type': 'tool_use', 'id': 'tool-edit', 'name': 'Edit', 'input': {'file_path': 'src/value.py', 'old_string': 'answer = 0', 'new_string': 'answer = 42'}}]}})
    emit({'type': 'user', 'tool_use_result': {'duration_ms': 123}, 'message': {'content': [
          {'type': 'tool_result', 'tool_use_id': 'tool-edit', 'content': '文件已更新。中文与表情🙂正常显示。'}]}})
    emit({'type': 'system', 'subtype': 'task_started', 'task_id': 'preview-agent', 'task_type': 'local_agent',
          'description': '后台检查示例', 'tool_use_id': 'tool-agent'})
    applied={'model':'claude-opus-5-5','effort':'medium'}
    update_state={'installed_version':'2.1.319','available_version':'2.1.321','channel':'latest','installation':'native',
                  'update_available':True,'checked_at':time.time(),'resolved_executable':'/preview/versions/2.1.319'}
    def rpc(route, op, **request):
        if op=='cli_update_models':return {'cli_version':'2.1.321','checked_at':time.time(),'model_prompts_sent':0,'models':[
            {'value':'default','resolvedModel':'claude-opus-5-5','displayName':'Default (recommended)'},
            {'value':'opus','resolvedModel':'claude-opus-5-5','displayName':'Opus 5.5'},
            {'value':'fable','resolvedModel':'claude-fable-5-2','displayName':'Fable 5.2','supportedEffortLevels':['low','medium','high','xhigh','max']},
            {'value':'claude-fable-5-1','resolvedModel':'claude-fable-5-1','displayName':'Fable 5.1'},
            {'value':'haiku','resolvedModel':'claude-haiku-5-5','displayName':'Haiku 5.5'}]}
        if op=='cli_update_check':return dict(update_state)
        if op=='cli_update_start':
            update_state.update(id='a'*32,phase='installing',started_at=time.time());return dict(update_state)
        if op=='cli_update_status':
            if time.time()-update_state['started_at']>1:
                update_state.update(phase='complete',installed_version='2.1.321',resolved_executable='/preview/versions/2.1.321',update_available=False,
                                    log='隔离预览：原生更新器安装完成。版本与控制协议校验通过。',verification={'protocol_ready':True,'model_prompts_sent':0})
            return dict(update_state)
        if op in ('capture','release','sync_apply'):return fixture.capture(route,op,**request)
        if op=='project_files':return {'files':['src/value.txt','tests/check.py','docs/中文 文件.md']}
        if op == 'session_operation':
            action = request['action']
            if action == 'list': return {'sessions': saved}
            identifier = request['session_id']
            if action == 'history':
                records = histories.get(identifier, [])
                return {'messages': records, 'offset': 0, 'next_offset': len(records), 'more': False}
            if action == 'rename':
                for row in saved:
                    if row['session_id'] == identifier: row['custom_title'] = row['summary'] = request['title']
                return {'renamed': True}
            if action == 'fork':
                fork = str(uuid.uuid4())
                saved.append({'session_id': fork, 'custom_title': request.get('title') or '会话分叉', 'last_modified': 1794182500000})
                histories[fork] = histories.get(identifier, [])
                return {'session_id': fork}
        if op == 'control_roundtrip':
            control = request['request']
            if control['subtype']=='get_settings':return {'applied':dict(applied)}
            if control['subtype']=='apply_flag_settings':
                settings=control['settings']
                if 'model' in settings:applied['model']={'opus':'claude-opus-5-5','sonnet':'claude-sonnet-5-5'}.get(settings['model'],settings['model'])
                if 'effortLevel' in settings:applied['effort']=settings['effortLevel']
                return {}
            if control['subtype']=='mcp_status':return {'mcpServers':[{'name':'workbench','status':'connected','serverInfo':{'name':'workbench','version':'1.2'},'tools':[{'name':'delegate_to_codex','description':'派单给本机 Codex'}]}]}
            if control['subtype']=='get_skills_dialog':return {'skills':[{'name':'preview-skill','display_name':'示例技能','state':'on','source':'project','description':'隔离预览的技能说明'}]}
            if control['subtype']=='reload_skills':return {'skills':[{'name':'preview-skill'}]}
            if control['subtype']=='reload_plugins':return {'plugins':[{'name':'preview-plugin','version':'1.1','path':'builtin'}],'commands':[{'name':'preview-skill'}],'error_count':0}
            if control['subtype']=='mcp_reconnect':return {}
            if control['subtype'] == 'get_context_usage':
                return {'totalTokens': 22500, 'maxTokens': 200000, 'model': 'claude-opus-5-5',
                        'categories': [{'id': 'messages', 'tokens': 20000}, {'id': 'system_prompt', 'tokens': 2500}]}
            if control['subtype'] == 'stop_task':
                emit({'type': 'system', 'subtype': 'task_notification', 'task_id': control['task_id'], 'status': 'stopped'})
            return {}
        if op == 'task_output':
            return {'text': '后台检查输出：完成第 1 项。\n' if not request.get('offset') else '', 'next_offset': 40, 'eof': True, 'available': True}
        if op == 'rules': return {'files': []}
        raise ValueError('预览不执行实际操作：'+op)
    def start(route):
        wb.update_state(route, cli_alive=True, phase='idle', connected=True, fresh_session=False)
        return {'started': True}
    server = ui.ThreadingHTTPServer(('127.0.0.1', 18766), ui.Handler)
    signal.signal(signal.SIGTERM, lambda *_: (_ for _ in ()).throw(KeyboardInterrupt()))
    try:
        with patch.object(ui, 'STATE', wb.STATE), patch.object(wb, 'rpc', side_effect=rpc), \
             patch.object(bridge, 'transfer', side_effect=fixture.transfer), \
             patch.object(wb, 'start_remote', side_effect=start), patch.object(wb, 'ensure_watch'), \
             patch.object(ui, 'quota', return_value={'available': False, 'error': '预览不查询订阅'}):
            print('http://127.0.0.1:18766/?project='+project, flush=True)
            server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
        fixture.tearDown()


if __name__ == '__main__':
    main()
