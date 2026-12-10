"""Inspect a stopped Claude print transcript and optionally stage a byte-preserving picker-visible copy."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile
import uuid


def entrypoint_span(line):
    """Locate the top-level JSON value, never a matching string inside message content."""
    decoder = json.JSONDecoder()
    pos = line.index('{') + 1
    match = None
    while True:
        while line[pos].isspace():
            pos += 1
        if line[pos] == '}':
            return match
        key, pos = decoder.raw_decode(line, pos)
        pos = line.index(':', pos) + 1
        while line[pos].isspace():
            pos += 1
        start = pos
        _, pos = decoder.raw_decode(line, pos)
        if key == 'entrypoint':
            if match:
                raise ValueError('首条用户消息含有重复的 entrypoint')
            match = start, pos
        while line[pos].isspace():
            pos += 1
        if line[pos] == '}':
            return match
        pos += 1


def stage(source, output_dir=None):
    source = Path(source)
    sid = str(uuid.UUID(source.stem))
    if source.name != sid + '.jsonl' or not source.is_file() or source.is_symlink():
        raise ValueError('请选择以原生会话 UUID 命名的普通 .jsonl 文件')
    destination = None
    temporary = None
    if output_dir is not None:
        output_dir = Path(output_dir).resolve(strict=True)
        destination = output_dir / source.name
        if not output_dir.is_dir() or output_dir == source.resolve().parent:
            raise ValueError('请选择单独的暂存目录')
        if os.path.lexists(destination):
            raise ValueError('暂存目录已经存在同名文件')
    before, after = hashlib.sha256(), hashlib.sha256()
    counts = {'user':0,'assistant':0}
    changed = None
    try:
        if destination:
            temporary = tempfile.NamedTemporaryFile(dir=output_dir, prefix='.cc-history-',delete=False)
        with source.open('rb') as stream:
            original = os.fstat(stream.fileno())
            for number, raw in enumerate(stream, 1):
                before.update(raw)
                result = raw
                if raw.strip():
                    try:
                        row = json.loads(raw)
                    except (ValueError, UnicodeError) as exc:
                        raise ValueError(f'第 {number} 行不是完整的 JSON 记录') from exc
                    if not isinstance(row,dict) or row.get('sessionId') not in (None,sid):
                        raise ValueError(f'第 {number} 行不能确认为该会话的记录')
                    kind = row.get('type')
                    if kind in counts and not row.get('isSidechain'):
                        counts[kind] += 1
                        if kind == 'user' and counts[kind] == 1:
                            if row.get('entrypoint') not in ('sdk-cli','cli'):
                                raise ValueError('首条用户消息的启动来源不在已验证的范围内')
                            if row.get('sessionId') != sid:
                                raise ValueError('首条用户消息没有匹配的会话 ID')
                            line = raw.decode('utf-8')
                            start,end = entrypoint_span(line)
                            if row['entrypoint'] == 'sdk-cli':
                                result = (line[:start]+'"cli"'+line[end:]).encode('utf-8')
                                changed = number
                after.update(result)
                if temporary:
                    temporary.write(result)
            current = source.stat()
            if (not os.path.samestat(original,current) or original.st_size != current.st_size
                    or original.st_mtime_ns != current.st_mtime_ns):
                raise ValueError('读取期间来源发生变化，请在会话退出后重新核对')
        if not counts['user']:
            raise ValueError('没有找到可核对的主会话用户消息')
        if temporary:
            temporary.flush()
            os.fsync(temporary.fileno())
            temporary.close()
            if changed:
                # Publish the completed copy without ever replacing an existing path.
                os.link(temporary.name,destination)
        return {'session_id':sid,'messages':counts,'changed_line':changed,'source_sha256':before.hexdigest(),
                'result_sha256':after.hexdigest(),'staged':bool(destination and changed)}
    finally:
        if temporary:
            temporary.close()
            Path(temporary.name).unlink(missing_ok=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description='核对旧 Claude 会话，可在独立目录生成供验收的副本。')
    parser.add_argument('transcript',type=Path)
    parser.add_argument('--output-dir',type=Path,help='已有的空暂存目录。省略时只核对来源。')
    args = parser.parse_args()
    try:
        print(json.dumps(stage(args.transcript,args.output_dir),ensure_ascii=False))
    except (ValueError,OSError) as exc:
        parser.exit(1,f'{exc}\n')
