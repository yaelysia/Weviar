#!/usr/bin/env python3
"""Synthetic detached-worker receipt fixture used by Rust storage-read tests."""
import fcntl
import json
from pathlib import Path
import subprocess
import sys

assert sys.argv[1] == '__storage-transfer'
folder = Path(sys.argv[2])
with (folder / 'worker.lock').open('a+') as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    row = json.loads((folder / 'job.json').read_text())
    row['started'] = True
    (folder / 'job.json').write_text(json.dumps(row))
    request = json.load(sys.stdin)
    code = 0
    with (folder / 'transfer.log').open('ab') as log:
        for command in request['commands']:
            code = subprocess.run(command, stdout=subprocess.DEVNULL, stderr=log).returncode
            if code:
                break
    row['phase'] = 'error' if code else 'complete'
    row['cloud_bytes'] = max((json.loads(line).get('stats', {}).get('bytes', 0)
                              for line in (folder / 'transfer.log').read_text().splitlines()), default=0)
    if code:
        row['failure'] = {'code': 'transfer_failed', 'message': 'fixture download failed'}
    (folder / 'job.json').write_text(json.dumps(row))
