"""Inspect local caches and explicitly remove only revalidated disposable data."""
from contextlib import ExitStack, contextmanager
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import threading
import uuid

import bridge
from cli_updates import process_stamp

LOCK=threading.Lock()
RUNNING=set()
TERMINAL=('completed','failed','cancelled')


def wb():
    import workbench
    return workbench


def state_path(project):return wb().folder(wb().sessions.project_id(project))/'cache-management.json'


def publish(project,**values):
    w=wb();value={**w.read(state_path(project),{}),**values,'updated_at':w.now()}
    bridge.save(state_path(project),value)
    for route in w.sessions.runtimes(project):w.live.notify(route)
    return value


def status(project):
    value=wb().read(state_path(project),{})
    if value.get('busy') and (not (stamp := process_stamp(value.get('pid'))) or stamp != value.get('process_stamp')):
        value=publish(project,busy=False,stage='interrupted',error='缓存操作进程已退出；已完成的清理记录保留，请重新扫描。')
    return value


def safe_path(path,root):
    path=Path(path);root=Path(root)
    if path==root or root not in path.parents or path.resolve()!=path.absolute():raise ValueError('缓存路径越界或包含符号链接')
    for parent in [path,*path.parents]:
        if parent.is_symlink():raise ValueError('缓存路径包含符号链接')
        if parent==root:break
    return path


def measure(path):
    """Allocated bytes; do not follow symlinks, mount points or count hardlinks twice."""
    path=Path(path)
    if not path.exists() or path.is_symlink():return 0
    device=path.stat().st_dev;seen=set();size=0
    pending=[path]
    while pending:
        item=pending.pop();stat=item.lstat()
        if stat.st_dev!=device:continue
        identity=(stat.st_dev,stat.st_ino)
        if identity in seen:continue
        seen.add(identity);size+=stat.st_blocks*512 if hasattr(stat, 'st_blocks') else stat.st_size
        if item.is_dir() and not item.is_symlink() and not getattr(stat, 'st_file_attributes', 0) & 0x400:
            pending.extend(item.iterdir())
    return size


def active_validation(project):
    w=wb()
    for route in w.sessions.runtimes(project):
        for job in w.jobs(route):
            path=w.job_path(route,job['id'])
            if job.get('status') not in TERMINAL or w.validation_runner_alive(route,path):return True
    return False


def disposable(project,entry):
    w=wb();kind=entry['kind'];path=safe_path(Path(entry['path']),Path(entry['root']))
    if not path.exists():return False,'已不存在'
    if kind=='validation':
        parent=path.parent;job=w.read(parent/'status.json',{})
        if path.name!='snapshot' or not w.JOB_ID.fullmatch(parent.name):return False,'无法确认验证快照'
        if job.get('status') not in TERMINAL or w.validation_runner_alive(entry['route'],parent):return False,'验证仍在运行'
        if (parent/'snapshot.pending.json').exists():return False,'远端快照仍待释放'
        return True,'已结束验证的源码/数据快照；保留日志、请求和测试结果'
    if kind=='fixed_data':
        if path.parent.name!='fixed-data' or not re.fullmatch(r'[a-f0-9]{64}',path.name) or not (path/'data').is_dir() or not (path/'metadata.json').is_file():return False,'无法确认固定数据缓存'
        if active_validation(project):return False,'有验证任务正在使用或准备固定数据'
        return True,'可重建的固定数据副本；下次验证会重新准备'
    if kind=='source_cache':return True,'下载加速副本；下次同步可重新建立'
    if kind=='sync_plan':
        plan=w.read(path/'plan.json',{});current=w.sync_merge.current(project) or {};operation=plan.get('operation') or {}
        if path.name==current.get('id'):return False,'当前同步预览及合并草稿'
        if operation and operation.get('stage')!='complete':return False,'保留未完成写回的恢复记录'
        if plan.get('history_only'):
            latest=w.read(w.folder(project)/'git-preview.json',{})
            if latest.get('id') and latest['id']!=path.name:return True,'已被后续 Git 历史预览替代'
            return False,'当前 Git 历史预览'
        if plan.get('status')=='applied' or plan.get('superseded_by'):return True,'已完成或被后续扫描替代的旧预览'
        return False,'未应用的合并草稿或无法确认的预览'
    return False,entry.get('reason','当前基线、历史记录或用途未确认，保留')


def inventory(project,progress=None):
    w=wb();project=w.sessions.project_id(project);entries=[];seen=set()
    def add(path,root,kind='protected',label=None,route=None,reason=None,bytes_override=None):
        path=Path(path)
        if path.name.endswith(('.lock','.pid')) or not path.exists() or str(path) in seen:return
        seen.add(str(path))
        entry={'id':hashlib.sha256(str(path).encode()).hexdigest()[:24],'path':str(path),'root':str(root),
            'kind':kind,'name':label or path.name,'route':route,'reason':reason}
        try:allowed,why=disposable(project,entry)
        except (OSError,ValueError) as error:allowed,why=False,str(error)
        entry.update(cleanable=allowed,reason=why)
        if progress:progress('scanning',item=entry['name'])
        entry['bytes']=measure(path) if bytes_override is None else bytes_override;entries.append(entry)
    for route in w.sessions.runtimes(project):
        runtime=w.runtime_folder(route)
        for path in runtime.iterdir():
            if path.name=='validations':continue
            if route==project and path.name=='sync-plans':
                for plan in path.iterdir():add(plan,runtime,'sync_plan','同步预览 / '+plan.name)
            elif route==project and path.name=='fixed-data':
                for version in path.iterdir():
                    if re.fullmatch(r'[a-f0-9]{64}',version.name):add(version,runtime,'fixed_data','固定数据 / '+version.name[:12])
                    else:add(version,runtime,reason='缓存锁或未确认的构建材料')
            else:
                kind='source_cache' if path.name=='source-cache' else 'protected'
                add(path,runtime,kind,reason=({'baseline':'当前共同基线','candidate':'最近云端快照','history.git':'Git 历史缓存','git-objects':'Git 对象缓存','repairs':'历史修复材料，未确认可丢弃'}).get(path.name,'运行记录或用途未确认，保留'))
        # Old snapshots may still live on the Windows state filesystem.
        for job in w.jobs(route):
            jobroot=w.job_path(route,job['id']);root=jobroot.parent
            snapshot=jobroot/'snapshot';snapshot_bytes=measure(snapshot)
            add(snapshot,root,'validation','验证快照 / '+job['id'],route,bytes_override=snapshot_bytes)
            remaining=sum(measure(child) for child in jobroot.iterdir() if child.name!='snapshot')
            add(jobroot,root,label='验证日志与结果 / '+job['id'],reason='保留日志、请求和结果',bytes_override=remaining)
    legacy=w.folder(project)
    for name in ('baseline','candidate'):add(legacy/name,legacy,reason='历史兼容基线，保留')
    entries.sort(key=lambda row:(not row['cleanable'],-row['bytes']))
    return {'revision':uuid.uuid4().hex,'scanned_at':w.now(),'location':'本机协作台验证缓存',
        'total_bytes':sum(row['bytes'] for row in entries),'cleanable_bytes':sum(row['bytes'] for row in entries if row['cleanable']),
        'entries':entries}


@contextmanager
def exclusive(path):
    with Path(path).open('a') as lock:
        try:fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        except BlockingIOError:raise ValueError('缓存仍有使用者，请稍后重新扫描') from None
        yield


def remove(project,entry):
    w=wb();root=Path(entry['root']);path=safe_path(Path(entry['path']),root)
    with ExitStack() as stack:
        if entry['kind']=='validation':
            if path.parent.parent!=root:raise ValueError('验证路径无效')
            acquired=stack.enter_context(w.job_lock(path.parent,blocking=False))
            if not acquired:raise ValueError('验证执行器仍持有快照')
        elif entry['kind']=='fixed_data':
            stack.enter_context(exclusive(path.parent/'lease.lock'))
            stack.enter_context(exclusive(path.parent/'cache.lock'))
        elif entry['kind']=='source_cache':stack.enter_context(exclusive(root/'download.lock'))
        elif entry['kind']=='sync_plan':stack.enter_context(exclusive(root/'sync.lock'))
        else:raise ValueError('此项不可自动清理')
        allowed,reason=disposable(project,entry)
        if not allowed:raise ValueError(reason)
        if not path.is_dir():raise ValueError('缓存目标不是目录')
        if os.name == 'nt':
            from wevia_windows_cache import remove_tree
            remove_tree(path)
        elif shutil.rmtree.avoids_symlink_attacks:
            shutil.rmtree(path)
        else:
            raise ValueError('当前环境缺少安全目录删除支持')


def start(project,action='scan',revision=None,items=None):
    w=wb();project=w.sessions.project_id(project);w.folder(project)
    if action not in ('scan','clean'):raise ValueError('未知的缓存操作')
    with LOCK:
        previous=status(project)
        if project in RUNNING:return previous
        report=previous.get('report') or {}
        if action=='clean':
            if revision!=report.get('revision'):raise ValueError('缓存列表已更新，请重新选择清理项目')
            if not isinstance(items,list) or not items or any(not isinstance(item,str) for item in items):raise ValueError('请选择要清理的缓存')
            selected={entry['id']:entry for entry in report.get('entries',[]) if entry['cleanable']}
            if any(item not in selected for item in items):raise ValueError('所选缓存不可清理，请重新扫描')
            entries=[selected[item] for item in dict.fromkeys(items)]
        else:entries=[]
        RUNNING.add(project)
        publish(project,busy=True,action=action,stage='queued',error=None,pid=os.getpid(),process_stamp=process_stamp(os.getpid()),
            operation_id=uuid.uuid4().hex,selected=[entry['id'] for entry in entries],removed=[],skipped=[])
    def run():
        try:
            with exclusive(w.runtime_folder(project)/'cache-maintenance.lock'):
                removed=[];skipped=[]
                for entry in entries:
                    publish(project,stage='cleaning',item=entry['name'])
                    try:remove(project,entry);removed.append(entry['name'])
                    except (OSError,ValueError) as error:skipped.append({'name':entry['name'],'reason':str(error)})
                    publish(project,removed=removed,skipped=skipped)
                report=inventory(project,lambda stage,**details:publish(project,stage=stage,**details))
                publish(project,busy=False,stage='complete',item=None,report=report)
        except Exception as error:publish(project,busy=False,stage='error',error=str(error))
        finally:
            with LOCK:RUNNING.discard(project)
    threading.Thread(target=run,name='cache-'+project,daemon=True).start()
    return status(project)
