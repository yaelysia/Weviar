"""Exercise packaged storage peers in isolated processes, without networking."""
import datetime
import json
import os
from pathlib import Path
import platform
import shlex
import subprocess
import sys
import tempfile


def ssh(launcher, mode):
    if mode != 'lost':
        if mode == 'readonly':
            print('fixture declined before writing', file=sys.stderr, flush=True)
        return subprocess.call([launcher, '__storage-helper'])
    # The receiver writes the target and sends COMPLETE. Simulate a connection
    # loss between that acknowledgement and the sender reading it.
    with subprocess.Popen([launcher, '__storage-helper'], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE) as receiver:
        def forward():
            line = sys.stdin.buffer.readline()
            receiver.stdin.write(line)
            receiver.stdin.flush()
        forward()
        hello = receiver.stdout.readline()
        sys.stdout.buffer.write(hello)
        sys.stdout.buffer.flush()
        forward()
        assert json.loads(receiver.stdout.readline()) == {'complete': True}
        assert receiver.wait(timeout=15) == 0
    return 1


def probe(args):
    if args[0] == 'copyto' and os.environ['WEVIA_FIXTURE_MODE'] == 'readonly':
        return 1
    # Only the synthetic transport mapping changes. All reads, permission
    # samples, archive creation and receiver writes use the packaged Rclone.
    for i, value in enumerate(args):
        if value.startswith('fixture:'):
            parts = value[len('fixture:'):]
            args[i] = parts[1:] if os.name == 'nt' else parts
    return subprocess.call([os.environ['WEVIA_FIXTURE_RCLONE'], *args])


def protocol(path):
    return ('/' if os.name == 'nt' else '') + path.as_posix()


def verify(launcher, rclone, root):
    script = str(Path(__file__).resolve())
    with tempfile.TemporaryDirectory(dir=root, prefix='peer-worker-') as tmp:
        base = Path(tmp).resolve()
        wrapper = base / ('probe.cmd' if os.name == 'nt' else 'probe')
        if os.name == 'nt':
            wrapper.write_text(f'@"{sys.executable}" -B "{script}" probe %*\n')
        else:
            wrapper.write_text(f'#!/bin/sh\nexec {shlex.quote(sys.executable)} -B {shlex.quote(script)} probe "$@"\n')
            wrapper.chmod(0o700)
        source = base / 'sample.txt'
        source.write_bytes(b'paired storage fixture\n')
        tree = base / 'batch'
        tree.mkdir()
        (tree / 'empty').mkdir()
        for i in range(128):
            (tree / f'item-{i:03d}.txt').write_bytes(f'{i}\n'.encode())

        if os.name != 'nt':
            # Termination while START is pending must clean up the proofs even
            # if OpenSSH still has the input pipe open.
            env = {**os.environ, 'PATH': str(Path(rclone).parent) + os.pathsep + os.environ.get('PATH', '')}
            request = {'op': 'upload', 'directory': True, 'folder': protocol(base),
                       'target': protocol(base / 'cancelled')}
            with subprocess.Popen([launcher, '__storage-helper'], env=env, stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as peer:
                peer.stdin.write((json.dumps(request) + '\n').encode())
                peer.stdin.flush()
                assert json.loads(peer.stdout.readline())['proofs']
                peer.terminate()
                assert peer.wait(timeout=5) != 0
            assert not list(base.glob('.wevia-path-*'))
            assert not (base / 'cancelled').exists()

        for mode in ('copy', 'readonly', 'lost', 'upload'):
            folder = base / mode
            dest = folder / 'target'
            job = folder / 'job'
            job.mkdir(parents=True)
            dest.mkdir()
            directory = mode == 'upload'
            item = tree if directory else source
            target = dest / item.name
            fallback = folder / 'used-fallback'
            (job / 'job.json').write_text(json.dumps({'phase': 'running'}), encoding='utf-8')
            if mode == 'readonly':
                (job / 'transfer.log').write_bytes(b'previous receipt\n')
            plan = {
                'op': 'upload' if directory else 'copy', 'remote': 'fixture', 'rclone': str(wrapper),
                'platform': platform.system().lower(), 'directory': directory,
                'source': str(item) if directory else protocol(item), 'folder': protocol(dest),
                'target': protocol(target),
                'sourceStat': {'IsDir': directory, 'Size': item.stat().st_size,
                               'ModTime': datetime.datetime.fromtimestamp(
                                   item.stat().st_mtime_ns // 1_000_000_000, datetime.timezone.utc).isoformat()},
                'ssh': [sys.executable, '-B', script, 'ssh', str(launcher), mode],
            }
            request = {'peer': plan, 'commands': [[sys.executable, '-B', script, 'fallback', str(fallback)]]}
            env = {**os.environ, 'WEVIA_FIXTURE_MODE': mode, 'WEVIA_FIXTURE_RCLONE': str(rclone),
                   'PATH': str(Path(rclone).parent) + os.pathsep + os.environ.get('PATH', '')}
            subprocess.run([launcher, '__storage-transfer', job], input=json.dumps(request).encode(),
                           env=env, timeout=90, check=True)
            receipt = json.loads((job / 'job.json').read_text(encoding='utf-8'))
            assert receipt['phase'] == ('error' if mode == 'lost' else 'complete'), (mode, receipt)
            assert fallback.exists() == (mode == 'readonly'), (mode, receipt)
            if directory:
                assert (job / 'archive.sent').exists()
                assert (target / 'empty').is_dir()
                assert {p.name: p.read_bytes() for p in target.glob('*.txt')} == {
                    p.name: p.read_bytes() for p in tree.glob('*.txt')}
            elif mode == 'readonly':
                assert not target.exists()
                assert (job / 'transfer.log').read_bytes() == b'previous receipt\n'
            else:
                assert target.read_bytes() == source.read_bytes()
            assert not list(dest.glob('.wevia-path-*'))


if __name__ == '__main__':
    operation, *arguments = sys.argv[1:]
    if operation == 'ssh':
        sys.exit(ssh(*arguments[:2]))
    if operation == 'probe':
        sys.exit(probe(arguments))
    if operation == 'fallback':
        Path(arguments[0]).touch()
    elif operation == 'verify':
        verify(*arguments)
