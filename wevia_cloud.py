"""Node-local cloud traffic policy and durable per-transfer accounting."""
from contextlib import closing
from datetime import datetime, timedelta, timezone
from functools import cache
from pathlib import Path
import json
import os
import re
import sqlite3
import time

import wevia_native_storage

FIELDS = ('upload_limit', 'download_limit', 'upload_rate', 'download_rate', 'upload_day_limit', 'download_day_limit')
# Keep values exact in both Python and browser JSON.
MAX_VALUE = 2 ** 53 - 1


def month(now):
    return datetime.fromtimestamp(now, timezone.utc).strftime('%Y-%m')


def scope(source, destination):
    result = []
    for location, direction in ((source, 'download'), (destination, 'upload')):
        key = (location or {}).get('source', '')
        if key.startswith('remote/') and key[7:]:
            result.append((key[7:], direction))
    return result


def default_policy():
    return {**dict.fromkeys(FIELDS), 'zone': 'UTC+00:00', 'reset': '00:00'}


def normalize_policy(value):
    # Read old monthly-only policies without losing the saved rate limits.
    if (not isinstance(value, dict) or not set(FIELDS[:4]).issubset(value)
            or set(value) - {*FIELDS, 'zone', 'reset'}):
        raise ValueError('云盘限制参数无效。')
    policy = {**default_policy(), **value}
    for key in FIELDS:
        number = policy[key]
        if number is not None and (type(number) is not int or
                not (1 if key.endswith('_rate') else 0) <= number <= MAX_VALUE):
            raise ValueError('限额需为非负整数、限速需为正整数；不限时留空。')
    zone, reset = policy['zone'], policy['reset']
    match = re.fullmatch(r'UTC([+-])(\d{2}):([0-5]\d)', zone) if isinstance(zone, str) else None
    if not match:
        raise ValueError('统计时区必须是 UTC 固定偏移。')
    offset = (int(match[2]) * 60 + int(match[3])) * (1 if match[1] == '+' else -1)
    if not -720 <= offset <= 840:
        raise ValueError('统计时区超出 UTC-12:00 至 UTC+14:00。')
    if not isinstance(reset, str) or not re.fullmatch(r'(?:[01]\d|2[0-3]):[0-5]\d', reset):
        raise ValueError('重置时刻必须为 HH:MM。')
    return policy


def period_bounds(now, policy):
    """Logical local day and month, both starting at the chosen reset time.

    Integer UTC minute boundaries let old samples be regrouped when the user
    changes an offset or reset time, without resetting the measured usage.
    """
    zone = policy['zone']
    offset = (int(zone[4:6]) * 60 + int(zone[7:9])) * (1 if zone[3] == '+' else -1)
    reset = int(policy['reset'][:2]) * 60 + int(policy['reset'][3:])
    shift = offset - reset
    logical = datetime.fromtimestamp(now + 60 * shift, timezone.utc)
    midnight = logical.replace(hour=0, minute=0, second=0, microsecond=0)
    day_start = int(midnight.timestamp() // 60) - shift
    month_start = int(midnight.replace(day=1).timestamp() // 60) - shift
    return logical, day_start, month_start


def quota_fields(value):
    if not isinstance(value, dict):
        raise ValueError('云盘未返回有效容量。')
    result = {}
    for key in ('total', 'used', 'free', 'trashed', 'other'):
        number = value.get(key)
        if type(number) is int and 0 <= number <= MAX_VALUE:
            result[key] = number
    # Some providers report a total and usage without a separate free field.
    # Separate trash or other storage may also consume the quota.
    if ('free' not in result and result.get('total', 0) > 0 and 'used' in result
            and not (result.get('trashed') or result.get('other'))):
        result['free'] = max(0, result['total'] - result['used'])
        result['free_estimated'] = True
    return result


@cache
def _sql(name):
    # The source node reads the same statements embedded in the packaged Rust node.
    return (Path(__file__).resolve().parent / 'terminal-prototype/src/storage/cloud' / name).read_text(encoding='utf-8')


def timed_uncertain(db, remote, direction, first, last, period):
    return db.execute(_sql('timed_uncertain.sql'), (remote, direction, first, last, period)).fetchone()[0]


def network_bytes(event):
    stats = event.get('stats') if isinstance(event, dict) else None
    if not isinstance(stats, dict):
        return None
    count = stats.get('bytes')
    if type(count) is not int or not 0 <= count <= MAX_VALUE:
        return None
    # Exclude server-side traffic, but charge retries and pending assistance.
    for key, sign in (('serverSideCopyBytes', -1), ('serverSideMoveBytes', -1),
                      ('retryBytes', 1), ('pendingAssistanceBytes', 1)):
        if key in stats:
            amount = stats[key]
            if type(amount) is int and 0 < amount <= (1 << 64) - 1:
                count = max(0, count + sign * amount)
    return count if count <= MAX_VALUE else None


def measure(lines):
    return active_stats(lines)[0]


_decode = json.JSONDecoder().decode


def sample(line):
    try:
        # Rclone emits UTF-8 JSON objects. Keep encoding detection for legacy logs.
        if type(line) is bytes and line.startswith(b'{"'):
            event = _decode(line.decode('utf-8', 'surrogatepass'))
        else:
            event = json.loads(line)
    except (ValueError, UnicodeError):
        return None
    count = network_bytes(event)
    marker = isinstance(event, dict) and type(event.get('weviaCloudAttempt')) is int
    return (event, count, marker) if count is not None or marker else None


def sample_speed(event):
    rate = event['stats'].get('speed')
    return int(rate) if type(rate) in (int, float) and 0 <= rate <= MAX_VALUE else None


def active_stats(lines):
    count = last = None
    base = 0
    for line in lines:
        if point := sample(line):
            event, value, marker = point
            if marker:
                base = count or 0
            if value is not None:
                last = event
                if count is None or base + value > count:
                    count = base + value
    return count, sample_speed(last) if last else None


def measure_file(path):
    try:
        with path.open('rb') as stream:
            native = wevia_native_storage.scan_traffic(stream, 0, None, 0, 0, finished=True)
            if native is not None:
                return native['count']
            return measure(stream)
    except OSError:
        return None


def event_minute(event, created, now):
    value = event.get('time')
    if isinstance(value, str):
        try:
            # Go writes RFC3339 with variable fractional precision. Python
            # 3.10 accepts only 3 or 6 digits; buckets need whole seconds.
            value = re.sub(r'(?<=:\d\d)\.\d+', '', value, count=1)
            stamp = datetime.fromisoformat(value.replace('Z', '+00:00'))
            if stamp.tzinfo is not None:
                return int(min(max(stamp.timestamp(), created), now) // 60), True
        except (ValueError, OverflowError, OSError):
            pass
    # Older/fake logs may not contain a timestamp. Do not pretend to know
    # a precise daily split; use the known job start and mark the estimate.
    return int(created // 60), False


class TrafficScan:
    """Read each append-only Rclone stats log once, retaining minute deltas."""
    def __init__(self):
        self.offset = 0
        self.attempt_base = 0
        self.identity = None
        self.count = None
        self.speed = None
        self.buckets = {}
        self.uncertain = False

    def read(self, path, created, now):
        try:
            with path.open('rb') as stream:
                info = os.fstat(stream.fileno())
                identity = (info.st_dev, info.st_ino)
                if self.identity != identity or info.st_size < self.offset:
                    self.__init__()
                    self.identity = identity
                if info.st_size == self.offset:
                    return self
                native = None if self.attempt_base else wevia_native_storage.scan_traffic(
                    stream, self.offset, self.count, created, now)
                if native is not None:
                    self.offset = native['offset']
                    self.attempt_base = native.get('attempt_base', 0)
                    if native['count'] is not None:
                        self.count, self.speed = native['count'], native['speed']
                    for minute, amount in native['buckets'].items():
                        minute = int(minute)
                        self.buckets[minute] = self.buckets.get(minute, 0) + amount
                    self.uncertain |= native['uncertain']
                    return self
                stream.seek(self.offset)
                while True:
                    line = stream.readline()
                    if not line or not line.endswith(b'\n'):
                        break
                    self.offset = stream.tell()
                    point = sample(line)
                    if point is None:
                        continue
                    event, count, marker = point
                    if marker:
                        self.attempt_base = self.count or 0
                    if count is None:
                        continue
                    if count == 0 and (self.count or 0) > self.attempt_base:
                        self.uncertain = True
                    count += self.attempt_base
                    self.speed = sample_speed(event)
                    delta = max(0, count - (self.count or 0))
                    self.count = max(count, self.count or 0)
                    if delta:
                        minute, exact = event_minute(event, created, now)
                        self.buckets[minute] = self.buckets.get(minute, 0) + delta
                        self.uncertain |= not exact
        except OSError:
            pass
        return self


class Ledger:
    def __init__(self, state):
        self.path = state / 'cloud-traffic.sqlite'
        self.scans = {}

    def open(self):
        db = sqlite3.connect(self.path)
        try:
            db.executescript(_sql('schema.sql'))
            if 'timed' not in {row[1] for row in db.execute('PRAGMA table_info(traffic)')}:
                db.execute('ALTER TABLE traffic ADD COLUMN timed INTEGER NOT NULL DEFAULT 0')
        except Exception:
            db.close()
            raise
        return db

    def save(self, remote, value):
        value = normalize_policy(value)
        with closing(self.open()) as db, db:
            db.execute('INSERT OR REPLACE INTO policy VALUES (?, ?)', (remote, json.dumps(value)))

    @staticmethod
    def policies(db):
        return {name: normalize_policy(json.loads(value)) for name, value in db.execute('SELECT remote,value FROM policy')}

    def scan(self, job, folder, now):
        identifier = job['id']
        created = job.get('created')
        # An earlier wall time in the same billing minute still identifies that
        # minute. Old month-only receipts cannot supply a daily split.
        if type(created) not in (float, int) or not 0 <= created // 60 <= now // 60:
            return None
        scanner = self.scans.setdefault(identifier, TrafficScan())
        scanner.read(folder / identifier / 'transfer.log', min(created, now), now)
        scanner.uncertain |= created > now
        return scanner

    def settle(self, db, jobs, folder, now):
        # Keep receipts independent of the UI's bounded transfer history.
        for job in jobs:
            if job.get('phase') == 'running' or not job.get('cloud_month'):
                continue
            remotes = scope(job.get('source'), job.get('destination'))
            if not remotes:
                continue
            try:
                metadata = (folder / job['id'] / 'transfer.log').stat()
                stamp = f'{metadata.st_size}:{metadata.st_mtime_ns}'
            except OSError:
                stamp = None
            resumable = job.get('lifetime_version') == 1 or (job.get('failure') or {}).get('code') == 'interrupted'
            stored = db.execute(_sql('settlement.sql'), (job['id'], stamp if resumable else None)).fetchone()
            if stored and stored[2]:
                self.scans.pop(job['id'], None)
                continue
            scanner = self.scan(job, folder, now)
            readings = (job.get('cloud_bytes'), stored and stored[0], scanner and scanner.count)
            count = max((n for n in readings if n is not None), default=None)
            buckets = dict(scanner.buckets) if scanner else {}
            # Preserve an existing worker receipt even if a log was lost or
            # the older worker had already measured more bytes.
            missing = (count or 0) - sum(buckets.values())
            if scanner and missing > 0:
                minute = int(job['created'] // 60)
                buckets[minute] = buckets.get(minute, 0) + missing
                scanner.uncertain = True
            timed = int(scanner is not None)
            uncertain = int(bool(count is None or not timed or (scanner and scanner.uncertain) or
                                 job.get('phase') != 'complete' or (stored and stored[1])))
            if timed and uncertain and not buckets:
                # An interrupted job with no measured bytes still belongs
                # to a logical period, which can differ from its UTC month.
                buckets[int(job['created'] // 60)] = 0
            db.executemany('INSERT OR REPLACE INTO traffic VALUES (?,?,?,?,?,?,?)',
                           [(job['id'], remote, direction, job['cloud_month'], count or 0, uncertain, timed)
                            for remote, direction in remotes])
            if timed:
                db.executemany('DELETE FROM traffic_minutes WHERE job=? AND remote=? AND direction=?',
                               [(job['id'], remote, direction) for remote, direction in remotes])
            if timed and buckets:
                db.executemany('INSERT OR REPLACE INTO traffic_minutes VALUES (?,?,?,?,?)',
                               [(job['id'], remote, direction, minute, value)
                                for remote, direction in remotes for minute, value in buckets.items()])
            if stamp is not None:
                db.execute('INSERT OR REPLACE INTO traffic_settlements VALUES (?,?)', (job['id'], stamp))
            self.scans.pop(job['id'], None)

    def retain(self, jobs, folder):
        if not any(job.get('cloud_month') and job.get('phase') != 'running' for job in jobs):
            return
        with closing(self.open()) as db, db:
            self.settle(db, jobs, folder, time.time())

    @staticmethod
    def usage_totals(db, remote, policy, now, active=None):
        logical, day_start, month_start = period_bounds(now, policy)
        last_minute = int(now // 60)
        history_start = day_start - 6 * 1440
        period = logical.strftime('%Y-%m')
        monthly = dict.fromkeys(('upload', 'download'), 0)
        history = [{'date': (logical - timedelta(days=6-i)).strftime('%m/%d'), 'upload': 0, 'download': 0}
                   for i in range(7)]
        for slot, up, down in db.execute(_sql('window.sql'), (remote, month_start, history_start, last_minute)):
            if slot >= 0:
                history[slot].update(upload=up, download=down)
            if slot < 0 or history_start + slot * 1440 >= month_start:
                monthly['upload'] += up
                monthly['download'] += down
        legacy = 0
        uncertain = dict.fromkeys(monthly, 0)
        # V1 month-only rows already pruned from the task history are still
        # included in their original month, but cannot supply daily history.
        for direction, count, failures in db.execute(
                '''SELECT direction,SUM(bytes),SUM(uncertain) FROM traffic
                   WHERE remote=? AND month=? AND timed=0 GROUP BY direction''',
                (remote, period)):
            monthly[direction] += count
            legacy += count
            uncertain[direction] += failures
        usage = {}
        for direction in monthly:
            uncertain[direction] += timed_uncertain(db, remote, direction, month_start, last_minute, period)
            identifier, running = (active or {}).get((remote, direction), (None, None))
            active_count = (running.count or 0) if running else 0
            if running:
                # Minute totals already include the stored part of a recovered job.
                extra = dict(running.buckets)
                settled = 0
                stored = db.execute('SELECT bytes,timed,uncertain,month FROM traffic WHERE job=? AND remote=? AND direction=?',
                                    (identifier,remote,direction)).fetchone()
                present = in_window = False
                for minute,count in db.execute('SELECT minute,bytes FROM traffic_minutes WHERE job=? AND remote=? AND direction=?',
                                               (identifier,remote,direction)):
                    present = True
                    in_window |= month_start <= minute <= last_minute
                    settled += count
                    if minute in extra:
                        extra[minute] = max(0, extra[minute] - count)
                estimated = running.uncertain
                if stored:
                    count,timed,failure,stored_month = stored
                    active_count = max(active_count,count)
                    in_month = stored_month == period
                    if not timed and in_month:
                        monthly[direction] -= count
                        legacy -= count
                    if failure and ((not timed and in_month) or (timed and (in_window or (count==0 and not present and in_month)))):
                        uncertain[direction] -= 1
                    estimated |= failure
                    missing = max(0, count - settled - sum(extra.values()))
                    if missing and in_month:
                        extra[month_start] = extra.get(month_start, 0) + missing
                        estimated = True
                for minute, count in extra.items():
                    if month_start <= minute <= last_minute:
                        monthly[direction] += count
                    if history_start <= minute <= last_minute:
                        history[(minute-history_start)//1440][direction] += count
                uncertain[direction] += int(estimated)
            today = history[-1][direction]
            daily_limit = policy[direction + '_day_limit']
            monthly_limit = policy[direction + '_limit']
            usage[direction] = {'today': today, 'bytes': monthly[direction],
                'day_remaining': None if daily_limit is None else max(0, daily_limit-today),
                'remaining': None if monthly_limit is None else max(0, monthly_limit-monthly[direction]),
                'active': active_count, 'running': running is not None,
                'speed': running.speed if running else 0, 'uncertain': uncertain[direction]}
        return usage, history, legacy

    def summary(self, names, jobs, folder, now):
        active, running = {}, set()
        with closing(self.open()) as db, db:
            self.settle(db, jobs, folder, now)
            policies = self.policies(db)
            for job in jobs:
                if job.get('phase') != 'running' or not job.get('cloud_month'):
                    continue
                running.add(job['id'])
                scanner = self.scan(job, folder, now)
                if scanner is not None:
                    for key in scope(job.get('source'), job.get('destination')):
                        active[key] = (job['id'], scanner)
            self.scans = {key: scanner for key, scanner in self.scans.items() if key in running}
            rows = []
            for remote in names:
                policy = policies.get(remote, default_policy())
                usage, history, legacy = self.usage_totals(db, remote, policy, now, active)
                rows.append({'name': remote, 'policy': policy, 'usage': usage,
                             'history': history, 'legacy_unallocated': legacy})
        return {'remotes': rows}

    def prepare(self, remotes, jobs, folder, now, command, env, expected_bytes=None):
        if not remotes:
            return command
        limits, rates = [], []
        with closing(self.open()) as db, db:
            self.settle(db, jobs, folder, now)
            policies = self.policies(db)
            for remote, direction in remotes:
                policy = policies.get(remote, default_policy())
                usage, _, _ = self.usage_totals(db, remote, policy, now)
                rate = policy[direction + '_rate']
                if rate is not None:
                    rates.append(rate)
                for label, field in (('今日', 'day_remaining'), ('本月', 'remaining')):
                    remaining = usage[direction][field]
                    if remaining is None:
                        continue
                    if remaining <= 0:
                        raise ValueError(f'{remote} 的{label}{"上传" if direction == "upload" else "下载"}流量额度已用完。')
                    limits.append(remaining)
        flags = []
        if limits:
            remaining = min(limits)
            if type(expected_bytes) is int and expected_bytes >= 0 and expected_bytes > remaining:
                raise ValueError('所选文件超过云盘日/月剩余流量额度。')
            # The initial cutoff is conservative when a job crosses a reset.
            # Native hard cutoff and direction-specific throttling remain in
            # Rclone rather than adding another data transport or scheduler.
            disabled = [v.strip() for v in env.get('RCLONE_DISABLE', '').split(',') if v.strip()]
            disabled = ','.join(dict.fromkeys([*disabled, 'Copy', 'Move']))
            flags += ['--max-transfer', f'{remaining}B', '--cutoff-mode', 'HARD', '--disable', disabled]
        if rates:
            # One copy carries the same payload from source to destination.
            # A single rate also enables Rclone's shared accounting limiter
            # for backends that bypass its transport bandwidth limiter.
            flags += ['--bwlimit', f'{min(rates)}B']
        if not flags:
            return command
        index = command.index('--')
        return [*command[:index], *flags, *command[index:]]
