"""Real signed member traffic with faults only in the fixture byte relay."""
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest

from tests.test_native_mesh import CatalogNode, PIGEONS


PROJECT_FAULT = r'''
        control = routes / ('project-once-' + os.environ['WEVIA_FIXTURE_ENDPOINT'] + '-' + sys.argv[3])
        if control.exists():
            import json, time
            incoming = s.makefile('rb')
            outgoing = sys.stdin.buffer
            def frame(stream):
                size = stream.read(4)
                if len(size) != 4: raise EOFError
                body = stream.read(int.from_bytes(size, 'big'))
                return size + body
            def publish(data):
                sys.stdout.buffer.write(data)
                sys.stdout.buffer.flush()
            magic = outgoing.read(4)
            hello = frame(outgoing)
            s.sendall(magic + hello)
            publish(frame(incoming))
            request = frame(outgoing)
            s.sendall(request)
            signed = frame(incoming)
            publish(signed)
            offer = json.loads(request[4:]).get('projects')
            reply = json.loads(signed[4:])['reply'].get('projects')
            if offer and reply and offer['digest'] != reply:
                mode = control.read_text()
                control.unlink()
                def row():
                    line = outgoing.readline()
                    if not line: raise EOFError
                    s.sendall(line)
                    return json.loads(line)
                for _ in range(row()):
                    project = row()
                    for _ in range(project[2]): row()
                # The server writes the return table only after incorporating
                # the complete, signed incoming catalog. Never alter signatures.
                if not incoming.readline(): raise EOFError
                control.with_suffix('.reached').write_text(str(os.getpid()))
                if mode == 'hold':
                    while True: time.sleep(.05)
            sys.exit(0)
'''

BLOCK_DIRECTION = r'''
    blocked = routes / ('project-block-' + os.environ['WEVIA_FIXTURE_ENDPOINT'] + '-' + sys.argv[3])
    if blocked.exists(): sys.exit(3)
'''


@unittest.skipUnless(sys.platform.startswith('linux'), 'Linux member transport fixture')
class ProjectSyncTest(unittest.TestCase):
    def wait_until(self, check, *, seconds=12):
        deadline = time.monotonic() + seconds
        value = None
        while time.monotonic() < deadline:
            value = check()
            if value:
                return value
            time.sleep(.05)
        self.fail(f'project sync condition did not complete: {value!r}')

    def mesh(self, node):
        code, body = node.request('GET', '/api/nodes')
        self.assertEqual(code, 200, body)
        return json.loads(body)['mesh']

    def test_interrupted_return_retries_without_blocking_member_revocation(self):
        with tempfile.TemporaryDirectory() as directory:
            routes = Path(directory)
            a, b, c = (CatalogNode(self, routes, letter) for letter in 'abc')
            a.op('mesh-create')
            for node in (b, c):
                a.op('mesh-accept', code=node.op('mesh-join-request')['code'])
            self.wait_until(lambda: all(len(self.mesh(n)['members']) == 3 for n in (a, b, c)))
            def settled():
                return all(row['phase'] == 'applied' for node in (a, b, c)
                           for row in self.mesh(node)['project_sync'].values())
            self.wait_until(settled)

            script = PIGEONS.replace('        sources = [s, 0]',
                                     PROJECT_FAULT + '\n        sources = [s, 0]').replace(
                "elif sys.argv[1:3] == ['fly','--stdio']:",
                "elif sys.argv[1:3] == ['fly','--stdio']:\n" + BLOCK_DIRECTION)
            for node in (a, b, c):
                (node.state / 'pigeons').write_text('#!' + sys.executable + '\n' + script)
            control = routes / ('project-once-' + a.endpoint + '-' + b.endpoint)
            reached = control.with_suffix('.reached')
            blocked = [routes / ('project-block-' + source.endpoint + '-' + target.endpoint)
                       for source in (a, b, c) for target in (a, b, c)
                       if source is not target and (source, target) != (a, b)]
            def arm(mode):
                # Once existing exchanges have finished, isolate A -> B until
                # the fault is reached. Otherwise B can obtain the same table
                # via B -> A or C first, legitimately skipping table transfer.
                self.wait_until(settled)
                for path in blocked:
                    path.touch()
                control.write_text(mode)
            def fault_reached():
                try:
                    self.wait_until(reached.exists)
                except AssertionError as error:
                    error.add_note(json.dumps({n.endpoint[0]: self.mesh(n)['project_sync']
                                               for n in (a, b, c)}))
                    raise
                finally:
                    for path in blocked:
                        path.unlink(missing_ok=True)
            arm('drop')
            profile = a.profile()
            created = a.mcp('create_project', {
                'name':'interrupted', 'device_id':a.endpoint, 'path':str(a.home),
                'local_incarnation':profile['incarnation'], 'member':profile['member'],
                'incarnation':profile['incarnation'], 'request_id':'7' * 32,
            })
            pid = created['project_id']
            fault_reached()
            self.assertTrue(any(p['id'] == pid for p in b.op('project-list')['projects']))
            self.wait_until(lambda: self.mesh(a)['project_sync'][b.endpoint]['phase'] == 'error')
            view = self.mesh(a)
            self.assertNotIn(b.endpoint, view['pending_sync'])
            self.assertTrue(view['project_sync'][b.endpoint]['error'])
            self.assertGreater(view['project_sync'][b.endpoint]['retry_seconds'], 0)
            # Only the return direction was lost. The next bounded retry is
            # idempotent and independently confirms the project digest.
            self.wait_until(lambda: self.mesh(a)['project_sync'][b.endpoint]['phase'] == 'applied', seconds=20)
            self.assertEqual([p['id'] for p in b.op('project-list')['projects']], [pid])
            reached.unlink()
            arm('hold')
            a.mcp('call_capability', {'id':'project.workspace.rename', 'arguments':{
                'project_id':pid, 'name':'held return', 'local_incarnation':profile['incarnation'],
            }})
            fault_reached()
            held_pid = int(reached.read_text())
            self.assertEqual(self.mesh(a)['project_sync'][b.endpoint]['phase'], 'in_flight')
            retired = c.profile()
            a.op('mesh-retire', endpoint=c.endpoint, member=retired['member'], incarnation=retired['incarnation'])
            self.wait_until(lambda: self.mesh(c)['left'] is True, seconds=10)
            # Another member's retirement completed while this transfer still
            # occupied its outbound slot. It did not hold membership busy.
            os.kill(held_pid, 0)
            retired = b.profile()
            a.op('mesh-retire', endpoint=b.endpoint, member=retired['member'], incarnation=retired['incarnation'])
            def closed():
                try:
                    os.kill(held_pid, 0)
                    return False
                except ProcessLookupError:
                    return True
            self.wait_until(closed, seconds=4)
            self.assertNotIn(b.endpoint, self.mesh(a)['project_sync'])
