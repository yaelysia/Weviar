"""Reuse isolated Rclone workers for storage reads and copy preflight."""
import base64
from collections import OrderedDict
from http.client import HTTPConnection, HTTPException
import json
import os
import re
import secrets
import subprocess
import threading
import time

from wevia_platform import BACKGROUND

MAX_READERS = 6
IDLE_SECONDS = 120
MAX_REPLY = 8 * 1024 * 1024
PORT_LINE = re.compile(rb'Serving remote control on http://127\.0\.0\.1:(\d+)/')


class Unavailable(Exception):
    """The optional fast path could not establish or retain its worker."""


class Fallback(Exception):
    """The listing needs the original streaming CLI path."""


def listing_path(argument, windows):
    alias, _, path = argument.partition(':')
    if path.startswith('//') or path == '..' or path.startswith('../'):
        return None
    if windows:
        # Keep a Windows drive as the backend root. In particular, do not
        # turn /C:/ into the drive-relative path /C: in operations/list.
        match = re.match(r'^/[A-Za-z]:/', path)
        if match:
            return alias + ':' + match[0], path[match.end():]
    if path.startswith('/'):
        return alias + ':/', path[1:]
    return alias + ':', path


class Reader:
    def __init__(self, program, env):
        password = secrets.token_urlsafe(32)
        self.auth = 'Basic ' + base64.b64encode(('wevia:' + password).encode()).decode()
        self.port = None
        self.ready = threading.Event()
        self.users = 0
        self.used = time.monotonic()
        self.large_listings = OrderedDict()
        self.list_lock = threading.Lock()
        self.process = subprocess.Popen(
            [program, 'rcd', '--rc-addr=127.0.0.1:0', '--rc-user=wevia',
             '--rc-no-auth=false', '--ask-password=false', '--contimeout=15s',
             '--timeout=60s', '--sftp-idle-timeout=3m',
             '--fs-cache-expire-duration=3m', '--log-level=NOTICE', '--use-json-log'],
            env={**env, 'RCLONE_RC_PASS': password}, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, **BACKGROUND)
        threading.Thread(target=self._read_startup, daemon=True, name='rclone-browse-log').start()

    def _read_startup(self):
        # Port 0 lets Rclone bind atomically; no check-then-bind race.
        # Drain stderr for the lifetime of the worker without accumulating logs.
        try:
            with self.process.stderr as stream:
                for line in stream:
                    if self.port is None and (match := PORT_LINE.search(line)):
                        self.port = int(match[1])
                        self.ready.set()
        finally:
            self.ready.set()

    def request(self, operation, params):
        if operation == 'list':
            key = params['fs'], params['remote']
            with self.list_lock:
                if self.large_listings.get(key, 0) > time.monotonic():
                    raise Fallback('directory exceeds the RC reply budget')
        if not self.ready.wait(5) or not self.port or self.process.poll() is not None:
            raise Unavailable('Rclone RC startup failed')
        conn = HTTPConnection('127.0.0.1', self.port, timeout=50)
        try:
            conn.request('POST', '/operations/' + operation, json.dumps(params).encode(),
                         {'Content-Type': 'application/json', 'Authorization': self.auth})
            response = conn.getresponse()
            if response.status != 200:
                # The CLI retains its existing path and error semantics if
                # this backend cannot enumerate through a fixed root.
                raise Fallback('Rclone RC list failed')
            raw = response.read(MAX_REPLY + 1)
            if len(raw) > MAX_REPLY:
                if operation == 'list':
                    with self.list_lock:
                        self.large_listings[key] = time.monotonic() + 90
                        self.large_listings.move_to_end(key)
                        if len(self.large_listings) > 64:
                            self.large_listings.popitem(last=False)
                raise Fallback('directory exceeds the RC reply budget')
        except TimeoutError as error:
            raise ValueError('读取存储超时，请检查设备连接后重试。') from error
        except (OSError, HTTPException) as error:
            raise Unavailable('Rclone RC disconnected') from error
        finally:
            conn.close()
        try:
            value = json.loads(raw)
            if not isinstance(value, dict):
                raise ValueError('invalid RC response')
            return value
        except ValueError as error:
            raise Fallback('invalid Rclone RC response') from error

    def listing(self, fs, remote):
        value = self.request('list', {'fs': fs, 'remote': remote, 'opt': {'noMimeType': True, 'recurse': False}})
        try:
            rows = value['list']
            if not isinstance(rows, list) or not all(
                    isinstance(row, dict) and isinstance(row.get('Name'), str)
                    and type(row.get('IsDir')) is bool and type(row.get('Size')) is int
                    for row in rows):
                raise ValueError('invalid listing')
            # Preserve the CLI's original-name order, which the duplicate
            # detection and cursor implementation rely on.
            rows.sort(key=lambda row: row['Name'])
        except (KeyError, TypeError, ValueError) as error:
            raise Fallback('invalid RC listing') from error
        return rows

    def close(self):
        if self.process.poll() is None:
            try:
                self.process.terminate()
                self.process.wait(timeout=1)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
            except ProcessLookupError:
                pass


class Pool:
    def __init__(self):
        self.lock = threading.Lock()
        self.workers = OrderedDict()
        self.failed = {}
        self.closed = False

    def reap(self):
        now = time.monotonic()
        with self.lock:
            retired = []
            for source, (_, reader) in list(self.workers.items()):
                if reader.process.poll() is not None or (
                        not reader.users and now - reader.used >= IDLE_SECONDS):
                    retired.append(self.workers.pop(source)[1])
            self.failed = {source: value for source, value in self.failed.items() if value[1] > now}
        for reader in retired:
            reader.close()

    def forget(self, source):
        with self.lock:
            old = self.workers.pop(source, None)
            self.failed.pop(source, None)
        if old:
            old[1].close()

    def close(self):
        with self.lock:
            self.closed = True
            readers = [value[1] for value in self.workers.values()]
            self.workers.clear()
            self.failed.clear()
        for reader in readers:
            reader.close()

    def read(self, source, identity, program, env, argument, windows, output):
        target = listing_path(argument, windows)
        if not target:
            return False
        rows = self.call(source, identity, program, env, lambda reader: reader.listing(*target))
        if rows is None:
            return False
        # Feed the existing bounded snapshot / streaming implementation.
        output.write('[\n')
        for index, row in enumerate(rows):
            output.write(('' if index == 0 else ',\n') + json.dumps(row, ensure_ascii=False))
        output.write('\n]')
        return True

    def query(self, source, identity, program, env, operation, params):
        if operation not in ('about', 'fsinfo', 'stat'):
            raise ValueError('Unknown storage read operation')
        return self.call(source, identity, program, env, lambda reader: reader.request(operation, params))

    def call(self, source, identity, program, env, callback):
        self.reap()
        retired = None
        reader = None
        try:
            with self.lock:
                if self.closed:
                    return None
                previous = self.workers.get(source)
                if previous and previous[0] != identity:
                    retired = self.workers.pop(source)[1]
                    previous = None
                if self.failed.get(source, (None, 0))[0] == identity:
                    return None
                if previous:
                    reader = previous[1]
                else:
                    if len(self.workers) >= MAX_READERS:
                        victim = next((key for key, (_, worker) in self.workers.items()
                                       if not worker.users), None)
                        if victim is None:
                            return None
                        retired = self.workers.pop(victim)[1]
                    try:
                        reader = Reader(program, env)
                    except OSError:
                        self.failed[source] = (identity, time.monotonic() + 30)
                        return None
                    self.workers[source] = identity, reader
                self.workers.move_to_end(source)
                reader.users += 1
        finally:
            if retired:
                retired.close()
        try:
            return callback(reader)
        except Fallback:
            return None
        except (Unavailable, ValueError) as error:
            with self.lock:
                current = self.workers.get(source)
                removed = current is not None and current[1] is reader
                if removed:
                    self.workers.pop(source)
                    self.failed[source] = (identity, time.monotonic() + 30)
            if removed:
                reader.close()
            if isinstance(error, ValueError):
                raise
            return None
        finally:
            with self.lock:
                reader.users -= 1
                reader.used = time.monotonic()
