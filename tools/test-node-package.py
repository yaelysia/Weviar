"""Start a distribution through its native entry point on an isolated loopback port."""
import argparse
import hashlib
import hmac
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime
from html.parser import HTMLParser
import json
import os
import platform
import re
from pathlib import Path
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid
from urllib.error import HTTPError
from urllib.parse import urljoin, urlsplit
from urllib.request import ProxyHandler, Request, build_opener
import zipfile


SKILL = Path('weviar/SKILL.md')
MANAGED = '<!-- Managed by Claude Workbench -->'
PIGEONS_REVISION = 'v0.2.4-weviar.1'


class PageAssets(HTMLParser):
    def __init__(self):
        super().__init__()
        self.references = []

    def handle_starttag(self, tag, attributes):
        attributes = dict(attributes)
        if tag == 'script' and 'src' in attributes:
            self.references.append((attributes['src'] or '', 'script'))
        elif tag == 'link' and 'stylesheet' in (attributes.get('rel') or '').lower().split():
            self.references.append((attributes.get('href') or '', 'stylesheet'))


def verify_page_assets(opener, origin, assets_root):
    """Follow the packaged page's own asset URLs through the running HTTP server."""
    with opener.open(origin + '/', timeout=5) as response:
        assert response.headers.get_content_type() == 'text/html', 'The node homepage is not HTML.'
        html = response.read().decode('utf-8')
    page = PageAssets()
    page.feed(html)
    local = urlsplit(origin)
    assets = set()
    for reference, kind in page.references:
        url = urlsplit(urljoin(origin + '/', reference))
        if (url.scheme, url.netloc) == (local.scheme, local.netloc):
            assets.add((url._replace(fragment='').geturl(), kind))
    assert {kind for _, kind in assets} == {'script', 'stylesheet'}, 'The homepage must load local scripts and styles.'
    for url, kind in sorted(assets):
        with opener.open(url, timeout=5) as response:
            expected = {'text/javascript', 'application/javascript'} if kind == 'script' else {'text/css'}
            content_type = response.headers.get_content_type()
            assert 200 <= response.status < 300, f'{url}: HTTP {response.status}'
            assert content_type in expected, f'{url}: expected {kind} MIME type, got {content_type}'
            content = response.read()
            assert content.strip(), f'{url}: empty {kind}'
            packaged = assets_root / urlsplit(url).path.lstrip('/')
            assert content == packaged.read_bytes(), f'{url}: response does not match the packaged asset'
    return html


def verify_browser(origin, root, node_name):
    node = shutil.which('node')
    assert node, '--browser requires host Node.js 24 and Chrome.'
    directory = root / 'browser files'
    directory.mkdir()
    entry = directory / 'package-browser.txt'
    entry.write_text('Isolated package browser fixture.\n', encoding='utf-8')
    subprocess.run([node, str(Path(__file__).with_name('test-node-browser.cjs')), origin,
                    str(directory), entry.name, node_name], check=True, timeout=80)


def node_action(opener, origin, csrf, **payload):
    request = Request(origin + '/api/nodes', data=json.dumps(payload).encode(), headers={
        'Content-Type': 'application/json', 'Origin': origin, 'X-Workbench-Node': csrf})
    try:
        with opener.open(request, timeout=15) as answer:
            return json.load(answer)
    except HTTPError as error:
        with error:
            detail = error.read(2048).decode('utf-8', errors='replace')
        operation = payload.get('operation', payload['action'])
        raise AssertionError(f'{operation} returned HTTP {error.code}: {detail}') from error


def mcp_rpc(opener, origin, method, params=None):
    payload = {'jsonrpc':'2.0','id':1,'method':method,'params':params or {}}
    with opener.open(Request(origin+'/mcp',data=json.dumps(payload).encode(),
                             headers={'Content-Type':'application/json'}),timeout=30) as response:
        reply=json.load(response)
    assert 'result' in reply and reply['id']==1,reply
    return reply['result']


def mcp_call(opener, origin, name, args=None):
    result=mcp_rpc(opener,origin,'tools/call',{'name':name,'arguments':args or {}})
    assert not result['isError'], result
    return result['structuredContent']


def expected_operation_ids():
    root = Path(__file__).resolve().parents[1]
    catalogs = root / 'terminal-prototype/src/capabilities'
    ids = {row['id'] for name in ('m0', 'm1', 'm2', 'm3', 'm4', 'android')
           for row in json.loads((catalogs / f'{name}.json').read_text(encoding='utf-8'))}
    manifest = json.loads((root / 'wevia-capabilities.json').read_text(encoding='utf-8'))
    aliases = {'new_session': 'create', 'resume_session': 'resume', 'session_state': 'state'}
    ids.update('agent.claude.' + aliases.get(action, action)
               for action in manifest['agent.claude-code.console']['actions'])
    return ids


def verify_agent_discovery(opener,origin):
    # The actual ZIP, not a mock catalog. Check the two public protocol
    # forms and then discover/call existing business paths without a model.
    for version in ('2025-06-18','2025-11-25'):
        initialized=mcp_rpc(opener,origin,'initialize',{'protocolVersion':version})
        assert initialized['protocolVersion']==version
        assert initialized['serverInfo']['name']=='wevia'
    standard=mcp_rpc(opener,origin,'tools/list')['tools']
    stateless={'io.modelcontextprotocol/protocolVersion':'2026-07-28'}
    discover=mcp_rpc(opener,origin,'server/discover')
    assert '2026-07-28' in discover['supportedVersions']
    revision=discover['_meta']['wevia/toolsetRevision']
    assert len(revision)==64 and all(c in '0123456789abcdef' for c in revision),revision
    listing=mcp_rpc(opener,origin,'tools/list',{'_meta':stateless})
    assert listing['resultType']=='complete' and listing['tools']==standard
    tools={t['name']:t for t in standard}
    assert len(tools)==len(standard)
    assert {'get_file_info', 'read_file'} <= tools.keys()
    first=mcp_call(opener,origin,'list_capabilities',{'limit':50})
    assert sum(group['total'] for group in first['groups'])==first['total']
    assert sum(group['direct_tools'] for group in first['groups'])==len(tools)-3
    domains={g['domain'] for g in first['groups']}
    expected = expected_operation_ids()
    expected_domains = {identifier.split('.', 1)[0] for identifier in expected}
    assert domains == expected_domains, (domains - expected_domains, expected_domains - domains)
    matches=list(first['matches'])
    cursor=first['next_cursor']
    while cursor is not None:
        page=mcp_call(opener,origin,'list_capabilities',{'limit':50,'cursor':cursor})
        matches.extend(page['matches'])
        cursor=page['next_cursor']
    ids = {row['id'] for row in matches}
    assert len(ids)==len(matches)==first['total']
    assert ids == expected, (ids - expected, expected - ids)
    removed = {'device.connection.pair', 'device.connection.unpair', 'device.connection.authorize_key',
               'device.lifecycle.invite', 'device.lifecycle.retire', 'device.lifecycle.replace'}
    assert ids.isdisjoint(removed), ids & removed
    assert {row['direct_tool'] for row in matches if 'direct_tool' in row}==set(tools)-{
        'list_capabilities','describe_capability','call_capability'}
    for query,identifier,name in [('copy_files','storage.transfer.start','copy_files'),
                                  ('运行命令','terminal.command.run','run_command'),
                                  ('wait_for_github_event','event.github.watch','wait_for_github_event')]:
        found=mcp_call(opener,origin,'list_capabilities',{'query':query,'detail':'schema','limit':1})
        assert found['matches'][0]['id']==identifier,found
        assert found['matches'][0]['inputSchema']==tools[name]['inputSchema']
    # Actual selection/read with known schemas, and a call through the
    # compatibility manifest. Do not invent a successful live provider.
    local=mcp_call(opener,origin,'get_device_status',{'device':'local'})
    generic=mcp_call(opener,origin,'call_capability',{'id':'device.directory.get','arguments':{'device':'local'}})
    assert all(local[key]==generic[key] for key in ('id','name','local','platform'))
    reply=mcp_rpc(opener,origin,'tools/call',{'_meta':stateless,'name':'get_device_status','arguments':{'device':'local'}})
    assert reply['resultType']=='complete' and not reply['isError']
    assert reply['structuredContent']['id']==local['id']
    legacy=mcp_call(opener,origin,'list_capabilities')
    assert 'agent.claude-code.console' in legacy['mcp_capabilities'] and 'devices' in legacy
    component='agent.claude-code.console'
    described=mcp_call(opener,origin,'describe_capability',{'capability':component})
    assert len(described['operations'])==10 and 'projects' in described['operations']
    projects=mcp_call(opener,origin,'call_capability',{'device':'local','capability':component,
                      'operation':'projects','arguments':{}})
    assert projects==mcp_call(opener,origin,'list_claude_projects',{'device':'local'})
    assert 'csrf' not in projects
    return revision


def verify_panel_events(opener, origin, csrf):
    with opener.open(origin + '/api/nodes-events', timeout=15) as stream:
        assert stream.headers.get_content_type() == 'text/event-stream'

        def wait_for(name, field, expected):
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                line = stream.readline()
                if not line:
                    break
                if line == b'event: ' + name + b'\n':
                    payload = stream.readline()
                    assert payload.startswith(b'data: ')
                    data = json.loads(payload[6:])
                    if data.get(field) == expected:
                        return data
            raise AssertionError('Missing packaged panel event: ' + name.decode())

        snapshot = wait_for(b'snapshot', 'csrf', csrf)
        assert 'management_jobs' in snapshot
        name = '验收节点'
        node_action(opener, origin, csrf, action='rename-node', name=name)
        patch = wait_for(b'patch', 'custom_name', name)
        assert 'csrf' not in patch


def verify_project_claude(opener, owner_base, claude_state, root):
    # Exercise the packaged execution-account adapter without requiring a mesh
    # transport, a Claude subscription or a model turn in the release fixture.
    token = json.loads((claude_state / 'github-owner.json').read_text(encoding='utf-8'))
    def owner(operation, arguments):
        data = json.dumps({'operation': operation, 'arguments': arguments}).encode()
        request = Request(owner_base + '/api/project-owner', data=data, headers={
            'Content-Type': 'application/json', 'X-Wevia-Github-Owner': token})
        with opener.open(request, timeout=15) as response:
            return json.load(response)

    workspace = root / 'project with spaces'
    workspace.mkdir()
    project = {'project_id': 'release-project', 'agent': 'claude'}
    context = {'project': {'id': project['project_id'], 'name': 'Release project'},
               'execution_device': 'fixture-owner', 'working_directory': str(workspace),
               'main_directory_id': 'fixture-directory', 'directories': [{'id': 'fixture-directory',
                   'device_id': 'fixture-owner', 'path': str(workspace), 'access': 'local', 'native_available': True}]}
    launch = {**project, 'main_directory': context['main_directory_id'], 'session': '', 'task': '',
              'working_directory': str(workspace), 'request_id': '1' * 24, 'context': context}
    created = owner('open', launch)
    assert created['route'] and created['session'], created
    session, = owner('list', project)['sessions']
    assert (session['id'], session['main_directory'], session['path']) == (
        created['session'], launch['main_directory'], str(workspace)), session
    resumed = owner('open', {**launch, 'session': session['id'], 'request_id': '2' * 24})
    assert resumed == created, resumed
    assert len(owner('list', project)['sessions']) == 1


def verify_terminal(operate, home, while_detached, mcp):
    session = operate(action='terminal-new', endpoint='local')['session']
    session_id = session['id']
    port, token = (home / 'server.info').read_text().split()
    windows = os.name == 'nt'
    commands = [
        ("$env:WEVIA_PKG='READY'; Write-Output ('WEVIA-'+$env:WEVIA_PKG)" if windows
         else "WEVIA_PKG=READY; printf 'WEVIA-%s\\n' \"$WEVIA_PKG\""),
        ("Write-Output ('REATTACH-'+$env:WEVIA_PKG)" if windows else "printf 'REATTACH-%s\\n' \"$WEVIA_PKG\""),
    ]
    try:
        for command, expected in zip(commands, (b'WEVIA-READY', b'REATTACH-READY')):
            with socket.create_connection(('127.0.0.1', int(port)), timeout=8) as sock, sock.makefile('rb') as reader:
                def send(data):
                    sock.sendall(struct.pack('>I', len(data)) + data)

                def read():
                    length, = struct.unpack('>I', reader.read(4))
                    if length > 4 * 1024 * 1024:
                        raise AssertionError('Unexpected terminal frame length.')
                    return reader.read(length)

                send(f'{token} attach {session_id}'.encode())
                assert read().startswith(b'+'), 'Failed to attach to new session'
                send(b'I' + command.encode() + b'\r')
                display = b''
                deadline = time.monotonic() + 10
                while expected not in display:
                    if time.monotonic() >= deadline:
                        raise AssertionError(f'Terminal did not produce {expected!r}')
                    display = (display + read())[-131072:]
                # Agent screen reads do not take over the current human viewer.
                screen = mcp('read_terminal', {'device': 'local', 'session_id': session_id})
                assert screen['attached'], screen
                if expected == b'WEVIA-READY':
                    command = ("Write-Output ('AGENT-'+$env:WEVIA_PKG)" if windows
                               else "printf 'AGENT-%s\\n' \"$WEVIA_PKG\"")
                    assert mcp('write_terminal', {'device': 'local', 'session_id': session_id,
                                                  'input': command + '\r'})['accepted']
                    deadline = time.monotonic() + 12
                    while b'AGENT-READY' not in display:
                        if time.monotonic() >= deadline:
                            raise AssertionError('Structured input did not reach the attached terminal')
                        display = (display + read())[-131072:]
            if expected == b'WEVIA-READY':
                while_detached()
                entries = operate(action='terminal-list', endpoint='local')['sessions']
                assert any(row['id'] == session_id and row['pid'] == session['pid'] for row in entries), entries
    finally:
        operate(action='terminal-close', endpoint='local', session_id=session_id)
    assert not operate(action='terminal-list', endpoint='local')['sessions']
    created = mcp('create_terminal', {'device': 'local', 'cwd': str(home.parent), 'rows': 24, 'cols': 80})
    args = {'device': 'local', 'session_id': created['session']['id']}
    try:
        assert mcp('call_capability', {'id': 'terminal.session.resize',
                                       'arguments': {**args, 'rows': 27, 'cols': 90}})['accepted']
        frame = mcp('read_terminal', args)
        assert (frame['rows'], frame['cols']) == (27, 90), frame
        assert any(row['id'] == args['session_id'] for row in mcp('list_terminals', {'device': 'local'})['sessions'])
    finally:
        assert mcp('close_terminal', args)['accepted']


def verify_m2_execution(mcp, root, upgrade):
    import base64
    import uuid
    windows = os.name == 'nt'
    short = ("[Console]::Out.Write('stdout'); [Console]::Error.Write('stderr'); exit 7" if windows
             else "printf stdout; printf stderr >&2; exit 7")
    result = mcp('run_command', {'device': 'local', 'cwd': str(root), 'command': short})
    assert result['exit_code'] == 7 and result['stdout'] == 'stdout' and result['stderr'] == 'stderr', result
    assert result['phase'] == 'error' and 'stdout_truncated' not in result, result
    full = mcp('run_command', {'device': 'local', 'command': 'exit 0', 'detail': 'full'})
    assert full['success'] and full['stdout'] == '' and full['stdout_bytes'] == 0 and full['device'], full
    truncated = mcp('run_command', {'device': 'local', 'command': (
        "[Console]::Out.Write('abcdef')" if windows else 'printf abcdef'), 'output_limit': 3})
    assert truncated['stdout'] == 'abc' and truncated['stdout_truncated'], truncated
    timed = mcp('run_command', {'device': 'local', 'command': (
        'Start-Sleep -Seconds 30' if windows else '/bin/sleep 30'), 'timeout_seconds': 2})
    assert timed['phase'] == 'timed_out' and 'exit_code' not in timed, timed
    command = ("[Console]::Out.Write('started'); while (-not (Test-Path -LiteralPath 'm2-release')) { Start-Sleep -Milliseconds 100 }; "
               "[Console]::Out.Write('finished'); [Console]::Error.Write('stderr')" if windows else
               "printf started; while [ ! -f m2-release ]; do /bin/sleep .1; done; printf finished; printf stderr >&2")
    args = {'device': 'local', 'cwd': str(root), 'command': command,
            'request_id': uuid.uuid4().hex, 'timeout_seconds': 240}
    receipt = mcp('start_background_command', args)
    task = receipt['task']
    gate = root / 'm2-release'

    def wait(ref, phase):
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            row = mcp('get_task', {'task': ref})
            if row['phase'] == phase:
                return row
            if row['phase'] in ('complete', 'error', 'cancelled', 'timed_out', 'unknown'):
                raise AssertionError(row)
            time.sleep(.1)
        raise AssertionError(row)

    try:
        wait(task, 'running')
        assert mcp('start_background_command', args)['task'] == task
        upgrade()
        assert mcp('get_task', {'task': task})['phase'] == 'running'
        gate.touch()
        completed = wait(task, 'complete')
        assert completed['record']['exit_code'] == 0, completed
        output = mcp('get_task_output', {'task': task, 'limit': 7, 'format': 'base64'})
        assert base64.b64decode(output['data']) == b'started', output
        assert mcp('get_task_output', {'task': task, 'offset': output['next_offset']})['data'] == 'finished'
        errors = mcp('get_task_output', {'task': task, 'stream': 'stderr'})
        assert errors['data'] == 'stderr', errors
        assert any(row['task'] == task for row in mcp('list_tasks', {'owner_device': 'local', 'kind': 'command'})['tasks'])
    finally:
        gate.touch()
        mcp('cancel_task', {'task': task})
    other = mcp('start_background_command', {'device': 'local', 'cwd': str(root),
        'command': 'Start-Sleep -Seconds 60' if windows else '/bin/sleep 60',
        'request_id': uuid.uuid4().hex, 'timeout_seconds': 70})['task']
    try:
        wait(other, 'running')
        assert mcp('cancel_task', {'task': other})['accepted']
        wait(other, 'cancelled')
    finally:
        mcp('cancel_task', {'task': other})


CC_FIXTURE = r"""
import json, os, sys, uuid
if os.name == 'nt':
    import ctypes
    import msvcrt
    console = ctypes.windll.kernel32
    handle = ctypes.c_void_p(msvcrt.get_osfhandle(0))
    assert console.SetConsoleMode(handle,0x200)  # ENABLE_VIRTUAL_TERMINAL_INPUT
    def read():
        buf, count = ctypes.create_unicode_buffer(1), ctypes.c_uint()
        assert console.ReadConsoleW(handle,buf,1,ctypes.byref(count),None)
        return buf[0]
else:
    import tty
    tty.setraw(0)
    read = lambda: sys.stdin.read(1)
print('\x1b[?2004h──────────\r\n❯ \r\n──────────\r\n? for shortcuts',flush=True)
pending = ''
while True:
    c = read()
    if not c or c in '\x03\x04':
        break
    pending += c
    if pending.endswith('\x1b[201~\r'):
        content = pending.removeprefix('\x1b[200~').removesuffix('\x1b[201~\r')
        row = dict(type='user',sessionId=sys.argv[1],uuid=str(uuid.uuid4()),cwd=os.getcwd(),
                   message={'content':content})
        with open(sys.argv[2],'a',encoding='utf-8') as log:
            log.write(json.dumps(row)+'\n')
        pending = ''
"""


def start_fixture_receiver(webhook, state):
    # The isolated dashboard and receiver share a database, but the test
    # configuration stays outside dashboard discovery to avoid the real port.
    import github_events
    import wevia_process

    marker = webhook / 'ready.json'
    log = webhook / 'receiver.log'
    program = Path(sys.executable).resolve(strict=True)
    receiver = wevia_process.start_command(Path(github_events.__file__).resolve().parent, webhook, log, [
        '-B', '-u', '-X', 'utf8', '-c',
        'import sys, github_events as g; from pathlib import Path; g.CONFIG=sys.argv[1]; '
        'g.run_receiver(Path(sys.argv[2]),Path(sys.argv[3]),0)',
        github_events.CONFIG, str(state), str(marker)], program=program)
    deadline = time.monotonic() + 15
    status = receiver
    while time.monotonic() < deadline:
        status = wevia_process.call('process-status', webhook)
        if not status.get('running') or status.get('pid') != receiver.get('pid'):
            break
        if marker.is_file():
            ready = json.loads(marker.read_text(encoding='utf-8'))
            if ready.get('pid') == receiver['pid'] and 0 < ready.get('port', 0) <= 65535:
                return receiver, ready
        time.sleep(.05)
    detail = log.read_text(encoding='utf-8', errors='replace')[-4096:] if log.is_file() else '(no receiver log)'
    raise AssertionError(f'Managed Webhook receiver not ready: {status}; launch={receiver}\n{detail}')


@contextmanager
def hold_old_launcher(app, version):
    if os.name != 'nt':
        yield
        return
    # An ordinary Windows read handle permits readers but denies deletion.
    # Keep it across the first replacement attempt, then permit the retry.
    backup = app / f'wevia-base-{version}.exe'
    with (app / 'Wevia.exe').open('rb') as current:
        yield
        deadline = time.monotonic() + 15
        while not backup.is_file() and time.monotonic() < deadline:
            time.sleep(.1)
        assert backup.is_file(), 'The new node never attempted launcher replacement.'
        time.sleep(.6)
        assert (app / 'Wevia.exe').read_bytes() == current.read(), 'Locked launcher changed unexpectedly.'


def switch_with_running_worker(state_path, version, slot, origin, dashboard):
    # This function runs under the original package interpreter, with the package on its import path.
    import cc_terminal
    import github_events
    import wevia_process
    import wevia_update
    import workbench

    state = Path(state_path)
    candidate = state / 'updates/versions' / slot
    control = state / 'test-worker'
    control.mkdir()
    worker = wevia_process.start_command(control, control, control / 'worker.log', ['-c', 'import time; time.sleep(240)'])
    terminal = webhook = None
    try:
        assert worker['started']
        project = workbench.register(str(control))['id']
        sid = str(uuid.uuid4())
        route = workbench.sessions.create(project,sid)
        wevia_process.ensure(cc_terminal.environment())
        log = Path(os.environ['CLAUDE_CONFIG_DIR'])/'projects/fixture'/(sid+'.jsonl')
        log.parent.mkdir(parents=True,exist_ok=True)
        run = workbench.folder(route)/'terminal-runs'/uuid.uuid4().hex
        run.mkdir(parents=True)
        terminal = cc_terminal.rpc('cc-open',cc_terminal.launch_key(run),
            {'program':sys.executable,'argv':['-X','utf8','-c',CC_FIXTURE,sid,str(log)],
             'cwd':str(control),'rows':24,'cols':80})
        workbench.bridge.save(cc_terminal.marker_dir()/f"{terminal['pid']}.json",
            dict(pid=terminal['pid'],kind='interactive',sessionId=sid,status='idle',cwd=str(control)))
        workbench.bridge.save(cc_terminal.record(route),{'terminal':terminal['id'],'pid':terminal['pid'],
            'route':route,'session':sid,'run':str(run)})

        # Share the isolated dashboard's database. Keep the fixture config
        # outside auto-discovery so no real Webhook port is bound.
        webhook = control/'webhook'
        webhook.mkdir()
        secret = 'synthetic-webhook-secret'
        (webhook/github_events.CONFIG).write_text(json.dumps({'example/repo':{
            'repository_id':321,'secret':secret,'events':['issues']}}),encoding='utf-8')
        github_events.CONFIG = str(webhook/github_events.CONFIG)
        store = github_events.Store(workbench.STATE)
        watch = store.submit(route,sid,{'repo':'example/repo','event':'issues','mode':'continuous','purpose':'update fixture'})['taskId']
        receiver, ready = start_fixture_receiver(webhook,workbench.STATE)
        webhook_url = f"http://127.0.0.1:{ready['port']}/github/webhooks/example/repo"
        opener = build_opener(ProxyHandler({}))
        def send_event(number):
            body = json.dumps({'action':'opened','issue':{'number':number},
                               'repository':{'id':321,'full_name':'example/repo'}}).encode()
            signature = hmac.new(secret.encode(),body,hashlib.sha256).hexdigest()
            request = Request(webhook_url,data=body,headers={'Content-Type':'application/json',
                'X-GitHub-Delivery':str(uuid.uuid4()),'X-GitHub-Event':'issues',
                'X-Hub-Signature-256':'sha256='+signature})
            with opener.open(request,timeout=5) as response:
                assert response.status==204
        send_event(1)
        delivered = 1
        with hold_old_launcher(wevia_update.ROOT.parent, wevia_update.VERSION), ThreadPoolExecutor(max_workers=1) as executor:
            switch = executor.submit(wevia_update.switch, state, int((state / 'node.pid').read_text()),
                                     candidate, version, slot)
            while not switch.done():
                delivered += 1
                send_event(delivered)
                time.sleep(1)
            switch.result()
        assert delivered > 1, 'The receiver saw no event during the update.'
        delivered += 1
        send_event(delivered)
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            try:
                with opener.open(origin + '/api/nodes', timeout=5) as response:
                    panel = json.load(response)
            except HTTPError as error:
                if error.code != 503:
                    raise
            else:
                if (panel['local']['version'] == version and
                        'agent.claude-code.console' in panel['local']['capabilities']):
                    break
            time.sleep(.2)
        else:
            raise AssertionError('Updated node did not advertise its Claude dashboard.')
        dashboard = node_action(opener, origin, panel['csrf'], action='claude-open', endpoint='local')['url'].rstrip('/')
        with opener.open(dashboard + '/health', timeout=5) as response:
            health = json.load(response)
        assert (health['version'], Path(health['root']).resolve()) == (version, (candidate / 'app').resolve()), health
        status = wevia_process.call('process-status', control)
        assert status['running'] and status['pid'] == worker['pid'], status
        listener = wevia_process.call('process-status',webhook)
        assert listener['running'] and listener['pid']==receiver['pid']
        watch_status = store.owner_status(watch)
        assert (watch_status['matched'], watch_status['session_id']) == (delivered, sid), watch_status
        with opener.open(dashboard+'/api/cc-running',timeout=8) as response:
            running = json.load(response)['sessions']
        assert any(row['session_id']==sid and row['project']==project for row in running), running
        with opener.open(dashboard+'/api/projects',timeout=8) as response:
            csrf = json.load(response)['csrf']
        request = Request(dashboard+'/api/cc-open',data=json.dumps({'id':project,'session':sid,'new':False}).encode(),
                          headers={'Content-Type':'application/json','Origin':dashboard,'X-Workspace-Token':csrf})
        with opener.open(request,timeout=8) as response:
            attached = json.load(response)
        assert (attached['session'],attached['terminal'])==(sid,terminal['id']),attached
        assert any(row['pid']==terminal['pid'] and row['id']==terminal['id'] for row in cc_terminal.terminal_entries())
        deadline = time.monotonic()+15+3*delivered
        while time.monotonic()<deadline and store.owner_status(watch)['pending']:
            time.sleep(.2)
        assert store.owner_status(watch)['delivered']==delivered,store.owner_status(watch)
        messages = cc_terminal.chat_page(project,sid)['messages']
        notifications = [json.loads(item['text'].split('\n',1)[1]) for item in messages]
        # Events that queued up during the switch arrive merged, grouped by watch.
        received = [(group['watch_id'],event['issue']['number']) for value in notifications
                    for group in value.get('notices',[value]) for event in group.get('events',[group])]
        assert received==[(watch,number) for number in range(1,delivered+1)],received
        return panel
    finally:
        # A failed terminal reattachment must not leave the independent
        # receiver/worker alive and contaminate later package checks.
        try:
            if terminal:
                cc_terminal.rpc('cc-stop',terminal['id'])
        finally:
            try:
                if webhook:
                    wevia_process.call('process-stop',webhook)
            finally:
                wevia_process.call('process-stop', control)


def verify_installed_pigeons(app, state, environment):
    build = json.loads((app / 'build.json').read_text(encoding='utf-8'))
    assert build['components']['pigeons']['revision'] == PIGEONS_REVISION
    suffix = '.exe' if os.name == 'nt' else ''
    source = app / 'tool-bin' / build['platform'] / f'pigeons-{PIGEONS_REVISION}{suffix}'
    installed = state / source.name
    assert installed.read_bytes() == source.read_bytes(), 'The bundled Pigeons revision was not staged into node state.'
    reported = subprocess.check_output([str(installed), 'version'], env=environment, timeout=10, text=True).strip()
    assert reported == f'pigeons {PIGEONS_REVISION}', reported


def stage_test_launcher(source, destination):
    # Only the disposable candidate changes. A distinct runnable image forces
    # the real backup and replacement path without requiring a second release.
    shutil.copy2(source, destination)
    if sys.platform == 'darwin':
        subprocess.run(['codesign', '--force', '--sign', '-', '--identifier', 'org.weviar.fixture',
                        str(destination)], check=True, timeout=30)
    else:
        # ELF and PE loaders ignore an overlay beyond their mapped segments.
        with destination.open('ab') as stream:
            stream.write(b'Weviar launcher upgrade fixture\n')
    assert source.read_bytes() != destination.read_bytes()


def verify_component_switch(app, state, release, environment, origin, dashboard):
    """Stage two versions of this build, then switch with a live PTY and managed worker."""
    old_app = app / 'app'
    major, minor, patch = map(int, release['version'].partition('-')[0].split('.'))
    version = f'{major}.{minor}.{patch + 1}'
    slot = f'v{version}-' + 'a' * 32
    staged = state / 'updates/versions' / slot / 'app'
    shutil.copytree(old_app, staged)
    launcher = 'Wevia.exe' if os.name == 'nt' else 'wevia'
    original = (app / launcher).read_bytes()
    stage_test_launcher(app / launcher, staged.parent / launcher)
    (staged / 'wevia-release.json').write_text(json.dumps({**release, 'version': version}), encoding='utf-8')
    python = old_app / 'runtime/python.exe' if os.name == 'nt' else sys.executable
    terminal = next((old_app / 'terminal-bin').glob('*/workbench-terminal' + ('.exe' if os.name == 'nt' else '')))
    driver = ("import json,runpy,sys; switch=runpy.run_path(sys.argv[1])['switch_with_running_worker']; "
              "print(json.dumps(switch(*sys.argv[2:])))")
    result = subprocess.run([str(python), '-B', '-X', 'utf8', '-c', driver, str(Path(__file__).resolve()),
                             str(state), version, slot, origin, dashboard], cwd=old_app, timeout=185,
                            env={**environment, 'WEVIA_SESSION_PROGRAM': str(terminal)},
                            capture_output=True, encoding='utf-8', errors='replace')
    assert result.returncode == 0, result.stderr
    backup = app / ("wevia-base-" + release['version'] + ('.exe' if os.name == 'nt' else ''))
    deadline = time.monotonic() + 40
    while not backup.is_file() and time.monotonic() < deadline:
        time.sleep(.2)
    assert backup.read_bytes() == original, 'Launcher backup did not preserve the prior executable.'
    verify_installed_pigeons(staged, state, environment)
    official = state / ('pigeons-v0.2.4.exe' if os.name == 'nt' else 'pigeons')
    assert official.read_bytes() == b'official-component-cache-fixture', 'Updating the node overwrote the official component cache.'
    return json.loads(result.stdout)


def verify_storage_helper(app, environment, root):
    windows = os.name == 'nt'
    home = root / ('ClaudeWorkbench' if windows else '.local/share/claude-workbench')
    binding = json.loads((home / 'storage-helper-v1.json').read_text(encoding='utf-8'))
    launcher = (app.parent / ('Wevia.exe' if windows else 'wevia')).resolve()
    assert Path(binding['native']).resolve() == launcher
    assert set(binding) == {'native'}, binding
    folder = root.as_posix()
    if windows:
        folder = '/' + folder
    request = {'op': 'upload', 'directory': True, 'folder': folder, 'target': folder + '/helper-check'}
    payload = (json.dumps(request) + '\n{"start":false}\n').encode()
    commands = [([str(launcher), '__storage-helper'], {**environment, 'PATH': ''})]
    if windows:
        wrapper = Path(__file__).resolve().parents[1] / 'terminal-prototype/src/peer_control/helper.cmd'
        commands.append((wrapper.read_text(encoding='ascii').strip().replace('__OPERATION__', 'storage-helper'), environment))
    else:
        commands.append(([str(home / 'storage-helper.sh')], {**environment, 'PATH': ''}))
    for argv, env in commands:
        result = subprocess.run(argv, cwd=root, env=env, timeout=20,
                                capture_output=True, input=payload)
        assert result.returncode == 2, (result.stdout, result.stderr)
        hello = json.loads(result.stdout.splitlines()[0])
        assert hello['protocol'] == 2 and hello['proofs']
        assert not list(root.glob('.wevia-path-*')) and not (root / 'helper-check').exists()
    rclone, = (app / 'tool-bin').glob('*/' + ('rclone.exe' if windows else 'rclone'))
    fixture = Path(__file__).resolve().parents[1] / 'tests/storage_worker_fixture.py'
    subprocess.run([sys.executable, '-B', fixture, 'verify', launcher, rclone.resolve(), root],
                   cwd=root, env=environment, timeout=180, check=True)


def verify_local_listing(operate, root, rclone):
    fixture = root / 'local-listing'
    fixture.mkdir()
    for name in ('sample', 'empty', '.hidden', 'Cafe\u0301', 'Case', 'case'):
        (fixture / name).write_bytes(b'' if name == 'empty' else b'local fixture')
    nested = fixture / 'nested'
    nested.mkdir()
    (nested / 'child').touch()
    (fixture / 'empty-dir').mkdir()
    if os.name == 'nt':
        # Directory junctions do not require symlink creation privileges.
        link = fixture / 'junction'
        subprocess.run(['cmd', '/c', 'mklink', '/J', str(link), str(nested)],
                       capture_output=True, check=True)
    else:
        link = fixture / 'dir-link'
        link.symlink_to(nested, target_is_directory=True)
        (fixture / 'file-link').symlink_to(fixture / 'sample')
        inaccessible = fixture / 'unreadable'
        inaccessible.mkdir()
        inaccessible.chmod(0)

    def stamp(value):
        # datetime stores microseconds; compare all nine fractional digits separately.
        second, fraction, zone = re.fullmatch(r'(.{19})(?:\.(\d+))?(Z|[+-]\d\d:\d\d)', value).groups()
        return datetime.fromisoformat(second + zone.replace('Z', '+00:00')), (fraction or '').ljust(9, '0')

    def rclone_entries(folder):
        return json.loads(subprocess.check_output(
            [rclone, 'lsjson', '--no-mimetype', '--max-depth=1', '--', str(folder)], timeout=30))

    def compare(folder, expected=None):
        if expected is None:
            expected = rclone_entries(folder)
        page = operate(action='storage-browse', location={'source': 'local', 'path': str(folder)}, refresh=True)
        assert page['total'] == len(expected)
        assert {r['name']: (r['directory'], r['size'], stamp(r['modified'])) for r in page['entries']} == {
            r['Name']: (r['IsDir'], r['Size'], stamp(r['ModTime'])) for r in expected}
        return page['entries']

    try:
        compare(fixture)
        # Rclone displays a physical DEL as ␡ and quotes a literal ␡. The
        # same display spelling can be a different type on the filesystem.
        encoded = fixture / 'encoded'
        encoded.mkdir()
        (encoded / 'pair\x7fitem').write_bytes(b'encoded source')
        (encoded / 'pair␡item').mkdir()
        (encoded / 'pair␡item' / 'nested').touch()
        (encoded / 'literal‛x').touch()
        (encoded / 'real�').write_bytes(b'valid name')
        expected = rclone_entries(encoded)
        if sys.platform.startswith('linux'):
            # JSON alone cannot distinguish these from a genuine U+FFFD.
            for bad in (b'real\xff', b'only\xfe'):
                with open(os.path.join(os.fsencode(encoded), bad), 'wb') as stream:
                    stream.write(b'invalid')
        entries = compare(encoded, expected)
        unavailable, = (r for r in entries if r['name'] == 'literal‛‛x')
        assert unavailable.get('path_error'), unavailable
        try:
            operate(action='storage-copy', source={'source': 'local', 'path': unavailable['path']},
                    destination={'source': 'local', 'path': str(root)}, directory=False)
        except AssertionError as error:
            assert 'Rclone 无法按此名称读取项目' in str(error), error
        else:
            raise AssertionError('Copy accepted a file Rclone cannot open by its displayed name.')
        compare(encoded / 'pair‛␡item')
        if os.name == 'nt':
            deep = nested
            while len(str(deep)) <= 260:
                deep = deep / 'long-path-component'
            deep.mkdir(parents=True)
            (deep / 'file').touch()
            compare(deep)
        try:
            operate(action='storage-copy', source={'source': 'local', 'path': str(link)}, directory=True,
                    destination={'source': 'local', 'path': str(root)})
        except AssertionError as error:
            assert '来源项目已变化' in str(error), error
        else:
            raise AssertionError('Copy accepted a directory link.')
    finally:
        if os.name != 'nt':
            inaccessible.chmod(0o700)
    return encoded / 'pair␡item'


def verify_storage(operate, root, rclone, mcp):
    encoded_source = verify_local_listing(operate, root, rclone)

    def copy(path, directory=False, target=None):
        result = mcp('copy_files', {'source': {'source': 'local', 'path': str(path)},
                                  'destination': target or {'source': 'local', 'path': str(destination)},
                                  'directory': directory})
        assert result['owner_device'] == result['access_device']
        task = result['task']
        assert task['kind']=='transfer' and task['owner_device']==result['owner_device']
        for _ in range(50):
            status = mcp('get_task', {'task':task})
            job = status['record']
            assert job['id']==result['job'] and status['task']==task
            if job['phase'] != 'running':
                return job
            time.sleep(.15)
        raise AssertionError('Packaged Rclone did not finish.')

    destination = root / 'output'
    destination.mkdir()
    source = root / '文件.txt'
    source.write_bytes(b'Wevia storage fixture')
    sources = mcp('list_storage_sources', {})
    assert sources['available']
    by_id = {item['id']: item for item in sources['sources']}
    assert by_id['local']['kind'] == 'local' and by_id['local']['roots']
    assert by_id['remote/storagefixture']['kind'] == 'remote'
    listing = mcp('browse_files', {'location':{'source':'local','path':str(root)},'query':source.name})
    assert listing['matched'] == 1 and listing['total'] > 1
    assert [item['path'] for item in listing['entries']] == [str(source)]
    assert listing['breadcrumbs'][-1]['path'] == str(root)
    location = {'source': 'local', 'path': str(source)}
    assert mcp('get_file_info', {'location': location})['size'] == source.stat().st_size
    first_text = mcp('read_file', {'location': location, 'limit': 5})
    tail = mcp('read_file', {'location': location, 'offset': first_text['next_offset'], 'revision': first_text['revision']})
    assert first_text['text'] + tail['text'] == source.read_text(encoding='utf-8')
    assert tail['next_offset'] is None
    remote = operate(action='storage-browse', location={'source': 'remote/storagefixture', 'path': ''})
    assert any(item['name'] == source.name for item in remote['entries'])
    pages = root / 'paginated'
    pages.mkdir()
    names = [f'row-{i:03d}' for i in range(203)]
    for name in names:
        (pages / name).touch()
    view = dict(action='storage-browse', location={'source': 'remote/storagefixture', 'path': pages.name},
                query='ROW-', sort='size', order='desc')
    first_page = operate(**view)
    assert first_page['matched'] == first_page['total'] == len(names)
    assert len(first_page['entries']) == 200 and first_page['next']
    last_page = operate(after=first_page['next'], **view)
    assert last_page['next'] is None
    assert [r['name'] for r in first_page['entries'] + last_page['entries']] == names[::-1]

    remote_target = {'source': 'remote/storagefixture', 'path': pages.name}
    def summary():
        value = mcp('call_capability', {'id': 'storage.cloud.summary', 'arguments': {'device': 'local'}})
        return next(r for r in value['remotes'] if r['name'] == 'storagefixture')

    policy = summary()['policy']

    def set_policy(**changes):
        assert mcp('call_capability', {'id': 'storage.cloud.set_policy', 'arguments': {
            'device': 'local', 'remote': 'storagefixture', 'policy': {**policy, **changes}}})['accepted']

    set_policy(upload_limit=source.stat().st_size - 1)
    try:
        copy(source, target=remote_target)
    except AssertionError as error:
        assert '超过云盘' in str(error), error
    else:
        raise AssertionError('Cloud copy ignored the remaining quota.')
    set_policy(upload_limit=4096)
    upload = copy(source, target=remote_target)
    assert upload['phase'] == 'complete', upload
    assert (pages / source.name).read_bytes() == source.read_bytes()
    usage = summary()['usage']['upload']
    assert usage['bytes'] == source.stat().st_size and usage['remaining'] == 4096 - usage['bytes'], usage
    refreshed = operate(action='storage-browse', location=remote_target, query=source.name)
    assert refreshed['matched'] == 1 and refreshed['total'] == len(names) + 1
    set_policy()
    first = copy(source)
    assert first['phase'] == 'complete', first
    assert first['source'] == {'source': 'local', 'name': by_id['local']['name'], 'path': str(source)}
    assert first['destination'] == {'source': 'local', 'name': by_id['local']['name'], 'path': str(destination)}
    target = destination / source.name
    assert target.read_bytes() == source.read_bytes()
    different = b'x' * source.stat().st_size
    target.write_bytes(different)
    os.utime(target, ns=(source.stat().st_atime_ns, source.stat().st_mtime_ns))
    conflict = copy(source)
    assert conflict['phase'] == 'error' and conflict['failure']['code'] == 'conflict', conflict
    assert target.read_bytes() == different
    assert list(destination.iterdir()) == [target]
    empty = root / '空目录'
    empty.mkdir()
    empty_copy = copy(empty, directory=True)
    assert empty_copy['phase'] == 'complete', empty_copy
    assert (destination / empty.name).is_dir()
    encoded_copy = copy(encoded_source)
    assert encoded_copy['phase'] == 'complete', encoded_copy
    assert (destination / 'pair\x7fitem').read_bytes() == b'encoded source'
    return first


@contextmanager
def report_package_logs(root):
    try:
        yield
    except Exception as error:
        if isinstance(error, (subprocess.CalledProcessError, subprocess.TimeoutExpired)) and error.stderr:
            print(error.stderr.decode(errors='replace') if isinstance(error.stderr, bytes) else error.stderr,
                  file=sys.stderr)
        for name in ('node state/nodes.log', 'terminal/server.log', 'claude-state/dashboard.log',
                     'claude-state/managed-sessions/server.log',
                     *(str(p.relative_to(root)) for p in (root / 'terminal/command-jobs').glob('*/stderr.log'))):
            path = root / name
            if path.is_file():
                print(f'{name}:\n{path.read_text(encoding="utf-8", errors="replace")[-12000:]}', file=sys.stderr)
        raise


def verify_without_python(app, command, environment, root, opener, origin, bundled_rclone):
    """Run the extracted node using only its native entry points and assets."""
    hidden = root / 'optional-adapter'
    hidden.mkdir()
    core_path = root / 'system-tools'
    core_path.mkdir()
    if os.name == 'nt':
        # Windows needs its own system tools for ConPTY; the CI runner's
        # Python and the Store's App Execution Aliases are outside this path.
        path = environment['PATH']
    else:
        for program in ('sh', 'uname'):
            (core_path / program).symlink_to(shutil.which(program))
        path = str(core_path)
    env = {**environment, 'PATH': path, 'WEVIA_CLAUDE_CLI': str(root / 'absent-cli')}
    assert all(shutil.which(name, path=path) is None for name in ('python3', 'python', 'python.exe'))
    state = root / 'native-only-state'
    state.mkdir()
    (state / 'node.pid').write_text('2147483647')
    (state / 'node-stop-2147483647').touch()
    moved = []
    try:
        for optional in [*app.glob('*.py'), app / 'runtime']:
            if optional.exists():
                optional.rename(hidden / optional.name)
                moved.append(optional)
        subprocess.run([*command, 'start', '--state', '~/native-only-state'], env=env, check=True, timeout=25, capture_output=True)
        with opener.open(origin + '/api/nodes', timeout=5) as response:
            panel = json.load(response)
        assert panel['local']['protocol'] == 1
        def operate(**value):
            return node_action(opener, origin, panel['csrf'], **value)
        manage = operate(action='node-manage', endpoint='local', operation='status', params={})
        assert manage['version'] == panel['local']['version']
        local = mcp_call(opener, origin, 'get_device_status', {'device': 'local'})
        assert local['local'] and local['version'] == manage['version']
        assert mcp_call(opener, origin, 'get_system_resources', {'device': 'local'})['accepted']
        assert 'tools' in mcp_call(opener, origin, 'get_environment', {'device': 'local'})
        assert 'processes' in mcp_call(opener, origin, 'list_processes', {'device': 'local', 'query': 'wevia'})
        assert 'agents' in mcp_call(opener, origin, 'list_agent_providers', {'device': 'local'})
        if bundled_rclone:
            found = mcp_call(opener, origin, 'browse_files',
                             {'location': {'source': 'local', 'path': str(app)}, 'query': 'wevia-release'})
            assert any(row['name'] == 'wevia-release.json' for row in found['entries'])
        created = operate(action='terminal-new', endpoint='local')['session']
        assert any(row['id'] == created['id'] for row in operate(action='terminal-list', endpoint='local')['sessions'])
        operate(action='terminal-close', endpoint='local', session_id=created['id'])
        if bundled_rclone:
            listing = operate(action='storage-browse', location={'source': 'local', 'path': str(app)}, query='wevia-release')
            assert any(row['name'] == 'wevia-release.json' for row in listing['entries'])
            destination = root / 'native-copy'
            destination.mkdir()
            source = app / 'wevia-release.json'
            job = operate(action='storage-copy', source={'source': 'local', 'path': str(source)},
                          destination={'source': 'local', 'path': str(destination)}, directory=False)['job']
            until = time.monotonic() + 15
            while time.monotonic() < until:
                record = next(row for row in operate(action='storage-status')['jobs'] if row['id'] == job)
                if record['phase'] != 'running':
                    assert record['phase'] == 'complete', record.get('failure')
                    break
                time.sleep(.1)
            else:
                raise AssertionError('Native copy worker did not finish.')
            assert (destination / source.name).read_bytes() == source.read_bytes()
        verify_panel_events(opener, origin, panel['csrf'])
    finally:
        try:
            if (state / 'node.pid').is_file():
                subprocess.run([*command, 'stop', '--state', str(state)], check=True, timeout=60, env=env)
        finally:
            for optional in moved:
                (hidden / optional.name).rename(optional)
    print('Native-only package passed startup, management, PTY, SSE, browsing and copy.', flush=True)


def verify(package, require_rclone=False, browser=False, smoke=False):
    windows = os.name == 'nt'
    launcher = 'Wevia.exe' if windows else 'wevia'
    with tempfile.TemporaryDirectory(prefix='wevia-package-check-') as folder, report_package_logs(Path(folder)):
        root = Path(folder).resolve()
        app = root / '织域 新安装'
        state = root / 'node state'
        terminal_home = root / 'terminal'
        with zipfile.ZipFile(package) as archive:
            assert {item.partition('/')[0] for item in archive.namelist()} == {launcher, 'README.md', 'app'}
            assert {'app/workbench_node.py', 'app/wevia_storage_peer.py',
                    'app/wevia_storage_batch.py'}.isdisjoint(archive.namelist())
            if windows:
                dlls = {name.rsplit('/', 1)[-1].lower() for name in archive.namelist()
                        if name.startswith('app/runtime/DLLs/')}
                assert {'_ctypes.pyd', '_ssl.pyd'} <= dlls, 'Missing Python runtime extensions'
                excluded = [name for name in dlls if re.fullmatch(
                    r'(?:tcl.*|tk.*)\.dll|(?:_tkinter|_test.*|_ctypes_test.*|xxlimited.*|xxsubtype.*)\.pyd', name)]
                assert not excluded, f'Unexpected Tcl/Tk or CPython test extensions: {sorted(excluded)}'
            source_skill = Path(__file__).resolve().parents[1] / 'skills' / SKILL
            assert archive.read(f'app/skills/{SKILL.as_posix()}') == source_skill.read_bytes()
            references=sorted((source_skill.parent/'references').glob('*.md'))
            required = {'devices.md', 'projects.md', 'terminal.md', 'storage.md', 'codex.md', 'claude.md', 'events.md'}
            assert required <= {p.name for p in references}, 'Missing a required Skill reference guide.'
            for reference in references:
                relative=reference.relative_to(source_skill.parent).as_posix()
                assert archive.read(f'app/skills/{SKILL.parent.as_posix()}/{relative}')==reference.read_bytes()
                assert '('+relative+')' in source_skill.read_text(encoding='utf-8')
            archive.extractall(app)
            for info in archive.infolist():
                if info.external_attr >> 16 & 0o100:
                    (app / info.filename).chmod(0o700)
            release = json.loads((app / 'app/wevia-release.json').read_text(encoding='utf-8'))
            arch = f'{platform.system().lower()}-{platform.machine().lower().replace("amd64", "x86_64")}'
            native_library = ('workbench_terminal_prototype.dll' if windows else
                              'libworkbench_terminal_prototype.dylib' if sys.platform == 'darwin' else
                              'libworkbench_terminal_prototype.so')
            assert (app / 'app/terminal-bin' / arch / native_library).is_file(), 'Packaged Rust system library is missing.'
            build = json.loads((app / 'app/build.json').read_text(encoding='utf-8'))
            assert (build['platform'], build['version']) == (arch, release['version'])
            assert build['components']['pigeons']['revision'] == PIGEONS_REVISION
            assert build['components']['pigeons']['upstream_commit'] == '3a3641cf0c7cd9e99ee059988b8435895ff3f883'
            tools = app / 'app/tool-bin' / arch
            pigeons = tools / (f'pigeons-{PIGEONS_REVISION}' + ('.exe' if windows else ''))
            assert pigeons.is_file() and os.access(pigeons, os.X_OK), 'The Pigeons component is missing or not executable.'
            for name in ('PIGEONS.md', 'PIGEONS-LICENSE-MIT.txt', 'PIGEONS-LICENSE-APACHE.txt'):
                assert (tools / name).stat().st_size > 0, f'Missing Pigeons provenance or license: {name}'
            network = app / 'app/tool-bin' / arch / ('weviar-pigeons.exe' if windows else 'weviar-pigeons')
            assert network.is_file() and os.access(network, os.X_OK), 'Packaged resident transport is missing.'
            rclone = app / 'app/tool-bin' / arch / ('rclone.exe' if windows else 'rclone')
            bundled_rclone = rclone.is_file() and os.access(rclone, os.X_OK)
            if require_rclone and not bundled_rclone:
                raise AssertionError('The storage-enabled package is missing its bundled Rclone.')
        cli = state / 'agent-bin' / ('workbench.exe' if windows else 'workbench')
        invocation = "& '" + str(cli).replace("'", "''") + "'" if windows else shlex.quote(str(cli))
        codex_skill = root / '.agents/skills' / SKILL
        claude_skill = root / '.claude/skills' / SKILL
        legacy_skill = codex_skill.parent.with_name('workbench-remote') / 'SKILL.md'
        for skill in (legacy_skill, claude_skill):
            skill.parent.mkdir(parents=True)
        legacy_content = f'{MANAGED}\n{invocation} devices\n'
        legacy_skill.write_text(legacy_content, encoding='utf-8-sig')
        personal = b'Personal skill with the same name.'
        (legacy_skill.parent/'personal.md').write_bytes(personal)
        claude_skill.write_bytes(personal)
        codex_refs=codex_skill.parent/'references'
        codex_refs.mkdir(parents=True)
        (codex_refs/'terminal.md').write_text(MANAGED+'\nobsolete guide',encoding='utf-8')
        (codex_refs/'personal.md').write_bytes(personal)
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0))
            port = listener.getsockname()[1]
        origin = f'http://127.0.0.1:{port}'
        # The fixture answers login and version probes without ever starting a model turn.
        claude = root / ('claude.cmd' if windows else 'claude')
        if windows:
            claude.write_text('@echo off\nif "%~1"=="--version" (echo fixture 1.0.0& exit /b 0)\n'
                              'if "%~1 %~2"=="auth status" (echo {"loggedIn":true}& exit /b 0)\nexit /b 1\n')
        else:
            claude.write_text("#!/bin/sh\ncase \"$*\" in --version) echo fixture-1.0.0;; "
                              "'auth status') echo '{\"loggedIn\":true}';; *) exit 1;; esac\n")
            claude.chmod(0o700)
        claude_state = root / 'claude-state'
        environment = {**os.environ, 'HOME': str(root), 'LOCALAPPDATA': str(root), 'USERPROFILE': str(root),
                       'WORKBENCH_TERMINAL_HOME': str(terminal_home), 'WEVIA_LOOPBACK_PORT': str(port),
                       'CLAUDE_CONFIG_DIR':str(root/'.claude'),
                       'WEVIA_CLAUDE_STATE': str(claude_state), 'WEVIA_CLAUDE_CLI': str(claude)}
        if bundled_rclone:
            environment.update(RCLONE_CONFIG=str(root / 'rclone.conf'), RCLONE_CONFIG_STORAGEFIXTURE_TYPE='alias',
                               RCLONE_CONFIG_STORAGEFIXTURE_REMOTE=str(root))
        if not windows:
            environment['SHELL'] = '/bin/sh'
        if windows:
            system = Path(environment['SYSTEMROOT']) / 'System32'
            environment['PATH'] = os.pathsep.join(map(str, (system, system / 'WindowsPowerShell/v1.0')))
            environment['PSExecutionPolicyPreference'] = 'Restricted'
        command = [str(app / launcher)]
        opener = build_opener(ProxyHandler({}))
        component = json.loads((app / 'app/wevia-capabilities.json').read_text(encoding='utf-8'))['agent.claude-code.console']
        try:
            # A declared component may not silently fall back to an old download.
            hidden_pigeons = pigeons.with_name(pigeons.name + '.fixture-hidden')
            pigeons.rename(hidden_pigeons)
            try:
                missing = subprocess.run(command + ['terminal', '--state', str(state),
                    '--peer', 'a' * 64, '--ssh-user', 'fixture'], env=environment,
                    capture_output=True, timeout=15)
                assert missing.returncode != 0 and '缺少声明的 Pigeons'.encode() in missing.stderr, missing.stderr
            finally:
                hidden_pigeons.rename(pigeons)
            if not smoke:
                verify_without_python(app / 'app', command, environment, root, opener, origin, bundled_rclone)
            state.mkdir(exist_ok=True)
            if smoke:
                (state / 'receiver.json').write_text('{"enabled": false}', encoding='utf-8')
            official = state / ('pigeons-v0.2.4.exe' if windows else 'pigeons')
            official.write_bytes(b'official-component-cache-fixture')
            (state / 'node.pid').write_text('incomplete')
            subprocess.run(command + ['start', '--state', str(state)], env=environment,
                           capture_output=True, check=True, timeout=45)
            with opener.open(origin + '/api/nodes', timeout=5) as response:
                panel = json.load(response)
            assert panel['local']['version'] == release['version'], panel['local']['version']
            verify_installed_pigeons(app / 'app', state, environment)
            assert official.read_bytes() == b'official-component-cache-fixture'
            if smoke:
                with opener.open(origin + '/api/node-health', timeout=5) as response:
                    health = json.load(response)
                assert health['protocol'] == 1 and health['version'] == release['version'] and health['state_id'], health
                verify_page_assets(opener, origin, app / 'app/web')
                if bundled_rclone:
                    subprocess.run([str(rclone), 'version'], env=environment, check=True, timeout=10, capture_output=True)
                print(f'{launcher} {release["version"]} passed package smoke tests.')
                return
            deadline = time.monotonic() + 15
            while 'terminal.sessions' not in panel['local']['capabilities']:
                if time.monotonic() >= deadline:
                    raise AssertionError(f"Packaged terminal was not advertised: {panel['local']['capabilities']}")
                time.sleep(.2)
                with opener.open(origin + '/api/nodes', timeout=8) as response:
                    panel = json.load(response)
            deadline = time.monotonic() + 35
            while (panel.get('local_resources') or {}).get('sampler') != 'rust':
                if time.monotonic() >= deadline:
                    raise AssertionError('Packaged node did not return a Rust resource sample.')
                time.sleep(.2)
                with opener.open(origin + '/api/nodes', timeout=8) as response:
                    panel = json.load(response)
            ram = panel['local_resources']['memory']
            assert ram['total'] > 0 and ram['used'] + ram['available'] == ram['total'], ram
            if ram.get('free') is not None and ram.get('reclaimable') is not None:
                assert ram['free'] + ram['reclaimable'] == ram['available'], ram
            verify_panel_events(opener, origin, panel['csrf'])
            assert panel['agent_skills'] == ['codex'], panel['agent_skills']
            expected = source_skill.read_text(encoding='utf-8').replace('__WORKBENCH_COMMAND__', invocation)
            assert codex_skill.read_text(encoding='utf-8') == expected
            assert not legacy_skill.parent.exists(), 'The retired managed skill is still discoverable.'
            data_home = root/'ClaudeWorkbench' if windows else root/'.local/share/claude-workbench'
            retired, = (data_home/'retired-skills').glob('skill-*/previous')
            assert (retired/'SKILL.md').read_text(encoding='utf-8-sig') == legacy_content
            assert (retired/'personal.md').read_bytes() == personal
            assert claude_skill.read_bytes() == personal
            assert not (claude_skill.parent/'references').exists()
            for reference in references:
                assert (codex_refs/reference.name).read_text(encoding='utf-8')==reference.read_text(encoding='utf-8')
            assert (codex_refs/'personal.md').read_bytes()==personal
            devices = subprocess.run([str(cli), 'devices'], env=environment, capture_output=True, check=True, timeout=5)
            assert b'DEVICE ID' in devices.stdout
            html = verify_page_assets(opener, origin, app / 'app/web')
            assert 'id="manage-batch"' in html and '>更新设备</button>' in html, 'Missing device update control'
            assert 'id="mesh-leave"' in html and '>退出织域</button>' in html, 'Missing leave control'
            if browser:
                # The SSE check renames the node; use its current state for the UI assertion.
                with opener.open(origin + '/api/nodes', timeout=5) as response:
                    node_name = json.load(response)['local']['name']
                verify_browser(origin, root, node_name)
            def operate(**payload):
                return node_action(opener, origin, panel['csrf'], **payload)

            assert (terminal_home / 'server.info').is_file(), 'The node did not start its terminal service.'
            deadline = time.monotonic() + 40
            while 'agent.claude-code.console' not in panel['local']['capabilities']:
                if time.monotonic() >= deadline:
                    logs = []
                    for item in (claude_state / 'dashboard-start.log', claude_state / 'session-service.log',
                                 claude_state / 'dashboard.log', claude_state / 'managed-sessions/server.log', state / 'nodes.log'):
                        if item.is_file():
                            with item.open('rb') as log:
                                log.seek(max(0, item.stat().st_size - 4096))
                                logs.append(item.name + '\n' + log.read().decode(errors='replace'))
                    raise AssertionError(f"Packaged Claude dashboard was not advertised: {panel.get('claude_discovery')}\n"
                                         + '\n'.join(logs))
                time.sleep(.3)
                with opener.open(origin + '/api/nodes', timeout=8) as response:
                    panel = json.load(response)
            dashboard = operate(action='claude-open', endpoint='local')['url'].rstrip('/')
            with opener.open(dashboard + '/health', timeout=5) as response:
                health = json.load(response)
            assert health['app'] == component['application'] and Path(health['root']).resolve() == (app / 'app').resolve()
            with opener.open(dashboard + '/api/projects', timeout=8) as response:
                assert 'projects' in json.load(response)
            projects = mcp_call(opener, origin, 'list_claude_projects', {'device': 'local'})
            assert 'projects' in projects and 'csrf' not in projects
            owner_port = health['owner_port']
            assert type(owner_port) is int and 0 < owner_port <= 65535
            verify_project_claude(opener, f'http://127.0.0.1:{owner_port}', claude_state, root)
            toolset_before=verify_agent_discovery(opener,origin)
            for name in ('cc.js','cc-chat.js','cc.css','desktop-ui.css','markdown-it.min.js','xterm.js','xterm.css','reset-cards.js','native-commands.zh-CN.js','usage-ui.js'):
                web_root=app/'app/web'
                asset=(web_root/'vendor' if name.startswith(('xterm.','markdown-it.')) else web_root)/name
                with opener.open(dashboard + '/assets/'+name, timeout=5) as response:
                    assert response.read()==asset.read_bytes(), f'Packaged Claude asset mismatch: {name}'
            if bundled_rclone:
                assert 'storage.peer-transfer.v1' in panel['local']['capabilities']
                verify_storage_helper(app / 'app', environment, root)
                completed_copy = verify_storage(
                    operate, root, rclone, lambda name, args: mcp_call(opener, origin, name, args))
                sources = mcp_call(opener, origin, 'list_storage_sources')
                assert 'remote/storagefixture' in {row['id'] for row in sources['sources']}
                args = {'location': {'source': 'remote/storagefixture', 'path': 'paginated'},
                        'query': 'ROW-', 'sort': 'size', 'order': 'desc'}
                first = mcp_call(opener, origin, 'browse_files', args)
                last = mcp_call(opener, origin, 'call_capability',
                                {'id': 'storage.directory.browse', 'arguments': {**args, 'after': first['next']}})
                assert len(first['entries']) == 200 and len(last['entries']) == 3 and last['next'] is None
                capacity = mcp_call(opener, origin, 'call_capability',
                                    {'id': 'storage.cloud.capacity', 'arguments': {
                                        'device': 'local', 'remote': 'storagefixture'}})
                # Rclone providers may not support About; verify the same
                # existing capacity path and its explicit warning semantics.
                expected = operate(action='storage-cloud-capacity', remote='storagefixture')
                assert capacity['quota'] == expected['quota']
                assert capacity.get('warning') == expected.get('warning')
                assert capacity.get('sampled_at') == expected.get('sampled_at')

            # Exercise the real packaged management entry and detached restart,
            # including the new CSRF and unchanged installed version.
            assert 'node.management.v1' in panel['local']['capabilities']
            # The last copy can publish its receipt before its detached worker exits.
            deadline = time.monotonic() + 15
            while True:
                managed = operate(action='node-manage', endpoint='local', operation='status', params={})
                if not managed['copying']:
                    break
                if time.monotonic() >= deadline:
                    raise AssertionError('Copy worker still holds the restart interlock after its final receipt.')
                time.sleep(.1)
            assert managed['version'] == release['version']
            previous_pid = (state / 'node.pid').read_text().strip()
            assert operate(action='node-manage', endpoint='local', operation='restart', params={})['accepted']
            deadline = time.monotonic() + 85
            while time.monotonic() < deadline:
                try:
                    if (state / 'node.pid').read_text().strip() != previous_pid:
                        with opener.open(origin + '/api/nodes', timeout=5) as response:
                            candidate = json.load(response)
                        if candidate.get('update', {}).get('phase') == 'complete':
                            panel = candidate
                            break
                except (OSError, ValueError):
                    pass
                time.sleep(.2)
            else:
                raise AssertionError('Packaged management restart did not restore the node.')
            assert panel['local']['version'] == release['version']

            def mcp(name, args):
                return mcp_call(opener, origin, name, args)

            def upgrade():
                def switch():
                    nonlocal panel
                    panel = verify_component_switch(app, state, release, environment, origin, dashboard)
                verify_m2_execution(mcp, root, switch)

            verify_terminal(operate, terminal_home, upgrade, mcp)
            toolset_after=mcp_rpc(opener,origin,'server/discover')['_meta']['wevia/toolsetRevision']
            assert toolset_after!=toolset_before
            for reference in references:
                assert (codex_refs/reference.name).read_text(encoding='utf-8')==reference.read_text(encoding='utf-8')
            assert (codex_refs/'personal.md').read_bytes()==personal and claude_skill.read_bytes()==personal
            active = json.loads((state / 'updates/current.json').read_text(encoding='utf-8'))['slot']
            candidate_launcher = state / 'updates/versions' / active / launcher
            deadline = time.monotonic() + 45
            while True:
                with opener.open(origin + '/api/nodes', timeout=5) as response:
                    panel = json.load(response)
                launcher_update = panel['launcher_update']
                if launcher_update['phase'] == 'complete':
                    break
                assert launcher_update['phase'] != 'error', launcher_update
                if time.monotonic() >= deadline:
                    raise AssertionError(f"Top-level launcher was not synchronized: {launcher_update}")
                time.sleep(.2)
            assert Path(launcher_update['path']).resolve() == (app / launcher).resolve(), launcher_update
            assert (app / launcher).read_bytes() == candidate_launcher.read_bytes()
            reported = subprocess.run(command + ['--version', '--state', str(state)], env=environment,
                                      capture_output=True, check=True, timeout=15)
            assert reported.stdout.decode().strip() == panel['local']['version'], reported.stdout
            if bundled_rclone:
                active = json.loads((state / 'updates/current.json').read_text(encoding='utf-8'))['slot']
                verify_storage_helper(state / 'updates/versions' / active / 'app', environment, root)
                # The replacement node must serve both persisted locations for an earlier transfer.
                restored = next(row for row in operate(action='storage-status')['jobs'] if row['id'] == completed_copy['id'])
                assert restored['source'] == completed_copy['source'] and restored['destination'] == completed_copy['destination']
            assert panel['can_exit'] is True
            assert operate(action='exit-node') == {'accepted': True}
            deadline = time.monotonic() + 15
            while True:
                with socket.socket() as connection:
                    connection.settimeout(.5)
                    if not (state / 'node.pid').exists() and connection.connect_ex(('127.0.0.1', port)) != 0:
                        break
                if time.monotonic() >= deadline:
                    raise AssertionError('The isolated node is still running after panel exit.')
                time.sleep(.15)
            print(f'{launcher} {release["version"]} passed packaged startup, live upgrade and panel exit.')
        finally:
            try:
                if (state / 'node.pid').is_file():
                    result = subprocess.run(command + ['stop', '--state', str(state)], env=environment, timeout=60)
                    if result.returncode and (state / 'node.pid').is_file():
                        os.kill(int((state / 'node.pid').read_text()), signal.SIGTERM)
                    assert not (state / 'node.pid').is_file(), 'Failed to stop the isolated node gracefully.'
            finally:
                dashboard_pid = claude_state / 'dashboard.pid'
                if (claude_state / 'managed-sessions/server.info').is_file():
                    python = app / 'app/runtime/python.exe' if windows else sys.executable
                    terminal = next((app / 'app/terminal-bin').glob('*/workbench-terminal' + ('.exe' if windows else '')))
                    try:
                        stopped = subprocess.run([str(python), '-B', '-X', 'utf8', str(app / 'app/dashboard.py'), 'stop'],
                                                 env={**environment, 'WEVIA_SESSION_PROGRAM': str(terminal)},
                                                 capture_output=True, timeout=15)
                    except subprocess.TimeoutExpired:
                        pass  # Fall back to the PID recorded under this fresh fixture state.
                    else:
                        if stopped.returncode == 0:
                            dashboard_pid.unlink(missing_ok=True)
                service_homes = (terminal_home, claude_state / 'managed-sessions', claude_state / 'interactive-terminals')
                for pid_file in (dashboard_pid, *(home / 'server.pid' for home in service_homes)):
                    if pid_file.is_file():
                        try:
                            os.kill(int(pid_file.read_text()), signal.SIGTERM)
                        except OSError as error:
                            if not isinstance(error, ProcessLookupError) and getattr(error, 'winerror', None) != 87:
                                raise
                for info in (home / 'server.info' for home in service_homes):
                    if info.is_file():
                        service_port = int(info.read_text().split()[0])
                        deadline = time.monotonic() + 5
                        while time.monotonic() < deadline:
                            with socket.socket() as probe:
                                probe.settimeout(.25)
                                if probe.connect_ex(('127.0.0.1', service_port)) != 0:
                                    break
                            time.sleep(.05)
                        else:
                            raise AssertionError('Isolated package service did not stop.')
        with socket.socket() as probe:
            assert probe.connect_ex(('127.0.0.1', port)) != 0, 'The isolated port is still open.'


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('package', type=Path)
    parser.add_argument('--require-rclone', action='store_true', help='Require and exercise the bundled storage component.')
    parser.add_argument('--browser', action='store_true', help='Exercise the packaged UI with host Node.js 24 and Chrome (Linux CI).')
    parser.add_argument('--smoke', action='store_true', help='Check isolated startup, version, health and packaged page assets only.')
    args = parser.parse_args()
    if os.name == 'nt':
        # A descendant retaining a Windows pipe can keep communicate() blocked
        # even after the launcher's own timeout. Emit the active call site.
        import faulthandler
        faulthandler.dump_traceback_later(180, repeat=True)
    try:
        verify(args.package.resolve(), args.require_rclone, args.browser, args.smoke)
    finally:
        if os.name == 'nt':
            faulthandler.cancel_dump_traceback_later()
