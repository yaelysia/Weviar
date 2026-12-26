"""Fresh native model metadata, independent of long-running session snapshots."""
import threading
import time

import bridge
import updater

LOCK = threading.RLock()
RUNNING = set()
REFRESH_SECONDS = 1800


def wb():
    import workbench
    return workbench


def path(project):
    from subscription import cache_path
    return cache_path(updater.folder(project), 'models.json')


def status(project):
    target = path(project)
    with LOCK:
        return {**wb().read_cached(target, {}), 'refreshing':str(target) in RUNNING}


def accept(project, value):
    models = value.get('models')
    if not isinstance(models,list) or not models or not all(isinstance(row,dict) and isinstance(row.get('value'),str) for row in models):
        raise ValueError('CLI 未返回有效模型目录')
    result = {'models':models, 'defaults':value.get('defaults') or {}, 'cli_version':value['cli_version'], 'checked_at':value.get('checked_at',time.time()), 'error':None}
    with LOCK:bridge.save(path(project),result)
    updater.notify(project)
    return result


def perform(project):
    target = path(project)
    try:
        if wb().NODE_STATE:
            import cli_updates
            accept(project,cli_updates.dispatch({'op':'cli_update_models','project':str(cli_updates.HOME)}))
        else:
            accept(project, wb().rpc(project,'cli_update_models'))
    except Exception as error:
        with LOCK:
            value = wb().read_cached(target,{})
            bridge.save(target,{**value,'error':str(error),'last_attempt_at':time.time()})
    finally:
        with LOCK:RUNNING.discard(str(target))
        updater.notify(project)


def settings_changed(since):
    """Aliases and defaults come from the user settings on this device."""
    if not wb().NODE_STATE:return False
    import cli_updates
    try:return (cli_updates.config_dir()/'settings.json').stat().st_mtime > since
    except OSError:return False


def refresh(project, force=False):
    if project is not None:project = wb().sessions.project_id(project)
    target = path(project)
    with LOCK:
        value = status(project)
        if str(target) in RUNNING:return value
        installed = updater.status(project).get('installed_version')
        known = value.get('cli_version')
        newer_cli = bool(installed and (not known or tuple(map(int,installed.split('.'))) > tuple(map(int,known.split('.')))))
        current = 'defaults' in value and not newer_cli and not settings_changed(value.get('checked_at',0))
        if not force and value.get('models') and current and time.time()-value.get('checked_at',0)<REFRESH_SECONDS:return value
        if not force and value.get('error') and time.time()-value.get('last_attempt_at',0)<30:return value
        RUNNING.add(str(target))
        threading.Thread(target=perform,args=(project,),daemon=True).start()
    updater.notify(project)
    return status(project)
