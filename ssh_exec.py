"""Keep a separate VPS-to-WSL SSH execution tunnel alive with the workbench.

This only supplies transport. It does not run model prompts, synchronize source
files, or replace the existing validation protocol.
"""
import argparse
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import threading
import time

import bridge

MONITOR = None
PROCESS = None


def wb():
    import workbench
    return workbench


def configuration():
    value=wb().read(wb().STATE/'ssh-exec.json',{})
    if not value.get('enabled'):return None
    if value.get('host') != wb().legacy_ssh_host(wb().STATE):
        raise ValueError('SSH 执行通道需要配置有效的主机别名')
    if any(type(value.get(key)) is not int or not 1024<=value[key]<=65535 for key in ('local_port','remote_port')):
        raise ValueError('SSH 执行端口必须是 1024–65535 的整数')
    return value


def forwarding(config):
    return '127.0.0.1:%s:127.0.0.1:%s'%(config['remote_port'],config['local_port'])


def alive(pid, config):
    try:
        process=Path('/proc',str(int(pid)))
        command=process.joinpath('cmdline').read_bytes()
        return (b'ssh' in command.lower() and forwarding(config).encode() in command and
                process.joinpath('stat').read_text().rsplit(')',1)[1].split()[0]!='Z')
    except (OSError,TypeError,ValueError,IndexError):return False


def server_ready():
    return subprocess.run(['systemctl','is-active','--quiet','claude-workbench-sshd.service'],
                          capture_output=True,timeout=5).returncode==0


def tail(path):
    try:
        with path.open('rb') as stream:
            stream.seek(max(0,path.stat().st_size-6000));return stream.read().decode(errors='replace')
    except FileNotFoundError:return ''


def status():return wb().read(wb().STATE/'ssh-exec-status.json',{'phase':'disabled'})


def update(**values):
    result={**status(),**values}
    if result!=status():
        result['updated_at']=wb().now();bridge.save(wb().STATE/'ssh-exec-status.json',result)
    return result


def release_process():
    global PROCESS
    if PROCESS is None:return
    if PROCESS.stdin is not None:
        try:PROCESS.stdin.close()
        except OSError:pass
    try:PROCESS.wait(timeout=2)
    except subprocess.TimeoutExpired:
        PROCESS.terminate()
        try:PROCESS.wait(timeout=2)
        except subprocess.TimeoutExpired:PROCESS.kill();PROCESS.wait()
    PROCESS=None


def ensure():
    global PROCESS
    w=wb();w.STATE.mkdir(parents=True,exist_ok=True)
    with (w.STATE/'ssh-exec.lock').open('a') as lock:
        try:fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        except BlockingIOError:return status()
        config=configuration()
        if PROCESS is not None and (config is None or PROCESS.poll() is not None):release_process()
        if config is None:return update(phase='disabled',pid=None,error=None)
        record=w.read(w.STATE/'ssh-exec-process.json',{})
        log=w.STATE/'ssh-exec-tunnel.log'
        if alive(record.get('pid'),config):
            ready=bool(record.get('ready'))
            if not ready:
                try:
                    with log.open('rb') as output:
                        ready=b'remote forward success' in output.read(65536)
                except FileNotFoundError:pass
                if ready:bridge.save(w.STATE/'ssh-exec-process.json',{**record,'ready':True})
            return update(phase='connected' if ready else 'connecting',pid=record['pid'],
                          remote_port=config['remote_port'],local_port=config['local_port'],error=None)
        if record.get('pid'):
            bridge.save(w.STATE/'ssh-exec-process.json',{})
            return update(phase='reconnecting',pid=None,error=tail(log)[-1200:] or 'SSH 执行通道已退出',retry_at=time.time()+5)
        if time.time()<status().get('retry_at',0):return status()
        if not server_ready():return update(phase='waiting_server',pid=None,error='本机 WSL SSH 服务尚未启动')
        # A remote stdin reader ties the forwarding lifetime to this service.
        # Windows SSH can outlive its WSL PID when a bare `ssh -N` is orphaned.
        command=[*bridge.SSH,'-T','-v','-o','ExitOnForwardFailure=yes','-R',forwarding(config),config['host'],'cat > /dev/null']
        with log.open('wb') as output:
            process=subprocess.Popen(command,stdin=subprocess.PIPE,stdout=output,stderr=subprocess.STDOUT,start_new_session=True)
        PROCESS=process
        bridge.save(w.STATE/'ssh-exec-process.json',{'pid':process.pid,'started_at':w.now()})
        return update(phase='connecting',pid=process.pid,remote_port=config['remote_port'],
                      local_port=config['local_port'],error=None,retry_at=0)


def stop():
    w=wb();config=configuration()
    value=w.read(w.STATE/'ssh-exec.json',{});bridge.save(w.STATE/'ssh-exec.json',{**value,'enabled':False})
    with (w.STATE/'ssh-exec.lock').open('a') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        record=w.read(w.STATE/'ssh-exec-process.json',{})
        release_process()
        if config and alive(record.get('pid'),config):
            try:os.kill(record['pid'],signal.SIGTERM)
            except ProcessLookupError:pass
        bridge.save(w.STATE/'ssh-exec-process.json',{})
        return update(phase='disabled',pid=None,error=None,retry_at=0)


def close():
    """Release this service's transport on shutdown, keeping it enabled."""
    w=wb()
    with (w.STATE/'ssh-exec.lock').open('a') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        config=configuration();record=w.read(w.STATE/'ssh-exec-process.json',{})
        release_process()
        if config and alive(record.get('pid'),config):
            try:os.kill(record['pid'],signal.SIGTERM)
            except ProcessLookupError:pass
        bridge.save(w.STATE/'ssh-exec-process.json',{})
        return update(phase='reconnecting' if config else 'disabled',pid=None,error=None,retry_at=0)


def start_monitor():
    global MONITOR
    if MONITOR and MONITOR.is_alive():return
    def run():
        while not wb().live.STOPPING.is_set():
            try:ensure()
            except Exception as error:update(phase='error',error=str(error))
            wb().live.STOPPING.wait(5)
    MONITOR=threading.Thread(target=run,name='ssh-exec-tunnel',daemon=True);MONITOR.start()


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action',choices=('status','start','stop'),default='status',nargs='?')
    action=parser.parse_args().action
    if action=='start':
        value=wb().read(wb().STATE/'ssh-exec.json',{})
        bridge.save(wb().STATE/'ssh-exec.json',{**value,'enabled':True})
        # The persistent service owns the pipe; a short-lived CLI must not launch it.
        result=update(phase='waiting_service',error=None,retry_at=0)
    else:result=stop() if action=='stop' else status()
    print(json.dumps(result,ensure_ascii=False,indent=2))
