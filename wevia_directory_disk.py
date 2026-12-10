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
from wevia_update import fcntl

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


def _windows_owned(file, *, claim=False):
    import ctypes as ct
    from ctypes import wintypes as wt
    import msvcrt
    kernel=ct.WinDLL('kernel32',use_last_error=True)
    security=ct.WinDLL('advapi32',use_last_error=True)
    kernel.GetCurrentProcess.restype=wt.HANDLE
    kernel.CloseHandle.argtypes=(wt.HANDLE,)
    kernel.LocalFree.argtypes=(ct.c_void_p,)
    security.OpenProcessToken.argtypes=(wt.HANDLE,wt.DWORD,ct.POINTER(wt.HANDLE))
    security.GetTokenInformation.argtypes=(wt.HANDLE,ct.c_int,ct.c_void_p,wt.DWORD,ct.POINTER(wt.DWORD))
    security.GetSecurityInfo.argtypes=(wt.HANDLE,wt.DWORD,wt.DWORD,
        ct.POINTER(ct.c_void_p),ct.c_void_p,ct.c_void_p,ct.c_void_p,ct.POINTER(ct.c_void_p))
    security.GetSecurityInfo.restype=wt.DWORD
    security.SetSecurityInfo.argtypes=(wt.HANDLE,wt.DWORD,wt.DWORD,ct.c_void_p,ct.c_void_p,ct.c_void_p,ct.c_void_p)
    security.SetSecurityInfo.restype=wt.DWORD
    security.EqualSid.argtypes=(ct.c_void_p,ct.c_void_p)
    owner,descriptor=ct.c_void_p(),ct.c_void_p()
    if security.GetSecurityInfo(msvcrt.get_osfhandle(file.fileno()),1,1,ct.byref(owner),None,None,None,ct.byref(descriptor)):
        return False
    token=wt.HANDLE()
    try:
        if not security.OpenProcessToken(kernel.GetCurrentProcess(),8,ct.byref(token)):
            return False
        size=wt.DWORD()
        security.GetTokenInformation(token,1,None,0,ct.byref(size))
        if not size.value:
            return False
        data=ct.create_string_buffer(size.value)
        if not security.GetTokenInformation(token,1,data,size,ct.byref(size)):
            return False
        sid=ct.cast(data,ct.POINTER(ct.c_void_p)).contents.value
        if claim:
            result=security.SetSecurityInfo(msvcrt.get_osfhandle(file.fileno()),1,1,sid,None,None,None)
            if result:
                raise ct.WinError(result)
            return True
        return bool(security.EqualSid(owner,sid))
    finally:
        if token:
            kernel.CloseHandle(token)
        kernel.LocalFree(descriptor)


def _create_owner(path):
    if os.name != 'nt':
        return path.open('x+b')
    import ctypes as ct
    from ctypes import wintypes as wt
    import msvcrt
    kernel=ct.WinDLL('kernel32',use_last_error=True)
    kernel.CreateFileW.argtypes=(wt.LPCWSTR,wt.DWORD,wt.DWORD,ct.c_void_p,wt.DWORD,wt.DWORD,wt.HANDLE)
    kernel.CreateFileW.restype=wt.HANDLE
    kernel.CloseHandle.argtypes=(wt.HANDLE,)
    # WRITE_OWNER lets the creator set the marker to its exact TokenUser SID;
    # elevated Windows tokens can default ordinary files to Administrators.
    handle=kernel.CreateFileW(str(path),0xC0080000,7,None,1,0x80,None)
    if handle==wt.HANDLE(-1).value:
        raise ct.WinError(ct.get_last_error())
    try:
        fd=msvcrt.open_osfhandle(handle,os.O_RDWR|os.O_BINARY)
    except BaseException:
        kernel.CloseHandle(handle)
        raise
    file=os.fdopen(fd,'r+b')
    try:
        if not _windows_owned(file,claim=True):
            raise OSError('无法设置目录快照的账户所有者')
        return file
    except BaseException:
        file.close()
        raise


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
            count, invalid = self.db.execute('''SELECT count(*),COALESCE(SUM(NOT modified_valid),0)
                FROM entries WHERE instr(folded,?)>0''', (query,)).fetchone()
            if sort == 'modified' and invalid:
                raise ValueError('Rclone 返回了无效的目录排序字段。')
            view = DiskView(self, query, sort, descending, count)
            try:
                view.build()
            except (sqlite3.Error, OSError):
                # Cache a bounded streaming view over the same immutable base.
                # No repeated Rclone/SSH enumeration or failed build per page.
                pass
            return view


class DiskView:
    def __init__(self, index, query, sort, descending, count):
        self.index, self.query, self.sort, self.descending, self.count = index, query, sort, descending, count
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
            db = sqlite3.connect(name, check_same_thread=False)
            _configure(db, grant)
            direction = 'DESC' if self.descending else 'ASC'
            order = f'rank ASC,value {direction},folded {direction},name {direction},object_id {direction},seq ASC'
            kind = 'INTEGER' if self.sort == 'size' else 'TEXT'
            db.execute(f'''CREATE TABLE sort_keys(rank INTEGER NOT NULL,value {kind} NOT NULL,folded TEXT NOT NULL,
                name TEXT NOT NULL,object_id TEXT NOT NULL,seq INTEGER NOT NULL,PRIMARY KEY({order})) WITHOUT ROWID''')
            db.execute('CREATE TABLE positions(pos INTEGER PRIMARY KEY,seq INTEGER NOT NULL)')
            value = {'name': 'folded', 'type': 'extension', 'size': 'size', 'modified': 'modified_key'}[self.sort]
            with db:
                rows = self.index.db.execute(f'SELECT NOT directory,{value},folded,name,object_id,seq FROM entries WHERE instr(folded,?)>0', (self.query,))
                db.executemany('INSERT INTO sort_keys VALUES(?,?,?,?,?,?)', rows)
                db.execute(f'INSERT INTO positions(seq) SELECT seq FROM sort_keys ORDER BY {order}')
                db.execute('DROP TABLE sort_keys')
            db.execute('PRAGMA incremental_vacuum').fetchall()
            db.execute('PRAGMA cache_size=-512')
            db.execute('PRAGMA query_only=ON')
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

    def _row(self, position):
        seq = self.db.execute('SELECT seq FROM positions WHERE pos=?', (position + 1,)).fetchone()[0]
        return self.index.db.execute(f'SELECT {_FIELDS},modified_key FROM entries WHERE seq=?', (seq,)).fetchone()

    def page(self, boundary, consumed, limit):
        with self.index.lock:
            if self.db is None:
                return self._stream(boundary, consumed, limit)
            def bound(upper):
                low, high = 0, self.count
                while low < high:
                    middle = low + (high - low) // 2
                    comparison = self._compare(self._row(middle), boundary)
                    if comparison < 0 or (upper and comparison == 0):
                        low = middle + 1
                    else:
                        high = middle
                return low
            start = 0
            if boundary is not None:
                end = bound(True)
                start = end if not consumed else min(bound(False) + consumed, end)
            return [_entry(self._row(n)) for n in range(start, min(self.count, start + limit))]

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
