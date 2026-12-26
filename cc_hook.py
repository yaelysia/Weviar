"""Record Claude lifecycle events without importing the node installation."""
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import uuid


def atomic_write(path, data):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as stream:
            temporary = Path(stream.name)
            stream.write(data)
        deadline = time.monotonic() + 1
        while True:
            try:
                os.replace(temporary, path)
                return
            except PermissionError as error:
                # Windows readers can briefly hold the previous record open.
                if getattr(error, 'winerror', None) not in (5, 32, 33) or time.monotonic() >= deadline:
                    raise
                time.sleep(.02)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def project_context(run, sid):
    path = run / 'project.json'
    if not path.is_file():
        return
    from http.client import HTTPException
    # Native CLI additional directories are fixed at launch.
    try:
        spec = json.loads(path.read_text(encoding='utf-8'))
        if sid != spec['session']:
            return
        sys.path.insert(0, spec['app'])
        import weviar_project_session as projects
        context = projects.current(spec['binding'])
        if projects.native_dirs(context) != spec['extra']:
            raise ValueError('项目目录已变更')
        response = {'hookSpecificOutput':{'hookEventName':'UserPromptSubmit',
                                          'additionalContext':projects.render(context)}}
    except (ImportError, OSError, HTTPException, ValueError, KeyError, TypeError):
        response = {'decision':'block', 'reason':'项目目录已变化或暂不可用，请核对项目并重新接续。'}
    print(json.dumps(response))


def hook(run, event):
    sid = str(uuid.UUID(event['session_id']))
    kind = event.get('hook_event_name')
    if kind == 'UserPromptSubmit':
        project_context(run, sid)
    record = {'session': sid, 'at': time.time()}
    if kind in ('SessionStart', 'UserPromptSubmit', 'SessionEnd'):
        name = 'activity.json'
        record.update(event=kind, cwd=event.get('cwd'))
    elif kind == 'StopFailure' and event.get('error') == 'rate_limit':
        name = 'limit.json'
        record['id'] = uuid.uuid4().hex
    else:
        return

    # Background jobs may inherit the same settings and must keep their own records.
    directory = run / 'sessions' / sid
    directory.mkdir(parents=True, exist_ok=True)
    atomic_write(directory / name, (json.dumps(record, ensure_ascii=False) + '\n').encode('utf-8'))


if __name__ == '__main__' and len(sys.argv) == 3 and sys.argv[1] == 'hook':
    hook(Path(sys.argv[2]), json.load(sys.stdin))
