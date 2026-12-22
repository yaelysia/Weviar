"""Cached, host-scoped update checks and durable native installer monitoring."""
import hashlib
import math
from pathlib import Path
import subprocess
import threading
import time

import bridge

LOCK = threading.RLock()
RUNNING = set()
ACTIVE = ('starting', 'queued', 'installing', 'verifying')
DEFAULTS = {'auto_check': True, 'interval_hours': 6}


def wb():
    import workbench
    return workbench


def folder(project):
    host = 'local' if wb().NODE_STATE and project is None else wb().config(project)['host']
    return wb().STATE/'cli-updates'/hashlib.sha256(host.encode()).hexdigest()[:24]


def valid_interval(hours):
    try:
        return type(hours) in (int, float) and hours > 0 and math.isfinite(hours * 3600)
    except OverflowError:
        return False


def status(project):
    base = folder(project)
    value = wb().read_cached(base/'status.json', {})
    settings = {**DEFAULTS, **wb().read_cached(base/'settings.json', {})}
    # Older writers accepted finite hours whose conversion to seconds overflows.
    # Keep those files readable without changing the user's automatic-check flag.
    if not valid_interval(settings['interval_hours']):
        settings['interval_hours'] = DEFAULTS['interval_hours']
    return {**value, 'settings': settings,
            'next_check_at': (value['checked_at']+settings['interval_hours']*3600) if settings['auto_check'] and value.get('checked_at') else None}


def save_settings(project, value):
    if not isinstance(value, dict) or set(value) != set(DEFAULTS):raise ValueError('更新检测设置不完整')
    hours = value['interval_hours']
    if type(value['auto_check']) is not bool or not valid_interval(hours):
        raise ValueError('检测间隔必须为可换算为有限秒数的正数，自动检测必须为开关值')
    with LOCK:bridge.save(folder(project)/'settings.json', value)
    notify(project)
    return status(project)


def notify(project):
    wb().live.invalidate_metadata()
    if project is None:return
    host = wb().config(project)['host']
    for entry in wb().projects():
        if wb().config(entry['id'])['host'] == host:
            wb().live.notify(entry['id'])


def write(project, /, **values):
    with LOCK:
        path = folder(project)/'status.json'
        bridge.save(path, {**wb().read(path, {}), **values})
    notify(project)


def monitor(project, identifier):
    # The detached VPS installer survives SSH and local service restarts.
    target = status(project).get('available_version')
    while True:
        try:
            value = wb().rpc(project, 'cli_update_status', job_id=identifier)
            if identifier is None and value['phase'] == 'complete' and target:
                installed = value.get('installed_version', '0.0.0')
                if tuple(map(int, installed.split('.'))) < tuple(map(int, target.split('.'))):
                    value = {**value, 'phase':'error', 'error':'恢复到的是较早的更新记录，尚未确认安装目标版本，请重新检测版本'}
            identifier = value.get('id') or identifier
            if value['phase'] == 'complete':value = {**value, 'update_available':False}
            write(project, **{**value, 'connection_error':None})
            if value['phase'] not in ACTIVE:
                if value['phase'] == 'complete':
                    import model_catalog
                    verification = value.get('verification') or {}
                    if verification.get('models'):
                        model_catalog.accept(project, {'models':verification['models'], 'cli_version':verification['installed_version']})
                    else:
                        model_catalog.refresh(project)
                return
        except (OSError, subprocess.SubprocessError) as error:
            write(project, connection_error=str(error))
        except Exception as error:
            write(project, phase='error', error=str(error), connection_error=None)
            return
        time.sleep(3)


def perform(project, action):
    key = str(folder(project))
    try:
        if action == 'monitor':
            monitor(project, status(project).get('id'));return
        if action == 'check':
            try:
                value = wb().rpc(project, 'cli_update_check')
                write(project, **{**value, 'phase':'available' if value['update_available'] else 'up_to_date',
                      'error':None, 'connection_error':None, 'last_attempt_at':time.time()})
            except Exception as error:
                write(project, phase='error', error=str(error), last_attempt_at=time.time())
            return
        try:
            value = wb().rpc(project, 'cli_update_start', worker_source=(Path(__file__).parent/'cli_updates.py').read_text())
        except Exception as error:
            # A lost reply can occur after the installer started. Discover it on
            # the next start request (the VPS deduplicates jobs under its lock).
            write(project, phase='error', error=str(error));return
        write(project, **{**value, 'error':value.get('error'), 'connection_error':None})
        if value['phase'] in ACTIVE:monitor(project, value['id'])
    except Exception as error:
        write(project, phase='error', error='更新状态处理失败：'+str(error))
    finally:
        with LOCK:RUNNING.discard(key)


def queue(project, action='check', automatic=False):
    project = wb().sessions.project_id(project)
    key = str(folder(project))
    with LOCK:
        value = status(project)
        if key in RUNNING:return value
        if value.get('phase') in ACTIVE:action = 'monitor'
        if automatic and action == 'check' and value.get('phase') != 'checking':
            settings = value['settings']
            due = max(value.get('checked_at', 0)+settings['interval_hours']*3600,
                      value.get('last_attempt_at', 0)+300)
            if not settings['auto_check'] or time.time()<due:return value
        if action not in ('check', 'install', 'monitor'):raise ValueError('未知的更新操作')
        RUNNING.add(key)
        if action != 'monitor':
            write(project, phase='checking' if action=='check' else 'starting', error=None, connection_error=None)
        threading.Thread(target=perform, args=(project,action), daemon=True).start()
    return status(project)


def start_automatic_checks():
    def run():
        while True:
            try:
                for entry in wb().projects():queue(entry['id'], automatic=True)
            except Exception:
                pass  # Next sweep retries; persisted operation errors are shown in the UI.
            time.sleep(30)
    threading.Thread(target=run, name='cli-update-checks', daemon=True).start()
