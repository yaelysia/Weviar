"""Share public node metadata independently of this device's SSH configuration."""
import base64
import hashlib
import json
import re
import time


ENDPOINT = re.compile(r'[a-f0-9]{64}')
CAPABILITY = re.compile(r'[a-z][a-z0-9.:-]{0,63}')
LIMIT = 512
ANSI = re.compile(r'\x1b\[[0-?]*[ -/]*[@-~]')
ROOST_ID = re.compile(r'roost is running! id:\s*([a-f0-9]{64})\b')
PIGEONS_PUBLIC_KEY = re.compile(r'[ybndrfg8ejkmcpqxot1uwisza345h769]{52}')
PIGEONS_BASE32 = str.maketrans('ybndrfg8ejkmcpqxot1uwisza345h769', 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567')


def roost_endpoint(log):
    try:
        endpoints = ROOST_ID.findall(ANSI.sub('', log.read_text(encoding='utf-8', errors='replace')))
    except OSError:
        return ''
    return endpoints[-1] if endpoints else ''


def recover_endpoint(log, public_key):
    """Recover the last local receiver's identity while it is stopped."""
    endpoint = roost_endpoint(log)
    try:
        value = public_key.read_text(encoding='ascii').strip()
    except (OSError, UnicodeError):
        return ''
    if not PIGEONS_PUBLIC_KEY.fullmatch(value):
        return ''
    key = base64.b32decode(value.translate(PIGEONS_BASE32) + '====')
    identifier = key.hex()
    return identifier if not endpoint or identifier == endpoint else ''


def name(value):
    if not isinstance(value, str) or len(value.strip()) > 80 or any(ord(c) < 32 or ord(c) == 127 for c in value):
        raise ValueError('设备名称最多 80 个字符，且不能包含控制字符。')
    return value.strip()


def record(value):
    if not isinstance(value, dict):
        raise ValueError('节点记录无效。')
    identifier = value.get('id')
    if not isinstance(identifier, str) or not ENDPOINT.fullmatch(identifier):
        raise ValueError('节点 ID 无效。')
    platform = value.get('platform')
    revision = value.get('revision')
    offers = value.get('capabilities')
    if (platform not in ('windows', 'linux', 'darwin') or type(revision) is not int
            or not 0 <= revision <= 9_007_199_254_740_991 or not isinstance(offers, list) or len(offers) > 48
            or any(not isinstance(item, str) or not CAPABILITY.fullmatch(item) for item in offers)):
        raise ValueError('节点平台、版本或能力无效。')
    return {'id': identifier, 'name': name(value.get('name')) or identifier[:12],
            'platform': platform, 'capabilities': sorted(set(offers)), 'revision': revision}


def digest(ordered_rows):
    data = json.dumps(ordered_rows, sort_keys=True, separators=(',', ':')).encode('ascii')
    return hashlib.sha256(data).hexdigest()


def check_batch(incoming):
    if not isinstance(incoming, list) or len(incoming) > LIMIT:
        raise ValueError('共享目录无效。')


def merge(rows, incoming, owner=None, protected=()):
    check_batch(incoming)
    changed = False
    for value in incoming:
        try:
            item = record(value)
        except ValueError:
            continue
        identifier = item['id']
        previous = rows.get(identifier)
        if identifier == owner or identifier in protected:
            continue
        if previous is None and len(rows) >= LIMIT:
            candidates = (key for key in rows if key != owner and key not in protected)
            oldest = min(candidates, key=lambda key: (rows[key]['revision'], key), default=None)
            if oldest is None or (item['revision'], identifier) <= (rows[oldest]['revision'], oldest):
                continue
            del rows[oldest]
        if previous is None or item['revision'] > previous['revision']:
            rows[identifier] = item
            changed = True
    return changed


def publish(rows, node):
    identifier = node.get('endpoint', '')
    if not ENDPOINT.fullmatch(identifier):
        return False
    item = record({'id': identifier, 'name': node['name'], 'platform': node['platform'],
                   'capabilities': node['capabilities'], 'revision': 0})
    previous = rows.get(identifier)
    if previous and item == {**previous, 'revision': 0}:
        return False
    if previous is None and len(rows) >= LIMIT:
        oldest = min(rows, key=lambda key: (rows[key]['revision'], key))
        del rows[oldest]
    item['revision'] = max(time.time_ns() // 1_000_000, (previous or {}).get('revision', 0) + 1)
    rows[identifier] = item
    return True
