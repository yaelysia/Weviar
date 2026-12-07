"""Storage explorer source metadata and transfer journals are owned by the node."""
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import wevia_storage as storage


class StorageMetadataTest(unittest.TestCase):
    def test_only_paired_devices_and_configured_remotes_are_sources(self):
        now = datetime.now(timezone.utc)
        peers = {
            'a' * 64: {'last_checked': now.isoformat(), 'result': {'ssh_connected': True}},
            'b' * 64: {'last_checked': now.isoformat(), 'error': 'probe failed'},
            'c' * 64: {'last_checked': None},
            'd' * 64: {'last_checked': (now - timedelta(minutes=3)).isoformat(),
                       'result': {'ssh_connected': True}},
        }
        node = SimpleNamespace(lock=threading.Lock(), peers=peers, device={'name': 'desk'},
                               directory={'a' * 64: {'name': 'server'}, 'e' * 64: {'name': 'other'}})
        api = storage.Storage(node)
        self.addCleanup(api.close)
        with patch.object(storage, 'program', return_value='rclone'), patch.object(api, 'remotes', return_value=['cloud']):
            response = api.sources()
        self.assertTrue(response['available'])
        local, *devices, remote = response['sources']
        self.assertEqual((local['kind'], local['name'], local['status']), ('local', 'desk', 'online'))
        self.assertEqual(local['roots'], storage.mount_points())
        self.assertEqual(local['shortcuts'][0]['path'], str(Path.home()))
        self.assertEqual([item['id'] for item in devices], ['peer/' + key for key in peers])
        self.assertEqual([item['status'] for item in devices], ['online', 'offline', 'unknown', 'unknown'])
        self.assertEqual(devices[0]['name'], 'server')
        self.assertEqual((remote['kind'], remote['path'], remote['status']), ('remote', '', 'configured'))

    @unittest.skipUnless(sys.platform.startswith('linux'), 'XDG user directories on Linux')
    def test_redirected_and_disabled_xdg_shortcuts(self):
        with tempfile.TemporaryDirectory() as temp:
            home = Path(temp)
            (home / '下载').mkdir()
            (home / 'config').mkdir()
            (home / 'config/user-dirs.dirs').write_text(
                'XDG_DOWNLOAD_DIR="$HOME/下载"\nXDG_DESKTOP_DIR="$HOME"\n', encoding='utf-8')
            with patch.dict(os.environ, XDG_CONFIG_HOME=str(home / 'config')):
                choices = {item['id']: item['path'] for item in storage.user_shortcuts(home)}
            self.assertEqual(choices, {'home': str(home), 'downloads': str(home / '下载')})

    def test_copy_persists_endpoint_labels_and_structured_worker_failure(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = {'source': 'local', 'path': str(root / 'sample')}
            dest = {'source': 'local', 'path': str(root / 'out')}
            node = SimpleNamespace(state=root, lock=threading.Lock(), device={'name': 'original'},
                                   update_in_progress=lambda _: False)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            script = ("import json,sys;print(json.dumps({'level':'error','msg':'immutable file modified'}),"
                      "file=sys.stderr);sys.exit(1)")
            with patch.object(api, 'query', return_value=b'{"IsDir":false}'), patch.object(
                    api, 'command', return_value=[sys.executable, '-c', script]):
                identifier = api.copy(source, dest, False)['job']
            api.jobs[identifier]['process'].wait(timeout=10)
            node.device['name'] = 'renamed'
            row = storage.Storage(node).status()['jobs'][0]
            self.assertEqual(row['source'], {**source, 'name': 'original'})
            self.assertEqual(row['destination'], {**dest, 'name': 'original'})
            self.assertIs(row['directory'], False)
            self.assertEqual(row['target'], str(root / 'out' / 'sample'))
            self.assertEqual((row['phase'], row['failure']['code']), ('error', 'conflict'))
            self.assertEqual(row['failure']['message'], row['error'])

    def test_copy_selects_peer_routes_only_for_an_advertised_destination(self):
        endpoint = 'd' * 64
        source_id = 'peer/' + endpoint
        info = {'platform': 'linux', 'capabilities': [storage.PEER_TRANSFER]}
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            node = SimpleNamespace(state=state, device={'endpoint': 'a' * 64}, lock=threading.Lock(),
                                   peers={endpoint: {'ssh_user': 'paired', 'result': {'node': info}}},
                                   directory={}, ssh_command=lambda *_: ['ssh', '-tt', 'node'],
                                   update_in_progress=lambda _: False)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            size = storage.PEER_COPY_MIN_BYTES
            def query(operation, paths, *args, **kwargs):
                if operation == 'lsjson':
                    return json.dumps({'IsDir': is_dir, 'Size': size}).encode()
                self.assertEqual(operation, 'backend')
                return json.dumps({'Name': 'sftp', 'Root': paths[1].split(':', 1)[1]}).encode()
            target = {'source': source_id, 'path': '/target'}
            remote = {'source': source_id, 'path': '/source/data'}
            local = {'source': 'local', 'path': str(state / 'data')}
            # The private SFTP environment is created after checking the user's options.
            clean = {k: v for k, v in os.environ.items() if not k.startswith('RCLONE_')}
            with patch.dict(os.environ, clean, clear=True), patch.object(api, 'query', side_effect=query), patch.object(
                    storage, 'program', return_value='rclone'), patch.object(api, 'start_copy') as launch:
                for src, is_dir, expected in [(remote, False, 'copy'), (local, True, 'upload'), (local, False, None)]:
                    api.copy(src, target, is_dir)
                    plan = launch.call_args.kwargs['plan']
                    self.assertEqual(plan['op'] if plan else None, expected)
                    if plan:
                        self.assertEqual(plan['target'], '/target/data')
                        self.assertIn('StrictHostKeyChecking=yes', plan['ssh'])
                is_dir = False
                size -= 1
                api.copy(remote, target, False)
                self.assertIsNone(launch.call_args.kwargs['plan'])
                size += 1
                with patch.dict(os.environ, RCLONE_FILTER='- *.tmp'):
                    api.copy(remote, target, False)
                    self.assertIsNone(launch.call_args.kwargs['plan'])
                info['capabilities'].clear()
                api.copy(remote, target, False)
                self.assertIsNone(launch.call_args.kwargs['plan'])

    def test_archive_phase_survives_subsequent_native_stats_and_panel_restart(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            job = root / 'storage-transfers' / ('a' * 32)
            job.mkdir(parents=True)
            (job / 'archive.sent').touch()
            (job / 'transfer.log').write_bytes(b'x' * 35000 + b'\n{"stats":{"bytes":3,"totalBytes":8}}\n')
            api = storage.Storage(SimpleNamespace(state=root))
            self.addCleanup(api.close)
            with patch.object(api, 'records', return_value=[{'id': job.name, 'phase': 'running'}]):
                row = api.status()['jobs'][0]
            self.assertEqual((row['stage'], row['bytes'], row['total']), ('materialize', 3, 8))

    def test_fallback_drops_probe_status_and_errors(self):
        with tempfile.TemporaryDirectory() as temp:
            job = Path(temp)
            def decline(plan, folder, log):
                log.write(b'{"level":"error","msg":"immutable file modified"}\n')
                (folder / 'archive.sent').touch()
            with (job / 'transfer.log').open('ab', buffering=0) as log, patch(
                    'wevia_storage_peer.run_peer', side_effect=decline):
                result = storage.run_transfer([[sys.executable, '-c', 'raise SystemExit(1)']], {'op': 'upload'}, job, log)
            self.assertEqual(result, 'error')
            self.assertFalse((job / 'archive.sent').exists())
            self.assertEqual((job / 'transfer.log').read_bytes(), b'')

    def test_conflict_survives_after_per_file_errors_leave_the_log_tail(self):
        for event in ({'level': 'notice', 'stats': {'lastError': 'immutable file modified'}},
                      {'level': 'notice', 'msg': 'Failed to copy: immutable file modified'}):
            with self.subTest(event=event):
                self.assertEqual(storage.transfer_failure(json.dumps(event).encode())['code'], 'conflict')

    def test_legacy_receipts_still_show_target_and_reason_without_inventing_locations(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            job = root / 'storage-transfers' / ('a' * 32)
            job.mkdir(parents=True)
            legacy = {'phase': 'error', 'created': 1, 'target': '/old/file', 'name': 'file', 'error': 'disk full'}
            (job / 'job.json').write_text(json.dumps(legacy))
            row = storage.Storage(SimpleNamespace(state=root)).status()['jobs'][0]
            self.assertIsNone(row.get('source'))
            self.assertIsNone(row.get('destination'))
            self.assertEqual(row['target'], '/old/file')
            self.assertEqual(row['failure'], {'code': 'transfer_failed', 'message': 'disk full'})
            self.assertEqual(json.loads((job / 'job.json').read_text()), legacy)

    def test_pairing_tokens_are_stable_for_metadata_but_not_repair_or_account_change(self):
        endpoint = 'a' * 64
        peer = {'ssh_user': 'alice', 'last_checked': None}
        node = SimpleNamespace(lock=threading.Lock(), peers={endpoint: peer}, device={}, directory={})
        api = storage.Storage(node)
        self.addCleanup(api.close)
        with node.lock:
            old = api.device_sources()[1]['connection']
            peer['name'] = 'renamed'
            self.assertEqual(api.device_sources()[1]['connection'], old)
            node.peers[endpoint] = {'ssh_user': 'bob'}
            new = api.device_sources()[1]['connection']
            self.assertNotEqual(old, new)
            node.peers[endpoint] = {'ssh_user': 'alice'}
            self.assertNotEqual(api.device_sources()[1]['connection'], old)
            node.peers.clear()
            api.device_sources()
            node.peers[endpoint] = peer
            self.assertNotEqual(api.device_sources()[1]['connection'], old)
            self.assertNotEqual(storage.Storage(node).device_sources()[1]['connection'],
                                api.device_sources()[1]['connection'])

    def test_copy_rejects_stale_source_and_destination_before_io_and_after_preflight(self):
        endpoint = 'b' * 64
        for peer_is_source in (True, False):
            with self.subTest(peer_is_source=peer_is_source), tempfile.TemporaryDirectory() as temp:
                node = SimpleNamespace(lock=threading.Lock(), peers={endpoint: {'ssh_user': 'alice'}},
                                       state=Path(temp), device={}, directory={},
                                       ssh_command=lambda *_: ['ssh', '-tt', 'peer'],
                                       update_in_progress=lambda _: False)
                api = storage.Storage(node)
                self.addCleanup(api.close)
                remote = {'source': 'peer/' + endpoint, 'path': '/file.txt' if peer_is_source else '/out'}
                remote = api.bound_location(remote)
                local = {'source': 'local', 'path': str(Path(temp) / ('out' if peer_is_source else 'file.txt'))}
                source, dest = (remote, local) if peer_is_source else (local, remote)
                node.peers[endpoint] = {'ssh_user': 'bob'}
                with patch.object(api, 'query') as query, patch.object(api, 'start_copy') as launch:
                    with self.assertRaisesRegex(ValueError, '连接已变更'):
                        api.copy(source, dest, False)
                    query.assert_not_called()
                    launch.assert_not_called()
                remote = api.bound_location({key: value for key, value in remote.items() if key != 'connection'})
                source, dest = (remote, local) if peer_is_source else (local, remote)

                def stat_source(operation, *args, **kwargs):
                    # The pairing changes during the source type check.
                    if operation == 'lsjson':
                        node.peers[endpoint] = {'ssh_user': 'charlie'}
                        return b'{"IsDir":false}'
                    return b'{"Name":"peer","Root":"/other"}'

                with patch.object(api, 'query', side_effect=stat_source), patch.object(
                        api, 'command', return_value=['rclone']), patch.object(
                        api, 'start_copy') as launch:
                    with self.assertRaisesRegex(ValueError, '连接已变更'):
                        api.copy(source, dest, False)
                    launch.assert_not_called()
