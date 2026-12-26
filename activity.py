"""Incremental native tool/task index on the existing Linux runtime filesystem."""
from contextlib import contextmanager
from collections import OrderedDict
from datetime import datetime, timezone
import base64
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import threading
import time

import attachments
import wevia_native_journal

LOCKS = {}
INDEX_VERSION = '4'
PAGE_CHARS = 16000
IMAGE_BYTES = 16 << 20
IMAGE_CACHE_BYTES = 32 << 20
IMAGE_IDLE_SECONDS = 120
IMAGE_CACHE = OrderedDict()
IMAGE_LOCK = threading.Lock()
IMAGE_READS = threading.BoundedSemaphore(2)


def wb():
    import workbench
    return workbench


@contextmanager
def database(route):
    connection = sqlite3.connect(wb().runtime_folder(route) / 'activity.sqlite', timeout=15)
    connection.row_factory = sqlite3.Row
    connection.executescript('''
        CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE IF NOT EXISTS tools (
            session TEXT, id TEXT, name TEXT, native_uuid TEXT, input TEXT, output TEXT,
            status TEXT, started TEXT, finished TEXT, duration REAL, exit_code INTEGER,
            PRIMARY KEY(session,id));
        CREATE TABLE IF NOT EXISTS tasks (
            session TEXT, id TEXT, run_id TEXT NOT NULL, description TEXT, kind TEXT, status TEXT,
            parent TEXT, tool_id TEXT, detail TEXT, updated TEXT,
            PRIMARY KEY(session,id,run_id));
        CREATE TABLE IF NOT EXISTS input_receipts (id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS output_pages (
            session TEXT, id TEXT, page INTEGER, text TEXT NOT NULL,
            PRIMARY KEY(session,id,page)) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS output_meta (
            session TEXT, id TEXT, length INTEGER NOT NULL, detail TEXT,
            PRIMARY KEY(session,id)) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS contexts (session TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE IF NOT EXISTS native_catalog (session TEXT PRIMARY KEY, value TEXT);
    ''')
    try:
        yield connection
        connection.commit()
    finally:
        connection.close()


def confirm_input(route, identifier):
    with database(route) as db:
        db.execute('INSERT OR IGNORE INTO input_receipts VALUES (?)',(identifier,))


def with_input_receipts(route, messages):
    ids=[row['id'] for row in messages if row.get('delivery')=='queued']
    if not ids:return messages
    w=wb();confirmed=set()
    if (w.runtime_folder(route)/'activity.sqlite').is_file():
        with database(route) as db:
            placeholders=','.join('?' for _ in ids)
            confirmed={r[0] for r in db.execute('SELECT id FROM input_receipts WHERE id IN ('+placeholders+')',ids)}
    records={}
    for key in ids:
        if key not in confirmed:
            path=w.folder(route)/'awaiting-cli'/key
            record=w.read_cached(path)
            if record is not None or path.is_file():
                records[key] = record or {}
            elif (w.folder(route)/'failed-input'/key).is_file():
                records[key] = {'delivery_state':'failed'}
    return [{**row,'cli_confirmed':True,'delivery_state':'confirmed'} if row['id'] in confirmed else
            {**row,'delivery_state':records[row['id']].get('delivery_state','legacy_unverified')}
            if row['id'] in records else row for row in messages]


def timestamp(event):
    return event.get('timestamp') or datetime.now(timezone.utc).isoformat()


def output_text(content, omit_images=False):
    if isinstance(content,str):return content
    if isinstance(content,list):
        return '\n'.join(b['text'] if isinstance(b,dict) and 'text' in b else json.dumps(b,ensure_ascii=False)
                         for b in content if not (omit_images and image_sources([b])))
    return json.dumps(content,ensure_ascii=False,indent=2)


def store_pages(db, session, identifier, text, detail=None):
    key=(session,identifier)
    db.execute('DELETE FROM output_pages WHERE session=? AND id=?',key)
    db.executemany('INSERT INTO output_pages VALUES (?,?,?,?)',
                   ((*key,pos//PAGE_CHARS,text[pos:pos+PAGE_CHARS]) for pos in range(0,len(text),PAGE_CHARS)))
    db.execute('INSERT OR REPLACE INTO output_meta VALUES (?,?,?,?)',
               (*key,len(text),json.dumps(detail,ensure_ascii=False) if detail is not None else None))


def output_page(db, key, length, offset, count):
    end=min(offset+count,length)
    rows=db.execute('SELECT text FROM output_pages WHERE session=? AND id=? AND page BETWEEN ? AND ? ORDER BY page',
                    (*key,offset//PAGE_CHARS,(end-1)//PAGE_CHARS)) if offset<end else ()
    text=''.join(row[0] for row in rows)
    start=offset%PAGE_CHARS
    return {'output':text[start:start+count],'offset':offset,'next_offset':end,'eof':end>=length}


def image_sources(content):
    if not isinstance(content,list):
        return []
    return [block['source'] for block in content
            if isinstance(block,dict) and block.get('type')=='image'
            and isinstance(block.get('source'),dict) and block['source'].get('type')=='base64'
            and isinstance(block['source'].get('data'),str)]


def observe(db, event, fallback=None, log_offset=None):
    kind, subtype = event.get('type'), event.get('subtype')
    if kind not in ('assistant', 'user', 'system', 'tool_progress', 'control_response'):
        return False
    session = event.get('session_id') or fallback or ''
    at = timestamp(event)
    changed = False
    info = {}
    if kind == 'system' and subtype == 'init':
        info = {k: event[k] for k in ('tools', 'mcp_servers', 'plugins', 'skills', 'model', 'claude_code_version', 'capabilities') if k in event}
    elif kind == 'system' and subtype in ('commands_changed', 'skills_changed'):
        info = {k: event[k] for k in ('commands', 'skills') if k in event}
    elif kind == 'control_response':
        response = event.get('response', {})
        value = response.get('response', {})
        if response.get('subtype') == 'success':
            info = {k: value[k] for k in ('models', 'commands', 'agents', 'plugins', 'claude_code_version') if k in value}
    if info:
        previous = db.execute('SELECT value FROM native_catalog WHERE session=?', (session,)).fetchone()
        value = {**(json.loads(previous[0]) if previous else {}), **info}
        db.execute('INSERT OR REPLACE INTO native_catalog VALUES (?,?)', (session, json.dumps(value, ensure_ascii=False)))
        changed = True
    if kind in ('assistant', 'user'):
        message = event.get('message', {})
        usage = message.get('usage')
        if kind == 'assistant' and usage:
            total = sum(usage.get(k, 0) or 0 for k in ('input_tokens', 'cache_read_input_tokens', 'cache_creation_input_tokens'))
            db.execute('INSERT OR REPLACE INTO contexts VALUES (?,?)', (session, json.dumps(
                {'totalTokens': total, 'source': 'last_response', 'approximate': True, 'at': at, 'model': message.get('model'), 'usage': usage})))
            changed = True
        content = message.get('content', [])
        for block in content if isinstance(content, list) else []:
            if block.get('type') == 'tool_use':
                db.execute('''INSERT INTO tools(session,id,name,native_uuid,input,status,started)
                    VALUES (?,?,?,?,?,'running',?) ON CONFLICT(session,id) DO UPDATE SET
                    name=excluded.name,native_uuid=excluded.native_uuid,input=excluded.input,
                    started=COALESCE(tools.started,excluded.started)''',
                    (session, block['id'], block.get('name', ''), event.get('uuid'), json.dumps(block.get('input', {}), ensure_ascii=False), at))
                changed = True
            elif block.get('type') == 'tool_result':
                identifier = block.get('tool_use_id')
                result = event.get('tool_use_result') or {}
                result = result if isinstance(result, dict) else {}
                duration = result.get('duration_ms', result.get('durationMs', result.get('elapsed_time_ms')))
                code = result.get('exit_code', result.get('exitCode'))
                db.execute('''INSERT INTO tools(session,id,name,output,status,finished,duration,exit_code)
                    VALUES (?,?,'',?,?,?,?,?) ON CONFLICT(session,id) DO UPDATE SET
                    output=excluded.output,status=excluded.status,finished=excluded.finished,
                    duration=excluded.duration,exit_code=excluded.exit_code''',
                    (session, identifier, None,
                     'failed' if block.get('is_error') else 'completed', at, duration, code))
                images = image_sources(block.get('content'))
                detail = {'image_offset':log_offset,'image_count':len(images)} if images and log_offset is not None else None
                store_pages(db,session,identifier,output_text(block.get('content'),omit_images=bool(detail)),detail)
                changed = True
    elif kind == 'tool_progress':
        identifier = event['tool_use_id']
        if event.get('heartbeat'):
            identifier = re.sub(r'-heartbeat-\d+$', '', identifier)
        seconds = event.get('elapsed_time_seconds')
        duration = seconds * 1000 if isinstance(seconds, (int, float)) else None
        db.execute('''INSERT INTO tools(session,id,name,status,started,duration)
            VALUES (?,?,?,'running',?,?) ON CONFLICT(session,id) DO UPDATE SET
            name=CASE WHEN tools.name='' THEN excluded.name ELSE tools.name END,
            duration=CASE WHEN tools.status='running' THEN excluded.duration ELSE tools.duration END''',
            (session, identifier, event.get('tool_name', ''), at, duration))
        changed = True
    elif subtype == 'background_tasks_changed':
        for task in event.get('tasks', []):
            changed = observe(db, {**event, **task, 'subtype': 'task_started', 'tasks': []}, session) or changed
    elif subtype in ('task_started', 'task_progress', 'task_notification', 'task_updated'):
        if subtype == 'task_updated':
            event = {**event, **event.get('patch', {})}
        identifier = event.get('task_id')
        if identifier:
            previous = db.execute('SELECT run_id FROM tasks WHERE session=? AND id=? ORDER BY rowid DESC LIMIT 1', (session,identifier)).fetchone()
            run_id = event.get('run_id') or (previous[0] if previous else '')
            existing = db.execute('SELECT detail,status FROM tasks WHERE session=? AND id=? AND run_id=?', (session,identifier,run_id)).fetchone()
            status = event.get('status') or (existing[1] if existing and subtype != 'task_started' else 'running')
            detail = {**(json.loads(existing[0]) if existing else {}), **event}
            db.execute('''INSERT INTO tasks VALUES (?,?,?,?,?,?,?,?,?,?)
                ON CONFLICT(session,id,run_id) DO UPDATE SET
                description=CASE WHEN excluded.description!='' THEN excluded.description ELSE tasks.description END,
                kind=COALESCE(excluded.kind,tasks.kind),status=excluded.status,
                parent=COALESCE(excluded.parent,tasks.parent),tool_id=COALESCE(excluded.tool_id,tasks.tool_id),
                detail=excluded.detail,updated=excluded.updated''',
                (session, identifier, run_id, event.get('description') or event.get('summary') or '',
                 event.get('task_type'), status, event.get('parent_task_id'), event.get('tool_use_id'), json.dumps(detail, ensure_ascii=False), at))
            changed = True
    return changed


def source_events(stream, offset, end):
    stream.seek(offset)
    session = None
    while stream.tell() < end:
        at = stream.tell()
        line = stream.readline()
        if not line.endswith(b'\n'):
            break
        try:
            event = json.loads(line)
        except ValueError:
            yield (), stream.tell()
            continue
        if not isinstance(event, dict):
            yield (), stream.tell()
            continue
        session = event.get('session_id') or session
        yield ((at, session, event),), stream.tell()


def scan(route):
    source = wb().folder(route) / 'stream.jsonl'
    if not source.exists():
        return
    with LOCKS.setdefault(route, threading.Lock()), database(route) as db:
        version = db.execute("SELECT value FROM meta WHERE key='version'").fetchone()
        if not version or version[0] != INDEX_VERSION:
            for table in ('meta', 'tools', 'tasks', 'contexts', 'native_catalog','output_pages','output_meta'):
                db.execute('DELETE FROM ' + table)
            db.execute("INSERT INTO meta VALUES ('version',?)", (INDEX_VERSION,))
        row = db.execute("SELECT value FROM meta WHERE key='offset'").fetchone()
        offset = int(row[0]) if row else 0
        end = source.stat().st_size
        if offset >= end:
            return
        changed = False
        fallback = wb().state(route).get('session_id')
        with source.open('rb') as stream:
            pages = wevia_native_journal.activity_events(stream, offset, end)
            if pages is None:
                pages = source_events(stream, offset, end)
            for records, offset in pages:
                for at, session, event in records:
                    changed = observe(db, event, session or fallback, at) or changed
        db.execute("INSERT OR REPLACE INTO meta VALUES ('offset',?)", (str(offset),))
    if changed:
        wb().bridge.save(wb().folder(route) / 'activity-stamp.json', {'offset': offset})
        wb().live.notify(route)


def snapshot(route, session_id=None, *, turn_start=None):
    if not (wb().runtime_folder(route) / 'activity.sqlite').exists():
        return {'tools': [], 'tasks': [], 'context': None, 'native': {}}
    session_id = session_id or wb().state(route).get('session_id') or ''
    with database(route) as db:
        fields = 'SELECT session,id,name,native_uuid,status,started,finished,duration,exit_code FROM tools '
        if turn_start is None:
            tools = [dict(row) for row in db.execute(fields+'WHERE session=? ORDER BY rowid DESC LIMIT 100', (session_id,))]
        else:
            # Fetch small inputs only for the displayed rows. Large edits and
            # output stay on the detail endpoint, even during a long turn.
            tools = [dict(row) for row in db.execute('''SELECT id,name,status,duration,exit_code,turn_count,
                CASE WHEN length(CAST(input AS BLOB)) <= 8192 THEN input END AS hint_input
                FROM tools JOIN (SELECT rowid AS selected, COUNT(*) OVER () AS turn_count
                FROM tools WHERE session=? AND rowid >=
                (SELECT rowid FROM tools WHERE session=? AND id=?) ORDER BY rowid DESC LIMIT 30)
                ON tools.rowid=selected ORDER BY selected DESC''',
                (session_id,session_id,turn_start))]
        tasks = [dict(row) for row in db.execute('''SELECT t.* FROM tasks t WHERE session=? AND NOT EXISTS
            (SELECT 1 FROM tasks newer WHERE newer.session=t.session AND newer.id=t.id AND newer.rowid>t.rowid)
            ORDER BY updated DESC LIMIT 100''', (session_id,))]
        context = db.execute('SELECT value FROM contexts WHERE session=?', (session_id,)).fetchone()
        catalog = db.execute('SELECT value FROM native_catalog WHERE session=?', (session_id,)).fetchone()
    for row in tasks:
        row['detail'] = json.loads(row['detail'])
    return {'tools': tools, 'tasks': tasks, 'context': json.loads(context[0]) if context else None, 'native': json.loads(catalog[0]) if catalog else {}}


def native(route):
    with database(route) as db:
        row = db.execute('SELECT value FROM native_catalog WHERE session=?', (wb().state(route).get('session_id') or '',)).fetchone()
    return json.loads(row[0]) if row else {}


def save_native(route, value):
    with LOCKS.setdefault(route, threading.Lock()), database(route) as db:
        db.execute('INSERT OR REPLACE INTO native_catalog VALUES (?,?)', (wb().state(route).get('session_id') or '', json.dumps(value, ensure_ascii=False)))
    wb().bridge.save(wb().folder(route) / 'activity-stamp.json', {'at': wb().now()})
    wb().live.notify(route)


def tool(route, identifier, session_id=None, offset=0, max_chars=16000):
    session_id = session_id or wb().state(route).get('session_id') or ''
    if type(offset) is not int or offset < 0 or type(max_chars) is not int or not 1 <= max_chars <= 65536:
        raise ValueError('工具输出分页参数无效')
    key=(session_id, identifier)
    with database(route) as db:
        row=db.execute('SELECT session,id,name,native_uuid,input,status,started,finished,duration,exit_code FROM tools WHERE session=? AND id=?',key).fetchone()
        if row is None:raise ValueError('没有找到这次工具调用')
        meta=db.execute('SELECT length,detail FROM output_meta WHERE session=? AND id=?',key).fetchone()
        detail = json.loads(meta['detail']) if meta and meta['detail'] else {}
        if meta is None:
            # Convert older indexes on first access; later reads select only pages.
            old=db.execute('SELECT output FROM tools WHERE session=? AND id=?',key).fetchone()[0]
            text=output_text(json.loads(old).get('content','')) if old else ''
            if old:
                store_pages(db,*key,text)
                db.execute('UPDATE tools SET output=NULL WHERE session=? AND id=?',key)
            length=len(text)
        else:length=meta[0]
        return {**dict(row),'input':json.loads(row['input'] or '{}'),'image_count':detail.get('image_count',0),
                **output_page(db,key,length,offset,max_chars)}


def _image_reference(route, session_id, identifier, index):
    with database(route) as db:
        row = db.execute('SELECT detail FROM output_meta WHERE session=? AND id=?',(session_id,identifier)).fetchone()
    detail = json.loads(row['detail']) if row and row['detail'] else {}
    if type(index) is not int or not 0<=index<detail.get('image_count',0):
        raise ValueError('没有找到这张工具输出图片')
    path = wb().folder(route)/'stream.jsonl'
    stat = path.stat()
    return path, detail['image_offset'], (stat.st_dev, stat.st_ino, detail['image_offset'], detail['image_count']), stat


def _read_image(path, offset, session_id, identifier, index, maximum=None):
    with path.open('rb') as stream:
        stream.seek(offset)
        # The ordinary browser path keeps its existing behavior. MCP reads
        # bound the journal record before JSON parsing and Base64 decoding.
        record = stream.readline((64 << 20) + 1 if maximum is not None else -1)
        end = stream.tell()
    if maximum is not None and len(record) > 64 << 20:
        raise ValueError('图片所在记录超过 64 MiB 读取上限')
    event = json.loads(record)
    if event.get('session_id', session_id)==session_id:
        for block in event['message']['content']:
            if block.get('type')=='tool_result' and block.get('tool_use_id')==identifier:
                images = image_sources(block.get('content'))
                if index<len(images):
                    encoded = images[index]['data']
                    if maximum is not None and len(encoded) > ((maximum + 2) // 3) * 4:
                        raise ValueError(f'工具图片超过 {maximum >> 20} MiB 上限，请使用 agent.claude.tool_image_read 分片读取')
                    raw = base64.b64decode(encoded,validate=True)
                    if maximum is not None and len(raw) > maximum:
                        raise ValueError(f'工具图片超过 {maximum >> 20} MiB 上限，请使用 agent.claude.tool_image_read 分片读取')
                    kind = attachments.image_type(raw)
                    if kind:
                        return raw,kind,end
    raise ValueError('没有找到有效的工具输出图片')


def tool_image(route, session_id, identifier, index, maximum=None):
    path, offset, _, _ = _image_reference(route, session_id, identifier, index)
    with _image_reader(maximum is not None):
        raw, kind, _ = _read_image(path, offset, session_id, identifier, index, maximum)
    return raw, kind


@contextmanager
def _image_reader(bounded=True):
    if bounded and not IMAGE_READS.acquire(blocking=False):
        raise ValueError('图片读取繁忙，请稍后重试')
    try:
        yield
    finally:
        if bounded:
            IMAGE_READS.release()


def _image_record_end(path, end):
    with path.open('rb') as stream:
        stream.seek(end - 1)
        return stream.read(1) == b'\n'


def _cached_image(key, path, source, revision, captured_at):
    now = time.monotonic()
    with IMAGE_LOCK:
        for old in [key for key, value in IMAGE_CACHE.items() if now - value['used'] >= IMAGE_IDLE_SECONDS]:
            del IMAGE_CACHE[old]
        cached = IMAGE_CACHE.get(key)
        stamp = dict(cached) if cached else None
    # No filesystem or database I/O holds the shared cache lock. Refresh stat
    # after looking up the entry, so a concurrent capture cannot make an older
    # pre-lock observation invalidate a newer, still-valid snapshot.
    if cached:
        stat = path.stat()
        valid = source == stamp['source'] and source[:2] == (stat.st_dev, stat.st_ino) and stat.st_size >= stamp['end'] and (
            stat.st_mtime_ns == stamp['modified'] or
            (stat.st_size > stamp['observed_size'] and _image_record_end(path,stamp['end'])))
        if valid:
            if revision is not None and revision != stamp['revision']:
                raise ValueError('图片内容版本不匹配，请从头读取')
            with IMAGE_LOCK:
                if IMAGE_CACHE.get(key) is cached:
                    cached.update(used=time.monotonic(), observed_size=stat.st_size, modified=stat.st_mtime_ns)
                    IMAGE_CACHE.move_to_end(key)
            return stamp
        with IMAGE_LOCK:
            if IMAGE_CACHE.get(key) is cached:
                if cached['captured_at'] >= captured_at:
                    raise ValueError('图片来源在并发读取时变化，请重新读取')
                del IMAGE_CACHE[key]
    if revision is not None:
        raise ValueError('图片快照已过期或来源已变化，请从头读取')
    return None


def tool_image_chunk(route, session_id, identifier, index, offset=0, limit=65536, revision=None):
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 65536:
        raise ValueError('图片读取位置或长度无效')
    if revision is not None and (not isinstance(revision, str) or not re.fullmatch('[a-f0-9]{64}', revision)):
        raise ValueError('图片内容版本无效')
    if offset and revision is None:
        raise ValueError('图片续读须保留首块返回的 revision')
    # Resolve the session/tool entry on every page. A cache never grants access
    # to a different route or to a removed/replaced journal object.
    # Order captures before their first source observation, independently from
    # LRU access times. A delayed reader must not evict a newer published image.
    captured_at = time.monotonic_ns()
    path, position, source, stat = _image_reference(route, session_id, identifier, index)
    key = (str(path.resolve()), session_id, identifier, index)
    cached = _cached_image(key, path, source, revision, captured_at)
    if cached is None:
        with _image_reader():
            raw, kind, end = _read_image(path, position, session_id, identifier, index, IMAGE_BYTES)
            _, _, current, current_stat = _image_reference(route, session_id, identifier, index)
            if current != source or current_stat.st_size < end or (current_stat.st_mtime_ns != stat.st_mtime_ns and (
                    current_stat.st_size <= stat.st_size or not _image_record_end(path,end))):
                raise ValueError('图片来源在读取时变化，请重新读取')
            stat = current_stat
            cached = {'source':source, 'raw':raw, 'media_type':kind, 'revision':hashlib.sha256(raw).hexdigest(), 'end':end,
                      'used':time.monotonic(), 'observed_size':stat.st_size, 'modified':stat.st_mtime_ns,
                      'captured_at':captured_at}
            with IMAGE_LOCK:
                current = IMAGE_CACHE.get(key)
                if current and current['captured_at'] >= captured_at:
                    if current['source'] != source or current['revision'] != cached['revision']:
                        raise ValueError('图片来源在并发读取时变化，请重新读取')
                    cached = current
                    cached['used'] = time.monotonic()
                    IMAGE_CACHE.move_to_end(key)
                else:
                    IMAGE_CACHE.pop(key, None)
                    while IMAGE_CACHE and (len(IMAGE_CACHE) >= 8 or sum(len(v['raw']) for v in IMAGE_CACHE.values()) + len(raw) > IMAGE_CACHE_BYTES):
                        IMAGE_CACHE.popitem(last=False)
                    IMAGE_CACHE[key] = cached
    raw = cached['raw']
    if offset > len(raw):
        raise ValueError('图片读取位置超出末尾')
    end = min(offset + limit, len(raw))
    return {'data':base64.b64encode(raw[offset:end]).decode('ascii'), 'encoding':'base64',
            'media_type':cached['media_type'], 'revision':cached['revision'], 'size':len(raw),
            'offset':offset, 'next_offset':end, 'more':end < len(raw)}


def historical_tool(route, session, identifier, offset, fetch):
    if type(offset) is not int or offset<0:raise ValueError('工具输出分页参数无效')
    key=('history:'+session,identifier)
    with database(route) as db:
        meta=db.execute('SELECT length,detail FROM output_meta WHERE session=? AND id=?',key).fetchone()
        if meta:return {**json.loads(meta['detail']),**output_page(db,key,meta['length'],offset,PAGE_CHARS)}
    value=dict(fetch())
    text=json.dumps(value.pop('output'),ensure_ascii=False,indent=2)
    if value.get('status') in ('completed','failed'):
        with database(route) as db:
            store_pages(db,*key,text,value)
            return {**value,**output_page(db,key,len(text),offset,PAGE_CHARS)}
    end=min(offset+PAGE_CHARS,len(text))
    return {**value,'output':text[offset:end],'offset':offset,'next_offset':end,'eof':end==len(text)}
