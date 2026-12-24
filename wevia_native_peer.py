"""Access to the in-process Rust OpenSSH control pool."""
import ctypes
import json
import math
import os

import wevia_native_system as native


class ConnectionLost(RuntimeError):
    pass


_COMMAND = ctypes.CFUNCTYPE(ctypes.c_void_p)
_ERRORS = {'closed': '配对连接已关闭。', 'busy': '此节点的控制请求仍在处理中。',
           'timeout': '等待目标节点响应超时。', 'disconnected': '与目标节点的控制连接已断开。'}


@native.bind_once
def _bind(lib):
    ptr = ctypes.c_void_p
    text = ctypes.c_char_p
    native.declare(lib.wevia_peer_pool_new, restype=ptr)
    native.declare(lib.wevia_peer_pool_drop, ptr, restype=None)
    native.declare(lib.wevia_peer_pool_close, ptr, restype=None)
    native.declare(lib.wevia_peer_pool_reap, ptr, restype=None)
    native.declare(lib.wevia_peer_pool_forget, ptr, text, restype=None)
    native.declare(lib.wevia_peer_pool_channel, ptr, text, restype=ptr)
    native.declare(lib.wevia_peer_channel_drop, ptr, restype=None)
    native.declare(lib.wevia_peer_request, ptr, _COMMAND, ctypes.c_uint16, text, text, ctypes.c_uint64, restype=ptr)


class Channel:
    def __init__(self, lib, handle):
        self.lib, self.handle = lib, handle

    def __del__(self):
        self.lib.wevia_peer_channel_drop(self.handle)

    def request(self, native_command, port, path, data=None, *, timeout):
        if not isinstance(path, str) or '\x00' in path:
            raise ValueError('未知节点控制入口。')
        if not 0 < port <= 65535 or timeout < 0 or not math.isfinite(timeout):
            raise ValueError('节点控制端口或超时无效。')
        command_buffer = None
        command_error = None

        @_COMMAND
        def command():
            nonlocal command_buffer, command_error
            try:
                argv = native_command() if callable(native_command) else native_command
                packed = json.dumps([os.fspath(arg) for arg in argv]).encode()
                command_buffer = ctypes.create_string_buffer(packed)
                return ctypes.addressof(command_buffer)
            except BaseException as error:
                command_error = error
                return None

        body = json.dumps(data, ensure_ascii=False).encode() if data is not None else None
        result = native.read_json(self.lib, 'wevia_peer_request', self.handle, command, port, path.encode(), body,
                                  math.ceil(timeout * 1000))
        if command_error is not None:
            raise command_error
        if 'reply' in result:
            return tuple(result['reply'])
        code = result['error']
        if code == 'route':
            raise ValueError('未知节点控制入口。')
        if code == 'start':
            raise OSError(result.get('errno') or 0, '启动 SSH 控制连接失败。')
        raise ConnectionLost(_ERRORS[code])


class Pool:
    def __init__(self, lib):
        self.lib = _bind(lib)
        self.handle = lib.wevia_peer_pool_new()

    def __del__(self):
        self.lib.wevia_peer_pool_drop(self.handle)

    def channel(self, key):
        handle = self.lib.wevia_peer_pool_channel(self.handle, json.dumps(key).encode())
        if not handle:
            raise ConnectionLost('节点正在退出。')
        return Channel(self.lib, handle)

    def forget(self, endpoint=None):
        self.lib.wevia_peer_pool_forget(self.handle, endpoint.encode() if endpoint is not None else None)

    def reap(self):
        self.lib.wevia_peer_pool_reap(self.handle)

    def close(self):
        self.lib.wevia_peer_pool_close(self.handle)
