"""Shared subscription usage lookup. No model requests."""
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import threading
import time

import bridge

LOCK = threading.Lock()

USAGE_QUERY = r'''
import json,os,shutil,subprocess,urllib.request,urllib.error
from pathlib import Path
from datetime import datetime,timezone
class SameHost(urllib.request.HTTPRedirectHandler):
    def redirect_request(self,req,fp,code,msg,headers,url):
        if not url.startswith('https://api.anthropic.com/'): raise RuntimeError('Unexpected redirect')
        return super().redirect_request(req,fp,code,msg,headers,url)
try:
    for attempt in range(2):
        config=Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home()/'.claude')
        x=json.loads((config/'.credentials.json').read_text())['claudeAiOauth']
        req=urllib.request.Request('https://api.anthropic.com/api/oauth/usage?cedar_ember=1',headers={
            'Authorization':'Bearer '+x['accessToken'],'anthropic-beta':'oauth-2025-04-20',
            'Accept':'application/json','User-Agent':'claude-project-workbench/1.0'})
        try:
            with urllib.request.build_opener(SameHost).open(req,timeout=20) as response: usage=json.load(response)
            break
        except urllib.error.HTTPError as e:
            if e.code!=401 or attempt: raise
            e.close()
            cli=os.environ.get('WEVIA_CLAUDE_CLI') or shutil.which('claude') or str(Path.home()/'.local/bin/claude')
            renewed=subprocess.run([cli,'auth','status'],stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=30)
            if renewed.returncode: raise RuntimeError('Claude 登录无法自动续期，请在 VPS 执行 claude auth login')
    safe={k:{name:v.get(name) for name in ('utilization','resets_at','is_enabled')} for k,v in usage.items()
          if (k in ('five_hour','seven_day','extra_usage') or k.startswith('seven_day_')) and isinstance(v,dict)}
    raw=usage.get('cedar_ember')
    resets=None
    if isinstance(raw,dict) and type(raw.get('eligible')) is bool:
        resets={'eligible':raw['eligible'],'ineligible_reason':raw.get('ineligible_reason'),'grants':[
            {k:g.get(k) for k in ('label','resets_left','resets_total','starts_at','ends_at','type','gives_back_weekly','paused','usable_now')}
            for g in raw.get('grants',[]) if isinstance(g,dict) and type(g.get('resets_left')) is int and g['resets_left']>=0]}
    print(json.dumps({'checked_at':datetime.now(timezone.utc).isoformat(),'usage':safe,'limit_resets':resets}))
except urllib.error.HTTPError as e:
    message={401:'Claude 登录需要重新认证，请在 VPS 执行 claude auth login',
             403:'订阅接口拒绝访问',429:'订阅查询过于频繁，请稍后再试'}.get(e.code,'订阅服务暂不可用，请稍后再试')
    print(json.dumps({'error':message,'http_status':e.code})); raise SystemExit(1)
except (OSError,ValueError,KeyError,RuntimeError,subprocess.TimeoutExpired) as e:
    message=str(e) if isinstance(e,RuntimeError) else '无法读取或续期 Claude 登录，请检查 VPS 登录状态和网络'
    print(json.dumps({'error':message})); raise SystemExit(1)
'''


def cache_path(state_dir, name='quota.json'):
    root = Path(state_dir)
    if os.environ.get('CLAUDE_CONFIG_DIR'):
        from cli_updates import config_dir
        scope = hashlib.sha256(os.fsencode(config_dir())).hexdigest()[:24]
        root = root / 'profiles' / scope
    return root / name


def query(state_dir, fresh_after=None):
    path = cache_path(state_dir)
    with LOCK:
        try:
            cached = json.loads(path.read_text())
            checked = datetime.fromisoformat(cached['checked_at']).timestamp()
            if 'limit_resets' in cached and time.time() - path.stat().st_mtime < 300 and (fresh_after is None or checked >= fresh_after):
                return cached
        except (OSError, ValueError, KeyError, TypeError):
            pass
        try:
            if os.environ.get('WEVIA_CLAUDE_STATE'):
                command = [sys.executable, '-c', USAGE_QUERY]
            else:
                from workbench import legacy_ssh_host
                command = [*bridge.SSH, legacy_ssh_host(state_dir), 'python3 -c ' + shlex.quote(USAGE_QUERY)]
            result = bridge.command(command, timeout=100)
        except subprocess.TimeoutExpired:
            raise RuntimeError('订阅额度查询超时，请稍后再试') from None
        except subprocess.CalledProcessError as exc:
            try:
                failure = json.loads(exc.stdout)
            except (ValueError, TypeError):
                raise RuntimeError('无法连接 VPS 查询订阅额度，请检查 SSH 连接') from None
            message = failure.get('error', '订阅额度查询失败')
            if failure.get('http_status'):
                message += '（HTTP ' + str(failure['http_status']) + '）'
            raise RuntimeError(message) from None
        value = json.loads(result.stdout)
        bridge.save(path, value)
        return value
