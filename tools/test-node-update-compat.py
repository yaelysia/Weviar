"""Run the v0.8.2 updater against the current node using a private loopback port."""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
from urllib.error import HTTPError
from urllib.request import ProxyHandler, build_opener


def verify(old, home):
    source = Path(__file__).resolve().parents[1]
    state = home / 'state'
    state.mkdir()
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        port = listener.getsockname()[1]
    os.environ.update(HOME=str(home), WEVIA_LOOPBACK_PORT=str(port), PYTHONDONTWRITEBYTECODE='1',
                      WEVIA_CLAUDE_CLI=str(home / 'no-claude'), WEVIA_CLAUDE_STATE=str(home / 'claude-state'))
    sys.path.insert(0, str(old))
    import wevia_update as updater

    assert updater.ROOT == old and updater.VERSION == '0.8.2', 'Expected the v0.8.2 updater checkout.'
    version = json.loads((source / 'wevia-release.json').read_bytes())['version']
    slot = f'v{version}-' + '1' * 32
    candidate = state / 'updates/versions' / slot
    # Stage tracked sources only, even when the checkout contains native builds or a nested old checkout.
    for name in subprocess.check_output(['git', 'ls-files', '-z'], cwd=source).split(b'\0')[:-1]:
        path = Path(os.fsdecode(name))
        dest = candidate / 'app' / path
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source / path, dest)

    def panel_ready():
        try:
            with build_opener(ProxyHandler({})).open(updater.ORIGIN + '/api/nodes', timeout=2) as reply:
                return json.load(reply)['local']['version'] == version
        except HTTPError as error:
            if error.code != 503:
                raise
            return False

    log = state / 'nodes.log'
    with log.open('ab') as output:
        process = updater.launch_node(old, state, output)
    pidfile = state / 'node.pid'
    try:
        assert updater.wait_until(lambda: updater.health().get('version') == updater.VERSION, 10), log.read_text()
        updater.switch(state, process.pid, candidate, version, slot)
        assert json.loads((state / 'updates/current.json').read_bytes()) == {'slot': slot, 'version': version}
        assert updater.active_root(state) == candidate
        assert updater.wait_until(panel_ready, 10) and updater.health()['version'] == version, log.read_text()
        print(f'v{updater.VERSION} updater activated v{version} and verified the running panel.')
    finally:
        if pidfile.is_file():
            try:
                os.kill(int(pidfile.read_text()), signal.SIGTERM)
            except ProcessLookupError:
                pass
        if process.poll() is None:
            process.terminate()
        try:
            process.wait(timeout=6)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        assert updater.wait_until(lambda: not pidfile.exists(), 6), log.read_text()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('old_checkout', type=Path, help='Path to a checkout of tag v0.8.2.')
    with tempfile.TemporaryDirectory(prefix='wevia-update-compat-') as tmp:
        verify(parser.parse_args().old_checkout.resolve(), Path(tmp).resolve())
