"""Session-owned input files; uploaded bytes never enter project synchronization."""
import base64
import binascii
import hashlib
import json
import re
import os
import shutil
from contextlib import contextmanager
import uuid


def wb():
    import workbench
    return workbench


def image_type(data):
    if data.startswith(b'\x89PNG\r\n\x1a\n'): return 'image/png'
    if data.startswith(b'\xff\xd8\xff'): return 'image/jpeg'
    if data.startswith((b'GIF87a', b'GIF89a')): return 'image/gif'
    if data[:4] == b'RIFF' and data[8:12] == b'WEBP': return 'image/webp'
    return None


def path(route, identifier):
    if not isinstance(identifier, str) or not re.fullmatch(r'[a-f0-9]{32}', identifier):
        raise ValueError('无效的附件 ID')
    return wb().folder(route) / 'attachments' / identifier


def upload(route, name, encoded):
    if not isinstance(name, str) or not name or name in ('.', '..') or re.search(r'[/\\\x00-\x1f]', name):
        raise ValueError('附件名称无效')
    try:
        data = base64.b64decode(encoded, validate=True)
    except (ValueError, TypeError, binascii.Error):
        raise ValueError('附件数据不是有效的 Base64') from None
    identifier = uuid.uuid4().hex
    folder = path(route, identifier)
    folder.mkdir(parents=True)
    (folder / 'data').write_bytes(data)
    image = image_type(data)
    value = {'id': identifier, 'name': name, 'size': len(data), 'kind': 'image' if image else 'file',
             'media_type': image or 'application/octet-stream', 'sha256': hashlib.sha256(data).hexdigest(),
             'session_id': wb().state(route).get('session_id'), 'at': wb().now()}
    wb().bridge.save(folder / 'metadata.json', value)
    (folder / 'draft').touch()
    return value


def terminal_path(folder, name):
    if (not isinstance(name,str) or not name or name in ('.','..') or re.search(r'[/\\\x00-\x1f]', name)
            or os.name == 'nt' and (':' in name or (folder/name).is_reserved() or name.endswith((' ','.')))):
        raise ValueError('执行设备不支持此附件名')
    return folder/'upload'/name


@contextmanager
def terminal_upload(route, name, stream, length):
    """Stage one copy, then let the caller verify the current terminal before publication."""
    identifier = uuid.uuid4().hex
    folder = path(route, identifier)
    target = terminal_path(folder, name)
    target.parent.mkdir(parents=True)
    try:
        digest = hashlib.sha256()
        image = None
        remaining = length
        with target.open('xb') as output:
            while remaining:
                block = stream.read(min(remaining, 256*1024))
                if not block:
                    raise ValueError('上传已中断，请重新选择文件')
                if remaining == length:
                    image = image_type(block)
                digest.update(block)
                output.write(block)
                remaining -= len(block)
        def publish(session):
            meta = dict(id=identifier,name=name,size=length,kind='image' if image else 'file',
                        media_type=image or 'application/octet-stream',sha256=digest.hexdigest(),
                        session_id=session,at=wb().now(),terminal_upload=True)
            (folder/'draft').touch()
            wb().bridge.save(folder/'metadata.json', meta)
            return dict(path=str(target),name=name,id=identifier)
        yield publish
    finally:
        if not (folder/'metadata.json').is_file():
            shutil.rmtree(folder,ignore_errors=True)


def claim_terminal_files(route, text, session):
    # Claim before the first possible paste. A partial terminal write can still contain a path.
    with wb().LOCK:
        for identifier in set(re.findall(r'([a-f0-9]{32})[/\\]+upload[/\\]+', text)):
            folder = path(route,identifier)
            meta, file = get(route,identifier)
            if meta.get('session_id') != session:
                raise ValueError('此附件属于另一会话，请重新添加')
            if meta.get('terminal_upload') or terminal_path(folder,meta['name']).is_file():
                (folder/'draft').unlink(missing_ok=True)


def get(route, identifier, *, allow_missing_file=False):
    folder = path(route, identifier)
    value = wb().read(folder / 'metadata.json')
    if (not isinstance(value, dict) or value.get('id') != identifier or 'session_id' not in value
            or not isinstance(value.get('name'), str)):
        raise ValueError('没有找到附件或附件信息已损坏')
    file = terminal_path(folder, value['name']) if value.get('terminal_upload') else folder/'data'
    if not allow_missing_file and not file.is_file():
        raise ValueError('没有找到附件')
    return value, file


def discard(route, identifier):
    w = wb()
    with w.LOCK:
        folder = path(route, identifier)
        if not folder.is_dir():
            return
        if not (folder / 'draft').is_file():
            raise ValueError('该附件已用于消息，无法移除')
        # The queue owns its inputs from the moment the outbox record is published.
        references = list((w.folder(route) / 'outbox').glob('*.json')) + list((w.folder(route) / 'awaiting-cli').glob('*'))
        for pending in references:
            if pending.is_dir():
                continue
            message = w.read(pending, {})
            message = message.get('message', message)
            if any(item['id'] == identifier for item in message.get('attachments', ())):
                raise ValueError('该附件已用于消息，无法移除')
        meta, file = get(route, identifier, allow_missing_file=True)
        if meta.get('session_id') != w.state(route).get('session_id'):
            raise ValueError('附件属于另一个会话')
        # Older terminal uploads kept an additional copy under upload/.
        if (folder/'upload').is_dir():
            if (folder/'upload').is_symlink():
                raise ValueError('附件路径已变化')
            terminal_path(folder,meta['name']).unlink(missing_ok=True)
            (folder/'upload').rmdir()
        if not meta.get('terminal_upload'):
            file.unlink(missing_ok=True)
        (folder / 'metadata.json').unlink()
        (folder / 'draft').unlink()
        folder.rmdir()


def select(route, identifiers):
    if not isinstance(identifiers, list) or any(not isinstance(i, str) for i in identifiers):
        raise ValueError('附件列表必须是附件 ID 数组')
    values = [get(route, identifier)[0] for identifier in dict.fromkeys(identifiers)]
    import sessions
    import session_service
    original = session_service.legacy_id(sessions.project_id(route)) if route == sessions.project_id(route) else None
    if any((v['session_id'] or original) != wb().state(route).get('session_id') for v in values):
        raise ValueError('附件属于另一个会话，请切回对应会话发送')
    return values


def find(project, session_id, identifier):
    import sessions
    import session_service
    w = wb()
    w.folder(project)
    session_id = session_id or w.state(project).get('session_id')
    for route in sessions.runtimes(project):
        if (path(route, identifier) / 'metadata.json').is_file():
            meta, file = get(route, identifier)
            owner = meta['session_id'] or (session_service.legacy_id(project) if route == project else None)
            if owner == session_id:
                return meta, file
    raise ValueError('此会话中没有找到附件')


def wire(route, message):
    """Read immutable staged bytes only while delivering this one message."""
    if not message.get('attachments'):
        return message
    values = []
    for item in message['attachments']:
        meta, file = get(route, item['id'])
        data = file.read_bytes()
        if meta['sha256'] != hashlib.sha256(data).hexdigest() or meta['sha256'] != item['sha256']:
            raise ValueError('待发送附件已变化，请重新添加：' + meta['name'])
        values.append({**meta, 'data': base64.b64encode(data).decode('ascii')})
    return {**message, 'attachments': values}


def remote_content(control, message):
    """Build Anthropic image blocks and explicit @ file references for native Read."""
    content = [{'type': 'text', 'text': message['text']}] if message.get('text') else []
    for item in message.get('attachments', []):
        identifier, name = item['id'], item['name']
        if not re.fullmatch(r'[a-f0-9]{32}', identifier) or name in ('', '.', '..') or re.search(r'[/\\\x00-\x1f]', name):
            raise ValueError('Invalid attachment filename')
        data = base64.b64decode(item['data'], validate=True)
        if hashlib.sha256(data).hexdigest() != item['sha256']:
            raise ValueError('Attachment integrity check failed')
        image = image_type(data)
        if item['kind'] == 'image':
            if image != item['media_type']:
                raise ValueError('Attachment image type changed')
            content.append({'type': 'image', 'source': {'type': 'base64', 'media_type': image, 'data': item['data']}})
        else:
            directory = control / 'attachments' / identifier
            directory.mkdir(parents=True, exist_ok=True)
            target = directory / name
            if target.is_symlink():
                raise ValueError('Attachment target is a symlink')
            if target.exists() and hashlib.sha256(target.read_bytes()).hexdigest() != item['sha256']:
                raise ValueError('Attachment target changed')
            if not target.exists():
                temporary = directory / ('.' + str(uuid.uuid4()) + '.tmp')
                temporary.write_bytes(data)
                temporary.replace(target)
            content.append({'type': 'text', 'text': '@' + json.dumps(str(target), ensure_ascii=False)})
    return content
