"""HTTP over an authenticated OpenSSH stdio forward. No local listening socket."""
from contextlib import suppress
from http.client import HTTPException, HTTPResponse
import json
import os
import queue
import re
import subprocess
import threading
import time

import wevia_native_peer
import wevia_native_system
from wevia_native_peer import ConnectionLost
from wevia_platform import BACKGROUND

ROUTES = {'/api/node-info', '/api/directory', '/api/node-manage'}
ROUTE_HINT = re.compile(rb'iroh::_events::path::selected:.*?network_path=(Ip|Relay)\(')
MAX_REPLY = 8 * 1024 * 1024
WINDOWS_PIPE = 'node.management.windows-pipe.v2'
UNIX_RELAY = 'node.management.unix-relay.v1'



class BorrowedReader:
    """HTTPResponse owns its reader, while SSH owns the underlying pipe."""
    def __init__(self, pipe):
        self.pipe = pipe

    def makefile(self, *_args):
        return self

    def __getattr__(self, name):
        return getattr(self.pipe, name)

    def close(self):
        pass


class Channel:
    def __init__(self, windows=False):
        self.windows = windows
        self.serial = threading.Lock()
        self.lock = threading.Lock()
        self.closed = False
        self.child = None
        self.route = ''
        self.used_at = time.monotonic()

    def drain(self, child):
        with child.stderr:
            for line in child.stderr:
                path = ROUTE_HINT.search(line)
                if path:
                    with self.lock:
                        if self.child is child:
                            self.route = 'direct' if path[1] == b'Ip' else 'relay'

    def disconnect(self, permanent=False):
        with self.lock:
            self.closed |= permanent
            child, self.child = self.child, None
            if child is not None and child.poll() is None:
                with suppress(OSError):
                    child.kill()
        if child is not None:
            threading.Thread(target=self.dispose, args=(child,), daemon=True).start()

    @staticmethod
    def dispose(child):
        child.wait()
        child.stdin.close()
        child.stdout.close()

    def start(self, native, port, strict):
        with self.lock:
            if self.closed:
                raise ConnectionLost('配对连接已关闭。')
            child = self.child
            if child is not None and child.poll() is None:
                return child
            if child is not None:
                child.stdin.close()
                child.stdout.close()
            native = native() if callable(native) else native
            self.route = ''
            trust = ['-o', 'StrictHostKeyChecking=yes']
            if self.windows:
                if not strict or type(port) is not int or not 0 < port <= 65535:
                    raise ValueError('Windows 账户中继仅处理指定端口的管理请求。')
                # Same one-shot native helper as peer_control/owner-pipe-v2.cmd.
                relay = (r'cmd.exe /d /v:on /c start "Wevia management relay" /b /wait '
                         rf'"!USERPROFILE!\AppData\Local\ClaudeWorkbench\Wevia management-{port}.exe" __owner-pipe-relay {port}')
            else:
                relay = f'exec "$HOME/.local/share/claude-workbench/management/Wevia-management-{port}" __owner-relay {port}'
            self.child = child = subprocess.Popen(
                [*native[:-2], *trust, '-T', 'peer', relay],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                env={**os.environ, 'RUST_LOG': 'iroh=debug'}, **BACKGROUND)
            threading.Thread(target=self.drain, args=(child,), daemon=True).start()
            return child

    def request(self, native, port, path, data=None, *, timeout):
        if path not in ROUTES:
            raise ValueError('未知节点控制入口。')
        if data is not None and len(json.dumps(data,ensure_ascii=False).encode())>4*1024*1024:
            raise ValueError('管理请求正文超过 4 MiB')
        deadline = time.monotonic() + timeout
        if not self.serial.acquire(timeout=timeout):
            raise ConnectionLost('此节点的控制请求仍在处理中。')
        try:
            self.used_at = time.monotonic()
            # Only reads can be retried. A lost response does not prove a POST failed.
            attempts = 2 if data is None and self.child is not None else 1
            for attempt in range(attempts):
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                child = self.start(native, port, path == '/api/node-manage')
                outcome = queue.Queue(maxsize=1)
                threading.Thread(target=self.exchange, args=(child, port, path, data, outcome), daemon=True).start()
                try:
                    result = outcome.get(timeout=remaining)
                except queue.Empty:
                    self.disconnect()
                    break
                if isinstance(result, Exception):
                    self.disconnect()
                    if attempt + 1 == attempts:
                        raise ConnectionLost('与目标节点的控制连接已断开。') from result
                    continue
                code, value, close = result
                route = self.route
                if close or self.windows:
                    self.disconnect()
                return code, value, route
            raise ConnectionLost('等待目标节点响应超时。')
        finally:
            self.used_at = time.monotonic()
            self.serial.release()

    def exchange(self, child, port, path, data, outcome):
        try:
            headers = [f'{"GET" if data is None else "POST"} {path} HTTP/1.1',
                       f'Host: 127.0.0.1:{port}', 'Connection: close' if self.windows else 'Connection: keep-alive', 'X-Wevia-Control: 1']
            payload = b''
            if data is not None:
                payload = json.dumps(data, ensure_ascii=False).encode('utf-8')
                headers.extend(['Content-Type: application/json', 'X-Wevia-Management: 1',
                                f'Content-Length: {len(payload)}'])
            child.stdin.write(('\r\n'.join(headers) + '\r\n\r\n').encode() + payload)
            if self.windows:
                # Windows SSH exec requires EOF before it returns the reply.
                child.stdin.close()
            else:
                child.stdin.flush()
            with HTTPResponse(BorrowedReader(child.stdout)) as response:
                response.begin()
                if response.length is None or response.length > MAX_REPLY:
                    raise ValueError('节点控制响应长度无效。')
                raw = response.read()
                if response.length != 0:
                    raise ValueError('节点控制响应提前结束。')
                value = json.loads(raw) if raw else {}
                outcome.put((response.status, value, response.will_close))
        except (HTTPException, OSError, ValueError) as error:
            outcome.put(error)


class SourcePool:
    def __init__(self, windows=False):
        self.windows = windows
        self.channels = {}
        self.closed = False

    def channel(self, key):
        # Caller holds the pairing lock during lookup and removal.
        if self.closed:
            raise ConnectionLost('节点正在退出。')
        if key not in self.channels:
            self.channels[key] = Channel(self.windows)
        return self.channels[key]

    def reap(self):
        now = time.monotonic()
        for key, channel in list(self.channels.items()):
            if not channel.serial.locked() and now - channel.used_at > 65:
                self.channels.pop(key).disconnect(permanent=True)

    def forget(self, endpoint=None):
        for key in list(self.channels):
            if endpoint is None or key[0] == endpoint:
                self.channels.pop(key).disconnect(permanent=True)

    def close(self):
        self.closed = True
        self.forget()


def Pool():
    lib = wevia_native_system.library()
    return wevia_native_peer.Pool(lib) if lib is not None else SourcePool()
