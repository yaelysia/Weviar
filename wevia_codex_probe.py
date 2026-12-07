"""Check the receiver's real Codex App Server and login without starting a turn."""
from functools import lru_cache
import json
import os
from pathlib import Path
import signal
import subprocess
import threading
import time

from wevia_platform import BACKGROUND, HOME, SUFFIX, WINDOWS

PROVIDER = HOME / 'bin' / ('workbench' + SUFFIX)
_refresh_generation = 0


def refresh():
    global _refresh_generation
    _refresh_generation += 1


def generation():
    return _refresh_generation


def stamp(path):
    try:
        info = Path(path).stat()
        return info.st_mtime_ns, info.st_size, info.st_ino
    except OSError:
        return None


def ready(provider):
    home = Path(os.environ.get('CODEX_HOME') or Path.home() / '.codex')
    fingerprint = (home, stamp(home / 'auth.json'), stamp(home / 'config.toml'), stamp(provider))
    return probe(provider, (int(time.monotonic() // 300), _refresh_generation, fingerprint))


def stop_probe_group(child):
    # Darwin killpg reports EPERM for groups containing only an unreaped zombie.
    # Always target the group: the provider can exit before its App Server children.
    child.poll()
    try:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except PermissionError:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=3)
            os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


@lru_cache(maxsize=4)
def probe(provider, minute, timeout=5):
    if WINDOWS:
        from wevia_windows_job import JobProcess as launch
    else:
        launch = subprocess.Popen
    try:
        # Do not retain failed JSON-RPC writes for a second flush after the provider exits.
        child = launch([str(provider), 'codex-provider', 'probe-stdio'], stdin=subprocess.PIPE,
                       stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, encoding='utf-8', bufsize=0,
                       start_new_session=not WINDOWS, **BACKGROUND)
    except (OSError, subprocess.SubprocessError):
        return False
    authenticated = False

    def send(value):
        child.stdin.write(json.dumps(value) + '\n')
        child.stdin.flush()

    def exchange():
        nonlocal authenticated
        try:
            send({'id': 1, 'method': 'initialize', 'params': {
                'clientInfo': {'name': 'wevia-probe', 'version': '1'}, 'capabilities': {'experimentalApi': True}}})
            for line in child.stdout:
                message = json.loads(line)
                if message.get('id') == 1:
                    if not isinstance(message.get('result'), dict):
                        return
                    send({'method': 'initialized'})
                    send({'id': 2, 'method': 'account/read', 'params': {'refreshToken': False}})
                elif message.get('id') == 2:
                    result = message.get('result') or {}
                    authenticated = bool(result.get('account')) or result.get('requiresOpenaiAuth') is False
                    return
        except (OSError, ValueError, AttributeError):
            pass
        finally:
            child.stdout.close()

    reader = threading.Thread(target=exchange, daemon=True)
    reader.start()
    try:
        reader.join(timeout)
        return not reader.is_alive() and authenticated
    finally:
        try:
            if WINDOWS:
                child.close_job()
            else:
                stop_probe_group(child)
            child.wait(timeout=3)
        finally:
            child.stdin.close()
        reader.join(timeout=3)
        if reader.is_alive():
            raise subprocess.TimeoutExpired('Codex probe output pipe', 3)
