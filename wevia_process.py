"""Use the node's terminal session service for background workers."""
import ctypes
import errno
from functools import lru_cache
import hashlib
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time

import wevia_native_system as native
from wevia_platform import BACKGROUND


def wait_unreaped(child, timeout):
    """Observe a solely owned Unix child without releasing its process ID."""
    if child.returncode is not None:
        raise ChildProcessError(errno.ECHILD, 'child was already reaped')
    if sys.platform == 'darwin':
        # CPython does not expose waitid on macOS. EVFILT_PROC observes exit
        # without consuming wait status; the caller exclusively owns Popen.
        queue = select.kqueue()
        try:
            change = select.kevent(child.pid, filter=select.KQ_FILTER_PROC,
                                   flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                                   fflags=select.KQ_NOTE_EXIT)
            try:
                events = queue.control([change], 1, timeout)
            except ProcessLookupError:
                # A zombie can leave the kqueue process table before its
                # parent reaps it. Popen still retains that leader identity.
                return True
            if events and events[0].flags & select.KQ_EV_ERROR:
                if events[0].data != errno.ESRCH:
                    raise OSError(events[0].data, 'cannot observe child process')
            return bool(events)
        finally:
            queue.close()
    deadline = time.monotonic() + timeout
    while True:
        try:
            observed = os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except InterruptedError:
            continue
        # ECHILD must propagate: its PID no longer belongs to this waiter.
        if observed is not None or time.monotonic() >= deadline:
            return observed is not None
        time.sleep(.02)


def close_process_group(child, timeout=2):
    """Keep the Unix leader waitable until all same-group children are stopped."""
    if hasattr(child, 'close_job'):
        child.close_job()
        child.wait()
        return
    observed = wait_unreaped(child, timeout)
    if child.returncode is not None:
        raise ChildProcessError(errno.ECHILD, 'child was already reaped')
    try:
        os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except PermissionError:
        # Darwin can report EPERM for a group containing only the zombie
        # leader. It is still ours to reap; never signal after that wait.
        if not observed:
            if sys.platform != 'darwin':
                raise
            # It may exit between the kqueue timeout and killpg. Reap only if
            # already stopped; no signal is issued after this check.
            child.wait(timeout=0)
            return
    child.wait()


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


def ensure(env=None):
    # The client starts a detached server. A descendant can retain inherited
    # pipe handles on Windows after the client exits, preventing communicate() from returning.
    env = environment() if env is None else env
    if (lib := _library()) is not None:
        try:
            _request(lib, env, 'ping')
            return
        except RuntimeError:
            pass  # The existing launcher handles a stopped or incompatible daemon.
    log = Path(env['WEVIA_CLAUDE_STATE']) / 'session-service.log'
    with log.open('ab') as output:
        subprocess.run([env['WEVIA_SESSION_PROGRAM'], 'ensure'], stdin=subprocess.DEVNULL,
                       stdout=output, stderr=output, env=env, timeout=8, check=True, **BACKGROUND)


def call(action, control, payload=None, *, env=None):
    env = environment(env)
    key = hashlib.sha256(os.fsencode(control.resolve())).hexdigest()[:16]
    return keyed_call(env, action, key, payload)


def keyed_call(env, action, key, payload=None):
    program = env['WEVIA_SESSION_PROGRAM']
    if (lib := _library()) is not None:
        return _request(lib, env, action, key, payload)
    result = subprocess.run([program, action, key], input=payload if payload is not None else b'',
                            capture_output=True, env=env, timeout=8, **BACKGROUND)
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
