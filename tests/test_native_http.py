"""Real Rust node with a synthetic update slot and an empty executable search path."""
from contextlib import ExitStack
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
import unittest


class NativeHttpTest(unittest.TestCase):
    def test_trial_activation_control_pool_and_panel_stream(self):
        with tempfile.TemporaryDirectory() as tmp, ExitStack() as cleanup:
            root = Path(tmp).resolve()
            state = root / 'state'
            slot = 'v1.2.3-' + 'a' * 32
            install = state / 'updates/versions' / slot
            app = install / 'app'
            app.mkdir(parents=True)
            (app / 'wevia-release.json').write_text('{"version":"1.2.3"}', encoding='utf-8')
            (app / 'nodes.html').write_text('fixture panel', encoding='utf-8')
            exe = 'wevia.exe' if os.name == 'nt' else 'wevia'
            binary = Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release' / exe
            shutil.copy2(binary, install / exe)
            home = root / 'home'
            home.mkdir()
            env = {**os.environ, 'HOME':str(home),'USERPROFILE':str(home),'LOCALAPPDATA':str(home),
                   'APPDATA':str(home),'PATH':str(home),'WEVIA_CLAUDE_CLI':str(home/'missing')}
            with socket.socket() as bound:
                bound.bind(('127.0.0.1',0))
                port = bound.getsockname()[1]
            env['WEVIA_LOOPBACK_PORT']=str(port)
            child = subprocess.Popen([str(install/exe),'serve','--state',str(state)],cwd=home,env=env,
                                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            def reap():
                if child.poll() is None:
                    child.kill()
                child.wait(timeout=8)
            cleanup.callback(reap)
            def get(path, headers=None):
                conn=HTTPConnection('127.0.0.1',port,timeout=3)
                try:
                    conn.request('GET',path,headers=headers or {})
                    response=conn.getresponse()
                    return response.status,response.read()
                finally:
                    conn.close()
            def await_get(path, status):
                until=time.monotonic()+12
                while time.monotonic()<until and child.poll() is None:
                    try:
                        code,data=get(path)
                        if code==status:
                            return data
                    except OSError:
                        pass
                    time.sleep(.04)
                self.fail(f'{path} did not return {status}, exit={child.poll()}')
            health=json.loads(await_get('/api/node-info',200))
            self.assertEqual(set(health),{'protocol','version','state_id','endpoint'})
            self.assertEqual(get('/')[0],503)
            pointer=state/'updates/current.json'
            pointer.write_text(json.dumps({'slot':slot,'version':'1.2.3'}),encoding='utf-8')
            panel=json.loads(await_get('/api/nodes',200))
            csrf=panel['csrf']
            self.assertEqual(get('/'),(200,b'fixture panel'))
            self.assertEqual(get('/',{'Host':'invalid.example'})[0],403)
            origin=f'http://127.0.0.1:{port}'
            def action(op, token):
                conn=HTTPConnection('127.0.0.1',port,timeout=3)
                try:
                    conn.request('POST','/api/nodes',json.dumps(op),
                                 {'Content-Type':'application/json','Origin':origin,'X-Workbench-Node':token})
                    res=conn.getresponse()
                    return res.status,json.loads(res.read())
                finally:
                    conn.close()
            self.assertEqual(action({'action':'exit-node'},'invalid')[0],403)
            ctrl=HTTPConnection('127.0.0.1',port,timeout=3)
            cleanup.callback(ctrl.close)
            for _ in range(2):
                ctrl.request('GET','/api/node-info',headers={'X-Wevia-Control':'1'})
                res=ctrl.getresponse()
                self.assertEqual(json.loads(res.read())['control_version'],1)
                self.assertFalse(res.will_close)
            stream=HTTPConnection('127.0.0.1',port,timeout=8)
            cleanup.callback(stream.close)
            stream.request('GET','/api/nodes-events')
            events=stream.getresponse()
            cleanup.callback(events.close)
            self.assertEqual(events.status,200)
            def event(kind):
                while line:=events.readline():
                    if line==b'event: '+kind+b'\n':
                        return json.loads(events.readline()[6:])
                self.fail('missing SSE frame')
            self.assertEqual(event(b'snapshot')['csrf'],csrf)
            name='合成节点'
            self.assertEqual(action({'action':'rename-node','name':name},csrf),(200,{'accepted':True}))
            until=time.monotonic()+8
            while time.monotonic()<until:
                patch=event(b'patch')
                if patch.get('custom_name')==name:
                    self.assertNotIn('csrf',patch)
                    break
            else:
                self.fail('missing renamed panel')
            self.assertEqual(action({'action':'exit-node'},csrf),(200,{'accepted':True}))
            self.assertEqual(child.wait(timeout=12),0)
            self.assertFalse((state/'node.pid').exists())
