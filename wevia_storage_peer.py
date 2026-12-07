"""Run a storage copy in the paired SSH account, after verifying its SFTP paths."""
from contextlib import ExitStack, suppress
from datetime import datetime
import base64
import json
import os
from pathlib import Path
import posixpath
import queue
import re
import secrets
import shlex
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time

from wevia_platform import BACKGROUND, HOME, WINDOWS
from wevia_storage_batch import name_key, portable_name
from wevia_update import read_json, write_json

BINDING = 'storage-helper-v1.json'
REPLY_SIZE = 4096
HANDSHAKE_TIMEOUT = 25
PROTOCOL = 2  # Require matching file-creation modes and a stable source before START is accepted.


def install_helper():
    HOME.mkdir(mode=0o700, parents=True, exist_ok=True)
    binding = HOME / BINDING
    value = {'python': sys.executable, 'helper': str(Path(__file__).resolve())}
    if read_json(binding) != value:
        write_json(binding, value)


def helper_command(platform):
    # The shell sees only this fixed bootstrap. File names and transfer options
    # travel through stdin, including when OpenSSH on Windows uses cmd.exe.
    if platform == 'windows':
        script = (r"$ErrorActionPreference='Stop';$b=Get-Content -Raw -Encoding UTF8 "
                  r"-LiteralPath (Join-Path $env:LOCALAPPDATA 'ClaudeWorkbench\storage-helper-v1.json')|ConvertFrom-Json;"
                  r"$p=New-Object Diagnostics.ProcessStartInfo;$p.FileName=$b.python;"
                  r"""$p.Arguments='-B -X utf8 "'+$b.helper+'"';$p.UseShellExecute=$false;"""
                  r"$c=[Diagnostics.Process]::Start($p);$c.WaitForExit();exit $c.ExitCode")
        encoded = base64.b64encode(script.encode('utf-16le')).decode('ascii')
        return 'powershell.exe -NoProfile -NonInteractive -EncodedCommand ' + encoded
    bootstrap = ("import json,os,pathlib;"
                 f"b=json.loads((pathlib.Path.home()/'.local/share/claude-workbench/{BINDING}').read_text(encoding='utf-8'));"
                 "os.execv(b['python'],[b['python'],'-B','-X','utf8',b['helper']])")
    return 'exec python3 -I -B -c ' + shlex.quote(bootstrap)


def native_path(value):
    if not isinstance(value, str) or not value or any(not ch.isprintable() for ch in value):
        raise ValueError('unsupported path')
    if WINDOWS:
        if not re.match(r'^/[A-Za-z]:/', value) or ':' in value[3:] or '\\' in value:
            raise ValueError('expected an SFTP drive path')
        value = value[1:]
    elif not value.startswith('/') or value.startswith('//'):
        raise ValueError('expected an absolute SFTP path')
    path = Path(value)
    if not all(portable_name(part) for part in path.parts[1:]):
        raise ValueError('encoded or nonportable SFTP name')
    return path


def includes_mount(path, directory):
    if sys.platform != 'linux':
        return os.path.ismount(path)
    # ismount alone cannot see a bind mount on the same filesystem. mountinfo
    # records the effective targets, escaping spaces and backslashes in names.
    root = os.fsencode(path.resolve())
    root = root.replace(b'\\', b'\\134').replace(b' ', b'\\040')
    with open('/proc/self/mountinfo', 'rb') as mounts:
        for line in mounts:
            target = line.split(b' ', 5)[4]
            if target == root or (directory and target.startswith(root + b'/')):
                return True
    return False


def source_proof(path, directory, expected):
    """Capture the sampled source generation and bytes expected from the SFTP read."""
    def generation(st):
        return (st.st_dev, st.st_ino, st.st_mode, st.st_size, st.st_mtime_ns, st.st_ctime_ns)

    info = path.lstat()
    if expected.get('IsDir') is not directory or includes_mount(path, directory):
        return None
    modified = expected.get('ModTime') or ''
    # SFTP v3 timestamps are whole seconds.
    try:
        timestamp = datetime.fromisoformat(modified[:19] + ('+00:00' if modified.endswith('Z') else modified[-6:]))
    except ValueError:
        return None
    if int(timestamp.timestamp()) != info.st_mtime_ns // 1_000_000_000:
        return None
    if getattr(info, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
        return None
    if not directory:
        if stat.S_ISREG(info.st_mode) and expected.get('Size') == info.st_size:
            return 1 + bool(info.st_size), generation(info)
        return None
    if not stat.S_ISDIR(info.st_mode):
        return None
    # SFTP and local Rclone handle links differently. Bound both this walk
    # and the subsequent proof that SFTP can open every ordinary source.
    sample_bytes = 0
    snapshot = {str(path): generation(info)}
    pending = [path]
    while pending:
        siblings = set()
        with os.scandir(pending.pop()) as entries:
            for entry in entries:
                key = name_key(entry.name)
                if len(snapshot) > 2048 or not portable_name(entry.name) or key in siblings:
                    return None
                siblings.add(key)
                st = entry.stat(follow_symlinks=False)
                snapshot[entry.path] = generation(st)
                if getattr(st, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
                    return None
                if stat.S_ISDIR(st.st_mode) and not os.path.ismount(entry.path):
                    pending.append(entry.path)
                elif stat.S_ISREG(st.st_mode):
                    sample_bytes += 1 + bool(st.st_size)
                else:
                    return None
    return sample_bytes, snapshot


def proof_dirs(plan):
    dirs = [plan['folder']]
    if plan['op'] == 'copy':
        parent = posixpath.dirname(plan['source'])
        if re.fullmatch(r'/[A-Za-z]:', parent):
            parent += '/'
        if parent != plan['folder']:
            dirs.append(parent)
    return dirs


def challenge_path(name, directory):
    return name + '.write/check' if directory else name + '.write'


def remove_challenge(path, token, directory):
    try:
        if stat.S_ISREG(path.lstat().st_mode):
            with path.open('rb') as stream:
                matches = stream.read(49) == token
            if matches:
                path.unlink()
    except FileNotFoundError:
        pass
    if directory:
        with suppress(FileNotFoundError, OSError):
            path.parent.rmdir()


def same_creation_permissions(check, directory, native):
    if WINDOWS:
        return True
    # SSH and its SFTP subsystem may use different umasks. Compare actual
    # modes in this parent, so inherited ACLs and directory setgid also apply.
    def permissions(path):
        info = path.stat()
        return info.st_uid, info.st_gid, stat.S_IMODE(info.st_mode)

    with ExitStack() as cleanup:
        sample = native
        if directory:
            native.mkdir()
            cleanup.callback(native.rmdir)
            if permissions(native) != permissions(check.parent):
                return False
            sample = native / 'check'
        with sample.open('xb'):
            cleanup.callback(sample.unlink)
        return permissions(sample) == permissions(check)


def send_line(stream, data):
    stream.write(json.dumps(data).encode('ascii') + b'\n')
    stream.flush()


def terminate(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=4)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def suitable_rclone(executable, upload):
    if not executable:
        return False
    result = subprocess.run([executable, 'version'], stdin=subprocess.DEVNULL, capture_output=True, timeout=6, **BACKGROUND)
    version = re.match(rb'rclone v(\d+)\.(\d+)\.', result.stdout)
    # The bundled release supports explicit --inplace=false and ZIP archive
    # browsing. Fall back to the controller's known client on older peers.
    if result.returncode or not version or tuple(map(int, version.groups())) < (1, 76):
        return False
    if upload:
        result = subprocess.run([executable, 'help', 'backend', 'archive'], stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=6, **BACKGROUND)
        return result.returncode == 0
    return True


def overlaps(source, target, directory):
    from wevia_storage import local_overlap
    return local_overlap(source.resolve(), target.resolve(), directory)


def accepts_target(target, directory):
    # Never let the native backend merge into an existing SFTP directory:
    # one of its descendants may be a link, junction or special file.
    try:
        info = target.lstat()
    except FileNotFoundError:
        return True
    return (not directory and stat.S_ISREG(info.st_mode) and
            not (getattr(info, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT))


def remote_copy(plan, stream, out):
    from wevia_storage import Storage, copy_flags, program

    op = plan['op']
    directory = plan['directory']
    if op not in ('copy', 'upload') or type(directory) is not bool or (op == 'upload' and not directory):
        raise ValueError('invalid transfer request')
    folder = native_path(plan['folder'])
    target = native_path(plan['target'])
    if target.parent != folder or not folder.is_dir():
        return 2
    parent_identity = folder.stat()
    source = None
    overlap = False
    proof = None
    if op == 'copy':
        source = native_path(plan['source'])
        if source.name != target.name:
            return 2
        overlap = overlaps(source, target, directory)
    if not overlap:
        if not accepts_target(target, directory):
            return 2
        if source:
            proof = source_proof(source, directory, plan.get('sourceStat', {}))
            if proof is None:
                return 2
        if not suitable_rclone(program(), op == 'upload'):
            return 2
    # Never create a destination or start Rclone before the controller has
    # observed both private markers through the original, pinned SFTP login.
    with ExitStack() as cleanup:
        proofs = []
        for path in map(native_path, proof_dirs(plan)):
            with tempfile.NamedTemporaryFile(prefix='.wevia-path-' + secrets.token_hex(16) + '-', dir=path, delete=False) as marker:
                token = secrets.token_hex(24)
                cleanup.callback(Path(marker.name).unlink, missing_ok=True)
                marker.write(token.encode())
            proofs.append([Path(marker.name).name, token])
        name, token = proofs[0]
        write_path = folder / challenge_path(name, directory)
        write_token = token[::-1].encode()
        if os.path.lexists(write_path.parent if directory else write_path):
            return 2
        cleanup.callback(remove_challenge, write_path, write_token, directory)
        send_line(out, {'protocol': PROTOCOL, 'proofs': proofs, 'overlap': overlap, 'sourceRead': proof[0] if proof else 0})
        go = json.loads(stream.readline(REPLY_SIZE))
        if go.get('start') is not True:
            return 2
        try:
            with write_path.open('rb') as check:
                verified = check.read(49) == write_token
            if verified:
                verified = same_creation_permissions(write_path, directory, folder / (name + '.native'))
            if verified and source:
                verified = source_proof(source, directory, plan.get('sourceStat', {})) == proof
        except OSError:
            verified = False
        if not verified:
            send_line(out, {'declined': True})
            return 2
    with tempfile.TemporaryDirectory(prefix='wevia-peer-copy-') as temp:
        if op == 'upload':
            from wevia_storage_batch import receive_upload
            argument = receive_upload(stream, go['size'], Path(temp))
        else:
            if overlaps(source, target, directory):
                raise ValueError('源和目标重叠，请选择其他目录。')
            argument = str(source)
        # Disconnect or an explicit close at the controller cancels any remote
        # child. The controller's worker itself survives a panel restart.
        disconnected = threading.Event()
        def watch_input():
            try:
                os.read(stream.fileno(), 1)
            finally:
                disconnected.set()
        threading.Thread(target=watch_input, daemon=True).start()
        if not os.path.samestat(parent_identity, folder.stat()) or not accepts_target(target, directory):
            raise ValueError('目标路径已变化，请刷新后重新选择。')
        if disconnected.is_set():
            return 1
        if directory:
            # This also preserves an empty source root. A concurrent creator
            # keeps its tree; this job never merges into it as a side effect.
            target.mkdir(exist_ok=False)
        api = Storage(None)
        flags = copy_flags(directory)
        command = api.command('copy' if directory else 'copyto', (argument, str(target)), flags)
        env = {k: v for k, v in os.environ.items() if not k.startswith('RCLONE_')}
        config = Path(temp) / 'rclone.conf'
        config.touch()
        env['RCLONE_CONFIG'] = str(config)
        with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, env=env, **BACKGROUND) as child:
            try:
                while child.poll() is None and not disconnected.wait(.1):
                    pass
            finally:
                terminate(child)
            if child.returncode or disconnected.is_set():
                return 1
        send_line(out, {'complete': True})
        return 0


def probe(command, cancel, limit=0):
    with tempfile.TemporaryFile() as output, subprocess.Popen(command, stdin=subprocess.DEVNULL,
            stdout=output, stderr=subprocess.DEVNULL, **BACKGROUND) as child:
        expires = time.monotonic() + HANDSHAKE_TIMEOUT
        try:
            while not cancel.exists() and time.monotonic() < expires:
                try:
                    code = child.wait(timeout=.2)
                except subprocess.TimeoutExpired:
                    if os.fstat(output.fileno()).st_size > limit:
                        return None
                    continue
                if code or output.tell() > limit:
                    return None
                output.seek(0)
                return output.read(limit)
            return None
        finally:
            terminate(child)


def verify_paths(plan, hello, cancel):
    from wevia_storage import copy_flags

    proofs = hello.get('proofs')
    dirs = proof_dirs(plan)
    if not isinstance(proofs, list) or len(proofs) != len(dirs):
        return False
    remote = plan['remote'] + ':'
    cat = [plan['rclone'], 'cat', '--ask-password=false', '--retries=1']
    for folder, proof in zip(dirs, proofs):
        if not isinstance(proof, list) or len(proof) != 2 or not all(isinstance(s, str) for s in proof):
            return False
        name, token = proof
        if not re.fullmatch(r'\.wevia-path-[a-zA-Z0-9_-]{1,64}', name) or not re.fullmatch('[0-9a-f]{48}', token):
            return False
        path = remote + posixpath.join(folder, name)
        if probe([*cat, '--count=49', '--', path], cancel, 49) != token.encode():
            return False
    if hello.get('overlap'):
        return True
    # A session can allow stat while disabling SFTP read, or allow reads but
    # make all SFTP writes read-only. Exercise the same backend and copy flags.
    if plan['op'] == 'copy':
        expected = hello.get('sourceRead')
        if type(expected) is not int or not 0 <= expected <= 4096:
            return False
        # Starting at EOF - 1 also bounds the actual SFTP payload: a one-byte
        # head read can otherwise prefetch megabytes across a slow connection.
        result = probe([*cat, '--tail=1', '--sftp-disable-concurrent-reads', '--buffer-size=0',
                        '--separator=:', '--', remote + plan['source']], cancel, expected)
        if result is None or len(result) != expected:
            return False
    name, token = proofs[0]
    path = remote + posixpath.join(plan['folder'], challenge_path(name, plan['directory']))
    with tempfile.TemporaryDirectory(dir=cancel.parent) as staging:
        local = Path(staging) / 'check'
        local.write_bytes(token[::-1].encode())
        command = [plan['rclone'], 'copyto', '--ask-password=false', *copy_flags(False), '--', str(local), path]
        return probe(command, cancel) is not None


def run_peer(plan, folder, log):
    """None means the regular copy may run. After START we never replay writes."""
    cancel = folder / 'cancel'
    started = False
    try:
        with ExitStack() as cleanup:
            archive = entries = None
            if plan['op'] == 'upload':
                from wevia_storage_batch import prepare_upload, upload_manifest
                entries = upload_manifest(plan, folder)
                if entries is None:
                    return 'cancelled' if cancel.exists() else None
            if cancel.exists():
                return 'cancelled'
            ssh = subprocess.Popen([*plan['ssh'], helper_command(plan['platform'])],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, **BACKGROUND)
            def close_ssh():
                # EOF also tells a preflight helper to remove its proof files.
                with suppress(OSError):
                    ssh.stdin.close()
                try:
                    ssh.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    terminate(ssh)
                reader.join(timeout=1)
                ssh.stdout.close()
            cleanup.callback(close_ssh)
            messages = queue.Queue(2)
            def read_responses():
                for _ in range(2):
                    try:
                        line = ssh.stdout.readline(REPLY_SIZE)
                    except (OSError, ValueError):
                        return
                    try:
                        message = json.loads(line)
                    except ValueError:
                        message = None
                    messages.put(message)
                    if not line:
                        break
            reader = threading.Thread(target=read_responses, daemon=True)
            reader.start()
            request = {k: plan[k] for k in ('op', 'directory', 'source', 'folder', 'target')}
            request['sourceStat'] = plan.get('sourceStat', {})
            send_line(ssh.stdin, request)
            expires = time.monotonic() + HANDSHAKE_TIMEOUT
            while not cancel.exists() and time.monotonic() < expires:
                try:
                    hello = messages.get(timeout=.2)
                    break
                except queue.Empty:
                    continue
            else:
                return 'cancelled' if cancel.exists() else None
            if not isinstance(hello, dict) or hello.get('protocol') != PROTOCOL or not verify_paths(plan, hello, cancel):
                return 'cancelled' if cancel.exists() else None
            if hello.get('overlap'):
                log.write((json.dumps({'level': 'error', 'msg': '源和目标重叠，请选择其他目录。'}) + '\n').encode())
                log.flush()
                return 'error'
            if entries is not None:
                archive = cleanup.enter_context(prepare_upload(plan, folder, entries))
                if archive is None:
                    return 'cancelled' if cancel.exists() else None
            if cancel.exists():
                return 'cancelled'
            started = True
            size = archive.stat().st_size if archive else 0
            send_line(ssh.stdin, {'start': True, 'size': size})
            sender = None
            if archive:
                def send_archive():
                    try:
                        sent = 0
                        last = time.monotonic()
                        send_line(log, {'stats': {'bytes': 0, 'totalBytes': size}, 'weviaStage': 'upload'})
                        with archive.open('rb') as source:
                            while chunk := source.read(256 * 1024):
                                ssh.stdin.write(chunk)
                                sent += len(chunk)
                                now = time.monotonic()
                                if now - last >= 1:
                                    send_line(log, {'stats': {'bytes': sent, 'totalBytes': size}, 'weviaStage': 'upload'})
                                    last = now
                            ssh.stdin.flush()
                        send_line(log, {'stats': {'bytes': sent, 'totalBytes': size}, 'weviaStage': 'upload'})
                        (folder / 'archive.sent').touch()
                        send_line(log, {'stats': {'bytes': 0, 'totalBytes': 0}, 'weviaStage': 'materialize'})
                    except (ValueError, OSError):
                        # EOF gives the receiver a short archive error.
                        with suppress(OSError):
                            ssh.stdin.close()
                sender = threading.Thread(target=send_archive)
                sender.start()
            try:
                while ssh.poll() is None and not cancel.exists():
                    with suppress(subprocess.TimeoutExpired):
                        ssh.wait(timeout=.2)
                if cancel.exists():
                    if sender is None or not sender.is_alive():
                        ssh.stdin.close()
                        with suppress(subprocess.TimeoutExpired):
                            ssh.wait(timeout=5)
                    return 'cancelled'
                reader.join(timeout=1)
                reply = messages.get_nowait() if not messages.empty() else None
                if ssh.returncode == 2 and reply == {'declined': True}:
                    return None
                if ssh.returncode == 0 and reply == {'complete': True}:
                    return 'complete'
                if not ssh.returncode:
                    raise ValueError('远端未确认复制结果。')
                return 'error'
            finally:
                terminate(ssh)
                if sender:
                    sender.join()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        if cancel.exists():
            return 'cancelled'
        if started:
            log.write((json.dumps({'level': 'error', 'msg': str(error)}) + '\n').encode())
            log.flush()
            return 'error'
        return None


if __name__ == '__main__':
    try:
        def interrupted(signum, frame):
            raise InterruptedError('SSH 连接已中断。')
        for sig in (signal.SIGTERM, getattr(signal, 'SIGHUP', signal.SIGTERM)):
            signal.signal(sig, interrupted)
        request = json.loads(sys.stdin.buffer.readline(16384))
        sys.exit(remote_copy(request, sys.stdin.buffer, sys.stdout.buffer))
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(json.dumps({'level': 'error', 'msg': str(error)}), file=sys.stderr, flush=True)
        sys.exit(1)
