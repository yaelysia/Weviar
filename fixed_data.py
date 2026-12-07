"""Versioned validation inputs with per-worker, copy-on-write mount views."""
from contextlib import contextmanager
from pathlib import Path
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import hashlib
import json
import os
import shutil
import subprocess
import tempfile

import bridge


def metadata(root):
    result = {}
    for base, dirs, files in os.walk(root):
        dirs[:] = sorted(d for d in dirs if d not in bridge.SKIP and (Path(base)/d).relative_to(root).as_posix() not in bridge.SKIP_PATHS)
        for name in dirs + sorted(files):
            path = Path(base) / name
            if path.is_symlink():
                raise RuntimeError('Fixed data contains a symlink: ' + str(path))
            if path.is_dir():
                result[path.relative_to(root).as_posix() + '/'] = ('directory',)
            elif path.is_file() and not name.startswith('.env') and not name.endswith(('.pyc', '.pyo')):
                stat = path.stat()
                result[path.relative_to(root).as_posix()] = (stat.st_mode, stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns)
    return result


def cached_copy(source, cache):
    cache.mkdir(parents=True, exist_ok=True)
    with (cache/'cache.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        before = metadata(source)
        version = hashlib.sha256(json.dumps([str(source.resolve()), before], sort_keys=True).encode()).hexdigest()
        target = cache/version
        if not target.is_dir():
            temporary = Path(tempfile.mkdtemp(prefix='.building-', dir=cache))
            try:
                bridge.command(['cp', '--archive', '--reflink=auto', '--', str(source), str(temporary/'data')])
                if metadata(source) != before:
                    raise RuntimeError('Fixed data changed while preparing validation; retry with a fresh snapshot')
                bridge.save(temporary/'metadata.json', metadata(temporary/'data'))
                temporary.rename(target)
            finally:
                if temporary.exists():
                    shutil.rmtree(temporary)
        saved = json.loads((target/'metadata.json').read_text())
        return target/'data', {name: tuple(stat) for name, stat in saved.items()}


@contextmanager
def mounted(source, target, cache):
    cache.mkdir(parents=True,exist_ok=True)
    with (cache/'lease.lock').open('a') as lease:
        # Hold the lease through the entire mount/copy lifetime, not just creation.
        fcntl.flock(lease,fcntl.LOCK_SH)
        with _mounted(source,target,cache) as view:yield view


@contextmanager
def _mounted(source, target, cache):
    lower, original = cached_copy(source, cache)
    # Upper/work must share a filesystem. They belong to this job only.
    with tempfile.TemporaryDirectory(prefix='.data-view-', dir=target.parent) as directory:
        base = Path(directory)
        (base/'upper').mkdir(); (base/'work').mkdir(); target.mkdir()
        paths = (lower, base/'upper', base/'work')
        try:
            if any(any(character in str(path) for character in ',:\\') for path in paths):
                raise ValueError('Unsupported mount-option separator')
            bridge.command(['mount', '-t', 'overlay', 'overlay', '-o',
                'lowerdir=%s,upperdir=%s,workdir=%s' % paths, str(target)])
        except (ValueError, OSError, subprocess.SubprocessError):
            # Some filesystems support namespaces but cannot host an upperdir.
            target.rmdir()
            bridge.command(['cp', '--archive', '--reflink=auto', '--', str(lower), str(target)])
            yield None
            return
        try:
            yield {'target': target, 'lower': lower, 'metadata': original, 'mount_workspace': base}
        finally:
            # This private mount namespace also disappears if the worker dies.
            bridge.command(['umount', '--lazy', '--', str(target)])


def changes(view):
    """Hash only copied-up/changed files, while checking additions and removals."""
    target, lower, original = view['target'], view['lower'], view['metadata']
    current = metadata(target)
    result = {name: 'deleted' for name in original.keys() - current.keys()}
    for name, stat in current.items():
        if stat == original.get(name):
            continue
        if name.endswith('/'):
            result[name] = 'directory'
            continue
        value = bridge.fingerprint(target/name)
        if name not in original or value != bridge.fingerprint(lower/name):
            result[name] = value
    return result
