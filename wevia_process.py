"""Use the node's terminal session service for background workers."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys


def start_agent(command, **options):
    if os.name == 'nt':
        from wevia_windows_job import JobProcess
        return JobProcess(command, creationflags=subprocess.CREATE_NO_WINDOW, **options)
    return subprocess.Popen(command, start_new_session=True, **options)


def stop_agent(child):
    if os.name == 'nt':
        child.close_job()
        child.wait()
    else:
        import bridge
        bridge.stop_process_group(child)


def environment(env=None):
    env = os.environ if env is None else env
    state = Path(env['WEVIA_CLAUDE_STATE'])
    return {**env, 'WORKBENCH_TERMINAL_HOME': str(state / 'managed-sessions')}


def ensure():
    # The client starts a detached server. A descendant can retain inherited
    # pipe handles on Windows after the client exits, preventing communicate() from returning.
    env = environment()
    log = Path(env['WEVIA_CLAUDE_STATE']) / 'session-service.log'
    with log.open('ab') as output:
        subprocess.run([env['WEVIA_SESSION_PROGRAM'], 'ensure'], stdin=subprocess.DEVNULL,
                       stdout=output, stderr=output, env=env, timeout=8, check=True)


def call(action, control, payload=None, *, env=None):
    env = environment(env)
    program = env['WEVIA_SESSION_PROGRAM']
    key = hashlib.sha256(os.fsencode(control.resolve())).hexdigest()[:16]
    result = subprocess.run([program, action, key], input=payload if payload is not None else b'',
                            capture_output=True, env=env, timeout=8)
    if result.returncode:
        raise RuntimeError('织域会话服务：' + result.stderr.decode(errors='replace').strip())
    return json.loads(result.stdout)


def start_command(cwd, control, log, command, *, program=None):
    arguments = [str(cwd.resolve()), str(log.resolve()), str(program or sys.executable),
                 str(len(os.environ))]
    arguments.extend(item for pair in os.environ.items() for item in pair)
    arguments.extend(command)
    return call('process-start', control, '\0'.join(arguments).encode())


def start(project, control):
    return start_command(project, control, control / 'worker.log', [
        str(Path(__file__).with_name('remote_session.py')), 'worker', str(control / 'launch.json')])
