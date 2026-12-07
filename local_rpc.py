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


def request(project, operation, values):
    """Fallback only before sending; never replay a request with an uncertain result."""
    if not eligible(operation,values) or getattr(INSIDE,'active',False) or SERVER_STATE==str(wb().STATE.absolute()):return None
    stream=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
    stream.settimeout(1)
    try:
        try:stream.connect(str(address()))
        except (FileNotFoundError,ConnectionRefusedError,socket.timeout):return None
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


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        raw=self.rfile.readline()
        if not raw:return
        previous=getattr(INSIDE,'active',False)
        try:
            value=json.loads(raw);project=value['project'];operation=value['operation'];values=value['values']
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


def start():
    global SERVER,SERVER_STATE
    if SERVER is not None:return SERVER
    path=address();path.parent.mkdir(mode=0o700,exist_ok=True)
    meta=path.parent.lstat()
    if not stat.S_ISDIR(meta.st_mode) or meta.st_uid!=os.getuid() or meta.st_mode&0o077:
        raise RuntimeError('本地连接代理目录权限异常')
    if path.exists():
        meta=path.lstat()
        if not stat.S_ISSOCK(meta.st_mode) or meta.st_uid!=os.getuid():raise RuntimeError('本地连接代理路径异常')
        with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as probe:
            probe.settimeout(1)
            try:probe.connect(str(path))
            except ConnectionRefusedError:path.unlink()
            else:raise RuntimeError('已有协作服务占用本地连接代理')
    server=Server(str(path),Handler);os.chmod(path,0o600)
    SERVER=server;SERVER_STATE=str(wb().STATE.absolute())
    threading.Thread(target=server.serve_forever,name='local-rpc-broker',daemon=True).start()
    return server


def stop():
    global SERVER,SERVER_STATE
    server=SERVER;SERVER=None;SERVER_STATE=None
    if server is not None:
        server.shutdown();server.server_close();Path(server.server_address).unlink(missing_ok=True)
