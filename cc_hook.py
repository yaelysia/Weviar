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


def hook(run, event):
    sid = str(uuid.UUID(event['session_id']))
    kind = event.get('hook_event_name')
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
