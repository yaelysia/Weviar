"""Project publication leases and incremental cache preparation on the VPS.

This module never makes merge decisions. Transport roots are disposable caches;
the workbench's acknowledged baseline is the merge ancestor.
"""
try:
    import fcntl
    from os import replace as replace_file
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
    from wevia_windows_lock import replace_file
from contextlib import ExitStack
import hashlib
import json
import os
import subprocess
from pathlib import Path
import shutil
import stat
import tempfile
import time
import uuid

SKIP = {'.git', '.venv', '.state', '.codegraph', '.codex', '.agents', '.aws', '.ssh',
        '__pycache__', '.pytest_cache', 'node_modules', '.workbench'}
SKIP_PATHS = {'.claude/worktrees', '.claude/projects', '.claude/cache'}
LEASES = {}
GUARD_VERSION = 2


class CloudVersionChanged(ValueError):
    """The prepared file transaction must be rebuilt from current files."""


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile('w', dir=path.parent, delete=False, encoding='utf-8') as stream:
            temporary = Path(stream.name)
            json.dump(value, stream, ensure_ascii=False)
        replace_file(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def read(path, default=None):
    try:return json.loads(path.read_text())
    except FileNotFoundError:return default


def fingerprint(path):
    return hash_file(path) if path.is_file() else None


def hash_file(path):
    with path.open('rb') as stream:
        digest=hashlib.sha256()
        for chunk in iter(lambda:stream.read(1024*1024), b''):digest.update(chunk)
        return digest.hexdigest()+(':x' if os.fstat(stream.fileno()).st_mode & 0o111 else ':-')


def path_problem(root, path, allow_directory):
    """Inspect the leaf without following it, even after walking the parents."""
    if any(p.is_symlink() for p in path.parents if p != root.parent):
        return '同步路径包含符号链接'
    try:
        mode = path.lstat().st_mode
    except (FileNotFoundError, NotADirectoryError):
        return None
    if stat.S_ISLNK(mode):
        return '同步路径包含符号链接'
    if not stat.S_ISREG(mode) and not (allow_directory and stat.S_ISDIR(mode)):
        return '同步目标不是普通文件'


def target(root, name, *, allow_directory=False, reviewed=False):
    rel = Path(name)
    path = root / rel
    relative = rel.as_posix()
    if (rel.is_absolute() or not rel.parts or '..' in rel.parts or
            any(part in SKIP or part.startswith('.env') for part in rel.parts) or
            any(relative == p or relative.startswith(p + '/') for p in SKIP_PATHS) or
            path_problem(root, path, allow_directory) or
            (reviewed and ('.DS_Store' in rel.parts or not path.resolve().is_relative_to(root.resolve())))):
        raise ValueError(('无效的同步文件路径：' if reviewed else '无效的同步路径：') + name)
    return path


def cache_target(root, name):
    """Reconcile obsolete path shapes only inside a transport-owned cache."""
    file = target(root, name, allow_directory=True)
    for parent in file.parents:
        if parent == root:break
        if parent.is_file():
            parent.unlink()
            break
    if file.is_dir():
        shutil.rmtree(file)
    return file


def remove_empty_directories(path):
    """A working directory may be replaced only after all its files are gone."""
    if path.is_symlink():raise ValueError('同步目标已变为符号链接：'+str(path))
    if not path.is_dir():return
    for _, dirs, files, directory in os.fwalk(path, topdown=False, follow_symlinks=False):
        if files:raise ValueError('目录含有未合并的内容：' + str(path))
        for name in dirs:
            os.rmdir(name, dir_fd=directory)
    path.rmdir()


def unmanaged_directory(root, name, managed):
    directory = target(root, name, allow_directory=True)
    if not directory.is_dir():return False
    for base, dirs, files in os.walk(directory):
        if any((Path(base)/d).is_symlink() for d in dirs):return True
        if any((Path(base)/f).relative_to(root).as_posix() not in managed for f in files):return True
    return False


def in_scope(name, config, *, directory=False):
    excluded = set(config.get('data_paths', ())) | set(config.get('reference_files', ())) | SKIP_PATHS
    if any(name == p or name.startswith(p + '/') for p in excluded):
        return False
    return any(p == '.' or name == p or name.startswith(p.rstrip('/') + '/')
               or directory and p.startswith(name + '/') for p in config['include_paths'])


def file_version(stat):
    return [stat.st_ino, stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns, stat.st_mode]


def locations(root):
    control = root / 'control'
    key = hashlib.sha256(str(root).encode()).hexdigest()[:20]
    cache = Path('/root/.local/share/claude-workbench/sync') / key
    return control, cache


class TurnLease:
    """A shared kernel lease survives SSH failures and dies with the CLI worker."""
    def __init__(self, root):
        control, _ = locations(root)
        control.mkdir(parents=True, exist_ok=True)
        self.handle = (control / 'publication.lock').open('a')
        self.held = False

    def acquire(self):
        if self.held:return True
        try:fcntl.flock(self.handle, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:return False
        self.held = True
        return True

    def release(self):
        if self.held:fcntl.flock(self.handle, fcntl.LOCK_UN)
        self.held = False

    def close(self):
        self.release();self.handle.close()


def begin(root, files_only=False):
    control, _ = locations(root)
    for file in ([] if files_only else [control / 'session.json', *control.glob('sessions/*/session.json')]):
        state = read(file, {})
        pid = state.get('worker_pid')
        try:running = str(file.parent / 'session_worker.py').encode() in Path('/proc', str(pid), 'cmdline').read_bytes()
        except OSError:running = False
        if (file.parent/'sync-reload.json').exists():
            return {'busy':True,'runtime':str(file.parent),'needs_reload':True}
        if running and (state.get('sync_guard_version') != GUARD_VERSION or state.get('phase') not in ('idle', 'stopped', 'error')):
            return {'busy': True, 'runtime': str(file.parent), 'needs_reload': state.get('sync_guard_version') != GUARD_VERSION}
    handle = ExitStack()
    handle.files_only = files_only
    try:
        for name in (('file-sync.lock',) if files_only else ('publication.lock','file-sync.lock')):
            lock=handle.enter_context((control/name).open('a'))
            fcntl.flock(lock,fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BaseException as error:
        handle.close()
        if isinstance(error,BlockingIOError):return {'busy':True}
        raise
    token = uuid.uuid4().hex
    LEASES[token] = (str(root), handle)
    return {'busy': False, 'lease': token}


def require(root, token, git=False):
    if token not in LEASES or LEASES[token][0] != str(root):
        raise ValueError('同步发布连接已变化，必须重新核对文件')
    if git and LEASES[token][1].files_only:
        raise ValueError('Git 操作需要独立的项目空闲锁')


def end(root, token):
    require(root, token)
    _, handle = LEASES.pop(token)
    handle.close()
    return {'released': True}


def inspect(root, config, baseline=None):
    project = root / 'project'
    control, cache = locations(root)
    for side in ('incoming', 'outgoing'):(cache / side).mkdir(parents=True, exist_ok=True)
    common_file = control / 'sync-common.json'
    if baseline is not None:save(common_file, baseline)
    common = read(common_file)
    if common is None:raise ValueError('尚未建立共同同步版本')
    previous = read(control / 'sync-index.json', {})
    found, index = {}, {}
    if (project/'.git').exists():
        raw = subprocess.run(['git','-C',str(project),'ls-files','--cached','--others','--exclude-standard','-z','--'],
                             check=True, capture_output=True).stdout
        # Compare an incoming local file with existing cloud bytes even when
        # Git ignores that path. Other untracked ignored files stay private.
        names = set(common) | set(config.get('file_targets', ()))
        names.update(os.fsdecode(p) for p in raw.split(b'\0') if p)
    else:
        names = set()
        for directory, dirs, files in os.walk(project):
            base = Path(directory)
            dirs[:] = [d for d in dirs if d not in SKIP and in_scope((base/d).relative_to(project).as_posix(), config, directory=True)]
            names.update((base/name).relative_to(project).as_posix() for name in files)
    for rel in names:
        parts = Path(rel).parts
        if (any(p in SKIP or p.startswith('.env') for p in parts) or rel.endswith(('.pyc','.pyo'))
                or not in_scope(rel, config)):continue
        file = target(project, rel, allow_directory=True)
        if not file.is_file():continue
        version = file_version(file.stat())
        old = previous.get(rel)
        value = old['hash'] if old and old['stat'] == version else fingerprint(file)
        index[rel] = {'stat': version, 'hash': value};found[rel] = value
        if value != common.get(rel):
            outgoing = cache_target(cache / 'outgoing', rel)
            if fingerprint(outgoing) != value:
                outgoing.parent.mkdir(parents=True, exist_ok=True)
                with tempfile.NamedTemporaryFile(dir=outgoing.parent, delete=False) as stream:
                    temporary = Path(stream.name)
                try:
                    shutil.copy2(file, temporary)
                    if fingerprint(temporary) != value or file_version(file.stat()) != version:
                        raise ValueError('云端文件正在变化：' + rel)
                    temporary.replace(outgoing)
                finally:temporary.unlink(missing_ok=True)
    if index != previous:save(control / 'sync-index.json', index)
    changes = {p: found.get(p) for p in common.keys() | found.keys() if common.get(p) != found.get(p)}
    import git_history
    return {'changes': changes, 'protected_dirs':[n for n in config.get('file_targets',[]) if unmanaged_directory(project,n,found)], 'cache': str(cache), 'git_state': git_history.describe(project),
            'version': hashlib.sha256(json.dumps(found, sort_keys=True).encode()).hexdigest()}


def apply(root, token, entries):
    require(root, token)
    project = root / 'project';_, cache = locations(root)
    def check(row):
        actual = fingerprint(target(project, row['path'], allow_directory=True))
        if actual not in (row['cloud'], row['result']):
            raise CloudVersionChanged('云端出现新修改，保留后重新同步：' + row['path'])
        return actual
    for row in entries:
        check(row)
        if row['result'] is not None and row['cloud'] != row['result']:
            if fingerprint(target(cache / 'incoming', row['path'])) != row['result']:
                raise ValueError('增量文件尚未传输完整：' + row['path'])
    for row in entries:
        if check(row) == row['result']:
            continue
        destination = target(project, row['path'], allow_directory=True)
        if row['result'] is None:destination.unlink(missing_ok=True)
        else:
            destination.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as stream:temporary = Path(stream.name)
            try:
                shutil.copy2(cache / 'incoming' / row['path'], temporary)
                if fingerprint(temporary) != row['result']:
                    raise ValueError('复制时增量文件已变化：' + row['path'])
                check(row)
                remove_empty_directories(destination)
                temporary.replace(destination)
            finally:temporary.unlink(missing_ok=True)
    return {'updated': len(entries)}


def receipt(root, token, entries):
    require(root, token)
    control, _ = locations(root)
    common = read(control / 'sync-common.json', {})
    for row in entries:
        if row['result'] is None:common.pop(row['path'], None)
        else:common[row['path']] = row['result']
    save(control / 'sync-common.json', common)
    return {'acknowledged': True}


def dispatch(root, request):
    op = request['op']
    if op == 'project_sync_begin':return begin(root,request.get('files_only',False))
    if op == 'project_sync_end':return end(root, request['lease'])
    if op == 'project_sync_inspect':return inspect(root, request['config'], request.get('baseline'))
    if op == 'project_sync_apply':return apply(root, request['lease'], request['files'])
    if op == 'project_sync_receipt':return receipt(root, request['lease'], request['files'])
    if op == 'project_sync_git':
        require(root,request['lease'],git=True)
        import git_history
        return git_history.action(root/'project',request['action'],request.get('expected'),request.get('target'),
                                  request.get('allow_unrelated',False),shared_versions=request.get('shared_versions'))
    if op == 'project_sync_git_versions':
        require(root,request['lease'],git=True)
        import git_history
        return git_history.matching_worktree_versions(root/'project',request['versions'])
    if op == 'project_sync_git_follow_branch':
        require(root, request['lease'], git=True)
        import git_history
        return git_history.follow_branch(root/'project', request['ref'], request['expected'], request['target'], workspace_root=root)
    if op == 'project_sync_gitlinks':
        require(root,request['lease'],git=True)
        import git_history
        return git_history.update_gitlinks(root/'project',request['expected'],request['target'],request['source'],request.get('staging'),request.get('shallow_roots'))
    if op == 'project_sync_gitlinks_locations':
        require(root,request['lease'],git=True)
        import git_history
        return git_history.gitlink_locations(root/'project',request['expected'],request['target'])
    raise ValueError('未知项目同步操作')
