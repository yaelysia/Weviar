#!/usr/bin/env python3
"""Bounded storage-read protocol fixture: local synthetic bytes, no network."""
import json
from pathlib import Path
import sys

root = Path(__file__).resolve().parents[3]
op = sys.argv[1]
paths = sys.argv[sys.argv.index('--') + 1:] if '--' in sys.argv else []
if op == 'rcd':
    sys.exit(1)  # Exercise the existing metadata CLI fallback.
if op == 'config':
    print('[local]\ntype = local')
elif op == 'listremotes':
    print('fixture:')
elif op == 'lsjson':
    path = paths[0]
    file = root / 'payload' if ':' in path else Path(path)
    print(json.dumps({'Name': file.name, 'Size': file.stat().st_size,
                      'IsDir': file.is_dir(), 'ModTime': 'fixture-version',
                      'ID': (root / 'object-id').read_text() if ':' in path else None}))
elif op == 'backend':
    print(json.dumps({'Name': 'fixture', 'Root': '', 'Features': {}}))
elif op == 'copyto':
    with (root / 'downloads').open('a') as out:
        out.write(json.dumps(sys.argv[1:]) + '\n')
    data = (root / 'payload').read_bytes()
    if (root / 'fail-download').exists():
        print(json.dumps({'stats': {'bytes': min(3, len(data))}}), file=sys.stderr)
        print(json.dumps({'level': 'error', 'msg': 'fixture download failed'}), file=sys.stderr)
        sys.exit(1)
    Path(paths[1]).write_bytes(data)
    print(json.dumps({'stats': {'bytes': len(data)}}), file=sys.stderr)
else:
    raise RuntimeError(f'unexpected fixture operation: {op}')
