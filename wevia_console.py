"""Private console bootstrap, instance TLS and the native account-local proxy."""
import base64
import ctypes
from functools import lru_cache
import hashlib
from http.client import HTTPConnection
import io
import json
import os
from pathlib import Path
import queue
import secrets
import socket
import ssl
import stat
import subprocess
import sys
import tempfile
import threading
from urllib.error import HTTPError

import wevia_loopback
import wevia_native_system
from wevia_platform import ARCH, WINDOWS, BACKGROUND


ROOT = Path(__file__).resolve().parent
MAX_DESCRIPTOR = 65536


def is_wsl():
    return bool(os.environ.get('WSL_DISTRO_NAME')) and not WINDOWS


@lru_cache(maxsize=1)
def library():
    lib = wevia_native_system.library()
    if lib is None:
        for folder in (ROOT/'terminal-prototype/target/release', ROOT/'output/terminal'/ARCH):
            path = folder/wevia_native_system.LIBRARY_NAME
            if path.is_file():
                lib = wevia_native_system.bind(path)
                break
    if lib is None:
        return None
    for name in ('wevia_console_certificate', 'wevia_console_runtime'):
        function = getattr(lib, name)
        function.argtypes = ()
        function.restype = ctypes.c_void_p
    lib.wevia_console_proxy_start.argtypes = (ctypes.c_char_p,)
    lib.wevia_console_proxy_start.restype = ctypes.c_void_p
    lib.wevia_console_proxy_url.argtypes = (ctypes.c_void_p,)
    lib.wevia_console_proxy_url.restype = ctypes.c_void_p
    lib.wevia_console_proxy_drop.argtypes = (ctypes.c_void_p,)
    lib.wevia_console_proxy_drop.restype = None
    lib.wevia_console_read_descriptor.argtypes = (ctypes.c_char_p,)
    lib.wevia_console_read_descriptor.restype = ctypes.c_void_p
    if WINDOWS:
        lib.wevia_console_publish_descriptor.argtypes = (ctypes.c_char_p, ctypes.c_char_p)
        lib.wevia_console_publish_descriptor.restype = ctypes.c_void_p
    return lib


def _native_json(lib, name, *args):
    value = wevia_native_system.read_json(lib, name, *args)
    if not isinstance(value, dict) or value.get('error'):
        if isinstance(value, dict) and value.get('kind') == 'not_found':
            raise FileNotFoundError(value['error'])
        raise RuntimeError(value.get('error', '原生控制台接口返回无效结果。') if isinstance(value, dict)
                           else '原生控制台接口返回无效结果。')
    return value


def native_program(*, windows=False):
    suffix = '.exe' if windows or WINDOWS else ''
    arch = 'windows-' + ARCH.rsplit('-', 1)[-1] if windows else ARCH
    candidates = [ROOT.parent/('Wevia.exe' if suffix else 'wevia'),
                  ROOT/'terminal-bin'/arch/('workbench'+suffix),
                  ROOT/'output/terminal'/arch/('workbench'+suffix),
                  ROOT/'terminal-prototype/target/release'/('wevia'+suffix)]
    for path in candidates:
        if path.is_file():
            return path
    raise RuntimeError('安装包缺少原生控制台组件，请完整构建或更新节点包。')


def _command_json(operation, *, windows=False):
    result = subprocess.run([str(native_program(windows=windows)), operation], stdin=subprocess.DEVNULL,
                            capture_output=True, timeout=15, **BACKGROUND)
    if result.returncode or len(result.stdout) > MAX_DESCRIPTOR:
        raise RuntimeError('原生控制台组件未能完成私有初始化。')
    value = json.loads(result.stdout)
    if not isinstance(value, dict) or value.get('error'):
        raise RuntimeError('原生控制台组件未返回有效初始化结果。')
    return value


def _private_directory(path):
    meta = path.lstat()
    if (not stat.S_ISDIR(meta.st_mode)
            or getattr(meta, 'st_file_attributes', 0) & getattr(stat, 'FILE_ATTRIBUTE_REPARSE_POINT', 0)
            or (not WINDOWS and (meta.st_uid != os.geteuid() or meta.st_mode & 0o077))):
        raise PermissionError('控制台运行目录不是当前账户的私有目录。')


def runtime(*, legacy_wsl=False):
    if legacy_wsl:
        # A Windows ACL does not isolate different Linux UIDs on a shared mount.
        # Reuse the legacy broker's Linux-private parent, never the project root.
        import local_rpc
        parent = local_rpc.address().parent
        parent.mkdir(mode=0o700, exist_ok=True)
        local_rpc.check_private_path(local_rpc.address(), socket_required=False)
        path = parent/'console-runtime'
        path.mkdir(mode=0o700, exist_ok=True)
        _private_directory(path)
        return path
    lib = library()
    value = _native_json(lib, 'wevia_console_runtime') if lib is not None else _command_json('__console-runtime')
    path = Path(value['path'])
    if not path.is_absolute():
        raise PermissionError('原生控制台返回了无效运行目录。')
    _private_directory(path)
    return path


def descriptor_path(state, *, legacy_wsl=False):
    normalized = str(Path(state).resolve())
    if WINDOWS:
        normalized = normalized.lower()
    return runtime(legacy_wsl=legacy_wsl)/(hashlib.sha256(normalized.encode('utf-8')).hexdigest()+'.json')


def _read_private(path):
    _private_directory(path.parent)
    flags = os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0)
    with os.fdopen(os.open(path, flags), 'rb') as source:
        meta = os.fstat(source.fileno())
        if not stat.S_ISREG(meta.st_mode) or (not WINDOWS and (meta.st_uid != os.geteuid() or meta.st_mode & 0o077)):
            raise PermissionError('控制台定位记录权限异常。')
        if path.is_symlink() or getattr(meta, 'st_file_attributes', 0) & getattr(stat, 'FILE_ATTRIBUTE_REPARSE_POINT', 0):
            raise PermissionError('控制台定位记录不是普通文件。')
        data = source.read(MAX_DESCRIPTOR+1)
    if len(data) > MAX_DESCRIPTOR:
        raise ValueError('控制台定位记录过大。')
    return json.loads(data)


def validate_descriptor(value, state=None):
    if (not isinstance(value, dict) or value.get('protocol') != 1 or type(value.get('port')) is not int
            or not 0 < value['port'] <= 65535):
        raise ValueError('控制台定位记录无效。')
    if 'owner_port' in value and (type(value['owner_port']) is not int or not 0 < value['owner_port'] <= 65535):
        raise ValueError('控制台会话端口无效。')
    for key in ('instance', 'credential'):
        text = value.get(key)
        if (not isinstance(text, str) or not 32 <= len(text) <= 256 or not text.isascii()
                or any(not (c.isalnum() or c in '-_') for c in text)):
            raise ValueError('控制台实例或凭据无效。')
    for key in ('ca_der', 'leaf_der'):
        text = value.get(key)
        if not isinstance(text, str) or not text or len(text) > 16384:
            raise ValueError('控制台证书无效。')
        base64.b64decode(text, validate=True)
    if not isinstance(value.get('state'), str) or not Path(value['state']).is_absolute():
        raise ValueError('控制台状态目录无效。')
    if state is not None and not os.path.samefile(state, value['state']):
        raise PermissionError('控制台状态目录不匹配。')
    actual = wevia_loopback.account_name()
    owner = value.get('owner')
    if not isinstance(owner, str) or (owner.casefold() != actual.casefold() if WINDOWS else owner != actual):
        raise PermissionError('控制台账户不匹配。')
    return value


def read_descriptor(state, *, legacy_wsl=False):
    if WINDOWS:
        # Reuse the native per-file SID/DACL validation, including files with an
        # explicitly broadened ACL inside an otherwise private parent folder.
        lib = library()
        if lib is None:
            raise RuntimeError('安装包缺少原生控制台权限验证组件。')
        value = _native_json(lib, 'wevia_console_read_descriptor', str(Path(state).resolve()).encode())
    else:
        value = _read_private(descriptor_path(state, legacy_wsl=legacy_wsl))
    return validate_descriptor(value, state)


class Identity:
    def __init__(self, state, *, legacy_wsl=False, **metadata):
        lib = library()
        certificate = _native_json(lib, 'wevia_console_certificate') if lib is not None else _command_json('__console-certificate', windows=legacy_wsl)
        self.path = descriptor_path(state, legacy_wsl=legacy_wsl)
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.minimum_version = ssl.TLSVersion.TLSv1_2
        self.context.set_alpn_protocols(['http/1.1'])
        with tempfile.TemporaryDirectory(prefix='tls-', dir=self.path.parent) as temporary:
            folder = Path(temporary)
            for name, key in (('certificate.pem', 'certificate_pem'), ('key.pem', 'private_key_pem')):
                descriptor = os.open(folder/name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                with os.fdopen(descriptor, 'w', encoding='ascii') as output:
                    output.write(certificate[key])
            self.context.load_cert_chain(folder/'certificate.pem', folder/'key.pem')
        self.value = {**metadata, 'protocol': 1, 'instance': secrets.token_hex(32),
                      'credential': secrets.token_hex(32), 'owner': wevia_loopback.account_name(),
                      'state': str(Path(state).resolve()), 'ca_der': certificate['ca_der'], 'leaf_der': certificate['leaf_der']}

    def publish(self, port):
        self.value['port'] = port
        validate_descriptor(self.value, self.value['state'])
        if WINDOWS:
            # Elevated tokens can default new files to the Administrators owner.
            # The native publisher creates an exact SID-private file before the
            # atomic replacement, matching the reader's owner and ACL checks.
            lib = library()
            if lib is None:
                raise RuntimeError('安装包缺少原生控制台权限验证组件。')
            result = _native_json(lib, 'wevia_console_publish_descriptor', str(self.path).encode('utf-8'),
                                  json.dumps(self.value, ensure_ascii=False).encode('utf-8'))
            if result.get('published') is not True:
                raise RuntimeError('原生控制台未确认私有定位记录发布。')
            return self.value
        temporary = self.path.with_name(self.path.name+'.'+secrets.token_hex(8)+'.tmp')
        try:
            descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(descriptor, 'w', encoding='utf-8') as output:
                json.dump(self.value, output, ensure_ascii=False)
            os.replace(temporary, self.path)
        finally:
            temporary.unlink(missing_ok=True)
        return self.value

    def close(self):
        try:
            if _read_private(self.path).get('instance') == self.value['instance']:
                self.path.unlink()
        except FileNotFoundError:
            pass


def request_json(descriptor, path, payload=None, csrf=None, timeout=15):
    validate_descriptor(descriptor)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_verify_locations(cadata=ssl.DER_cert_to_PEM_cert(base64.b64decode(descriptor['ca_der'], validate=True)))
    context.set_alpn_protocols(['http/1.1'])
    connection = HTTPConnection('127.0.0.1', descriptor['port'], timeout=timeout)
    try:
        wevia_loopback.connect_owned(connection)
        connection.sock = context.wrap_socket(connection.sock, server_hostname='localhost')
        if connection.sock.getpeercert(binary_form=True) != base64.b64decode(descriptor['leaf_der'], validate=True):
            raise PermissionError('控制台 TLS 实例证书不匹配。')
        headers = {'X-Wevia-Console': descriptor['credential']}
        data = None
        if payload is not None:
            data = json.dumps(payload, ensure_ascii=False).encode()
            headers.update({'Content-Type': 'application/json', 'X-Workspace-Token': csrf or '',
                            'Origin': f'https://127.0.0.1:{descriptor["port"]}'})
        connection.request('POST' if data is not None else 'GET', path, data, headers)
        response = connection.getresponse()
        body = response.read(MAX_DESCRIPTOR+1)
        if len(body) > MAX_DESCRIPTOR:
            raise ValueError('控制台初始化响应过大。')
        if not 200 <= response.status < 300:
            raise HTTPError(path, response.status, response.reason, response.headers, io.BytesIO(body))
        return json.loads(body) if body else None
    finally:
        connection.close()


def health(state, timeout=1, *, legacy_wsl=False):
    return request_json(read_descriptor(state, legacy_wsl=legacy_wsl), '/health', timeout=timeout)


class Proxy:
    def __init__(self, descriptor, transport=None, listen=0, *, windows=False):
        config = json.dumps({'descriptor': descriptor, 'transport': transport or {'kind':'local'}, 'listen':listen}).encode()
        self.lib = None if windows else library()
        self.handle = None
        self.child = None
        try:
            if self.lib is not None:
                self.handle = self.lib.wevia_console_proxy_start(config)
                if not self.handle:
                    raise RuntimeError('当前账户的控制台代理未能启动。')
                value = _native_json(self.lib, 'wevia_console_proxy_url', self.handle)
            else:
                self.child = subprocess.Popen([str(native_program(windows=windows)), '__console-proxy'],
                                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, **BACKGROUND)
                self.child.stdin.write(config+b'\n')
                self.child.stdin.flush()
                replies = queue.Queue(maxsize=1)
                child = self.child
                threading.Thread(target=lambda: replies.put(child.stdout.readline(MAX_DESCRIPTOR+1)), daemon=True).start()
                line = replies.get(timeout=20)
                if not line.endswith(b'\n') or len(line) > MAX_DESCRIPTOR:
                    raise RuntimeError('控制台代理未返回有效地址。')
                value = json.loads(line)
            self.url = value['url']
            if not isinstance(self.url, str) or not self.url.startswith('http://127.0.0.1:'):
                raise RuntimeError('控制台代理地址无效。')
        except BaseException:
            self.close()
            raise

    def close(self):
        if self.handle is not None:
            self.lib.wevia_console_proxy_drop(self.handle)
            self.handle = None
        if self.child is not None:
            child, self.child = self.child, None
            try:
                try:child.stdin.close()
                except OSError:pass
                child.wait(timeout=8)
            except subprocess.TimeoutExpired:
                try:child.kill()
                except ProcessLookupError:pass
                child.wait(timeout=5)
            finally:
                child.stdout.close()


def wsl_transport():
    return {'kind':'command', 'argv':['wsl.exe', '--distribution', os.environ['WSL_DISTRO_NAME'],
            '--user', wevia_loopback.account_name(), '--cd', str(ROOT), '--exec', '/usr/bin/python3', '-B',
            str(ROOT/'dashboard.py'), 'console-stdio']}


def stdio(state, *, legacy_wsl=False):
    """The Windows proxy owns HTTP/TLS; this helper only forwards one owned socket."""
    if legacy_wsl:
        import local_rpc
        descriptor = validate_descriptor(local_rpc.console_descriptor(), state)
    else:
        descriptor = read_descriptor(state)
    connection = HTTPConnection('127.0.0.1', descriptor['port'], timeout=10)
    try:
        wevia_loopback.connect_owned(connection)
        stream = connection.sock
        stream.settimeout(None)
    except BaseException:
        connection.close()
        raise
    errors = []
    def send():
        try:
            while True:
                data = sys.stdin.buffer.read1(65536)
                if not data:
                    break
                stream.sendall(data)
        except OSError as error:
            errors.append(error)
        finally:
            try:stream.shutdown(socket.SHUT_WR)
            except OSError:pass
    sender = threading.Thread(target=send, daemon=True)
    sender.start()
    try:
        while True:
            data = stream.recv(65536)
            if not data:
                break
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()
    finally:
        connection.close()
    if errors:
        raise errors[0]
