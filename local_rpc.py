"""Private local IPC: background workers reuse the service's live SSH channel."""
import hashlib
import json
import os
from pathlib import Path
import socket
import socketserver
import stat
import subprocess
import tempfile
import threading

SERVER = None
SERVER_STATE = None
CONSOLE_DESCRIPTOR = None
INSIDE = threading.local()


def wb():
    import workbench
    return workbench


def eligible(operation, values):
    return operation.startswith('project_sync_') or operation in ('capture','release','runtime_settings','control_roundtrip') or (
        operation=='git_sync_action' and values.get('action') in ('check','describe'))


def address():
    base=Path(tempfile.gettempdir())/('claude-workbench-'+str(os.getuid()))
    digest=hashlib.sha256(str(wb().STATE.absolute()).encode()).hexdigest()[:24]
    return base/(digest+'.sock')


def check_private_path(path, *, socket_required=True):
    """Reject symlinks and foreign/writable paths before opening the broker."""
    meta=path.parent.lstat()
    if not stat.S_ISDIR(meta.st_mode) or meta.st_uid!=os.geteuid() or meta.st_mode&0o077:
        raise PermissionError('本地连接代理目录权限异常')
    if socket_required:
        meta=path.lstat()
        if not stat.S_ISSOCK(meta.st_mode) or meta.st_uid!=os.geteuid() or meta.st_mode&0o077:
            raise PermissionError('本地连接代理路径或权限异常')


def check_peer(stream):
    """Authenticate the connected process, including replacement after lstat."""
    if hasattr(socket,'SO_PEERCRED'):
        import struct
        _,uid,_=struct.unpack('3i',stream.getsockopt(socket.SOL_SOCKET,socket.SO_PEERCRED,struct.calcsize('3i')))
    else:
        # macOS exposes getpeereid(3), but CPython does not expose it on socket.
        import ctypes
        libc=ctypes.CDLL(None,use_errno=True)
        function=getattr(libc,'getpeereid',None)
        if function is None:raise PermissionError('本地连接代理账户验证不可用')
        function.argtypes=[ctypes.c_int,ctypes.POINTER(ctypes.c_uint),ctypes.POINTER(ctypes.c_uint)]
        function.restype=ctypes.c_int
        uid_value=ctypes.c_uint();gid=ctypes.c_uint()
        if function(stream.fileno(),ctypes.byref(uid_value),ctypes.byref(gid))!=0:
            raise PermissionError('本地连接代理账户验证失败')
        uid=uid_value.value
    if uid!=os.geteuid():raise PermissionError('本地连接代理不属于当前账户')


def request(project, operation, values):
    """Fallback only before sending; never replay a request with an uncertain result."""
    if not eligible(operation,values) or getattr(INSIDE,'active',False) or SERVER_STATE==str(wb().STATE.absolute()):return None
    path=address()
    try:check_private_path(path)
    except FileNotFoundError:return None
    stream=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
    stream.settimeout(1)
    try:
        try:stream.connect(str(path))
        except (FileNotFoundError,ConnectionRefusedError,socket.timeout):return None
        check_peer(stream)
        stream.settimeout(95 if operation=='capture' else 45)
        try:
            stream.sendall((json.dumps({'project':project,'operation':operation,'values':values},ensure_ascii=False)+'\n').encode())
            with stream.makefile('rb') as reply:
                raw=reply.readline()
            if not raw:raise EOFError('本地连接代理已退出')
            value=json.loads(raw)
        except (OSError,ValueError,EOFError) as error:
            raise subprocess.SubprocessError('连接代理结果未确认，不会重复提交：'+str(error)) from error
        if value.get('error'):
            kind={'transport':subprocess.SubprocessError,'value':ValueError}.get(value.get('kind'),RuntimeError)
            raise kind(value['error'])
        return value
    finally:stream.close()


def console_descriptor():
    """Private bootstrap for the Windows/WSL proxy; never an HTTP operation."""
    path=address()
    check_private_path(path)
    with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as stream:
        stream.settimeout(5)
        stream.connect(str(path))
        check_peer(stream)
        stream.sendall(b'{"operation":"console-descriptor"}\n')
        with stream.makefile('rb') as reply:
            raw=reply.readline(65537)
        if not raw.endswith(b'\n') or len(raw)>65536:
            raise ValueError('本地控制台定位回复无效')
        value=json.loads(raw)
        if value.get('error'):raise RuntimeError(value['error'])
        return value['result']


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        check_peer(self.connection)
        raw=self.rfile.readline()
        if not raw:return
        previous=getattr(INSIDE,'active',False)
        try:
            value=json.loads(raw);operation=value['operation']
            if operation=='console-descriptor':
                if CONSOLE_DESCRIPTOR is None:raise ValueError('本地控制台尚未发布实例')
                result=CONSOLE_DESCRIPTOR
            else:
                project=value['project'];values=value['values']
                if not isinstance(values,dict) or not eligible(operation,values):raise ValueError('未知的本地连接代理操作')
                wb().folder(project)
                INSIDE.active=True
                result=wb().rpc(project,operation,**values)
            response={'result':result}
        except Exception as error:
            cause=error
            while cause.__cause__ is not None:cause=cause.__cause__
            kind='transport' if isinstance(cause,(OSError,subprocess.SubprocessError)) else 'value' if isinstance(error,ValueError) else 'runtime'
            response={'error':str(error),'kind':kind}
        finally:INSIDE.active=previous
        try:self.wfile.write((json.dumps(response,ensure_ascii=False)+'\n').encode())
        except (BrokenPipeError,ConnectionResetError):pass


if hasattr(socketserver, 'ThreadingUnixStreamServer'):
    class Server(socketserver.ThreadingUnixStreamServer):
        daemon_threads=True


def start(*,console_descriptor=None):
    global SERVER,SERVER_STATE,CONSOLE_DESCRIPTOR
    if SERVER is not None:return SERVER
    path=address();path.parent.mkdir(mode=0o700,exist_ok=True)
    check_private_path(path,socket_required=False)
    if path.exists() or path.is_symlink():
        check_private_path(path)
        with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as probe:
            probe.settimeout(1)
            try:probe.connect(str(path))
            except ConnectionRefusedError:path.unlink()
            else:raise RuntimeError('已有协作服务占用本地连接代理')
    server=Server(str(path),Handler);os.chmod(path,0o600)
    SERVER=server;SERVER_STATE=str(wb().STATE.absolute());CONSOLE_DESCRIPTOR=console_descriptor
    threading.Thread(target=server.serve_forever,name='local-rpc-broker',daemon=True).start()
    return server


def stop():
    global SERVER,SERVER_STATE,CONSOLE_DESCRIPTOR
    server=SERVER;SERVER=None;SERVER_STATE=None;CONSOLE_DESCRIPTOR=None
    if server is not None:
        server.shutdown();server.server_close();Path(server.server_address).unlink(missing_ok=True)
