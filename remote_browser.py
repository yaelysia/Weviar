"""On-demand access to the existing VPS browser through a loopback SSH tunnel."""
import json
import os
import signal
import subprocess
import threading
import time
from pathlib import Path
from urllib.parse import quote, urlsplit

import bridge

LOCK=threading.Lock()
PORTS={'direct':16082,'proxy':16081}
BROWSER_WINDOW=r'''
import ctypes,ctypes.util,json,os,subprocess,time,urllib.request
from pathlib import Path

def choose_browser(windows, saved_id, screen_width, screen_height):
    usable={identifier: width*height for identifier, (width,height,mapped,events) in windows.items()
            if mapped==2 and events & (1<<2) and width>=screen_width//2 and height>=screen_height//2}
    if saved_id in usable:return saved_id
    return max(usable,key=usable.get) if usable else None

def browser_window():
    # Use the installed X11 libraries; no debugger endpoint or extra software.
    os.environ.update(DISPLAY=':99',XAUTHORITY='/run/claude-browser/Xauthority')
    x=ctypes.CDLL(ctypes.util.find_library('X11'));test=ctypes.CDLL(ctypes.util.find_library('Xtst'))
    display=ctypes.c_void_p;window=ctypes.c_ulong
    class Hint(ctypes.Structure):_fields_=[('name',ctypes.c_void_p),('kind',ctypes.c_void_p)]
    class Attributes(ctypes.Structure):
        _fields_=[(name,ctypes.c_int) for name in ('x','y','width','height','border','depth')]+[
            ('visual',ctypes.c_void_p),('root',window)]+[(name,ctypes.c_int) for name in ('klass','bit_gravity','win_gravity','backing_store')]+[
            ('backing_planes',window),('backing_pixel',window),('save_under',ctypes.c_int),('colormap',window),
            ('map_installed',ctypes.c_int),('map_state',ctypes.c_int),('all_event_masks',ctypes.c_long),
            ('your_event_mask',ctypes.c_long),('do_not_propagate_mask',ctypes.c_long),('override_redirect',ctypes.c_int),
            ('screen',ctypes.c_void_p)]
    x.XOpenDisplay.argtypes=[ctypes.c_char_p];x.XOpenDisplay.restype=display
    x.XDefaultRootWindow.argtypes=[display];x.XDefaultRootWindow.restype=window
    x.XQueryTree.argtypes=[display,window,ctypes.POINTER(window),ctypes.POINTER(window),ctypes.POINTER(ctypes.POINTER(window)),ctypes.POINTER(ctypes.c_uint)]
    x.XGetClassHint.argtypes=[display,window,ctypes.POINTER(Hint)]
    x.XGetWindowAttributes.argtypes=[display,window,ctypes.POINTER(Attributes)]
    x.XDefaultScreen.argtypes=[display]
    x.XDisplayWidth.argtypes=x.XDisplayHeight.argtypes=[display,ctypes.c_int]
    x.XFree.argtypes=[ctypes.c_void_p]
    x.XMapRaised.argtypes=[display,window]
    x.XMoveResizeWindow.argtypes=[display,window,ctypes.c_int,ctypes.c_int,ctypes.c_uint,ctypes.c_uint]
    x.XSetInputFocus.argtypes=[display,window,ctypes.c_int,ctypes.c_ulong]
    x.XKeysymToKeycode.argtypes=[display,ctypes.c_ulong];x.XKeysymToKeycode.restype=ctypes.c_uint
    x.XSync.argtypes=[display,ctypes.c_int];x.XCloseDisplay.argtypes=[display]
    error_handler=ctypes.CFUNCTYPE(ctypes.c_int,display,ctypes.c_void_p)(lambda *_:0)
    x.XSetErrorHandler.argtypes=[type(error_handler)];x.XSetErrorHandler(error_handler)
    test.XTestFakeKeyEvent.argtypes=[display,ctypes.c_uint,ctypes.c_int,ctypes.c_ulong]
    connection=x.XOpenDisplay(None)
    if not connection:raise RuntimeError('无法连接 VPS 浏览器显示服务')
    try:
        screen=x.XDefaultScreen(connection)
        width,height=x.XDisplayWidth(connection,screen),x.XDisplayHeight(connection,screen)
        record=Path('/run/claude-browser/workbench-window.json')
        try:saved=json.loads(record.read_text())
        except (OSError,ValueError):saved={}
        def windows(parent,depth=0):
            root,owner,count=window(),window(),ctypes.c_uint();children=ctypes.POINTER(window)()
            if not x.XQueryTree(connection,parent,ctypes.byref(root),ctypes.byref(owner),ctypes.byref(children),ctypes.byref(count)):return {}
            ids=[children[i] for i in range(count.value)]
            if children:x.XFree(children)
            found={}
            for identifier in ids:
                hint=Hint()
                if x.XGetClassHint(connection,identifier,ctypes.byref(hint)):
                    kind=ctypes.string_at(hint.kind).decode(errors='replace') if hint.kind else ''
                    if hint.name:x.XFree(hint.name)
                    if hint.kind:x.XFree(hint.kind)
                    if 'google-chrome' in kind.lower():
                        attributes=Attributes()
                        if x.XGetWindowAttributes(connection,identifier,ctypes.byref(attributes)):
                            found[identifier]=(attributes.width,attributes.height,attributes.map_state,attributes.all_event_masks)
                        continue
                if depth<3:found.update(windows(identifier,depth+1))
            return found
        for attempt in range(48):
            found=windows(x.XDefaultRootWindow(connection))
            identifier=choose_browser(found,saved.get('id'),width,height)
            if identifier is not None:break
            if attempt==12 and not found:
                subprocess.Popen(['runuser','-u','claude-browser','--','env','DISPLAY=:99','XAUTHORITY=/run/claude-browser/Xauthority',
                    'google-chrome','--user-data-dir=/var/lib/claude-browser/profile','--no-first-run',
                    '--window-size=1280,800','--window-position=0,0','https://claude.ai/settings/usage'],
                    stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,start_new_session=True)
            time.sleep(.25)
        else:raise RuntimeError('VPS Chrome 没有可操作的浏览器窗口')
        reused=saved.get('id')==identifier
        x.XMoveResizeWindow(connection,identifier,0,0,1280,800)
        x.XMapRaised(connection,identifier);x.XSetInputFocus(connection,identifier,1,0);x.XSync(connection,0)
        if not reused:
            def key(symbol,pressed):test.XTestFakeKeyEvent(connection,x.XKeysymToKeycode(connection,symbol),pressed,0)
            key(0xffe3,1);key(ord('l'),1);key(ord('l'),0);key(0xffe3,0)
            for character in 'https://claude.ai/settings/usage':
                if character==':':key(0xffe1,1)
                key(ord(character),1);key(ord(character),0)
                if character==':':key(0xffe1,0)
            key(0xff0d,1);key(0xff0d,0);x.XSync(connection,0)
            record.write_text(json.dumps({'id':identifier}))
        return reused
    finally:x.XCloseDisplay(connection)

'''
REMOTE=BROWSER_WINDOW+r'''
# Keep the vendor viewer unchanged. This entry clears the transient password
# fragment immediately after noVNC reads it; it never enters an HTTP URL/log.
web=Path('/usr/share/novnc')
html=(web/'vnc.html').read_text()
ui=(web/'app/ui.js').read_text()
entry='src="app/ui.js"'
read="password = WebUtil.getConfigVar('password');"
if html.count(entry)!=1 or ui.count(read)!=1:raise RuntimeError('noVNC 自动认证入口不匹配，请检查版本')
(web/'workbench-vnc.html').write_text(html.replace(entry,'src="app/workbench-ui.js"'))
(web/'app/workbench-ui.js').write_text(ui.replace(read,read+"\n            if (window.location.hash) window.history.replaceState(null, '', window.location.pathname + window.location.search);"))
# VNC's legacy d3des key convention reverses each byte's bits relative to DES.
secret=subprocess.run(['openssl','enc','-d','-des-ecb','-nopad','-K','e84ad660c4721ae0',
    '-provider','legacy','-in','/var/lib/claude-browser/vnc.pass'],capture_output=True,check=True,timeout=5).stdout
password=secret[:8].rstrip(b'\0').decode('latin1')
if not password:raise RuntimeError('现有 VNC 口令不可读取')
subprocess.run(['systemctl','start','claude-browser.service'],check=True,timeout=25)
for attempt in range(40):
    try:
        urllib.request.urlopen('http://127.0.0.1:6080/vnc.html',timeout=1).close();break
    except OSError:time.sleep(.25)
else:raise RuntimeError('VPS 远程浏览器未能启动')
reused=browser_window()
print(json.dumps({'password':password,'reused':reused}))
'''


def ssh_route(route):
    import workbench as wb
    host = wb.legacy_ssh_host(wb.STATE)
    if route=='direct':
        return bridge.SSH, host
    args=bridge.SSH.copy()
    index=args.index('ProxyCommand=none')
    del args[index-1:index+1]
    return args, f'{host}-proxy'


def forward(route):
    return f'127.0.0.1:{PORTS[route]}:127.0.0.1:6080'


def pid_path(route):
    import workbench as wb
    name='remote-browser-proxy-tunnel.pid' if route=='proxy' else 'remote-browser-tunnel.pid'
    return wb.STATE/name


def tunnel_pid(route):
    try:
        pid=int(pid_path(route).read_text())
        args=Path('/proc',str(pid),'cmdline').read_bytes().rstrip(b'\0').split(b'\0')
        host = ssh_route(route)[1].encode()
        if args[-1]==host and b'-L' in args and forward(route).encode() in args and any(arg.endswith(b'/ssh.exe') for arg in args):
            return pid
    except (OSError,ValueError):return None


def tunnel_ready(route):
    # SSH runs on Windows; probe there, rather than binding/probing a WSL port
    # (WSL's automatic localhost forwarding would reserve a competing port).
    bridge.command(['/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe',
        '-NoLogo','-NoProfile','-NonInteractive','-Command',
        f"$ErrorActionPreference='Stop'; (Invoke-WebRequest -UseBasicParsing http://127.0.0.1:{PORTS[route]}/workbench-vnc.html -TimeoutSec 2).StatusCode"],timeout=6)


def node_viewers(state):
    """Viewer addresses are owned by the execution account, never supplied by a page."""
    try:
        config=json.loads((Path(state)/'browser-viewer.json').read_text(encoding='utf-8'))
    except FileNotFoundError:
        return {}
    if not isinstance(config,dict):
        raise ValueError('浏览器入口配置无效')
    viewers={}
    for route in PORTS:
        if route not in config:
            continue
        url=config[route]
        if not isinstance(url,str) or any(ord(c)<33 or c=='\\' for c in url):
            raise ValueError('浏览器入口地址无效')
        parts=urlsplit(url)
        if not parts.hostname or parts.username is not None or parts.password is not None or parts.fragment or not (
            parts.scheme=='https' or (parts.scheme=='http' and parts.hostname in ('localhost','127.0.0.1','::1'))
        ):
            raise ValueError('浏览器入口需要 HTTPS 或本机回环地址')
        viewers[route]=url
    return viewers


def node_browser(state,route=None):
    viewers=node_viewers(state)
    if not viewers or (route is not None and route not in viewers):
        raise ValueError('执行账户未配置此浏览器入口')
    with LOCK:
        bridge.command(['systemctl','start' if route else 'stop','claude-browser.service'],timeout=30)
        if route is None:
            return {'message':'VPS 浏览器已关闭'}
        import sys
        bridge.command([sys.executable,'-c',BROWSER_WINDOW+'\nbrowser_window()'],timeout=25)
        return {'url':viewers[route],'message':'已打开 VPS 浏览器，可在官方使用情况页查看或兑换。'}


def open_browser(route='direct'):
    if route not in ('direct','proxy'):
        raise ValueError('远程浏览器连接方式无效')
    ssh,host=ssh_route(route)
    with LOCK:
        # The SSH client runs through Windows interop. Keep the script out of
        # command-line quoting by sending it directly to Python's stdin.
        try:
            result=bridge.command(ssh+['-T',host,'python3 -u -B -'],data=REMOTE.encode(),timeout=45)
        except subprocess.TimeoutExpired:
            raise RuntimeError('启动 VPS 浏览器超时，请重试。') from None
        except subprocess.CalledProcessError as error:
            lines=(error.stderr or b'').decode(errors='replace').strip().splitlines()
            detail=lines[-1][:500] if lines else f'SSH 退出码 {error.returncode}'
            raise RuntimeError(f'启动 VPS 浏览器失败：{detail}') from None
        credentials=json.loads(result.stdout)
        child=None
        if tunnel_pid(route) is None:
            pid_file=pid_path(route)
            log=pid_file.with_suffix('.log')
            with log.open('ab') as output:
                child=subprocess.Popen(ssh+['-N','-o','ExitOnForwardFailure=yes','-L',forward(route),host],
                    stdin=subprocess.DEVNULL,stdout=output,stderr=output,start_new_session=True)
            pid_file.write_text(str(child.pid))
        for attempt in range(10):
            if child and child.poll() is not None:raise RuntimeError('远程浏览器 SSH 隧道退出，请检查端口或连接：'+log.read_text(errors='replace')[-800:])
            try:
                tunnel_ready(route)
                return {'url':f'http://127.0.0.1:{PORTS[route]}/workbench-vnc.html?autoconnect=1&resize=scale&view_only=0&quality=4#password='+quote(credentials['password'],safe=''),
                        'message':('已复用 VPS 浏览器窗口，保留当前页面。' if credentials.get('reused') else '已打开 VPS 浏览器中的使用情况页。')+'请在远程画面查看或兑换重置卡。'}
            except (OSError,subprocess.SubprocessError):time.sleep(.3)
        if child and child.poll() is None:child.terminate()
        raise RuntimeError('远程浏览器 SSH 隧道未能建立，请检查连接')


def close_browser():
    with LOCK:
        ssh,host=ssh_route('proxy' if tunnel_pid('proxy') else 'direct')
        try:
            bridge.command(ssh+[host,'systemctl stop claude-browser.service'],timeout=30)
        finally:
            for route in PORTS:
                pid=tunnel_pid(route)
                if pid:
                    try:os.kill(pid,signal.SIGTERM)
                    except ProcessLookupError:pass
                pid_path(route).unlink(missing_ok=True)
    return {'message':'VPS 浏览器和远程画面隧道已关闭；Claude Code 保持运行。'}
