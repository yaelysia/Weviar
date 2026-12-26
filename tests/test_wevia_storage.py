"""Exercise storage browsing with account remotes and isolated peer configurations."""
from datetime import datetime, timezone
import json
import os
from pathlib import Path, PureWindowsPath
import shutil
import tempfile
import sys
import time
import threading
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import wevia_storage as storage


class StorageTest(unittest.TestCase):
    def test_copy_rejects_same_file_via_hard_link(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'data'
            source.touch()
            dest = root / 'out'
            dest.mkdir()
            (dest / source.name).hardlink_to(source)
            node = SimpleNamespace(lock=threading.Lock(), update_in_progress=lambda _: False)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            with patch.object(api, 'query', return_value=b'{"IsDir":false}'):
                with self.assertRaisesRegex(ValueError, '重叠'):
                    api.copy({'source': 'local', 'path': str(source)}, {'source': 'local', 'path': str(dest)}, False)

    def test_copy_rechecks_selected_object_id_and_rejects_ambiguous_references(self):
        node = SimpleNamespace(lock=threading.Lock(), update_in_progress=lambda _: False)
        api = storage.Storage(node)
        self.addCleanup(api.close)
        source = {'source': 'remote/drive', 'path': 'sample', 'object_id': 'old'}
        destination = {'source': 'local', 'path': str(Path.cwd())}
        with patch.object(api, 'remotes', return_value=['drive']), patch.object(
                api, 'query', return_value=b'{"IsDir":false,"ID":"replacement"}') as query:
            with self.assertRaisesRegex(ValueError, '来源项目已变化'):
                api.copy(source, destination, False)
            with self.assertRaisesRegex(ValueError, '同名'):
                api.copy({**source, 'path_error': storage.AMBIGUOUS_PATH}, destination, False)
            operations = [call.args[0] for call in query.call_args_list]
            self.assertEqual(operations.count('lsjson'), 1)
            self.assertLessEqual(operations.count('backend'), 1)

    def test_windows_peer_rejects_names_that_change_the_target_path(self):
        endpoint = 'a' * 64
        node = SimpleNamespace(lock=threading.Lock(), peers={endpoint: {'ssh_user': 'user'}},
                               directory={endpoint: {'platform': 'windows'}},
                               ssh_command=lambda *_: ['ssh', '-tt', 'peer'], update_in_progress=lambda _: False)
        api = storage.Storage(node)
        self.addCleanup(api.close)
        with patch.object(api, 'remotes', return_value=['drive']), patch.object(api, 'query') as query:
            for name in ('a\\b', 'a:b'):
                with self.subTest(name=name), self.assertRaisesRegex(ValueError, 'Windows'):
                    api.copy({'source': 'remote/drive', 'path': name}, {'source': 'peer/' + endpoint, 'path': '/D:/'}, False)
            query.assert_not_called()

    def test_extended_windows_backend_roots_compare_with_native_drive_and_unc_paths(self):
        class ResolvedWindowsPath(PureWindowsPath):
            def resolve(self):
                return self

        api = storage.Storage(SimpleNamespace(device={}))
        self.addCleanup(api.close)
        roots = [('D:/Data', '//?/D:/Data'), ('//server/share/Data', '//?/UNC/server/share/Data')]
        with patch.object(storage, 'Path', ResolvedWindowsPath), patch.object(storage, 'WINDOWS', True):
            for native, extended in roots:
                with self.subTest(root=native):
                    info = {'Root': extended, 'Name': 'local', 'Features': {'IsLocal': True}}
                    with patch.object(api, 'query', return_value=json.dumps(info).encode()):
                        self.assertEqual(api.identity('local', native, {}, 'folder'),
                                         api.identity('remote/drive', 'drive:', {}, 'folder'))

    @unittest.skipUnless(shutil.which('rclone'), '需要 PATH 上的 Rclone')
    def test_browse_follows_reconfigured_remote_before_snapshot_expires(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / 'rclone.conf'
            for name in ('first', 'second'):
                (root / name).mkdir()
                (root / name / name).touch()
            def configure(name):
                replacement = config.with_suffix('.new')
                replacement.write_text(f'[disk]\ntype = alias\nremote = {root / name}\n', encoding='utf-8')
                replacement.replace(config)

            configure('first')
            api = storage.Storage(None)
            self.addCleanup(api.close)
            location = {'source': 'remote/disk', 'path': ''}
            with patch.dict(os.environ, RCLONE_CONFIG=str(config)), patch.object(api, 'query', wraps=api.query) as queries:
                self.assertEqual(api.browse(location)['entries'][0]['name'], 'first')
                self.assertEqual(api.browse(location, query='FIRST')['matched'], 1)
                self.assertEqual([call.args[0] for call in queries.call_args_list].count('listremotes'), 1)
                configure('second')
                self.assertEqual(api.browse(location)['entries'][0]['name'], 'second')
                config.unlink()
                with self.assertRaisesRegex(ValueError, '找不到.*远端'):
                    api.browse(location)

    @unittest.skipUnless(shutil.which('rclone'), '需要 PATH 上的 Rclone')
    def test_browse_config_file_and_environment_aliases(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'sample.txt').write_text('sample')
            config = root / 'rclone.conf'
            config.write_text(f'[Account Drive]\ntype = alias\nremote = {root}\n', encoding='utf-8')
            settings = {
                'RCLONE_CONFIG': str(config),
                'RCLONE_CONFIG_WEVIA_ACCOUNT_TYPE': 'alias',
                'RCLONE_CONFIG_WEVIA_ACCOUNT_REMOTE': str(root),
            }
            api = storage.Storage(SimpleNamespace(lock=threading.Lock(), peers={}))
            self.addCleanup(api.close)
            with patch.dict(os.environ, settings), patch.object(storage, 'program', return_value=shutil.which('rclone')):
                sources = {item['id'] for item in api.sources()['sources']}
                for source in ('remote/Account Drive', 'remote/wevia_account'):
                    with self.subTest(source=source):
                        self.assertIn(source, sources)
                        result = api.browse({'source': source, 'path': ''})
                        self.assertIn('sample.txt', [item['name'] for item in result['entries']])

    @unittest.skipUnless(shutil.which('rclone'), '需要 PATH 上的 Rclone')
    def test_peer_browse_reuses_real_sftp_subsystem_across_uncached_directories(self):
        """The fixture is a real Rclone SFTP subsystem over the SSH pipe contract."""
        import wevia_browse_pool as pool
        from http.client import HTTPConnection

        executable = shutil.which('rclone')
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            tree = root / 'tree'
            for name in ('first', 'second'):
                (tree / name).mkdir(parents=True)
                (tree / name / (name + '.txt')).write_bytes(name.encode())
            calls = root / 'handshakes'
            proxy = root / 'ssh_fixture.py'
            proxy.write_text(
                'import subprocess,sys\n'
                'assert sys.argv[-2:] == ["-s","sftp"], sys.argv\n'
                'with open(sys.argv[3],"a",encoding="utf-8") as f:f.write("sftp\\n")\n'
                'raise SystemExit(subprocess.call([sys.argv[1],"serve","sftp",sys.argv[2],'
                '"--stdio","--log-level=ERROR"]))\n', encoding='utf-8')
            config = root / 'rclone.conf'
            config.touch()
            (root / 'known_hosts').touch()
            (root / 'key').touch()
            endpoint = 'c' * 64
            source = 'peer/' + endpoint
            peer = {'ssh_user': 'alice', 'result': {'node': {'platform': 'linux'}}}
            node = SimpleNamespace(lock=threading.RLock(), peers={endpoint: peer},
                                   directory={}, state=root, identity=root / 'key',
                                   ssh_command=lambda *_: [sys.executable, '-B', str(proxy),
                                       executable, str(tree), str(calls), '-tt', 'peer'])
            api = storage.Storage(node)
            self.addCleanup(api.close)
            try:
                env = {k: v for k, v in os.environ.items() if not k.startswith('RCLONE_')}
                env['RCLONE_CONFIG'] = str(config)
                with patch.dict(os.environ, env, clear=True), patch.object(storage, 'program', return_value=executable):
                    location = api.bound_location({'source': source, 'path': '/'})
                    listing = api.browse(location)
                    self.assertEqual([row['name'] for row in listing['entries']], ['first', 'second'])
                    for name in ('first', 'second', 'first'):
                        result = api.browse({**location, 'path': '/' + name}, refresh=True)
                        self.assertEqual([row['name'] for row in result['entries']], [name + '.txt'])
                        self.assertEqual(result['entries'][0]['path'], '/' + name + '/' + name + '.txt')
                    self.assertEqual(calls.read_text().splitlines(), ['sftp'])
                    reader = api.browse_pool.workers[source][1]
                    connection = HTTPConnection('127.0.0.1', reader.port, timeout=5)
                    try:
                        connection.request('POST', '/operations/list', b'{}',
                                           {'Content-Type': 'application/json'})
                        self.assertEqual(connection.getresponse().status, 401)
                    finally:
                        connection.close()

                    # Oversized replies must still use the existing CLI listing
                    # and preserve its metadata rather than dropping entries.
                    with patch.object(pool, 'MAX_REPLY', 1):
                        fallback = api.browse({**location, 'path': '/first'}, refresh=True)
                    self.assertEqual(fallback, result)
                    self.assertEqual(calls.read_text().splitlines(), ['sftp', 'sftp'])
                    api.browse_pool.forget(source)
                    self.assertIsNotNone(reader.process.poll())
                    node.peers[endpoint] = {**peer, 'ssh_user': 'bob'}
                    with self.assertRaisesRegex(ValueError, '连接已变更'):
                        api.browse(location)
                    api.browse({'source': source, 'path': '/second'})
                    new_reader = api.browse_pool.workers[source][1]
                    self.assertIsNot(new_reader, reader)
                    self.assertEqual(calls.read_text().splitlines(), ['sftp', 'sftp', 'sftp'])
                    new_reader.used -= pool.IDLE_SECONDS + 1
                    api.browse_pool.reap()
                    self.assertNotIn(source, api.browse_pool.workers)
                    self.assertIsNotNone(new_reader.process.poll())
            finally:
                api.close()

    def test_large_directory_only_pays_for_one_oversize_rc_reply(self):
        import wevia_browse_pool as pool
        with patch.object(pool.subprocess, 'Popen'), patch.object(pool.threading, 'Thread'), \
                patch.object(pool, 'HTTPConnection') as http, patch.object(pool.time, 'monotonic', return_value=1) as clock:
            reader = pool.Reader('fixture', {})
            reader.ready.set()
            reader.port = 1
            reader.process.poll.return_value = None
            response = http.return_value.getresponse.return_value
            response.status = 200
            response.read.side_effect = [b'x' * (pool.MAX_REPLY + 1), b'{"list":[]}', b'{"list":[]}']
            for _ in range(2):
                with self.assertRaises(pool.Fallback):
                    reader.listing('remote:', 'large')
            self.assertEqual(http.call_count, 1)
            self.assertEqual(reader.listing('remote:', 'small'), [])
            clock.return_value = 92
            self.assertEqual(reader.listing('remote:', 'large'), [])
            self.assertEqual(http.call_count, 3)

    def test_browse_pool_path_preserves_absolute_relative_and_windows_roots(self):
        from wevia_browse_pool import listing_path
        cases = [
            ('peer:/', False, ('peer:/', '')),
            ('peer:/home/目录', False, ('peer:/', 'home/目录')),
            ('peer:relative/path', False, ('peer:', 'relative/path')),
            ('peer:/C:/', True, ('peer:/C:/', '')),
            ('peer:/D:/folder', True, ('peer:/D:/', 'folder')),
            ('peer://server/share', True, None),
            ('peer:../parent', False, None),
        ]
        for path, windows, expected in cases:
            with self.subTest(path=path):
                self.assertEqual(listing_path(path, windows), expected)

    def test_peer_and_same_named_account_remote_keep_their_own_settings(self):
        endpoint = 'a' * 64
        name = 'wevia_' + endpoint
        user_key = f'RCLONE_CONFIG_{name.upper()}_TYPE'
        node = SimpleNamespace(lock=threading.Lock(), peers={endpoint: {'ssh_user': 'user'}},
                               directory={}, ssh_command=lambda *_: ['ssh', '-tt', 'peer'])
        api = storage.Storage(node)
        self.addCleanup(api.close)
        env = {user_key: 'alias'}
        with patch.object(api, 'remotes', return_value=[name]):
            peer = api.location({'source': 'peer/' + endpoint, 'path': '/'}, env)[0].partition(':')[0]
            remote = api.location({'source': 'remote/' + name, 'path': ''}, env)[0]
        self.assertNotEqual(peer, name)
        self.assertEqual(remote, name + ':')
        self.assertEqual(env[user_key], 'alias')
        self.assertEqual(env['RCLONE_CONFIG_' + peer.upper() + '_TYPE'], 'sftp')
        self.assertIn('StrictHostKeyChecking=yes', env['RCLONE_CONFIG_' + peer.upper() + '_SSH'])

    def test_unsupported_copy_flag_identifies_the_required_upgrade(self):
        self.assertIn('升级', storage.error_text(b'Error: unknown flag: --inplace\nUsage: rclone copyto'))

    def test_remote_copy_enumerates_accounts_once_but_rechecks_each_request(self):
        with tempfile.TemporaryDirectory() as directory:
            node = SimpleNamespace(state=Path(directory), device={}, lock=threading.Lock(),
                                   update_in_progress=lambda _: False)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            accounts = b'inbox:\narchive:\n'

            def query(operation, paths=(), flags=(), environment=None):
                if operation == 'listremotes':
                    return accounts
                if operation == 'backend':
                    return json.dumps({'Name': paths[1], 'Root': '/'}).encode()
                self.assertEqual((operation, flags), ('lsjson', ('--stat', '--no-mimetype')))
                return b'{"IsDir":false}'

            src = {'source': 'remote/inbox', 'path': 'folder/a'}
            dst = {'source': 'remote/archive', 'path': 'out'}
            with patch.object(api, 'query', side_effect=query) as calls, patch.object(
                    storage, 'program', return_value='rclone'), patch.object(api, 'start_copy') as launch:
                api.copy(src, dst, False)
                self.assertCountEqual([call.args[0] for call in calls.call_args_list],
                                      ['listremotes', 'lsjson', 'backend', 'backend'])
                command = launch.call_args.args[0]
                self.assertIn('--immutable', command)
                self.assertEqual(command[-2:], ['inbox:folder/a', 'archive:out/a'])
                accounts = b'inbox:\n'
                with self.assertRaisesRegex(ValueError, '找不到.*远端'):
                    api.copy(src, dst, False)
                self.assertEqual(launch.call_count, 1)

    def test_managed_peer_skips_features_only_for_distinct_devices(self):
        endpoint = 'a' * 64
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            node = SimpleNamespace(state=root, device={'endpoint': 'b' * 64}, directory={},
                                   peers={endpoint: {'ssh_user': 'alice'}}, lock=threading.Lock(),
                                   ssh_command=lambda *_: ['ssh', '-tt', 'peer'],
                                   update_in_progress=lambda _: False)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            src = {'source': 'peer/' + endpoint, 'path': '/root/a'}
            dest = {'source': 'local', 'path': str(root)}

            def query(operation, *args, **kwargs):
                if operation == 'lsjson':
                    return b'{"IsDir":false}'
                self.assertEqual(operation, 'backend')
                return json.dumps({'Name': 'sftp', 'Root': str(root)}).encode()

            with patch.object(api, 'query', side_effect=query) as calls, patch.object(
                    storage, 'program', return_value='rclone'), patch.object(api, 'start_copy') as launch:
                api.copy(src, dest, False)
                self.assertEqual([call.args[0] for call in calls.call_args_list], ['lsjson'])
                peer_alias = launch.call_args.args[0][-2].partition(':')[0]
                self.assertIn('StrictHostKeyChecking=yes', launch.call_args.args[1][
                              'RCLONE_CONFIG_' + peer_alias.upper() + '_SSH'])
                node.device['endpoint'] = endpoint
                with self.assertRaisesRegex(ValueError, '重叠'):
                    api.copy(src, dest, False)
                self.assertEqual(launch.call_count, 1)
                self.assertCountEqual([call.args[0] for call in calls.call_args_list], ['lsjson', 'lsjson', 'backend'])

    @unittest.skipUnless(shutil.which('rclone'), '需要 PATH 上的 Rclone')
    def test_overlap_through_local_alias_correct_type_and_bounded_listing(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / 'folder'
            src.mkdir()
            for i in range(204):
                (src / f'item-{i:03}.txt').touch()
            node = SimpleNamespace(state=root, device={}, lock=threading.Lock(), peers={}, update_in_progress=lambda _: False)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            settings = {'RCLONE_CONFIG': str(root / 'unused'), 'RCLONE_CONFIG_DRIVE_TYPE': 'alias',
                        'RCLONE_CONFIG_DRIVE_REMOTE': str(root)}
            with patch.dict(os.environ, settings), patch.object(storage, 'program', return_value=shutil.which('rclone')):
                local = {'source': 'local', 'path': str(src)}
                remote = {'source': 'remote/drive', 'path': 'folder'}
                with self.assertRaisesRegex(ValueError, '重叠'):
                    api.copy(local, remote, True)
                with self.assertRaisesRegex(ValueError, '类型已变化'):
                    api.copy(local, remote, False)
                first = api.browse(remote)
                self.assertEqual(len(first['entries']), 200)
                second = api.browse(remote, first['next'])
                self.assertIsNone(second['next'])
                self.assertEqual([row['name'] for row in second['entries']], [f'item-{i:03}.txt' for i in range(200, 204)])

    def test_source_copy_preserves_resume_data_and_native_request_receipts(self):
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            api = storage.Storage(SimpleNamespace(state=state))
            self.addCleanup(api.close)
            folder = state / 'storage-transfers'
            def create(index, **fields):
                task = folder / f'{index:032x}'
                task.mkdir(parents=True)
                row = dict(id=task.name, phase='complete', created=index)
                row.update(fields)
                (task / 'job.json').write_text(json.dumps(row))
                (task / 'checkpoint').touch()
                return task
            cancelled = create(0, mode='native', phase='cancelled')
            done = create(1, mode='native', native_request={'source': 'existing'})
            other = create(2, mode='future-worker')
            discarded = create(14, mode='native', phase='cancelled', checkpoint_discarded=True)
            for i in range(15, 26):
                create(i)
            with patch.object(storage.subprocess, 'Popen', side_effect=OSError('test')), self.assertRaises(OSError):
                api.start_copy(['rclone'], {}, 'test', '/test', None)
            for task in (cancelled, other):
                self.assertTrue((task / 'checkpoint').exists())
            self.assertFalse(done.exists())
            self.assertFalse(discarded.exists())
            self.assertTrue(json.loads((state / 'storage-transfer-receipts' / (discarded.name + '.json')).read_text())['checkpoint_discarded'])
            receipt = json.loads((state / 'storage-transfer-receipts' / (done.name + '.json')).read_text())
            self.assertTrue(receipt['history_pruned'])
            self.assertEqual(receipt['native_request']['source'], 'existing')

    def test_worker_survives_node_restart_and_can_be_cancelled_from_new_instance(self):
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            node = SimpleNamespace(state=state)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            script = "import json,sys,time;print(json.dumps({'level':'info','object':'done.txt','msg':'Copied (new)'}),file=sys.stderr,flush=True);time.sleep(30)"
            identifier = api.start_copy([sys.executable, '-c', script], os.environ.copy(), 'archive', '/out/archive', None)['job']
            worker = api.jobs[identifier]['process']
            try:
                api.close()
                restarted = storage.Storage(node)
                self.addCleanup(restarted.close)
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline and not restarted.results(identifier)['entries']:
                    time.sleep(.05)
                self.assertTrue(restarted.copying())
                with self.assertRaises(storage.CopyConflict):
                    restarted.start_copy([], {}, 'second', '/out/second', None)
                with patch.object(storage, 'log_tail', side_effect=AssertionError('回收不需要进度日志')):
                    restarted.reap()
                self.assertEqual(restarted.results(identifier)['entries'][0]['name'], 'done.txt')
                restarted.cancel(identifier)
                worker.wait(timeout=5)
                with patch.object(restarted, 'invalidate_transfer') as invalidate:
                    self.assertEqual(restarted.status()['jobs'][0]['phase'], 'cancelled')
                    restarted.status()
                    invalidate.assert_called_once()
                    self.assertEqual(invalidate.call_args.args[0]['id'], identifier)
                self.assertFalse(restarted.copying())
            finally:
                if worker.poll() is None:
                    api.cancel(identifier)
                    worker.wait(timeout=5)



class CloudManagementTest(unittest.TestCase):
    def test_quota_and_directional_limits_and_retained_receipts(self):
        import wevia_cloud as cloud
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            ledger = cloud.Ledger(state)
            defaults = dict.fromkeys(cloud.FIELDS)
            ledger.save('a', {**defaults, 'download_limit': 100, 'download_rate': 2048})
            ledger.save('b', {**defaults, 'upload_limit': 150, 'upload_rate': 4096})
            source, destination = {'source': 'remote/a'}, {'source': 'remote/b'}
            self.assertEqual(cloud.scope(source, destination), [('a', 'download'), ('b', 'upload')])
            period = '2025-12'
            now = datetime(2025, 12, 7, 12, tzinfo=timezone.utc).timestamp()
            receipt = {'id': 'x', 'phase': 'complete', 'cloud_month': period, 'source': source,
                       'destination': destination, 'created': now - 60, 'cloud_bytes': 30}
            ledger.retain([receipt], state)
            ledger.retain([receipt], state)
            restarted = cloud.Ledger(state)
            rows = restarted.summary(['a', 'b'], [], state, now)['remotes']
            self.assertEqual(rows[0]['usage']['download']['remaining'], 70)
            self.assertEqual(rows[1]['usage']['upload']['bytes'], 30)
            self.assertEqual(rows[1]['usage']['download']['bytes'], 0)
            cmd = restarted.prepare(cloud.scope(source, destination), [], state, now,
                                    ['rclone', 'copy', '--', 'a:', 'b:'], {}, None)
            self.assertEqual(cmd[cmd.index('--max-transfer') + 1], '70B')
            self.assertEqual(cmd[cmd.index('--bwlimit') + 1], '2048B')
            upload = restarted.prepare([('b', 'upload')], [], state, now,
                                       ['rclone', 'copyto', '--', 'src', 'b:dst'], {})
            self.assertEqual(upload[upload.index('--bwlimit') + 1], '4096B')
            other = restarted.prepare([('b', 'download')], [], state, now,
                                      ['rclone', 'copyto', '--', 'b:src', 'dst'], {})
            self.assertNotIn('--bwlimit', other)
            self.assertIn('--disable', cmd)
            with self.assertRaisesRegex(ValueError, '超过'):
                restarted.prepare(cloud.scope(source, destination), [], state, now,
                                  cmd, {}, 71)
            self.assertEqual(restarted.summary(['a'], [], state, datetime(2026, 1, 1, tzinfo=timezone.utc).timestamp())
                             ['remotes'][0]['usage']['download']['remaining'], 100)
            restarted.save('a', {**defaults, 'download_limit': 0})
            with self.assertRaisesRegex(ValueError, '额度已用完'):
                restarted.prepare(cloud.scope(source, destination), [], state, now, cmd, {})
            with self.assertRaises(ValueError):
                restarted.save('b', {**defaults, 'upload_rate': 0})

    def test_native_cloud_retry_has_process_boundaries_not_progress_rollbacks(self):
        import wevia_cloud as cloud
        lines = [b'{"stats":{"bytes":60}}', b'{"weviaCloudAttempt":2}', b'{"stats":{"bytes":0}}',
                 b'{"stats":{"bytes":100}}', b'{"stats":{"bytes":80}}', b'{"stats":{"bytes":100}}']
        self.assertEqual(cloud.measure(lines), 160)
        self.assertEqual(cloud.active_stats(lines)[0], 160)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'transfer.log'
            scanner = cloud.TrafficScan()
            with patch.object(cloud.wevia_native_storage, 'scan_traffic', return_value=None):
                for line in lines:
                    with path.open('ab') as f:
                        f.write(line + b'\n')
                    scanner.read(path, 10, 20)
            self.assertEqual(scanner.count, 160)
            self.assertEqual(sum(scanner.buckets.values()), 160)
            offset = path.stat().st_size
            self.assertEqual(storage.log_tail(path.parent, offset), b'')
            with path.open('ab') as f:
                f.write(b'{"nativeStats":{"bytes":9}}')
            self.assertEqual(json.loads(storage.log_tail(path.parent, offset))['nativeStats']['bytes'], 9)

    def test_server_side_and_partial_stats_and_unknown_capacity(self):
        import wevia_cloud as cloud
        data = [
            b'not json',
            b'{"stats":{"bytes":80,"serverSideCopyBytes":70,"speed":8}}',
            b'{"stats":{"bytes":100,"serverSideCopyBytes":70,"speed":12}}',
        ]
        self.assertEqual(cloud.measure(data), 30)
        self.assertEqual(cloud.active_stats(data), (30, 12))
        retry = [b'{"stats":{"bytes":16,"pendingAssistanceBytes":4}}',
                 b'{"stats":{"bytes":16,"retryBytes":4}}']
        self.assertEqual(cloud.measure(retry), 20)
        self.assertEqual(cloud.quota_fields({'total': None, 'used': 0, 'free': -1}), {'used': 0})
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            ledger = cloud.Ledger(root)
            now = datetime(2025, 12, 7, 12, tzinfo=timezone.utc).timestamp()
            row = {'id': 'job', 'source': {'source': 'remote/a'}, 'phase': 'running',
                   'cloud_month': '2025-12', 'created': now-60}
            folder = root / 'job'
            folder.mkdir()
            (folder / 'transfer.log').write_bytes(b'\n'.join(data) + b'\n')
            active = ledger.summary(['a'], [row], root, now)
            self.assertEqual(active['remotes'][0]['usage']['download']['bytes'], 30)
            self.assertEqual(active['remotes'][0]['usage']['download']['speed'], 12)
            done = {**row, 'phase': 'cancelled', 'cloud_bytes': 30}
            finished = ledger.summary(['a'], [done], root, now)
            self.assertEqual(finished['remotes'][0]['usage']['download']['uncertain'], 1)

    def test_daily_monthly_reset_boundaries_and_restart(self):
        import wevia_cloud as cloud
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            ledger = cloud.Ledger(root)
            now = datetime(2025, 12, 1, 0, 31, tzinfo=timezone.utc).timestamp()
            policy = {**cloud.default_policy(), 'zone': 'UTC+08:00', 'reset': '08:30',
                      'upload_day_limit': 25, 'upload_limit': 100, 'upload_rate': 2048}
            ledger.save('a', policy)
            row = {'id': 'boundary', 'destination': {'source': 'remote/a'}, 'phase': 'running',
                   'cloud_month': '2025-12', 'created': now-180}
            folder = root / row['id']
            folder.mkdir()
            log = folder / 'transfer.log'
            log.write_text(json.dumps({'time': '2025-12-01T00:29:59.123456789Z', 'stats': {'bytes': 30, 'speed': 8}})+'\n',
                           encoding='utf-8')
            first = ledger.summary(['a'], [row], root, now)['remotes'][0]
            self.assertEqual(first['usage']['upload']['today'], 0)
            self.assertEqual(first['history'][-2]['upload'], 30)
            with log.open('a', encoding='utf-8') as stream:
                stream.write(json.dumps({'time': '2025-12-01T08:30:01.12345+08:00', 'stats': {'bytes': 50, 'speed': 20}})+'\n')
            current = ledger.summary(['a'], [row], root, now)['remotes'][0]
            self.assertEqual(current['usage']['upload']['today'], 20)
            self.assertEqual(current['usage']['upload']['bytes'], 20)
            self.assertEqual(current['usage']['upload']['day_remaining'], 5)
            self.assertEqual(current['usage']['upload']['remaining'], 80)
            self.assertEqual(current['history'][-1]['upload'], 20)
            done = {**row, 'phase': 'complete', 'cloud_bytes': 50}
            finished = ledger.summary(['a'], [done], root, now)['remotes'][0]
            self.assertEqual(finished['usage']['upload']['uncertain'], 0)
            restarted = cloud.Ledger(root)
            restored = restarted.summary(['a'], [], root, now)['remotes'][0]
            self.assertEqual(restored['usage']['upload']['today'], 20)
            self.assertEqual(restored['history'], finished['history'])
            cmd = restarted.prepare([('a', 'upload')], [], root, now,
                                    ['rclone', 'copyto', '--', 'src', 'a:dst'], {})
            self.assertEqual(cmd[cmd.index('--max-transfer')+1], '5B')
            self.assertEqual(cmd[cmd.index('--bwlimit')+1], '2048B')
            with self.assertRaisesRegex(ValueError, '超过'):
                restarted.prepare([('a', 'upload')], [], root, now, cmd, {}, 6)
            # Changing the reset time regroups actual recorded minutes instead
            # of throwing away the previous daily traffic.
            restarted.save('a', {**policy, 'reset': '00:00'})
            changed = restarted.summary(['a'], [], root, now)['remotes'][0]
            self.assertEqual(changed['usage']['upload']['today'], 50)
            self.assertEqual(changed['usage']['upload']['bytes'], 50)
            with self.assertRaisesRegex(ValueError, '今日'):
                restarted.prepare([('a', 'upload')], [], root, now, cmd, {})
            for bad in ({'zone': 'UTC+15:00'}, {'reset': '25:00'}, {'upload_day_limit': -1}):
                with self.assertRaises(ValueError):
                    restarted.save('a', {**policy, **bad})

    def test_interrupted_receipt_follows_remote_month_after_tasks_are_pruned(self):
        import wevia_cloud as cloud
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            now = datetime(2025, 12, 1, 1, tzinfo=timezone.utc).timestamp()
            ledger = cloud.Ledger(root)
            ledger.save('a', {**cloud.default_policy(), 'zone': 'UTC-05:00'})
            row = {'id': 'interrupted', 'destination': {'source': 'remote/a'}, 'phase': 'error',
                   'cloud_month': '2025-12', 'created': now - 10}
            ledger.retain([row], root)
            restarted = cloud.Ledger(root)
            def uncertain(at):
                summary = restarted.summary(['a'], [], root, at)
                return summary['remotes'][0]['usage']['upload']['uncertain']
            self.assertEqual(uncertain(now), 1)
            self.assertEqual(uncertain(now + 5 * 3600), 0)

    def test_capacity_estimates_free_with_total_and_used(self):
        from wevia_cloud import quota_fields

        self.assertEqual(quota_fields({'total': 5368709120, 'used': 829387334}),
                         {'total': 5368709120, 'used': 829387334, 'free': 4539321786, 'free_estimated': True})
        self.assertEqual(quota_fields({'total': 100, 'used': 30, 'free': 0}),
                         {'total': 100, 'used': 30, 'free': 0})
        self.assertEqual(quota_fields({'total': 100, 'used': 120})['free'], 0)
        for sample in ({'total': 100}, {'used': 30}, {'total': 100, 'used': 30, 'other': 10},
                       {'total': 100, 'used': 30, 'trashed': 20}, {'total': 0, 'used': 0}):
            with self.subTest(sample=sample):
                self.assertNotIn('free', quota_fields(sample))

    def test_capacity_uses_about_and_policy_validates_configured_remote(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            node = SimpleNamespace(state=root)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            def query(operation, paths=(), flags=(), environment=None):
                if operation == 'listremotes':
                    return b'cloud:\n'
                self.assertEqual((operation, paths), ('about', ('cloud:',)))
                self.assertIn('--json', flags)
                return b'{"total":100,"used":30,"free":70}'
            with patch.object(api, 'query', side_effect=query), patch.object(api, 'browse_config_key', return_value='same'):
                self.assertEqual(api.cloud_capacity('cloud')['quota']['free'], 70)
                self.assertEqual(api.cloud_capacity('cloud')['quota']['total'], 100)
                with self.assertRaises(ValueError):
                    api.cloud_policy('removed', {})
                self.assertTrue(api.cloud_policy('cloud', {
                    'upload_limit': 1000, 'download_limit': None, 'upload_rate': None, 'download_rate': None})['accepted'])
                self.assertEqual(api.cloud_summary()['remotes'][0]['policy']['upload_limit'], 1000)

    @unittest.skipUnless(shutil.which('rclone'), '需要 PATH 上的 Rclone')
    def test_real_rclone_transfer_receipts_and_budget_rejection(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            remote, downloaded = root / 'cloud', root / 'downloaded'
            remote.mkdir()
            downloaded.mkdir()
            config = root / 'rclone.conf'
            config.write_text(f'[cloud]\ntype = alias\nremote = {remote}\n', encoding='utf-8')
            payload = root / 'sample.bin'
            payload.write_bytes(b'x' * 65536)
            node = SimpleNamespace(state=root, lock=threading.Lock(), device={}, peers={},
                                   update_in_progress=lambda _: False)
            api = storage.Storage(node)
            self.addCleanup(api.close)
            policy = {'upload_limit': 262144, 'download_limit': 131072, 'upload_day_limit': 131072,
                      'upload_rate': 10485760, 'download_rate': None}
            def wait(result):
                worker = api.jobs[result['job']]['process']
                try:
                    worker.wait(timeout=20)
                finally:
                    if worker.poll() is None:
                        api.cancel(result['job'])
                        worker.wait(timeout=5)
                job = next(row for row in api.status()['jobs'] if row['id'] == result['job'])
                self.assertEqual(job['phase'], 'complete', job)
            logging = {'RCLONE_LOG_FILE': str(root / 'account.log')}
            if sys.platform.startswith('linux'):
                logging['RCLONE_LOG_SYSTEMD'] = 'true'
            with patch.dict(os.environ, RCLONE_CONFIG=str(config), **logging), patch.object(
                    storage, 'program', return_value=shutil.which('rclone')):
                api.cloud_policy('cloud', policy)
                wait(api.copy({'source': 'local', 'path': str(payload)}, {'source': 'remote/cloud', 'path': ''}, False))
                self.assertEqual((remote / payload.name).read_bytes(), payload.read_bytes())
                wait(api.copy({'source': 'remote/cloud', 'path': payload.name},
                              {'source': 'local', 'path': str(downloaded)}, False))
                self.assertEqual((downloaded / payload.name).read_bytes(), payload.read_bytes())
                restarted = storage.Storage(node)
                self.addCleanup(restarted.close)
                result = restarted.cloud_summary()['remotes'][0]
                self.assertEqual(result['usage']['upload']['bytes'], 65536)
                self.assertEqual(result['usage']['download']['bytes'], 65536)
                self.assertEqual(result['usage']['upload']['remaining'], 196608)
                self.assertEqual(result['usage']['upload']['today'], 65536)
                self.assertEqual(result['usage']['download']['today'], 65536)
                self.assertEqual(result['usage']['upload']['day_remaining'], 65536)
                larger = root / 'larger.bin'
                larger.write_bytes(b'x' * 65537)
                with self.assertRaisesRegex(ValueError, '超过'):
                    restarted.copy({'source': 'local', 'path': str(larger)}, {'source': 'remote/cloud', 'path': ''}, False)
