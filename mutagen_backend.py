"""Mutagen is a persistent delta transport between owned caches, never projects."""
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import threading
import time

import bridge

LOCK = threading.Lock()
FLUSHES = {}
COMPLETED = {}
RETRY_IDLE_SECONDS = 10


class TransferPending(RuntimeError):
    def __init__(self,progress):
        super().__init__('增量传输正在进行')
        self.progress=progress


def wb():
    import workbench
    return workbench


def settings():
    value = wb().read(wb().STATE / 'mutagen.json', {})
    if not isinstance(value,dict) or not isinstance(value.get('binary'),str) or not Path(value['binary']).is_file():
        raise RuntimeError('增量传输组件尚未配置')
    if not isinstance(value.get('remote_agent'), str) or not value['remote_agent'].strip():
        raise RuntimeError('增量传输组件缺少 remote_agent 配置')
    return value


def environment():
    config = settings()
    # Keep UNIX socket paths below sockaddr_un's limit even for deep workspaces.
    key = hashlib.sha256(str(wb().STATE.absolute()).encode()).hexdigest()[:12]
    root = Path.home() / '.cache' / 'wb-sync' / key
    root.mkdir(parents=True, exist_ok=True, mode=0o700)
    wrappers = root / 'bin';wrappers.mkdir(exist_ok=True)
    paths = [entry for entry in os.get_exec_path() if Path(entry).resolve() != wrappers.resolve()]
    ssh = shutil.which(bridge.SSH[0], path=os.pathsep.join(paths))
    if not ssh or Path(ssh).resolve() == (wrappers/'ssh').resolve():
        raise RuntimeError('无法定位 SSH 客户端，请检查 PATH')
    client = [str(Path(ssh).absolute()), *bridge.SSH[1:]]
    agent = config['remote_agent']
    command = "env MUTAGEN_DATA_DIRECTORY=/root/.local/share/claude-workbench/mutagen/data " + shlex.quote(agent)
    script = ("#!/usr/bin/python3\nimport os,sys,re\nargs=sys.argv[1:]\n"
              "for i,arg in enumerate(args):\n"
              " if '.mutagen/agents/' in arg and 'mutagen-agent' in arg:\n"
              "  args[i]=re.sub(r'(?:[~./a-zA-Z0-9_-]*\\.mutagen/agents/[^ /]+/mutagen-agent)'," + repr(command) + ",arg)\n"
              "ssh=" + repr(client) + "\nos.execv(ssh[0],ssh+args)\n")
    for name, content in [('ssh', script), ('scp', '#!/bin/sh\nexec /usr/bin/scp "$@"\n')]:
        file = wrappers / name
        if not file.exists() or file.read_text() != content:file.write_text(content);file.chmod(0o700)
    return {**os.environ, 'MUTAGEN_DATA_DIRECTORY': str(root / 'daemon'), 'MUTAGEN_SSH_PATH': str(wrappers)}


def run(*args, timeout=40):
    result = subprocess.run([settings()['binary'], *args], env=environment(), capture_output=True, timeout=timeout)
    if result.returncode:raise subprocess.SubprocessError('增量传输连接失败：' + result.stderr.decode(errors='replace')[-1200:])
    return result.stdout.decode()


def sessions(project, cache):
    """Idempotent configuration, two one-way sessions; working trees excluded."""
    w = wb();config = w.config(project)
    root = w.runtime_folder(project) / 'transport'
    for name in ('incoming', 'outgoing'):(root/name).mkdir(parents=True, exist_ok=True)
    key = hashlib.sha256(str(w.folder(project)).encode()).hexdigest()[:16]
    names = ['wb-' + key + '-up', 'wb-' + key + '-down']
    with LOCK:
        known = {s['name']: s for s in json.loads(run('sync', 'list', '--template', '{{json .}}')) or []}
        endpoints = [(str(root/'outgoing'), config['host']+':'+cache+'/incoming'),
                     (config['host']+':'+cache+'/outgoing', str(root/'incoming'))]
        for name, (alpha, beta) in zip(names, endpoints):
            if name not in known:
                run('sync', 'create', alpha, beta, '--name', name, '--mode', 'one-way-replica',
                    '--watch-mode', 'no-watch', '--no-global-configuration', '--hash', 'sha256',
                    '--default-file-mode', '0600', '--default-directory-mode', '0700', timeout=75)
    return root, names


def flush(name, revision=None):
    def inspect():
        values=json.loads(run('sync','list',name,'--template','{{json .}}'))
        if len(values)!=1:raise subprocess.SubprocessError('增量传输会话不存在')
        return values[0]
    def validate(value):
        problems = [value.get('lastError')]
        for side in ('alpha', 'beta'):
            endpoint = value.get(side, {})
            problems += [p.get('error') for key in ('scanProblems', 'transitionProblems') for p in endpoint.get(key, [])]
            if not endpoint.get('connected'):problems.append('传输端点未连接')
        if any(problems):raise subprocess.SubprocessError('增量文件尚未就绪：' + '; '.join(p for p in problems if p))
    def checked():
        try:
            value=inspect();validate(value)
            return value
        except Exception:
            FLUSHES.pop(name,None);COMPLETED.pop(name,None)
            raise
    def request(value):
        # Commit the latch only after the daemon accepted the request. A failed
        # request must not leave a promise that nobody will ever complete.
        FLUSHES.pop(name,None)
        COMPLETED.pop(name,None)
        run('sync','flush',name,'--skip-wait')
        return {'cycle':value.get('successfulCycles',0)+1,'revision':revision,
                'identifier':value.get('identifier'),'last_cycle':value.get('successfulCycles',0),'requested_at':time.monotonic()}
    value=checked()
    completed=COMPLETED.get(name)
    if completed and (completed['identifier']!=value.get('identifier') or value.get('successfulCycles',0)<completed['cycle']):
        COMPLETED.pop(name,None);completed=None
    if revision is not None and completed and completed['revision']==revision and value['status']=='watching':return [value]
    pending=FLUSHES.get(name)
    # Reconnects can reset cycle counters or replace a session. Idle + no cycle
    # progress is not a transfer: safely reissue the cache-only flush request.
    reset=pending and (pending['identifier']!=value.get('identifier') or value.get('successfulCycles',0)<pending['last_cycle'])
    idle=pending and value['status']=='watching' and value.get('successfulCycles',0)<pending['cycle'] and time.monotonic()-pending['requested_at']>=RETRY_IDLE_SECONDS
    if pending is None or reset or idle:
        pending=request(value);FLUSHES[name]=pending
    deadline=time.monotonic()+1.2
    while True:
        value=checked()
        if value.get('successfulCycles',0)>=pending['cycle'] and value['status']=='watching':
            FLUSHES.pop(name,None)
            if pending['revision']!=revision:return flush(name,revision)
            COMPLETED[name]={'revision':revision,'identifier':value.get('identifier'),'cycle':value.get('successfulCycles',0)}
            return [value]
        pending['last_cycle']=value.get('successfulCycles',0)
        if time.monotonic()>=deadline:
            progress=value.get('beta',{}).get('stagingProgress') or value.get('alpha',{}).get('stagingProgress') or {}
            idle_seconds=max(0,time.monotonic()-pending['requested_at'])
            raise TransferPending({'session':name,'status':value['status'],'waiting_seconds':int(idle_seconds),**progress})
        time.sleep(.1)
