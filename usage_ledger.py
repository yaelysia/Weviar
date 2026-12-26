"""Incremental token ledger from native Claude transcripts, without model calls."""
from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
import sys
from pathlib import Path
import shlex
import sqlite3
import threading
import time
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

try:
    TZ = ZoneInfo('Asia/Shanghai')
except ZoneInfoNotFoundError:
    TZ = timezone(timedelta(hours=8), 'Asia/Shanghai')
COUNTERS = ('input_tokens', 'cache_creation_input_tokens', 'cache_read_input_tokens', 'output_tokens')
LOCK = threading.Lock()
RUNNING = False


def timestamp(value):
    try:return datetime.fromisoformat(value.replace('Z', '+00:00')).timestamp()
    except (AttributeError, TypeError, ValueError):return None


def totals(rows):
    result = {key:sum(row[key] for row in rows) for key in COUNTERS}
    result['total_tokens'] = sum(result.values())
    return result


def periods(now, quota):
    moment = datetime.fromtimestamp(now, TZ)
    today = moment.replace(hour=0, minute=0, second=0, microsecond=0)
    reset = timestamp((quota or {}).get('usage', {}).get('seven_day', {}).get('resets_at'))
    if reset is not None:
        while reset <= now:reset += 7*86400
    return [
        ('cycle', '订阅周周期', reset-7*86400 if reset else now-7*86400, reset or now),
        ('week', '本周一至今', (today-timedelta(days=today.weekday())).timestamp(), now),
        ('today', '今天', today.timestamp(), now),
        ('seven_days', '最近七天', now-7*86400, now),
    ]


def usage_buckets(db, windows, now):
    """Scan each message once, splitting at period starts and Shanghai midnights."""
    starts = {start for _, _, start, _ in windows if start <= now}
    earliest = min(starts)
    midnight = datetime.fromtimestamp(now, TZ).replace(hour=0, minute=0, second=0, microsecond=0)
    while midnight.timestamp() > earliest:
        starts.add(midnight.timestamp())
        midnight -= timedelta(days=1)
    sums = ', '.join(f'SUM({key}) AS {key}' for key in COUNTERS)
    end, upper = now, '<='  # Only the newest bucket includes its upper boundary.
    for start in sorted(starts, reverse=True):
        source = f'FROM messages WHERE stamp >= ? AND stamp {upper} ?'
        sql = f'SELECT model, COUNT(*) AS messages, {sums} {source} GROUP BY model'
        try:
            groups = db.execute(sql, (start, end)).fetchall()
        except sqlite3.OperationalError as error:
            if str(error) != 'integer overflow':
                raise
            # Individual counters fit SQLite, but their sum can need a Python int.
            groups = db.execute(f'SELECT model, 1 AS messages, {", ".join(COUNTERS)} {source}', (start, end))
        day = datetime.fromtimestamp(start, TZ).strftime('%Y-%m-%d')
        for row in groups:
            yield start, day, row
        end, upper = start, '<'


def scan(projects, database, quota=None, now=None):
    """Run on the VPS. Retain counts only; never copy transcript contents."""
    now = time.time() if now is None else now
    root = Path(projects).resolve();database = Path(database)
    database.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    db = sqlite3.connect(database, timeout=60)
    try:
        os.chmod(database, 0o600)
        db.execute('CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY, identity TEXT, offset INTEGER, anchor TEXT)')
        db.execute('CREATE TABLE IF NOT EXISTS profile(id INTEGER PRIMARY KEY, root TEXT)')
        db.execute('BEGIN IMMEDIATE')
        if not db.execute('SELECT 1 FROM profile').fetchone():
            # An old shared cache may already contain counts from multiple profiles.
            mixed = any(root not in Path(path).parents for path, in db.execute('SELECT path FROM files'))
            db.execute('INSERT INTO profile VALUES (1,?)', (None if mixed else str(root),))
        owner = db.execute('SELECT root FROM profile WHERE id=1').fetchone()[0]
        db.commit()
        if owner != str(root):
            db.close()
            suffix = hashlib.sha256(os.fsencode(root)).hexdigest()[:24]
            return scan(root, database.with_name(f'{database.stem}-{suffix}{database.suffix}'), quota, now)
        db.row_factory = sqlite3.Row
        db.execute('CREATE TABLE IF NOT EXISTS messages(id TEXT PRIMARY KEY, stamp REAL, model TEXT, input_tokens INTEGER, cache_creation_input_tokens INTEGER, cache_read_input_tokens INTEGER, output_tokens INTEGER)')
        db.execute('CREATE INDEX IF NOT EXISTS message_stamp ON messages(stamp)')
        db.commit();db.execute('BEGIN IMMEDIATE')
        scanned=read_bytes=invalid=0
        for path in sorted(root.rglob('*.jsonl')):
            # Native files only; a symlink must never widen the collection scope.
            if path.is_symlink() or root not in path.resolve().parents or not path.is_file():continue
            stat=path.stat();identity=f'{stat.st_dev}:{stat.st_ino}'
            previous=db.execute('SELECT * FROM files WHERE path=?',(str(path),)).fetchone()
            offset=previous['offset'] if previous and previous['identity']==identity and stat.st_size>=previous['offset'] else 0
            with path.open('rb') as stream:
                if offset:
                    stream.seek(max(0,offset-256))
                    if hashlib.sha256(stream.read(min(offset,256))).hexdigest()!=previous['anchor']:offset=0
                    elif offset == stat.st_size:
                        scanned += 1
                        continue
                stream.seek(offset)
                while offset < stat.st_size:
                    raw = stream.readline(stat.st_size - offset)
                    if not raw.endswith(b'\n'):break  # Retry a partial append on the next scan.
                    offset += len(raw)
                    read_bytes += len(raw)
                    try:
                        row=json.loads(raw)
                        if row.get('type')!='assistant':continue
                        message=row.get('message') or {};usage=message.get('usage') or {}
                        values=[max(0,int(usage.get(key) or 0)) for key in COUNTERS]
                        if not any(values):continue
                        stamp=timestamp(row.get('timestamp'))
                        identifier=message.get('id') or row.get('requestId') or row.get('uuid')
                        if not isinstance(identifier, str) or not identifier.strip():
                            invalid += 1
                            continue
                        if stamp is None:continue
                        db.execute('''INSERT INTO messages VALUES(?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET
                            stamp=MIN(stamp,excluded.stamp), model=excluded.model,
                            input_tokens=MAX(input_tokens,excluded.input_tokens),
                            cache_creation_input_tokens=MAX(cache_creation_input_tokens,excluded.cache_creation_input_tokens),
                            cache_read_input_tokens=MAX(cache_read_input_tokens,excluded.cache_read_input_tokens),
                            output_tokens=MAX(output_tokens,excluded.output_tokens)''',
                            (identifier,stamp,str(message.get('model') or 'unknown'),*values))
                    except (ValueError, TypeError, AttributeError, OverflowError):invalid+=1
                stream.seek(max(0,offset-256));anchor=hashlib.sha256(stream.read(min(offset,256))).hexdigest()
            db.execute('INSERT OR REPLACE INTO files VALUES(?,?,?,?)',(str(path),identity,offset,anchor));scanned+=1
        db.commit()
        db.execute('BEGIN')  # All report windows share a consistent snapshot.
        earliest=db.execute('SELECT MIN(stamp) FROM messages').fetchone()[0]
        windows = periods(now, quota)
        buckets = list(usage_buckets(db, windows, now))
        result=[]
        for key,label,start,end in windows:
            rows=[]
            models={};days={}
            for stamp,day,row in buckets:
                if stamp < start:continue
                rows.append(row)
                models.setdefault(row['model'],[]).append(row)
                days.setdefault(day,[]).append(row)
            result.append({'id':key,'name':label,'start':datetime.fromtimestamp(start,timezone.utc).isoformat(),
                'end':datetime.fromtimestamp(end,timezone.utc).isoformat(),'messages':sum(r['messages'] for r in rows),**totals(rows),
                'models':[{'model':model,**totals(items)} for model,items in sorted(models.items())],
                'days':[{'day':day,**totals(items)} for day,items in sorted(days.items())],
                'partial_coverage':earliest is None or earliest>start})
        return {'checked_at':datetime.fromtimestamp(now,timezone.utc).isoformat(),'timezone':'Asia/Shanghai',
            'source':'执行设备的 Claude Code 会话日志','earliest_at':datetime.fromtimestamp(earliest,timezone.utc).isoformat() if earliest else None,
            'files':scanned,'bytes_read':read_bytes,'invalid_lines':invalid,'periods':result,'quota':quota}
    finally:db.close()


def cached():
    import workbench as wb
    from cli_updates import process_stamp
    import subscription
    value=wb.read(subscription.cache_path(wb.STATE,'usage-ledger.json'),{})
    if value.get('refreshing') and (not (stamp := process_stamp(value.get('pid'))) or stamp != value.get('process_stamp')):
        return publish({**value,'refreshing':False,'error':'上次统计进程已退出，可重新查询；保留上次结果。'})
    return value


def publish(value):
    import bridge
    import workbench as wb
    import subscription
    bridge.save(subscription.cache_path(wb.STATE,'usage-ledger.json'),value)
    for route in wb.sessions.routes():wb.live.notify(route)
    return value


def refresh():
    """Return immediately; scans are serialized and survive page navigation."""
    global RUNNING
    from cli_updates import process_stamp
    with LOCK:
        if RUNNING:return cached()
        RUNNING=True
        publish({**cached(),'refreshing':True,'error':None,'started_at':datetime.now(timezone.utc).isoformat(),
            'pid':os.getpid(),'process_stamp':process_stamp(os.getpid())})
    def run():
        global RUNNING
        import bridge
        import subscription
        import workbench as wb
        try:
            quota=wb.read(subscription.cache_path(wb.STATE),{})
            quota_error=None
            try:quota=subscription.query(wb.STATE)
            except Exception as error:quota_error=str(error)
            source=Path(__file__).read_text(encoding='utf-8')
            bootstrap=("import json,sys,os; from pathlib import Path; x=json.load(sys.stdin); "
                       "scope={'__name__':'usage_ledger'};exec(compile(x['source'],'usage_ledger.py','exec'),scope);"
                       "home=Path.home(); config=Path(os.environ.get('CLAUDE_CONFIG_DIR') or home/'.claude');"
                       "print(json.dumps(scope['scan'](str(config/'projects'),str(home/'.cache/claude-workbench/token-usage.sqlite'),x['quota'])))")
            command = ([sys.executable, '-c', bootstrap] if wb.NODE_STATE else
                       bridge.SSH+[wb.legacy_ssh_host(wb.STATE),'python3 -c '+shlex.quote(bootstrap)])
            report=json.loads(bridge.command(command,
                data=json.dumps({'source':source,'quota':quota}).encode(),timeout=180).stdout)
            publish({'refreshing':False,'report':report,'quota_error':quota_error})
        except Exception as error:publish({**cached(),'refreshing':False,'error':str(error)})
        finally:
            with LOCK:RUNNING=False
    threading.Thread(target=run,name='native-token-ledger',daemon=True).start()
    return cached()
