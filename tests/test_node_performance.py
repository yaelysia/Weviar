"""Exercise node reuse, push delivery and cache lifetimes with loopback fixtures."""
from contextlib import ExitStack
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

import wevia_manage
import wevia_peer_control
import wevia_storage
import workbench_node as wb
from tests.ports import serving


RELAY = """
import os, socket, sys, threading
channel = socket.create_connection(('127.0.0.1', int(sys.argv[1])))
def input_to_socket():
    try:
        while data := os.read(sys.stdin.fileno(), 65536):
            channel.sendall(data)
        channel.shutdown(socket.SHUT_WR)
    except OSError:
        pass
threading.Thread(target=input_to_socket, daemon=True).start()
with channel:
    while data := channel.recv(65536):
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()
"""


class NodePerformanceTest(unittest.TestCase):
    def setUp(self):
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.root = Path(self.stack.enter_context(tempfile.TemporaryDirectory()))
        self.node = wb.Node(self.root / 'node', restore=False)
        self.node.device['endpoint'] = self.endpoint = 'a' * 64
        self.node.local = lambda: {
            'endpoint': self.endpoint, 'name': self.node.device.get('name') or 'fixture',
            'platform': 'linux', 'capabilities': [wevia_manage.CAPABILITY, wb.TERMINAL_SESSIONS],
            'version': 'fixture', 'protocol': 1, 'mode': 'node', 'running': True, 'ssh_port': 22}
        self.node.receiver_status = lambda: (True, self.endpoint)
        self.stack.callback(self.node.executor.shutdown)
        self.server = self.stack.enter_context(wb.NodeServer(('127.0.0.1', 0), wb.Handler))
        self.port = self.server.server_port
        self.stack.enter_context(patch.object(wb, 'PORT', self.port))
        self.stack.enter_context(patch.object(wb.wevia_resources.sampler, 'snapshot', return_value=None))
        self.stack.enter_context(patch.object(wb.wevia_loopback, 'owned_by_node_account', return_value=True))
        self.server.node = self.node
        self.server.trial_slot = None
        self.server.service_actions = lambda: None
        self.stack.enter_context(serving(self.server))
        self.stack.callback(self.node.panel_events.close)

    def test_probe_directory_and_authorized_management_share_one_ssh_channel(self):
        # Legacy Python compatibility adapter: this is not the native N3 pool.
        # The Rust two-lane contract is tested in test_native_http and peer_control.rs.
        peer = wb.Node(self.root / 'peer', restore=False)
        self.stack.callback(peer.executor.shutdown)
        self.stack.callback(peer.peer_control.close)
        account = wb.wevia_loopback.account_name()
        peer.peers[self.endpoint] = {'endpoint': self.endpoint, 'ssh_user': account}
        relay = self.root / 'relay.py'
        relay.write_text(RELAY, encoding='utf-8')
        native = [sys.executable, '-B', str(relay), str(self.port), '-tt', 'peer']
        peer.ssh_command = lambda endpoint, user: native
        status = peer.probe(self.endpoint, account)
        self.assertEqual(status['node']['control_version'], 1)
        self.assertTrue(any(row['id'] == self.endpoint for row in status['directory']))
        pairing = peer.storage.peer_connection(self.endpoint, peer.peers[self.endpoint])
        channel = peer.peer_control.channel((self.endpoint, account, pairing))
        child = channel.child
        self.assertIsNotNone(child)
        peer.peers[self.endpoint]['result'] = status
        self.assertEqual(wevia_manage.invoke(peer, self.endpoint, 'logs', {'kind': 'node'}, pairing),
                         {'text': '', 'truncated': False})
        self.assertIs(channel.child, child)
        peer.peer_control.forget(self.endpoint)
        with self.assertRaises(wevia_peer_control.ConnectionLost):
            channel.request(native, self.port, '/api/node-info', timeout=1)
        child.wait(timeout=5)

    def test_panel_only_queues_a_copy_refused_by_the_worker_slot(self):
        source, target = self.root / 'file', self.root / 'out'
        source.touch()
        target.mkdir()
        request = dict(action='storage-copy', source=dict(source='local', path=str(source)),
                       destination=dict(source='local', path=str(target)))
        headers = {'Origin': wb.ORIGIN, 'Content-Type': 'application/json', 'X-Workbench-Node': self.node.csrf}
        connection = HTTPConnection('127.0.0.1', self.port, timeout=5)
        self.addCleanup(connection.close)
        self.node.storage.jobs['pending'] = {'pending': True}
        with patch.object(wevia_storage, 'program', return_value='rclone'), \
                patch.object(self.node.storage, 'query', return_value='{"IsDir":false}'):
            for directory in (False, True):
                connection.request('POST', '/api/nodes', json.dumps(dict(request, directory=directory)), headers)
                response = connection.getresponse()
                self.assertEqual(response.status, 400)
                error = json.load(response)
                self.assertIn('来源类型已变化' if directory else '已有文件复制', error['error'])
                self.assertIs(error.get('copy_conflict', False), not directory)

    def test_events_send_a_snapshot_then_just_the_changed_fields(self):
        connection = HTTPConnection('127.0.0.1', self.port, timeout=5)
        self.addCleanup(connection.close)
        connection.request('GET', '/api/nodes-events')
        response = connection.getresponse()
        self.addCleanup(response.close)
        self.assertEqual(response.status, 200)

        def event(name):
            while line := response.readline():
                if line == ('event: ' + name + '\n').encode():
                    payload = response.readline()
                    self.assertTrue(payload.startswith(b'data: '))
                    return json.loads(payload[6:])
            self.fail('event stream ended')

        current = event('snapshot')
        self.assertIn('storage_status', current)
        self.assertIn('management_jobs', current)
        self.node.message = '状态已变更'
        self.node.panel_events.wake()
        self.assertEqual(event('patch'), {'message': '状态已变更'})

    def test_process_search_uses_the_same_sample_and_refreshes_in_background(self):
        ready = threading.Event()
        begin = threading.Event()
        rows = [{'name': 'fixture', 'pid': 10, 'ppid': 1, 'memory': 25, 'cpu': 1, 'identity': 'unit'}]

        def sample():
            begin.set()
            ready.wait(3)
            return rows

        with patch.object(wevia_manage.system, 'process_rows', side_effect=sample) as read:
            first = self.node.management_snapshot.processes('')
            self.assertTrue(first['refreshing'])
            self.assertEqual(first['processes'], [])
            self.assertTrue(begin.wait(2))
            ready.set()
            self.node.management_snapshot.pending['processes'][0].result(timeout=2)
            self.assertEqual(self.node.management_snapshot.processes('fix')['processes'], rows)
            self.assertEqual(self.node.management_snapshot.processes('10')['processes'], rows)
            read.assert_called_once()


class StorageInvalidationTest(unittest.TestCase):
    def test_copy_only_invalidates_the_destination_tree_and_related_clouds(self):
        storage = wevia_storage.Storage(None)
        marker = object()
        keys = [(location, path, marker) for location, path in [
            ('remote/a', 'parent'), ('remote/a', 'parent/new'), ('remote/a', 'parent/new/child'),
            ('remote/a', 'parent/sibling'), ('remote/a', 'other'), ('remote/b', 'parent')]]
        for key in keys:
            storage.browse_cache[key] = marker
        storage.cloud_capacity_cache.update(a=marker, b=marker, c=marker)
        storage.invalidate_transfer({'source': {'source': 'remote/c'}, 'target': 'parent/new', 'directory': True,
                                     'destination': {'source': 'remote/a', 'path': 'parent'}})
        self.assertEqual(list(storage.browse_cache), keys[3:])
        self.assertEqual(list(storage.cloud_capacity_cache), ['b'])


class PooledCloudTest(unittest.TestCase):
    @unittest.skipUnless(wevia_storage.program(), '需要已有的 Rclone')
    def test_cloud_listing_capacity_and_preflight_share_a_worker_per_remote(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            first, second = root / 'first', root / 'second'
            first.mkdir()
            second.mkdir()
            (first / 'sample.txt').write_text('one', encoding='utf-8')
            (second / 'different.txt').write_text('two', encoding='utf-8')
            env = {key: value for key, value in os.environ.items() if not key.startswith('RCLONE_')}
            env.update(RCLONE_CONFIG=str(root / 'isolated.conf'),
                       RCLONE_CONFIG_SAMPLE_TYPE='alias', RCLONE_CONFIG_SAMPLE_REMOTE=str(first),
                       RCLONE_CONFIG_SECOND_TYPE='alias', RCLONE_CONFIG_SECOND_REMOTE=str(second))
            storage = wevia_storage.Storage(None)
            self.addCleanup(storage.close)
            with patch.dict(os.environ, env, clear=True):
                location = {'source': 'remote/sample', 'path': ''}
                self.assertEqual([row['name'] for row in storage.browse(location)['entries']], ['sample.txt'])
                worker = storage.browse_pool.workers['remote/sample'][1]
                self.assertIn('quota', storage.cloud_capacity('sample', refresh=True))
                stat = storage.pooled_query(location, 'sample:sample.txt', env, 'stat')
                self.assertEqual(stat['item']['Size'], 3)
                info = storage.pooled_query(location, 'sample:', env, 'fsinfo')
                self.assertIn('Features', info)
                self.assertIs(storage.browse_pool.workers['remote/sample'][1], worker)
                self.assertEqual([row['name'] for row in storage.browse({
                    'source': 'remote/second', 'path': ''})['entries']], ['different.txt'])
                self.assertIsNot(storage.browse_pool.workers['remote/second'][1], worker)
                env['RCLONE_CONFIG_SAMPLE_REMOTE'] = str(second)
                os.environ['RCLONE_CONFIG_SAMPLE_REMOTE'] = str(second)
                self.assertEqual([row['name'] for row in storage.browse(location)['entries']], ['different.txt'])
                self.assertIsNot(storage.browse_pool.workers['remote/sample'][1], worker)
