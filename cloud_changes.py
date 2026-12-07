"""Coalesced, read-only cloud difference refreshes after native CLI turns."""
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import hashlib
import json
import threading
import time
import uuid

import bridge


def wb():
    import workbench
    return workbench


def status(project):return wb().read(wb().folder(wb().sessions.project_id(project))/'cloud-diff.json',{})


def update(project,**values):
    w=wb();project=w.sessions.project_id(project);base=w.folder(project)
    with (base/'cloud-diff.lock').open('a') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        value={**w.read(base/'cloud-diff.json',{}),**values}
        bridge.save(base/'cloud-diff.json',value)
    for route in w.sessions.runtimes(project):w.live.notify(route)
    return value


def dirty(project,reason='turn_completed'):
    return update(project,generation=uuid.uuid4().hex,requested_at=wb().now(),reason=reason,not_before=time.time()+2)


def version(manifest):return hashlib.sha256(json.dumps(manifest,sort_keys=True,separators=(',',':')).encode()).hexdigest()


def checked(project,generation,manifest,captured_at):
    return update(project,checked_generation=generation,version=version(manifest),captured_at=captured_at,checked_at=wb().now(),error=None,retry_after=0)


def refresh_pending():
    import sync_tasks
    w=wb()
    for project in w.projects():
        project=project['id'];c=w.config(project)
        if c.get('automatic_sync',True):continue
        if not c.get('auto_refresh_cloud',True) or not w.state(project).get('prepared'):continue
        value=status(project)
        if not value.get('generation') or value.get('generation')==value.get('checked_generation'):continue
        if time.time()<max(value.get('not_before',0),value.get('retry_after',0)):continue
        tasks=w.runtime_folder(project)/'sync-tasks'
        if any(w.read(path,{}).get('status') in sync_tasks.ACTIVE for path in tasks.glob('t_*/status.json')):continue
        task=sync_tasks.start(project,'refresh',{'cloud_generation':value['generation']},automatic=True)
        update(project,refresh_task=task['id'])


def start_monitor():
    w=wb()
    for project in w.projects():
        if w.state(project['id']).get('prepared'):dirty(project['id'],'reconnected')
    def loop():
        while True:
            try:refresh_pending()
            except Exception as error:print('自动检查云端差异失败：'+str(error),flush=True)
            time.sleep(3)
    threading.Thread(target=loop,name='cloud-differences',daemon=True).start()
