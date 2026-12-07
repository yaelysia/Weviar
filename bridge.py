"""Shared SSH, source synchronization and existing-environment test helpers."""
try:
    import fcntl
    from os import replace as replace_file
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
    from wevia_windows_lock import replace_file
import base64
import codecs
from contextlib import nullcontext
import hashlib
import json
import os
from pathlib import Path, PurePosixPath, PureWindowsPath
import re
import shlex
import signal
import subprocess
import sys
import time
import tempfile
from datetime import datetime, timezone
from functools import lru_cache

WINDOWS_SSH = Path('/mnt/c/Program Files/Git/usr/bin/ssh.exe')
WINDOWS_POWERSHELL = Path('/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe')


def ssh_client():
    client = 'ssh'
    profile = Path.home().as_posix()
    if os.environ.get('WSL_DISTRO_NAME') and WINDOWS_SSH.is_file():
        try:
            result = subprocess.run(
                [str(WINDOWS_POWERSHELL), '-NoProfile', '-NonInteractive', '-Command',
                 '[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $env:USERPROFILE'],
                check=True, capture_output=True, timeout=5, encoding='utf-8-sig')
        except (OSError, subprocess.SubprocessError, UnicodeError):
            pass
        else:
            windows_profile = PureWindowsPath(result.stdout.strip())
            if windows_profile.is_absolute():
                client = str(WINDOWS_SSH)
                profile = windows_profile.as_posix()
    ssh = profile.rstrip('/') + '/.ssh'
    return [client, '-F', ssh + '/config',
            '-o', 'BatchMode=yes', '-o', 'IdentityAgent=none', '-o', 'ProxyCommand=none',
            '-o', 'ProxyJump=none', '-o', 'StrictHostKeyChecking=yes',
            '-o', 'UserKnownHostsFile=' + ssh + '/known_hosts',
            '-o', 'ConnectTimeout=20', '-o', 'ServerAliveInterval=15', '-o', 'ServerAliveCountMax=2']


SSH = ssh_client()
SKIP = {".git", ".venv", ".codegraph", ".codex", ".agents", ".aws", ".ssh",
        "__pycache__", ".pytest_cache", "node_modules", ".DS_Store"}
SKIP_PATHS = {'.claude/worktrees', '.claude/projects', '.claude/cache'}


def save(path, data):
    if path.name == "status.json":
        data["updated_at"] = datetime.now(timezone.utc).isoformat()
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary=None
    try:
        with tempfile.NamedTemporaryFile(mode='w',encoding='utf-8',prefix=path.name+'.',suffix='.tmp',dir=path.parent,delete=False) as stream:
            temporary=Path(stream.name)
            stream.write(json.dumps(data,ensure_ascii=False,indent=2)+'\n')
        replace_file(temporary, path)
    finally:
        if temporary is not None:temporary.unlink(missing_ok=True)


def record_event(run_dir, actor, message, **details):
    event = {"at": datetime.now(timezone.utc).isoformat(), "actor": actor, "message": message, **details}
    with (run_dir / "events.jsonl").open("a", encoding="utf-8") as output:
        output.write(json.dumps(event, ensure_ascii=False) + "\n")


def safe_relative(value):
    p = PurePosixPath(value)
    if p.is_absolute() or not p.parts or any(t in ("..", ".") for t in p.parts):
        raise ValueError("Invalid project-relative path: " + value)
    return p.as_posix()


def fingerprint(path):
    with path.open('rb') as stream:
        digest = hashlib.sha256()
        for chunk in iter(lambda:stream.read(1024*1024), b''):digest.update(chunk)
        return digest.hexdigest() + (':x' if os.fstat(stream.fileno()).st_mode & 0o111 else ':-')


@lru_cache(maxsize=1)
def filesystem_mounts():
    mounts=[]
    for line in Path('/proc/mounts').read_text().splitlines():
        fields=line.split()
        mount=re.sub(r'\\([0-7]{3})',lambda m:chr(int(m[1],8)),fields[1])
        mounts.append((Path(mount),fields[2],fields[3]))
    return sorted(mounts,key=lambda item:len(str(item[0])),reverse=True)


@lru_cache(maxsize=256)
def filesystem_permissions(root):
    path=Path(root).resolve()
    for mount,kind,options in filesystem_mounts():
        if path.is_relative_to(mount):
            windows=kind=='drvfs' or (kind=='9p' and 'aname=drvfs' in options)
            metadata=bool(re.search(r'(?:^|[,;])metadata(?:[,;]|$)',options))
            return windows,not windows or metadata
    return False,True


def local_fingerprint(value, reference, posix_modes):
    if value is None or posix_modes:return value
    return value[:64]+(reference[-2:] if reference else ':-')


def indexed_executables(workspace):
    if not (Path(workspace)/'.git').exists():return set()
    result=command(['git','-C',str(workspace),'ls-files','--stage','-z'])
    return {os.fsdecode(row.split(b'\t',1)[1]) for row in result.stdout.split(b'\0') if row.startswith(b'100755 ')}


def user_file_permissions(workspace, files):
    """Protect received files for the current user; never copy a VPS owner/ACL."""
    windows,posix_modes=filesystem_permissions(str(workspace))
    existing=[(path,executable) for path,executable in files if path.is_file()]
    if windows and existing:
        paths=[command(['wslpath','-w',str(path)]).stdout.decode().strip() for path,_ in existing]
        payload=base64.b64encode(json.dumps(paths,ensure_ascii=False).encode()).decode()
        script="""$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$paths=ConvertFrom-Json ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([Console]::In.ReadToEnd())))
$sid=[Security.Principal.WindowsIdentity]::GetCurrent().User
foreach($path in $paths){
 $file=New-Object IO.FileInfo($path)
 if(-not $file.Exists -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)){throw 'Expected an ordinary project file'}
 $acl=New-Object Security.AccessControl.FileSecurity
 $acl.SetOwner($sid)
 $acl.SetAccessRuleProtection($true,$false)
 $rule=New-Object Security.AccessControl.FileSystemAccessRule($sid,'FullControl','Allow')
 $acl.AddAccessRule($rule)
 $file.SetAccessControl($acl)
}
"""
        encoded=base64.b64encode(script.encode('utf-16le')).decode()
        result=subprocess.run(['/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe',
            '-NoProfile','-NonInteractive','-EncodedCommand',encoded],input=payload.encode(),capture_output=True)
        if result.returncode:
            raise RuntimeError('设置本地当前用户权限失败：'+result.stderr.decode(errors='replace').strip())
    if posix_modes:
        for path,executable in existing:path.chmod(0o700 if executable else 0o600)


def manifest(root, excluded=(), directories=False):
    result = {}
    for base, dirs, files in os.walk(root):
        dirs[:] = sorted(d for d in dirs if d not in SKIP and (Path(base)/d).relative_to(root).as_posix() not in SKIP_PATHS and (Path(base)/d).relative_to(root).as_posix() not in excluded)
        for name in dirs + sorted(files):
            p = Path(base) / name
            if p.is_symlink():
                raise RuntimeError("Symlink is outside this first version's sync contract: " + str(p))
            if directories and p.is_dir():
                result[p.relative_to(root).as_posix() + '/'] = 'directory'
            if p.is_file():
                rel = p.relative_to(root).as_posix()
                if name.startswith(".env") or name.endswith((".pyc", ".pyo")):
                    continue
                result[rel] = fingerprint(p)
    return result


def reference_path(value):
    root = Path(__file__).resolve().parent
    source = Path(value.replace('{bridge}', str(root)))
    if not source.exists() and value.startswith('{bridge}/'):
        try:
            relative = safe_relative(value.removeprefix('{bridge}/'))
            archived = root / '.state' / 'reference-files' / relative
            if archived.resolve().is_relative_to(root / '.state' / 'reference-files') and archived.is_file():
                return archived
        except ValueError:
            pass
    return source


def command(args, cwd=None, data=None, stdout=None, timeout=None, env=None):
    return subprocess.run(args, cwd=cwd, input=data, stdout=stdout or subprocess.PIPE,
                          stderr=subprocess.PIPE, check=True, timeout=timeout,**({'env':env} if env is not None else {}))


def transfer(source, destination, host, data_paths=(), delete=False, copy_dest=None, ignore_existing=False):
    args = ["rsync", "-rltpz", "--checksum", "--safe-links", "--timeout=60", "--stats",
            "-e", shlex.join([*SSH, '-C'])]
    for name in SKIP:
        args += ["--exclude", name]
    for name in SKIP_PATHS:
        args += ['--exclude','/'+name+'/']
    args += ["--exclude", ".env*", "--exclude", "*.pyc", "--exclude", "*.pyo"]
    for rel in data_paths:
        args += ["--exclude", "/" + rel]
    if delete:
        args += ["--delete"]
    if ignore_existing:
        args += ['--ignore-existing']
    if copy_dest is not None:
        args += ["--copy-dest", str(copy_dest)]
    # Paths are supplied as separate argv entries; SSH quoting is handled by rsync.
    try:
        command(args + [source, destination], stdout=sys.stdout, timeout=90)
    except subprocess.TimeoutExpired:
        raise RuntimeError('文件传输超时（90 秒），请检查 SSH 连接后重试。') from None
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or b'').decode(errors='replace').strip()
        raise RuntimeError('文件传输失败（rsync 退出码 %s）：%s' %
                           (error.returncode, detail or '连接中断，未收到错误详情')) from error


def patch_for(baseline, candidate, workspace, patch_file):
    old, new = manifest(baseline), manifest(candidate)
    posix_modes=filesystem_permissions(str(workspace))[1]
    changed = sorted(k for k in old.keys() | new.keys() if local_fingerprint(old.get(k),new.get(k),posix_modes) != new.get(k))
    for name in changed:
        actual = workspace / name
        if actual.is_symlink() or any(p.is_symlink() for p in actual.parents if p != workspace.parent):
            raise RuntimeError("Refusing symlink destination: " + name)
        current = fingerprint(actual) if actual.is_file() else None
        if local_fingerprint(current,old.get(name),posix_modes) != old.get(name):
            raise RuntimeError("Local file changed since handoff; nothing applied: " + name)
    diff = subprocess.run(["git", "diff", "--no-index", "--binary", "--no-ext-diff",
                           baseline.name, candidate.name], cwd=baseline.parent,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if diff.returncode not in (0, 1):
        raise RuntimeError(diff.stderr.decode(errors="replace"))
    patch_file.write_bytes(diff.stdout)
    return changed


def read_text_chunk(path, offset=0, max_bytes=16000):
    if type(offset) is not int or offset < 0 or type(max_bytes) is not int or not 4 <= max_bytes <= 65536:
        raise ValueError('日志 offset 必须非负，max_bytes 必须在 4 到 65536 之间')
    if not path.exists():
        return {'text': '', 'offset': 0, 'next_offset': 0, 'total_bytes': 0, 'eof': True}
    if not path.is_file() or path.is_symlink():
        raise ValueError('日志文件不可读取')
    total = path.stat().st_size
    with path.open('rb') as source:
        offset = min(offset, total)
        source.seek(offset)
        while offset < total:
            first = source.read(1)
            if not first or first[0] & 0xc0 != 0x80:
                break
            offset += 1
        source.seek(offset)
        raw = source.read(max_bytes)
    decoder = codecs.getincrementaldecoder('utf-8')(errors='replace')
    text = decoder.decode(raw, final=offset + len(raw) >= total)
    next_offset = offset + len(raw) - len(decoder.getstate()[0])
    return {'text': text, 'offset': offset, 'next_offset': next_offset, 'total_bytes': total, 'eof': next_offset >= total}


def stop_process_group(child, grace=5):
    """Wait for the group, not just its /usr/bin/time leader, before killing."""
    group=child.pid  # Every validation is started in its own session.
    if group==os.getpgrp():raise RuntimeError('Refusing to stop the current process group')
    try:os.killpg(group,signal.SIGTERM)
    except ProcessLookupError:
        child.wait();return
    deadline=time.monotonic()+grace
    while time.monotonic()<deadline:
        child.poll()  # Reap the leader so it cannot keep the group alive alone.
        try:os.killpg(group,0)
        except ProcessLookupError:break
        time.sleep(.05)
    else:
        try:os.killpg(group,signal.SIGKILL)
        except ProcessLookupError:pass
    child.wait()


def run_tests(config, workspace, run_dir, round_number, stopping, *, cwd=None, env=None, stdin_path=None):
    results = []
    lock_path = config.get('validation_lock')
    with (open(lock_path, 'a') if lock_path else nullcontext()) as lock:
        while lock is not None:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if stopping():
                    raise InterruptedError("Stop requested while waiting for validation lock")
                time.sleep(1)
        before = manifest_for_inputs(config, workspace)
        for index, check in enumerate(config["checks"], 1):
            argv = [a.replace("{bridge}", str(Path(__file__).resolve().parent)) for a in check]
            output = run_dir / ("round-%s-check-%s.log" % (round_number, index))
            metrics = output.with_suffix(".metrics")
            timed = ["/usr/bin/time", "-f", "wall_seconds=%e\nmax_rss_kib=%M", "-o", str(metrics)]
            if not Path("/usr/bin/time").exists():
                timed = []
            start = time.monotonic()
            timed_out = False
            print("TEST " + shlex.join(argv), flush=True)
            record_event(run_dir, "本机验证", "开始执行检查", round=round_number, check=index, command=argv)
            save(run_dir / "validation-progress.json", {"round": round_number, "check": index,
                 "total": len(config["checks"]), "state": "running", "command": argv, "log": str(output)})
            with output.open("wb") as log, (stdin_path.open('rb') if stdin_path else nullcontext(subprocess.DEVNULL)) as input_stream:
                child = subprocess.Popen(timed + argv, cwd=cwd or workspace, env=env, stdin=input_stream, stdout=log,
                                         stderr=subprocess.STDOUT, start_new_session=True)
                try:
                    while child.poll() is None:
                        cancelled = stopping()
                        if cancelled or time.monotonic() - start > config.get("test_timeout_seconds", 1800):
                            stop_process_group(child)
                            if cancelled:
                                raise InterruptedError("Validation cancelled")
                            timed_out = True
                            break
                        time.sleep(.25)
                finally:
                    if child.poll() is None:
                        stop_process_group(child)
            log_page = read_text_chunk(output, max(0, output.stat().st_size - 24000), 24000)
            results.append({"command": argv, "returncode": 124 if timed_out else child.returncode, "timed_out": timed_out,
                            "wall_seconds": round(time.monotonic() - start, 3),
                            "metrics": metrics.read_text() if metrics.exists() else None,
                            "log": str(output), "feedback": log_page['text'], "log_offset": log_page['offset'],
                            "log_bytes": log_page['total_bytes'], "log_truncated": log_page['offset'] > 0})
            save(run_dir / ("round-%s-validation.json" % round_number), results)
            save(run_dir / "validation-progress.json", {"round": round_number, "check": index,
                 "total": len(config["checks"]), "state": "passed" if results[-1]['returncode'] == 0 else "failed"})
            record_event(run_dir, "本机验证", "检查通过" if results[-1]['returncode'] == 0 else "检查失败",
                         round=round_number, check=index, returncode=results[-1]['returncode'],
                         wall_seconds=results[-1]["wall_seconds"])
        after = manifest_for_inputs(config, workspace)
        additions = after.keys() - before.keys()
        if additions and config.get('verify_snapshot_tree') and (workspace/'.git').exists():
            candidates = [p for p in additions if not any(p==d or p.startswith(d+'/') for d in config['data_paths'])]
            if candidates:
                result=subprocess.run(['git','-C',str(workspace),'check-ignore','--stdin','-z'],
                    input=b'\0'.join(os.fsencode(p) for p in candidates)+b'\0',capture_output=True)
                if result.returncode not in (0,1):raise RuntimeError(result.stderr.decode(errors='replace'))
                for p in result.stdout.split(b'\0'):
                    if p:after.pop(os.fsdecode(p),None)
        if before != after:
            raise RuntimeError("Source changed during validation; results rejected")
    return results


def manifest_for_inputs(config, workspace):
    result = {}
    if config.get('verify_snapshot_tree'):
        excluded = set(config['data_paths'])
        for view in config.get('isolated_data_views', {}).values():
            excluded.add(view['mount_workspace'].relative_to(workspace).as_posix())
        result = manifest(workspace, excluded)
    for rel in config["include_paths"]:
        path = workspace / rel
        if path.is_symlink() or not path.resolve().is_relative_to(workspace.resolve()):
            raise RuntimeError("Input escapes project root or is a symlink: " + str(path))
        if rel in config.get('isolated_data_views', {}):
            import fixed_data
            result[rel] = fixed_data.changes(config['isolated_data_views'][rel])
        elif path.is_dir():
            result.update({rel + "/" + k: v for k, v in manifest(path, directories=rel in config.get("data_paths", ())).items()})
        else:
            result[rel] = fingerprint(path)
    for rel, source in config.get("reference_files", {}).items():
        result[rel] = fingerprint(reference_path(source))
    return result
