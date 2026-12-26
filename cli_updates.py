"""VPS-side native Claude Code updater. Invoked through the existing private SSH RPC."""
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import json
import os
from pathlib import Path
import queue
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import uuid

WINDOWS = os.name == 'nt'

HOME = Path.home()
CLI = Path(os.environ.get('WEVIA_CLAUDE_CLI') or shutil.which('claude') or HOME / '.local/bin/claude')
DIRECTORY = Path(os.environ.get('WEVIA_CLAUDE_UPDATE_DIR') or HOME / '.local/share/claude-workbench/updates')
SOURCES = ('https://downloads.claude.ai/claude-code-releases',
           'https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases')
ACTIVE = ('queued', 'installing', 'verifying')


def version(value):
    match = re.search(r'(?<!\d)(\d+\.\d+\.\d+)(?!\d)', str(value))
    if not match:raise ValueError('无法识别 Claude Code 版本：' + str(value)[:100])
    return match[1]


def newer(a, b):return tuple(map(int, a.split('.'))) > tuple(map(int, b.split('.')))


def read(path, default=None):
    try:return json.loads(path.read_text())
    except FileNotFoundError:return default


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + '.' + uuid.uuid4().hex + '.tmp')
    temporary.write_text(json.dumps(value, ensure_ascii=False))
    temporary.replace(path)


def config_dir():
    return Path(os.environ.get('CLAUDE_CONFIG_DIR') or HOME/'.claude').resolve()


def installation():
    result = subprocess.run([str(CLI), '--version'], capture_output=True, text=True, timeout=15, check=True)
    target = CLI.resolve(strict=True)
    config = read(Path(os.environ.get('CLAUDE_CONFIG_DIR') or HOME)/'.claude.json', {})
    return {'installed_version': version(result.stdout), 'executable': str(CLI), 'resolved_executable': str(target),
            'installation': config.get('installMethod') or ('native' if target.parent.name == 'versions' else 'unknown')}


def channel_for(project):
    channel = 'latest'
    for path in (config_dir()/'settings.json', project / '.claude/settings.json', project / '.claude/settings.local.json',
                 Path('/etc/claude-code/managed-settings.json')):
        value = read(path, {})
        if value.get('autoUpdatesChannel') in ('latest', 'stable'):channel = value['autoUpdatesChannel']
    return channel


def check(project):
    result = installation();channel = channel_for(project);errors = []
    for source in SOURCES:
        try:
            with urllib.request.urlopen(source + '/' + channel, timeout=7) as response:
                raw = response.read(200).decode().strip()
            if not re.fullmatch(r'\d+\.\d+\.\d+', raw):raise ValueError('发行源未返回有效版本号')
            return {**result, 'channel': channel, 'available_version': raw,
                    'update_available': newer(raw, result['installed_version']), 'source': source,
                    'checked_at': time.time()}
        except Exception as error:errors.append(source + ': ' + str(error))
    raise ValueError('官方版本检测失败：' + '; '.join(errors))


MODEL_ENV = re.compile(r'ANTHROPIC_(?:MODEL|SMALL_FAST_MODEL|DEFAULT_[A-Z]+_MODEL\w*|CUSTOM_MODEL_OPTION\w*)|CLAUDE_CODE_(?:EFFORT_LEVEL|MODEL_CAPABILITIES)')


def model_settings():
    """The user settings that choose a model, effort and permission mode.
    Hooks, credentials and endpoints stay out of the probe."""
    try:value = json.loads((config_dir()/'settings.json').read_text(encoding='utf-8-sig'))
    except (OSError, ValueError):value = {}
    value = value if isinstance(value, dict) else {}
    part = lambda key:value[key] if isinstance(value.get(key), dict) else {}
    result = {key:value[key] for key, kind in (('model', str), ('effortLevel', str), ('availableModels', list), ('modelOverrides', dict))
              if isinstance(value.get(key), kind)}
    result['env'] = {key:item for key, item in part('env').items() if MODEL_ENV.fullmatch(key) and isinstance(item, str)}
    if isinstance(part('permissions').get('defaultMode'), str):
        result['permissions'] = {'defaultMode':value['permissions']['defaultMode']}
    return result


def health(chosen=None):
    """Check the installed executable and control protocol without a model prompt.
    With model_settings(), also report what a new session of this account starts with."""
    info = installation();messages = queue.Queue()
    with tempfile.TemporaryDirectory(prefix='workbench-update-check-') as directory:
        options = ['--model', 'haiku', '--permission-mode', 'default']
        if chosen is not None:
            (Path(directory)/'settings.json').write_text(json.dumps(chosen))
            options = ['--settings', str(Path(directory)/'settings.json')]
        child = subprocess.Popen([str(CLI), '-p', '--input-format', 'stream-json', '--output-format', 'stream-json', '--verbose',
            *options, '--setting-sources', ''], cwd=directory,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, encoding='utf-8', start_new_session=not WINDOWS)
        def receive():
            for line in child.stdout:
                try:messages.put(json.loads(line))
                except ValueError:pass
        threading.Thread(target=receive, daemon=True).start()
        def ask(request):
            identifier = str(uuid.uuid4())
            child.stdin.write(json.dumps({'type':'control_request','request_id':identifier,'request':request})+'\n');child.stdin.flush()
            deadline = time.monotonic()+25
            while time.monotonic() < deadline:
                try:event = messages.get(timeout=max(.1, deadline-time.monotonic()))
                except queue.Empty:raise ValueError('CLI 控制协议检查超时') from None
                result = event.get('response', {})
                if event.get('type') == 'control_response' and result.get('request_id') == identifier:
                    if result.get('subtype') != 'success':raise ValueError(result.get('error') or 'CLI 拒绝控制请求')
                    return result.get('response', {})
            raise ValueError('CLI 控制协议检查超时')
        try:
            initial = ask({'subtype':'initialize'})
            settings = ask({'subtype':'get_settings'})
            if not isinstance(initial.get('commands'), list) or not settings.get('applied', {}).get('model'):
                raise ValueError('新版 CLI 初始化或设置回读不完整')
            reported = initial.get('claude_code_version')
            if reported and version(reported) != info['installed_version']:raise ValueError('启动版本与已安装版本不一致')
            result = {**info, 'protocol_ready': True, 'model_prompts_sent': 0, 'models':initial.get('models', [])}
            if chosen is not None:
                applied = settings['applied']
                # This variable overrides --effort and every later change.
                fixed = chosen['env'].get('CLAUDE_CODE_EFFORT_LEVEL') or os.environ.get('CLAUDE_CODE_EFFORT_LEVEL')
                result['defaults'] = {'model':applied['model'], 'effort':applied.get('effort'), 'mode':initial.get('current_permission_mode'),
                                      'effort_fixed':fixed in ('low', 'medium', 'high', 'xhigh', 'max')}
            return result
        finally:
            terminate(child, 5)
            child.stdin.close();child.stdout.close()
            store = config_dir()/'projects'/re.sub('[^a-zA-Z0-9]', '-', directory)
            if store.is_dir() and store.name.startswith('-tmp-workbench-update-check-'):shutil.rmtree(store)


def process_stamp(pid):
    if type(pid) is not int or pid <= 0:
        return None
    if WINDOWS:
        from wevia_windows_process import process_stamp as windows_stamp
        return windows_stamp(pid)
    if sys.platform == 'darwin':
        result = subprocess.run(['ps', '-o', 'lstart=', '-p', str(pid)], capture_output=True, text=True, timeout=3)
        return result.stdout.strip() if result.returncode == 0 else None
    try:
        return Path('/proc', str(pid), 'stat').read_text().rsplit(')', 1)[1].split()[19]
    except (OSError, IndexError):
        return None


def terminate(child, timeout):
    if child.poll() is None:
        try:
            if WINDOWS:
                child.terminate()
            else:
                os.killpg(child.pid, signal.SIGTERM)
            child.wait(timeout=timeout)
        except ProcessLookupError:
            child.wait()
        except subprocess.TimeoutExpired:
            if WINDOWS:
                child.kill()
            else:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            child.wait()


def job_path(identifier):
    if not isinstance(identifier, str) or not re.fullmatch(r'[a-f0-9]{32}', identifier):raise ValueError('无效的更新任务')
    return DIRECTORY / identifier


def status(identifier):
    folder = job_path(identifier);state = read(folder/'status.json')
    if not state:raise ValueError('更新任务不存在')
    if state['phase'] in ACTIVE:
        pid = state.get('pid')
        stamp = process_stamp(pid)
        alive = stamp is not None and ('process_stamp' not in state or state['process_stamp'] == stamp)
        if alive and 'process_stamp' not in state and sys.platform.startswith('linux'):
            try:
                alive = os.fsencode(folder/'worker.py') in Path('/proc', str(pid), 'cmdline').read_bytes().split(b'\0')
            except OSError:
                alive = False
        if not alive:
            state = read(folder/'status.json')
            if state['phase'] in ACTIVE:
                state.update(phase='error', error='更新进程已退出，请检查原生更新日志并重新检测版本')
                save(folder/'status.json', state)
    log = folder/'native.log'
    if log.exists():
        with log.open('rb') as stream:
            size = stream.seek(0,2);stream.seek(max(0,size-24000));state['log'] = stream.read().decode(errors='replace')
        state['log_truncated'] = size > 24000
    return state


def start(project, worker_source):
    DIRECTORY.mkdir(parents=True, exist_ok=True)
    with (DIRECTORY/'start.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        previous = read(DIRECTORY/'active.json', {})
        if previous.get('id'):
            existing = status(previous['id'])
            if existing['phase'] in ACTIVE:return existing
        checked = check(project)
        if not checked['update_available']:return {'phase':'up_to_date', **checked}
        if checked['installation'] != 'native':raise ValueError('当前不是原生安装，不能使用此原生更新流程')
        identifier = uuid.uuid4().hex;folder = job_path(identifier);folder.mkdir()
        script = folder / 'worker.py'
        script.write_text(worker_source, encoding='utf-8')
        command = [sys.executable, '-u', str(script), str(folder)]
        if WINDOWS:
            for name in ('wevia_windows_lock.py', 'wevia_windows_process.py'):
                shutil.copyfile(Path(__file__).with_name(name), folder / name)
            # Embedded Python uses an isolated ._pth, even for script entry points.
            command = [sys.executable, '-u', '-c',
                       "import runpy,sys;sys.path.insert(0,sys.argv[1]);runpy.run_module('worker',run_name='__main__')",
                       str(folder)]
        state = {**checked, 'id': identifier, 'phase':'queued', 'project':str(project), 'started_at':time.time()}
        save(folder/'status.json', state)
        with (folder/'worker.log').open('ab') as output:
            process = subprocess.Popen(command,
                stdin=subprocess.DEVNULL,stdout=output,stderr=subprocess.STDOUT,start_new_session=not WINDOWS,
                env={**os.environ, 'WEVIA_CLAUDE_CLI': str(CLI), 'WEVIA_CLAUDE_UPDATE_DIR': str(DIRECTORY)})
        state.update(pid=process.pid, process_stamp=process_stamp(process.pid));save(folder/'status.json',state);save(DIRECTORY/'active.json',{'id':identifier})
        threading.Thread(target=process.wait, daemon=True).start()
        return state


def worker(folder):
    # The parent records the child PID before releasing this lock.
    with (DIRECTORY/'start.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        state = read(folder/'status.json');state.update(pid=os.getpid(), process_stamp=process_stamp(os.getpid()), phase='installing');save(folder/'status.json',state)
    try:
        before = installation()
        with (folder/'native.log').open('ab') as log:
            process = subprocess.Popen([str(CLI),'update'],cwd=state['project'],stdin=subprocess.DEVNULL,stdout=log,stderr=subprocess.STDOUT,start_new_session=not WINDOWS)
            try:code = process.wait(timeout=600)
            except subprocess.TimeoutExpired:
                terminate(process, 10)
                raise ValueError('原生更新超过 10 分钟，请检查网络；未强制切换安装入口')
        state['exit_code'] = code
        after = installation();state.update(after)
        if code != 0:raise ValueError('原生更新命令退出码 '+str(code))
        if newer(state['available_version'],after['installed_version']):
            raise ValueError('原生更新器没有安装检测到的新版本；请查看频道、管理策略或原生日志')
        if newer(before['installed_version'],after['installed_version']):raise ValueError('更新后版本反而降低，未标记为成功')
        state['phase'] = 'verifying';save(folder/'status.json',state)
        state['verification'] = health()
        state.update(phase='complete', error=None, finished_at=time.time())
    except Exception as error:
        state.update(phase='error', error=str(error), finished_at=time.time())
        try:state.update(installation())
        except Exception:pass
    save(folder/'status.json',state)


def dispatch(request):
    project = Path(request['project']) if request.get('project') else Path(request['root'])/'project'
    if not project.is_dir():project = HOME
    if request['op'] == 'cli_update_check':return check(project)
    if request['op'] == 'cli_update_start':return start(project,request['worker_source'])
    if request['op'] == 'cli_update_status':
        # Recover a job whose start reply was lost before its ID was saved locally.
        identifier = request.get('job_id') or read(DIRECTORY/'active.json', {}).get('id')
        if not identifier:return {'phase':'error', 'error':'服务器未找到更新任务，请重新检测版本'}
        return status(identifier)
    if request['op'] == 'cli_update_health':return health()
    if request['op'] == 'cli_update_models':
        value = health(model_settings())
        return {'models':value['models'], 'defaults':value['defaults'], 'cli_version':value['installed_version'],
                'checked_at':time.time(), 'model_prompts_sent':0}
    raise ValueError('未知的 CLI 更新操作')


if __name__ == '__main__':worker(Path(sys.argv[1]))
