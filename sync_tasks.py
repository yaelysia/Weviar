"""Durable, independent sync workers; they never start a model or a CLI session."""
from contextlib import contextmanager
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import threading
import time
import uuid

import bridge

ACTIVE=('queued','working','cancelling','retry_wait')
READ_ONLY=('prepare','refresh','git-prepare')


class Cancelled(Exception):pass


def wb():
    import workbench
    return workbench


def path(project,identifier):
    if not isinstance(identifier,str) or not re.fullmatch(r't_[a-f0-9]{24}',identifier):raise ValueError('无效的同步任务')
    return wb().runtime_folder(wb().sessions.project_id(project))/'sync-tasks'/identifier


def status(project,identifier,full=True):
    value=wb().read(path(project,identifier)/'status.json')
    if not value:raise ValueError('同步任务不存在')
    return value if full else {k:v for k,v in value.items() if k!='result'}


def latest(project):return wb().read(wb().folder(wb().sessions.project_id(project))/'sync-task.json')


def write(project,identifier,**values):
    with (path(project,identifier)/'status.lock').open('a') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        return _write(project,identifier,**values)


def _write(project,identifier,**values):
    w=wb();p=path(project,identifier);previous=w.read(p/'status.json',{});epoch=time.time()
    stage=values.get('stage',previous.get('stage'));terminal=values.get('status') in ('complete','error','cancelled')
    changed=stage!=previous.get('stage')
    if (changed or terminal) and previous.get('stage_started_epoch') is not None:
        values['timings']=[*previous.get('timings',[]),{'stage':previous['stage'],'seconds':round(max(0,epoch-previous['stage_started_epoch']),3)}]
    if changed or not previous:values['stage_started_epoch']=None if terminal else epoch
    elif terminal:values['stage_started_epoch']=None
    value={**previous,**values,'updated_at':w.now()}
    bridge.save(p/'status.json',value)
    with (w.runtime_folder(project)/'sync-tasks'/'pointer.lock').open('a') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        pointer=w.folder(project)/'sync-task.json';old=w.read(pointer)
        if not old or old['id']==identifier or value['created_at']>=old['created_at']:
            bridge.save(pointer,{k:v for k,v in value.items() if k!='result'})
    w.live.notify(project)
    return value


def spawn(project,identifier,resume=False):
    p=path(project,identifier)
    with (p/'worker.log').open('ab',buffering=0) as log:
        process=subprocess.Popen([sys.executable,'-B',str(Path(__file__).resolve()),'run',project,identifier,'--state-root',str(wb().STATE),*(['--resume'] if resume else [])],
            cwd=wb().ROOT,stdin=subprocess.DEVNULL,stdout=log,stderr=log,start_new_session=True)
    threading.Thread(target=process.wait,daemon=True).start()


def start(project,kind,values=None,automatic=False):
    w=wb();project=w.sessions.project_id(project);w.folder(project)
    if kind not in ('prepare','refresh','apply','git','git-prepare'):raise ValueError('未知的同步任务')
    if values is not None and not isinstance(values,dict):raise ValueError('同步任务参数必须为对象')
    request={'kind':kind,'values':values or {}}
    base=w.runtime_folder(project)/'sync-tasks';base.mkdir(exist_ok=True)
    with (base/'queue.lock').open('a') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        for p in base.glob('t_*/status.json'):
            old=w.read(p,{})
            if old.get('status') in ACTIVE and w.read(p.parent/'request.json')==request:return old
        identifier='t_'+uuid.uuid4().hex[:24];p=path(project,identifier);p.mkdir()
        bridge.save(p/'request.json',request)
        value=write(project,identifier,id=identifier,project_id=project,kind=kind,status='queued',stage='queued',created_at=w.now(),automatic=automatic,cancellable=kind in READ_ONLY)
        try:spawn(project,identifier)
        except Exception as error:write(project,identifier,status='error',error=str(error));raise
        return value


def cancel(project,identifier):
    value=status(project,identifier)
    if value['status'] not in ACTIVE:return value
    if value['status']=='retry_wait':return write(project,identifier,status='cancelled',error='已取消自动重试；未写入项目文件。' if value['kind'] in READ_ONLY else '已暂停自动恢复；已完成的写回及阶段记录保留。',cancellable=False)
    if value['kind'] not in READ_ONLY and not(value['kind']=='git' and value.get('stage')=='updating_data'):raise ValueError('文件写回不能在中途取消；可关闭页面，任务会继续并保存恢复状态')
    (path(project,identifier)/'cancel').touch()
    return write(project,identifier,status='cancelling')


def alive(project,identifier):
    try:
        pid=int((path(project,identifier)/'runner.pid').read_text());process=Path('/proc',str(pid))
        args=process.joinpath('cmdline').read_bytes().split(b'\0')
        return str(Path(__file__).resolve()).encode() in args and project.encode() in args and identifier.encode() in args and process.joinpath('stat').read_text().rsplit(')',1)[1].split()[0]!='Z'
    except (OSError,ValueError,IndexError):return False


def release(project,identifier):
    value=status(project,identifier);pending=value.get('snapshot')
    if not pending:return
    try:wb().rpc(project,'release',snapshot=pending);write(project,identifier,snapshot=None,cleanup_error=None)
    except (OSError,RuntimeError,subprocess.SubprocessError,ValueError) as error:
        write(project,identifier,cleanup_error=str(error),cleanup_retry_at=time.time()+30)


def transport_failure(error):
    while error.__cause__ is not None:
        error = error.__cause__
    if isinstance(error, (ConnectionError, TimeoutError)):
        return True
    if isinstance(error, (subprocess.CalledProcessError, subprocess.TimeoutExpired)):
        command = error.cmd
        command = command[0] if isinstance(command, (tuple,list)) and command else command
        program = Path(str(command)).name.lower().removesuffix('.exe')
        if program not in ('ssh','scp','rsync'):
            return False
        if isinstance(error, subprocess.TimeoutExpired):
            return True
        return error.returncode in ((10,12,30,35,255) if program == 'rsync' else (255,))
    return isinstance(error, (RuntimeError, subprocess.SubprocessError)) and any(
        word in str(error).lower() for word in ('connection lost','connection reset','connection closed',
            'connection refused','ssh timeout','传输超时','连接中断','增量传输连接失败'))


def run(project,identifier,resume=False):
    import sync_merge
    w=wb();p=path(project,identifier);request=w.read(p/'request.json');kind=request['kind'];values=request['values']
    with (p/'worker.lock').open('a') as lock:
        try:fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        except BlockingIOError:return
        (p/'runner.pid').write_text(str(os.getpid()))
        current=status(project,identifier)
        if current['status'] not in ACTIVE:return
        write(project,identifier,status='working',stage='waiting',started_at=current.get('started_at') or w.now(),error=None)
        def progress(stage,**details):
            if stage=='snapshot_released':write(project,identifier,snapshot=None);return
            if (kind in READ_ONLY or stage in ('updating_data','publishing_data')) and (p/'cancel').exists():raise Cancelled('已取消；项目文件未写入，完整的已传对象会在下次更新时复用')
            write(project,identifier,stage=stage,cancellable=kind in READ_ONLY or stage=='updating_data',**details)
        try:
            progress('waiting')
            if kind=='prepare':result={'plan':sync_merge.prepare(project,progress)}
            elif kind=='git-prepare':result={'plan':sync_merge.prepare_git(project,progress)}
            elif kind=='refresh':result={'files':w.refresh_changes(project,progress,values.get('cloud_generation'))}
            elif kind=='apply':
                plan=sync_merge.current(project)
                if resume:
                    if plan['id']!=values['plan'] or (plan.get('operation') or {}).get('task_id')!=identifier:raise ValueError('原同步操作已被其他预览取代，请重新扫描')
                    values={**values,'revision':plan['revision']}
                result={'plan':sync_merge.apply(project,values['plan'],values['revision'],values.get('include_git'),progress,identifier)}
            else:
                progress('updating_data' if values.get('action','').startswith('gitlinks') else 'git_history')
                result=sync_merge.git_action(project,values.get('plan'),values.get('revision'),values.get('side'),values.get('action'),values.get('allow_unrelated',False),progress)
            write(project,identifier,status='complete',stage='complete',result=result,finished_at=w.now(),cancellable=False)
        except Cancelled as error:write(project,identifier,status='cancelled',stage='cancelled',error=str(error),finished_at=w.now())
        except Exception as error:
            if kind=='refresh':
                import cloud_changes
                cloud_changes.update(project,error=str(error),retry_after=time.time()+30)
            operation=(sync_merge.current(project) or {}).get('operation') or {}
            transport=transport_failure(error)
            if transport and (kind in READ_ONLY or kind=='apply' and operation.get('task_id')==identifier):
                retries=current.get('retries',0)+1
                delay=min(30,2**min(retries,5)) if kind in READ_ONLY else min(300,15*2**min(retries-1,5))
                write(project,identifier,status='retry_wait',error=str(error),retries=retries,retry_after=time.time()+delay,cancellable=True)
            else:write(project,identifier,status='error',error=str(error),finished_at=w.now(),cancellable=False)
        finally:release(project,identifier)


def reconcile():
    w=wb()
    for project in w.projects():
        project=project['id'];base=w.runtime_folder(project)/'sync-tasks'
        for p in base.glob('t_*/status.json'):
            value=w.read(p,{});identifier=value.get('id')
            if not identifier:continue
            if value.get('status') in ACTIVE and not alive(project,identifier):
                if value['status']=='retry_wait':
                    if time.time()>=value['retry_after']:
                        resume=value['kind']=='apply'
                        write(project,identifier,status='queued',resume_pending=resume);spawn(project,identifier,resume=resume)
                    continue
                age=time.time()-__import__('datetime').datetime.fromisoformat(value['created_at']).timestamp()
                if age<5:continue
                if value['status']=='queued':spawn(project,identifier,resume=value.get('resume_pending',False));continue
                if value['status']=='cancelling':write(project,identifier,status='cancelled',finished_at=w.now(),cancellable=False);continue
                plan=w.sync_merge.current(project) or {};operation=plan.get('operation') or {}
                if value['kind']=='apply' and operation.get('task_id')==identifier and not operation.get('error') and not value.get('recovery_attempted'):
                    write(project,identifier,recovery_attempted=True);spawn(project,identifier,resume=True)
                else:write(project,identifier,status='error',error='同步执行进程已退出；已保留操作阶段，请重新查看并继续同步或重新扫描。',cancellable=False)
            if value.get('snapshot') and value.get('status') not in ACTIVE and time.time()>=value.get('cleanup_retry_at',0):release(project,identifier)


def start_monitor():
    def loop():
        while True:
            try:reconcile()
            except Exception as error:print('同步任务核对失败：'+str(error),file=sys.stderr,flush=True)
            time.sleep(3)
    threading.Thread(target=loop,name='sync-task-monitor',daemon=True).start()


if __name__=='__main__':
    if '--state-root' in sys.argv:wb().STATE=Path(sys.argv[sys.argv.index('--state-root')+1])
    run(sys.argv[2],sys.argv[3],'--resume' in sys.argv[4:])
