"""Bounded disposable SQLite directory indexes for the Python compatibility node."""
from functools import cmp_to_key
import os
from pathlib import Path
import sqlite3
import stat
import shutil
import tempfile
import threading
import weakref
from wevia_platform import fcntl

MEMORY = 8 * 1024 * 1024
SNAPSHOT_BYTES = 128 * 1024 * 1024
GLOBAL_BYTES = 256 * 1024 * 1024
_lock = threading.Lock()
_reserved = 0
_reaped = set()
_FIELDS = 'name,folded,directory,extension,size,modified,object_id,ambiguous'
_NAMES = _FIELDS.split(',')


def _configure(db, budget, cache=2048):
    if budget < 8 * 4096:
        raise OSError('目录快照磁盘预算不足')
    db.executescript(f'''PRAGMA page_size=4096; PRAGMA auto_vacuum=INCREMENTAL;
        PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA mmap_size=0;
        PRAGMA cache_size=-{cache}; PRAGMA max_page_count={budget // 4096};''')


def _drop_base(db, owner, directory):
    global _reserved
    db.close()
    owner.close()
    directory.cleanup()
    with _lock:
        _reserved -= SNAPSHOT_BYTES


def _drop_view(db, path):
    db.close()
    try:
        path.unlink()
    except FileNotFoundError:
        pass
    except OSError:
        # The base still owns this directory; a failed removal remains counted
        # by the next candidate's file-size grant and is retried on base cleanup.
        pass


def _entry(row):
    result = dict(zip(_NAMES, row[:8]))
    result['directory'] = bool(result['directory'])
    result['ambiguous'] = bool(result['ambiguous'])
    return result


def _windows_token_user(kernel, security):
    import ctypes as ct
    from ctypes import wintypes as wt
    kernel.GetCurrentProcess.restype = wt.HANDLE
    kernel.CloseHandle.argtypes = (wt.HANDLE,)
    kernel.LocalFree.argtypes = (ct.c_void_p,)
    security.OpenProcessToken.argtypes = (wt.HANDLE, wt.DWORD, ct.POINTER(wt.HANDLE))
    security.GetTokenInformation.argtypes = (wt.HANDLE, ct.c_int, ct.c_void_p, wt.DWORD, ct.POINTER(wt.DWORD))
    token = wt.HANDLE()
    if not security.OpenProcessToken(kernel.GetCurrentProcess(), 8, ct.byref(token)):
        raise ct.WinError(ct.get_last_error())
    try:
        size = wt.DWORD()
        security.GetTokenInformation(token, 1, None, 0, ct.byref(size))
        if not size.value:
            raise ct.WinError(ct.get_last_error())
        data = ct.create_string_buffer(size.value)
        if not security.GetTokenInformation(token, 1, data, size, ct.byref(size)):
            raise ct.WinError(ct.get_last_error())
        return data  # TOKEN_USER starts with a SID pointer into this buffer.
    finally:
        kernel.CloseHandle(token)


def _windows_owned(file):
    import ctypes as ct
    from ctypes import wintypes as wt
    import msvcrt
    kernel = ct.WinDLL('kernel32', use_last_error=True)
    security = ct.WinDLL('advapi32', use_last_error=True)
    user = _windows_token_user(kernel, security)
    security.GetSecurityInfo.argtypes = (wt.HANDLE, wt.DWORD, wt.DWORD, ct.POINTER(ct.c_void_p),
                                         ct.c_void_p, ct.c_void_p, ct.c_void_p, ct.POINTER(ct.c_void_p))
    security.GetSecurityInfo.restype = wt.DWORD
    security.EqualSid.argtypes = (ct.c_void_p, ct.c_void_p)
    owner, descriptor = ct.c_void_p(), ct.c_void_p()
    if security.GetSecurityInfo(msvcrt.get_osfhandle(file.fileno()), 1, 1, ct.byref(owner),
                                None, None, None, ct.byref(descriptor)):
        return False
    try:
        return bool(owner and security.EqualSid(owner, ct.c_void_p.from_buffer(user)))
    finally:
        kernel.LocalFree(descriptor)


def _create_owner(path):
    if os.name != 'nt':
        return path.open('x+b')
    import ctypes as ct
    from ctypes import wintypes as wt
    import msvcrt

    class SecurityAttributes(ct.Structure):
        _fields_ = [('length', wt.DWORD), ('descriptor', ct.c_void_p), ('inherit', wt.BOOL)]

    kernel = ct.WinDLL('kernel32', use_last_error=True)
    security = ct.WinDLL('advapi32', use_last_error=True)
    user = _windows_token_user(kernel, security)
    security.ConvertSidToStringSidW.argtypes = (ct.c_void_p, ct.POINTER(wt.LPWSTR))
    security.ConvertStringSecurityDescriptorToSecurityDescriptorW.argtypes = (
        wt.LPCWSTR, wt.DWORD, ct.POINTER(ct.c_void_p), ct.POINTER(wt.DWORD))
    kernel.CreateFileW.argtypes = (wt.LPCWSTR, wt.DWORD, wt.DWORD, ct.POINTER(SecurityAttributes),
                                   wt.DWORD, wt.DWORD, wt.HANDLE)
    kernel.CreateFileW.restype = wt.HANDLE
    # Match the native marker. Changing just the owner after creation can
    # leave the account unable to reopen a file with an inherited DACL.
    sid = wt.LPWSTR()
    if not security.ConvertSidToStringSidW(ct.c_void_p.from_buffer(user), ct.byref(sid)):
        raise ct.WinError(ct.get_last_error())
    try:
        sddl = f'O:{sid.value}D:P(A;;FA;;;{sid.value})'
    finally:
        kernel.LocalFree(sid)
    descriptor = ct.c_void_p()
    if not security.ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, 1, ct.byref(descriptor), None):
        raise ct.WinError(ct.get_last_error())
    try:
        attrs = SecurityAttributes(ct.sizeof(SecurityAttributes), descriptor, False)
        handle = kernel.CreateFileW(str(path), 0xC0000000, 7, ct.byref(attrs), 1, 0x80, None)
        if handle == wt.HANDLE(-1).value:
            raise ct.WinError(ct.get_last_error())
    finally:
        kernel.LocalFree(descriptor)
    try:
        fd = msvcrt.open_osfhandle(handle, os.O_RDWR | os.O_BINARY)
    except BaseException:
        kernel.CloseHandle(handle)
        raise
    return os.fdopen(fd, 'r+b')


def _reap_stale(root):
    for folder in root.glob('wevia-directory-*'):
        try:
            metadata = folder.lstat()
            if not stat.S_ISDIR(metadata.st_mode):
                continue
            if os.name != 'nt' and (metadata.st_uid != os.geteuid() or metadata.st_mode & 0o077):
                continue
            # TemporaryDirectory is private to this account. On Windows its
            # directory inherits the account TEMP ACL; verify the lock owner too.
            with (folder/'owner.lock').open('r+b') as owner:
                if os.name == 'nt' and not _windows_owned(owner):
                    continue
                try:
                    fcntl.flock(owner,fcntl.LOCK_EX|fcntl.LOCK_NB)
                except BlockingIOError:
                    continue
            shutil.rmtree(folder)
        except (OSError, ValueError):
            continue


class DiskIndex:
    @classmethod
    def read(cls, entries, modification_key):
        global _reserved
        with _lock:
            root=Path(tempfile.gettempdir())
            if root not in _reaped:
                _reap_stale(root)
                _reaped.add(root)
            if _reserved + SNAPSHOT_BYTES > GLOBAL_BYTES:
                return None
            _reserved += SNAPSHOT_BYTES
        directory = None
        db = owner = None
        try:
            directory = tempfile.TemporaryDirectory(prefix='wevia-directory-')
            owner = _create_owner(Path(directory.name)/'owner.lock')
            fcntl.flock(owner,fcntl.LOCK_EX)
            db = sqlite3.connect(str(Path(directory.name) / 'entries.sqlite'), check_same_thread=False)
            _configure(db, SNAPSHOT_BYTES)
            db.execute('''CREATE TABLE entries(seq INTEGER PRIMARY KEY,name TEXT NOT NULL,folded TEXT NOT NULL,
                directory INTEGER NOT NULL,extension TEXT NOT NULL,size INTEGER NOT NULL,modified TEXT,
                object_id TEXT NOT NULL,ambiguous INTEGER NOT NULL,modified_key TEXT NOT NULL,modified_valid INTEGER NOT NULL)''')
            count = 0
            with db:
                for row in entries:
                    try:
                        modified, valid = modification_key(row.modified), True
                    except (ValueError, OverflowError):
                        modified, valid = '', False
                    db.execute('INSERT INTO entries VALUES(?,?,?,?,?,?,?,?,?,?,?)', (count, *row, modified, valid))
                    count += 1
            db.execute('PRAGMA query_only=ON')
            db.execute('BEGIN')  # One read transaction for the immutable snapshot.
            self = cls()
            self.db, self.directory, self.count = db, directory, count
            self.lock = threading.RLock()
            weakref.finalize(self, _drop_base, db, owner, directory)
            return self
        except BaseException:
            if db:
                db.close()
            if owner:
                owner.close()
            if directory:
                directory.cleanup()
            with _lock:
                _reserved -= SNAPSHOT_BYTES
            raise

    def __len__(self):
        return self.count

    def view(self, query, sort, descending):
        with self.lock:
            if sort == 'modified' and self.db.execute('''SELECT 1 FROM entries
                    WHERE NOT modified_valid AND instr(folded,?)>0 LIMIT 1''', (query,)).fetchone():
                raise ValueError('Rclone 返回了无效的目录排序字段。')
            view = DiskView(self, query, sort, descending)
            try:
                view.build()
            except (sqlite3.Error, OSError):
                # Cache a bounded streaming view over the same immutable base.
                # No repeated Rclone/SSH enumeration or failed build per page.
                view.count = self.db.execute('SELECT count(*) FROM entries WHERE instr(folded,?)>0',
                                             (query,)).fetchone()[0] if query else self.count
            return view


class DiskView:
    def __init__(self, index, query, sort, descending):
        self.index, self.query, self.sort, self.descending = index, query, sort, descending
        self.count = 0
        self.db = None

    def __len__(self):
        return self.count

    def build(self):
        folder = Path(self.index.directory.name)
        grant = SNAPSHOT_BYTES - sum(path.stat().st_size for path in folder.iterdir())
        fd, name = tempfile.mkstemp(prefix='view-', suffix='.sqlite', dir=folder)
        os.close(fd)
        path, db = Path(name), None
        try:
            db = sqlite3.connect(name, check_same_thread=False, uri=True)
            _configure(db, grant)
            # Keep sorting and paging inside SQLite. The base is sealed and
            # owned by this index. Each view uses a bounded read-only cache.
            source = (folder / 'entries.sqlite').absolute().as_uri() + '?mode=ro'
            db.execute('ATTACH DATABASE ? AS snapshot', (source,))
            db.execute('PRAGMA snapshot.cache_size=-512')
            db.execute('PRAGMA snapshot.mmap_size=0')
            direction = 'DESC' if self.descending else 'ASC'
            order = f'rank ASC,value {direction},folded {direction},name {direction},object_id {direction},seq ASC'
            kind = 'INTEGER' if self.sort == 'size' else 'TEXT'
            db.execute(f'''CREATE TABLE sort_keys(rank INTEGER NOT NULL,value {kind} NOT NULL,folded TEXT NOT NULL,
                name TEXT NOT NULL,object_id TEXT NOT NULL,seq INTEGER NOT NULL,PRIMARY KEY({order})) WITHOUT ROWID''')
            db.execute('CREATE TABLE positions(pos INTEGER PRIMARY KEY,seq INTEGER NOT NULL)')
            value = {'name': "''", 'type': 'extension', 'size': 'size', 'modified': 'modified_key'}[self.sort]
            with db:
                db.execute(f'''INSERT INTO sort_keys SELECT NOT directory,{value},folded,name,object_id,seq
                               FROM snapshot.entries WHERE instr(folded,?)>0''', (self.query,))
                self.count = db.execute(f'INSERT INTO positions(seq) SELECT seq FROM sort_keys ORDER BY {order}').rowcount
                db.execute('DROP TABLE sort_keys')
            db.execute('PRAGMA incremental_vacuum').fetchall()
            db.execute('PRAGMA cache_size=-512')
            db.execute('PRAGMA query_only=ON')
            db.execute('BEGIN')
            self.db = db
            weakref.finalize(self, _drop_view, db, path)
        except BaseException:
            if db:
                db.close()
            path.unlink(missing_ok=True)
            raise

    def _value(self, row):
        return row[4] if self.sort == 'size' else row[3] if self.sort == 'type' else row[8] if self.sort == 'modified' else row[1]

    def _compare(self, row, boundary):
        rank = int(not row[2])
        other_rank = int(not boundary['directory'])
        if rank != other_rank:
            return (rank > other_rank) - (rank < other_rank)
        left = (self._value(row), row[1], row[0])
        right = (boundary['value'], boundary['folded'], boundary['name'])
        if boundary.get('id') is not None:
            left, right = (*left, row[6]), (*right, boundary['id'])
        value = (left > right) - (left < right)
        return -value if self.descending else value

    def _rows(self, start, end):
        return self.db.execute(f'''SELECT {_FIELDS},modified_key FROM positions JOIN snapshot.entries USING(seq)
                                   WHERE pos BETWEEN ? AND ? ORDER BY pos''', (start + 1, end))

    def page(self, boundary, consumed, limit):
        with self.index.lock:
            if self.db is None:
                return self._stream(boundary, consumed, limit)
            def bound(upper):
                low, high = 0, self.count
                while low < high:
                    middle = low + (high - low) // 2
                    comparison = self._compare(self._rows(middle, middle + 1).fetchone(), boundary)
                    if comparison < 0 or (upper and comparison == 0):
                        low = middle + 1
                    else:
                        high = middle
                return low
            start = 0
            if boundary is not None:
                end = bound(True)
                start = end if not consumed else min(bound(False) + consumed, end)
            return [_entry(row) for row in self._rows(start, min(self.count, start + limit))]

    def _stream(self, boundary, consumed, limit):
        def compare(a, b):
            row, other = a[1], b[1]
            result = self._compare(row, dict(directory=bool(other[2]), value=self._value(other),
                                             folded=other[1], name=other[0], id=other[6]))
            return result or ((a[0] > b[0]) - (a[0] < b[0]))
        key = cmp_to_key(compare)
        candidates, equal = [], 0
        for seq, row in enumerate(self.index.db.execute(f'SELECT {_FIELDS},modified_key FROM entries ORDER BY seq')):
            if self.query not in row[1]:
                continue
            if boundary is not None:
                comparison = self._compare(row, boundary)
                if comparison < 0:
                    continue
                if comparison == 0:
                    equal += 1
                    if not consumed or equal <= consumed:
                        continue
            if limit:
                candidates.append((seq, row))
                if len(candidates) >= 2 * limit:
                    candidates.sort(key=key)
                    del candidates[limit:]
        candidates.sort(key=key)
        return [_entry(row) for _, row in candidates[:limit]]
