"""Send a bounded set of small local files through the paired copy worker as one archive."""
from contextlib import contextmanager
import ntpath
import os
from pathlib import Path, PureWindowsPath
import stat
import subprocess
import tempfile
import threading
import unicodedata
import zipfile

from wevia_platform import BACKGROUND
import wevia_native_storage


MIN_FILES = 128
MAX_ENTRIES = 16384
MAX_FILE_BYTES = 1024 * 1024
MAX_CONTENT_BYTES = 64 * 1024 * 1024
MAX_ARCHIVE_BYTES = 96 * 1024 * 1024


def limits():
    return dict(min_files=MIN_FILES, max_entries=MAX_ENTRIES, max_file_bytes=MAX_FILE_BYTES,
                max_content_bytes=MAX_CONTENT_BYTES)


def portable_name(name):
    # Rclone's native path encodings differ between the local and SFTP
    # backends. Leave names requiring translation on the usual copy path.
    return (name not in ('', '.', '..') and name.isprintable() and
            not any('\u2400' <= ch <= '\u2426' or '\uff01' <= ch <= '\uff5e' or ch == '‛' for ch in name) and
            not name.endswith((' ', '.')) and not any(ch in '<>:"/\\|?*' for ch in name)
            and not (ntpath.isreserved(name) if hasattr(ntpath, 'isreserved') else PureWindowsPath(name).is_reserved()))


def name_key(name):
    return unicodedata.normalize('NFD', name).casefold()


def source_manifest(source, cancel):
    lib = wevia_native_storage.native.library()
    if lib is not None:
        return wevia_native_storage.source_manifest(lib, source, cancel, limits())
    root = Path(source)
    if not root.is_absolute() or not ordinary(root.lstat(), stat.S_ISDIR):
        return None
    entries = {}
    count = total = 0
    pending = [(root, '')]
    while pending:
        directory, prefix = pending.pop()
        if cancel.exists():
            return None
        siblings = set()
        with os.scandir(directory) as children:
            for child in children:
                key = name_key(child.name)
                if not portable_name(child.name) or len(entries) >= MAX_ENTRIES or key in siblings:
                    return None
                siblings.add(key)
                name = prefix + child.name
                info = child.stat(follow_symlinks=False)
                if ordinary(info, stat.S_ISDIR):
                    entries[name + '/'] = 0
                    pending.append((child.path, name + '/'))
                elif ordinary(info, stat.S_ISREG) and info.st_size <= MAX_FILE_BYTES:
                    total += info.st_size
                    if total > MAX_CONTENT_BYTES:
                        return None
                    entries[name] = info.st_size
                    count += 1
                else:
                    return None
    return entries if count >= MIN_FILES else None


def ordinary(info, accepts_mode):
    is_reparse = getattr(info, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
    return accepts_mode(info.st_mode) and not is_reparse


def archive_manifest(path):
    """Validate member names, types and expanded sizes before Rclone sees the ZIP."""
    lib = wevia_native_storage.native.library()
    if lib is not None:
        return wevia_native_storage.archive_manifest(lib, Path(path), limits())
    entries = {}
    tree = {}
    total = 0
    with zipfile.ZipFile(path) as archive:
        if len(archive.infolist()) > MAX_ENTRIES:
            raise ValueError('小文件归档的项目数量超限。')
        for member in archive.infolist():
            name = member.filename
            directory = member.is_dir()
            parts = (name[:-1] if directory else name).split('/')
            mode = stat.S_IFMT(member.external_attr >> 16)
            if (not all(portable_name(part) for part in parts) or name in entries
                    or member.orig_filename != name or member.flag_bits & 1
                    or mode not in (0, stat.S_IFDIR if directory else stat.S_IFREG)
                    or member.file_size > MAX_FILE_BYTES or (directory and member.file_size)):
                raise ValueError('小文件归档中的项目无效。')
            # ZIPs may list children before their directory. Implicit parents
            # must have the same spelling and type as subsequent members.
            parent = tree
            for index, part in enumerate(parts):
                is_dir = index < len(parts) - 1 or directory
                key = name_key(part)
                if key not in parent:
                    parent[key] = (part, {} if is_dir else None)
                spelling, children = parent[key]
                if spelling != part or is_dir != (children is not None):
                    raise ValueError('小文件归档中的路径冲突。')
                parent = children
            entries[name] = member.file_size
            total += member.file_size
            if total > MAX_CONTENT_BYTES:
                raise ValueError('小文件归档的内容超限。')
    return entries


def pack(source, rclone, path, cancel):
    # Feed the archive writer via stdout so we can bound its temporary file
    # even if the source grows after the eligibility scan.
    command = [rclone, 'archive', 'create', '--format', 'zip', '--ask-password=false', '--', source]
    with path.open('xb') as output, subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, **BACKGROUND) as process:
        done = threading.Event()
        def watch_cancel():
            while not done.wait(.1):
                if cancel.exists():
                    process.kill()
                    return
        watcher = threading.Thread(target=watch_cancel)
        watcher.start()
        try:
            remaining = MAX_ARCHIVE_BYTES
            while chunk := process.stdout.read(min(remaining + 1, 256 * 1024)):
                if len(chunk) > remaining or cancel.exists():
                    return False
                output.write(chunk)
                remaining -= len(chunk)
            return process.wait() == 0 and not cancel.exists()
        finally:
            done.set()
            if process.poll() is None:
                process.kill()
            watcher.join()


def upload_manifest(plan, folder):
    # Non-default transfer/encoding options may differ on the target's local
    # backend. Configured remote definitions do not affect this local source.
    if any(k.startswith('RCLONE_') and k != 'RCLONE_CONFIG' and not k.startswith('RCLONE_CONFIG_')
           for k in os.environ):
        return None
    source = Path(plan['source'])
    try:
        # The detached worker's receipts and archive must not be inside its source.
        if folder.resolve().is_relative_to(source.resolve()):
            return None
        return source_manifest(source, folder / 'cancel')
    except (OSError, ValueError):
        return None


@contextmanager
def prepare_upload(plan, folder, entries=None):
    if entries is None:
        entries = upload_manifest(plan, folder)
    if entries is None:
        yield None
        return
    try:
        temp = tempfile.TemporaryDirectory(dir=folder)
    except OSError:
        yield None
        return
    with temp as staging:
        archive = Path(staging) / 'files.zip'
        try:
            ready = (pack(plan['source'], plan['rclone'], archive, folder / 'cancel')
                     and archive_manifest(archive) == entries)
        except (OSError, ValueError, zipfile.BadZipFile):
            ready = False
        yield archive if ready else None


def receive_upload(stream, size, directory):
    """Stage a complete archive in private storage; destination writes happen later."""
    if type(size) is not int or not 0 < size <= MAX_ARCHIVE_BYTES:
        raise ValueError('小文件归档长度无效。')
    path = Path(directory) / 'files.zip'
    with path.open('xb') as output:
        remaining = size
        while remaining:
            chunk = stream.read(min(remaining, 256 * 1024))
            if not chunk:
                raise ValueError('小文件归档传输中断。')
            output.write(chunk)
            remaining -= len(chunk)
    try:
        archive_manifest(path)
    except zipfile.BadZipFile:
        raise ValueError('小文件归档无效。') from None
    return ':archive:' + str(path)
