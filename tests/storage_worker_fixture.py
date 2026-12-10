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
import uuid


def trace(stage, **values):
    # Report only protocol stages, byte counts and exit codes from this synthetic
    # job. Proof tokens and machine paths never enter Actions output.
    with open(os.environ['WEVIA_FIXTURE_TRACE'], 'a', encoding='utf-8') as out:
        out.write(json.dumps({'stage': stage, **values}) + '\n')


def ssh(launcher, mode):
    if mode == 'readonly':
        print('fixture declined before writing', file=sys.stderr, flush=True)
    trace('ssh')
    with subprocess.Popen([launcher, '__storage-helper'], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=sys.stderr.buffer) as receiver:
        def forward_start(line):
            receiver.stdin.write(line)
            receiver.stdin.flush()

        request = sys.stdin.buffer.readline()
        forward_start(request)
        hello = receiver.stdout.readline()
        if not hello:
            trace('no-hello', code=receiver.wait(timeout=10))
            return receiver.returncode
        metadata = json.loads(hello)
        trace('hello', protocol=metadata.get('protocol'), proofs=len(metadata.get('proofs', [])),
              size=metadata.get('sourceRead'))
        sys.stdout.buffer.write(hello)
        sys.stdout.buffer.flush()
        start = sys.stdin.buffer.readline()
        if not start:
            receiver.stdin.close()
            code = receiver.wait(timeout=10)
            trace('before-start', code=code)
            return code
        forward_start(start)
        size = json.loads(start).get('size', 0)
        trace('start', size=size)
        remaining = size
        while remaining:
            block = sys.stdin.buffer.read(min(remaining, 256 * 1024))
            if not block:
                receiver.stdin.close()
                return receiver.wait(timeout=10)
            receiver.stdin.write(block)
            remaining -= len(block)
        receiver.stdin.flush()
        reply = receiver.stdout.readline()
        if reply and json.loads(reply) == {'proofs_released': True}:
            assert json.loads(request).get('proof_notice') is True
            sys.stdout.buffer.write(reply)
            sys.stdout.buffer.flush()
            reply = receiver.stdout.readline()
        code = receiver.wait(timeout=30)
        phase = 'no-reply' if not reply else next(iter(json.loads(reply)), 'empty')
        trace('receiver', phase=phase, code=code)
        if mode == 'lost':
            # The receiver wrote the target. Drop its reply on the return path.
            assert phase == 'complete' and code == 0
            return 1
        sys.stdout.buffer.write(reply)
        sys.stdout.buffer.flush()
        return code


def probe(args):
    operation = args[0]
    if operation == 'copyto' and os.environ['WEVIA_FIXTURE_MODE'] == 'readonly':
        trace('write-denied')
        return 1
    for i, value in enumerate(args):
        if value.startswith('fixture:'):
            parts = value[len('fixture:'):]
            args[i] = os.fspath(Path(parts[1:] if os.name == 'nt' else parts))
    # In particular on Windows, explicitly attach each inherited standard handle.
    # The Rust caller captures cat in a seekable file and ZIP in a binary pipe.
    output = subprocess.PIPE if operation == 'cat' else sys.stdout.buffer
    result = subprocess.run([os.environ['WEVIA_FIXTURE_RCLONE'], *args],
                            stdin=subprocess.DEVNULL, stdout=output, stderr=sys.stderr.buffer)
    if operation == 'cat':
        trace('source-tail' if '--tail=1' in args else 'marker', code=result.returncode,
              size=len(result.stdout))
        sys.stdout.buffer.write(result.stdout)
        sys.stdout.buffer.flush()
    else:
        trace(operation, code=result.returncode)
    return result.returncode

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
            nonce = uuid.uuid4().hex
            request = {'op': 'upload', 'lifetime_nonce': nonce, 'directory': True, 'folder': protocol(base),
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
            control = subprocess.run([launcher, '__storage-helper'], env=env,
                input=(json.dumps({'op':'lifetime-ack','nonce':nonce})+'\n').encode(),
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=10, check=True)
            assert json.loads(control.stdout)['terminal'] is True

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
                'proof_notice': mode == 'copy',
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
                   'WEVIA_FIXTURE_TRACE': str(folder / 'trace.jsonl'),
                   'PATH': str(Path(rclone).parent) + os.pathsep + os.environ.get('PATH', '')}
            subprocess.run([launcher, '__storage-transfer', job], input=json.dumps(request).encode(),
                           env=env, timeout=90, check=True)
            receipt = json.loads((job / 'job.json').read_text(encoding='utf-8'))
            traces = (folder / 'trace.jsonl').read_text(encoding='utf-8').splitlines() if (folder / 'trace.jsonl').exists() else []
            assert receipt['phase'] == ('running' if mode == 'lost' else 'complete'), (mode, receipt, traces)
            if mode == 'lost':
                assert receipt['lifecycle'] == 'unknown'
            assert fallback.exists() == (mode == 'readonly'), (mode, receipt, traces)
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
            if mode == 'copy':
                assert (job / 'proofs.done').is_file()
            assert not list(dest.glob('.wevia-path-*'))
            # A lost START reply leaves the sender reserved until this exact
            # receiving nonce has a durable terminal receipt. Never replay copy.
            remote = json.loads((job / 'helper.json').read_text(encoding='utf-8'))
            for operation in ('lifetime-status','lifetime-ack'):
                control = subprocess.run([launcher,'__storage-helper'],env=env,
                    input=(json.dumps({'op':operation,'nonce':remote['nonce']})+'\n').encode(),
                    stdout=subprocess.PIPE,stderr=subprocess.PIPE,timeout=10,check=True)
                result = json.loads(control.stdout)
                assert result['nonce'] == remote['nonce'] and result['terminal'] is True
                if mode in ('copy','lost','upload'):
                    assert result['phase'] == 'complete'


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
