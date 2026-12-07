"""Use the node's terminal session service for background workers."""
import ctypes
from functools import lru_cache
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

import wevia_native_system as native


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


@lru_cache(maxsize=1)
def _bind(lib):
    lib.wevia_managed_process.argtypes = (ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p,
                                         ctypes.c_char_p, ctypes.c_size_t)
    lib.wevia_managed_process.restype = ctypes.c_void_p
    return lib


def _library():
    lib = native.library()
    return lib if lib is not None and hasattr(lib, 'wevia_managed_process') else None


def _request(lib, env, action, key='', payload=None):
    data = payload if payload is not None else b''
    value = native.read_json(_bind(lib), 'wevia_managed_process', env['WORKBENCH_TERMINAL_HOME'].encode(),
                             action.encode('ascii'), key.encode('ascii'), data, len(data))
    if 'error' in value:
        raise RuntimeError('织域会话服务：' + value['error'])
    return value['value']


def ensure():
    # The client starts a detached server. A descendant can retain inherited
    # pipe handles on Windows after the client exits, preventing communicate() from returning.
    env = environment()
    if (lib := _library()) is not None:
        try:
            _request(lib, env, 'ping')
            return
        except RuntimeError:
            pass  # The existing launcher handles a stopped or incompatible daemon.
    log = Path(env['WEVIA_CLAUDE_STATE']) / 'session-service.log'
    with log.open('ab') as output:
        subprocess.run([env['WEVIA_SESSION_PROGRAM'], 'ensure'], stdin=subprocess.DEVNULL,
                       stdout=output, stderr=output, env=env, timeout=8, check=True)


def call(action, control, payload=None, *, env=None):
    env = environment(env)
    program = env['WEVIA_SESSION_PROGRAM']
    key = hashlib.sha256(os.fsencode(control.resolve())).hexdigest()[:16]
    if (lib := _library()) is not None:
        return _request(lib, env, action, key, payload)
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
