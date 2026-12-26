"""HTTP framing and listener lifetime for Weviar's Python loopback services."""
from functools import lru_cache
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from socketserver import TCPServer
import sys
import threading


json_text = json.JSONEncoder(ensure_ascii=False).encode


# Only the fixed public rejections sent before a body is read.
@lru_cache(maxsize=16)
def rejection(reason):
    return json_text({'error': reason}).encode()


class LoopbackServer(ThreadingHTTPServer):
    def server_bind(self):
        # The listener has a numeric loopback address. Never wait for reverse DNS.
        TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


class BoundedServer(LoopbackServer):
    """Reserve a worker before starting the thread, including for a TLS handshake."""
    busy_reply = None

    def __init__(self, *args, **kwargs):
        self.slots = threading.BoundedSemaphore(32)
        super().__init__(*args, **kwargs)

    def process_request(self, request, client_address):
        if not self.slots.acquire(blocking=False):
            try:
                if self.busy_reply:
                    request.sendall(self.busy_reply)
            except OSError:
                pass
            finally:
                self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self.slots.release()
            raise

    def process_request_thread(self, request, client_address):
        try:
            self.serve_client(request, client_address)
        finally:
            self.slots.release()

    def serve_client(self, request, client_address):
        super().process_request_thread(request, client_address)


class JsonHandler(BaseHTTPRequestHandler):
    """Services keep their own authentication, routes, response headers and size limits."""

    def begin_get(self):
        lengths = self.headers.get_all('Content-Length', [])
        if self.headers.get('Transfer-Encoding') is not None or (lengths and lengths != ['0']):
            self.close_connection = True
            self.send_value(400, {'error': 'GET 请求不能携带正文'})
            return False
        return True

    def reject_post(self, code, reason):
        # Respond before reading an unauthenticated body. Drain a small pending
        # write so a TCP reset cannot truncate the JSON response on close.
        self.close_connection = True
        self.send_value(code, rejection(reason))
        self.wfile.flush()
        try:
            size = int(self.headers.get('Content-Length', 0))
            if size > 0:
                self.connection.settimeout(1)
                self.rfile.read1(min(size, 65536))
        except (OSError, ValueError):
            pass

    def body_length(self, allow_empty=False, limit=sys.maxsize, invalid='请求长度无效'):
        # Exactly one decimal length, no transfer coding. Inspect the fields together.
        length = None
        for name, value in self.headers.raw_items():
            key = name.lower()
            if key == 'transfer-encoding':
                break
            if key != 'content-length':
                continue
            if length is not None or not value.isascii() or not value.isdecimal():
                break
            try:
                length = int(value)
            except ValueError:
                break
        else:
            if length is not None and (allow_empty or length) and length <= limit:
                return length
        self.close_connection = True
        raise ValueError(invalid)

    def read_json(self, limit=sys.maxsize, invalid='请求长度无效'):
        length = self.body_length(False, limit, invalid)
        data = self.rfile.read(length)
        if len(data) != length:
            self.close_connection = True
            raise ValueError('请求正文尚未完整接收')
        return json.loads(data)
