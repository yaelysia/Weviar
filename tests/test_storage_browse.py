"""Explorer listing contracts shared by local, paired and configured storage."""
import json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path, PureWindowsPath
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import wevia_storage as storage
from workbench_node import Node


class StorageBrowseTest(unittest.TestCase):
    def setUp(self):
        self.node = SimpleNamespace(storage=storage.Storage(None))
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.location = {'source': 'local', 'path': str(self.root)}
        self.files = []
        self.scans = 0

        def listing(operation, paths, flags, env, output):
            self.assertEqual(operation, 'lsjson')
            self.scans += 1
            output.write('[\n' + ',\n'.join(json.dumps(row) for row in self.files) + '\n]')

        query = patch.object(self.node.storage, 'query', listing)
        query.start()
        self.addCleanup(query.stop)

    def browse(self, **params):
        return Node.operate(self.node, {'action': 'storage-browse', 'location': self.location, **params})

    def file(self, name, size=1, modified='', directory=False):
        self.files.append({'Name': name, 'IsDir': directory, 'Size': size, 'ModTime': modified})

    def test_search_counts_whole_folder_and_legacy_cursor(self):
        for index in range(205):
            self.file(f'document-{index:03}.txt', index)
        self.file('名字 "Archive",Straße.ZIP')
        first = self.browse()
        self.assertEqual((first['total'], first['matched'], len(first['entries'])), (206, 206, 200))
        self.assertEqual(first['next'], [False, 'document-199.txt'])
        second = self.browse(after=first['next'])
        self.assertEqual((second['total'], len(second['entries']), second['next']), (206, 6, None))
        result = self.browse(query='STRASSE')
        self.assertEqual((result['total'], result['matched'], result['next']), (206, 1, None))
        entry = result['entries'][0]
        self.assertEqual(entry['type'], 'zip')
        self.assertEqual(entry['path'], str(self.root / entry['name']))
        self.assertEqual(result['breadcrumbs'][-1]['path'], self.location['path'])
        self.assertEqual(result['parent'], str(self.root.parent))
        self.assertEqual(self.scans, 1)

    def test_refresh_expiry_and_local_directory_changes_read_again(self):
        directory = self.root / 'folder'
        directory.mkdir()
        self.location['path'] = str(directory)
        with patch.object(storage.time, 'monotonic', return_value=100) as clock:
            self.assertEqual(self.browse()['total'], 0)
            self.file('a')
            self.assertEqual(self.browse()['total'], 0)
            self.assertEqual(self.browse(refresh=True)['total'], 1)
            self.file('b')
            clock.return_value += storage.BROWSE_CACHE_SECONDS
            self.assertEqual(self.browse()['total'], 2)
            self.file('c')
            # Replacing the directory at the same path changes its identity.
            directory.rename(self.root / 'previous')
            directory.mkdir()
            self.assertEqual(self.browse()['total'], 3)
            self.assertEqual(self.scans, 4)

    def test_config_switch_during_scan_does_not_cache_another_accounts_rows(self):
        api = self.node.storage
        config = 'original'
        original = api.query
        def scan(*args):
            nonlocal config
            if self.scans == 0:
                config = 'replacement'
            self.files.clear()
            self.file(config)
            original(*args)

        self.location = {'source': 'remote/cloud', 'path': ''}
        with patch.object(api, 'remotes', return_value=['cloud']), patch.object(
                api, 'browse_config_key', side_effect=lambda env: config), patch.object(api, 'query', scan):
            self.assertEqual(self.browse()['entries'][0]['name'], 'replacement')
            config = 'original'
            self.assertEqual(self.browse()['entries'][0]['name'], 'original')
            self.assertEqual(self.browse()['entries'][0]['name'], 'original')
            self.assertEqual(self.scans, 2)

    @patch.object(storage, 'BROWSE_CACHE_BYTES', 1)
    @patch.object(storage, 'BROWSE_PAGE', 2)
    def test_oversized_directory_streams_all_pages_without_retaining_rows(self):
        for name in ('a', 'b', 'c'):
            self.file(name)
        first = self.browse()
        self.assertEqual(first['total'], 3)
        second = self.browse(after=first['next'])
        self.assertEqual([row['name'] for row in second['entries']], ['c'])
        self.assertEqual(self.scans, 2)

    @patch.object(storage, 'BROWSE_CACHE_BYTES', 330 * 1024)
    def test_decoded_oversize_releases_reservations_and_streams_the_next_page(self):
        for i in range(2000):
            self.file(f'{i:04}')
        api = self.node.storage
        with patch.object(api, 'load_snapshot', wraps=api.load_snapshot) as build:
            first = self.browse()
            second = self.browse(after=first['next'])
            self.assertEqual(build.call_count, 1)
        self.assertEqual(second['entries'][0]['name'], '0200')
        self.assertEqual(second['matched'], 2000)
        self.assertEqual(api.browse_build_bytes, 0)
        self.assertEqual(sum(item.weight for item in api.browse_cache.values()), 0)

    @patch.object(storage, 'BROWSE_CACHE_FOLDERS', 2)
    def test_snapshot_count_is_bounded_and_recently_read_directories_survive(self):
        for name in ('a', 'b', 'c'):
            (self.root / name).mkdir()
        for name in ('a', 'b', 'a', 'c', 'a', 'b'):
            self.location['path'] = str(self.root / name)
            self.browse()
        self.assertEqual(self.scans, 4)

    def test_directory_indexes_share_a_byte_budget_and_evict_oldest(self):
        api = self.node.storage
        for folder in ('one', 'two', 'three'):
            (self.root / folder).mkdir()
        for index in range(200):
            self.file(f'{index}.txt')
        self.location['path'] = str(self.root / 'one')
        self.browse()
        charge = next(iter(api.browse_cache.values())).weight
        with patch.object(storage, 'BROWSE_CACHE_BYTES', 2 * charge):
            for folder in ('two', 'one', 'three', 'one', 'two'):
                self.location['path'] = str(self.root / folder)
                self.browse()
                self.assertLessEqual(sum(item.weight for item in api.browse_cache.values()), 2 * charge)
        self.assertEqual(self.scans, 4)
        self.assertEqual(api.browse_build_bytes, 0)

    @patch.object(storage, 'BROWSE_PAGE', 4)
    def test_sorted_pages_seek_the_cursor_and_bound_cached_searches(self):
        for i in range(120):
            self.file(f'entry-{i}.txt', i % 2, f'2025-05-01T12:30:{i % 60:02}Z', i % 7 == 0)
        with patch.object(storage, 'modification_key', wraps=storage.modification_key) as keys:
            first = self.browse(sort='modified', order='desc', query='entry')
            keys.reset_mock()
            second = self.browse(sort='modified', order='desc', query='entry', after=first['next'])
            self.assertLess(keys.call_count, 12)  # binary search plus one cursor key
            self.assertEqual(second['matched'], 120)
        for query in ('e', 'en', 'entry-1', 'absent'):
            self.browse(query=query)
        snapshot = next(iter(self.node.storage.browse_cache.values()))
        self.assertEqual(len(snapshot.indexes), storage.BROWSE_CACHE_VIEWS)
        with patch.object(storage, 'BROWSE_CACHE_BYTES', 1):
            streamed = self.browse(sort='modified', order='desc', query='entry', after=first['next'], refresh=True)
        self.assertEqual(second, streamed)

    @patch.object(storage, 'BROWSE_PAGE', 2)
    def test_equal_names_on_remotes_keep_their_listing_order_across_pages(self):
        sizes = [4, 1, 2, 8, 5, 6]
        for size in sizes:
            self.file('duplicate.txt', size)
        self.file('a.txt', 3)
        self.file('z.txt', 7)
        for budget in (storage.BROWSE_CACHE_BYTES, 1):
            with patch.object(storage, 'BROWSE_CACHE_BYTES', budget):
                for order in ('asc', 'desc'):
                    for sort in ('name', 'type', 'modified'):
                        with self.subTest(budget=budget, order=order, sort=sort):
                            page = self.browse(order=order, sort=sort, refresh=True)
                            seen = [row['size'] for row in page['entries']]
                            for _ in range(3):
                                self.assertIsNotNone(page['next'])
                                page = self.browse(order=order, sort=sort, after=page['next'])
                                seen.extend(row['size'] for row in page['entries'])
                            self.assertIsNone(page['next'])
                            self.assertEqual(seen, [3, *sizes, 7] if order == 'asc' else [7, *sizes, 3])

    @patch.object(storage, 'BROWSE_PAGE', 2)
    def test_provider_ids_resume_duplicate_names_when_scans_change_order(self):
        for size in (4, 2, 3, 1):
            self.file('copy.txt', size)
            self.files[-1]['ID'] = str(size)
        self.file('z.txt', 5)
        for order in ('asc', 'desc'):
            with self.subTest(order=order):
                first = self.browse(order=order, refresh=True)
                self.files.reverse()
                with patch.object(storage, 'BROWSE_CACHE_BYTES', 1):
                    middle = self.browse(order=order, after=first['next'], refresh=True)
                self.files.reverse()
                last = self.browse(order=order, after=middle['next'], refresh=True)
                self.assertEqual([e['size'] for page in (first, middle, last) for e in page['entries']],
                                 [1, 2, 3, 4, 5] if order == 'asc' else [5, 4, 3, 2, 1])
                self.assertIsNone(last['next'])
        legacy = self.browse(after=[False, 'copy.txt'])
        self.assertEqual([entry['name'] for entry in legacy['entries']], ['z.txt'])

    @patch.object(storage, 'BROWSE_PAGE', 1)
    def test_duplicate_references_are_display_only_even_when_sorted_apart(self):
        self.file('docs', 0, directory=True)
        self.file('docs', 7)
        self.file('sample', 3)
        self.files[-1]['ID'] = 'provider-id'
        for budget in (storage.BROWSE_CACHE_BYTES, 1):
            with self.subTest(budget=budget), patch.object(storage, 'BROWSE_CACHE_BYTES', budget):
                folder = self.browse(sort='size', refresh=True)
                single = self.browse(sort='size', after=folder['next'])
                duplicate = self.browse(sort='size', after=single['next'])
                self.assertEqual(single['entries'][0]['object_id'], 'provider-id')
                self.assertNotIn('path_error', single['entries'][0])
                for page in (folder, duplicate):
                    item = page['entries'][0]
                    self.assertIn('同名', item['path_error'])
                    with self.assertRaisesRegex(ValueError, '同名'):
                        self.node.storage.browse({**self.location, **item})

    def test_concurrent_reads_share_a_scan_and_invalidation_detaches_it(self):
        api = self.node.storage
        original = api.query
        started = threading.Event()
        resume = threading.Event()

        def blocked(*args):
            original(*args)
            if self.scans == 1:
                started.set()
                self.assertTrue(resume.wait(5))

        with patch.object(api, 'query', blocked), ThreadPoolExecutor(3) as pool:
            first = pool.submit(self.browse)
            try:
                self.assertTrue(started.wait(5))
                api.invalidate_transfer({'destination': self.location, 'target': str(self.root / 'new')})
                self.file('new')
                others = [pool.submit(self.browse) for _ in range(2)]
                self.assertEqual([future.result(timeout=5)['total'] for future in others], [1, 1])
            finally:
                resume.set()
            self.assertEqual(first.result(timeout=5)['total'], 0)
        self.assertEqual(self.browse()['total'], 1)
        self.assertEqual(self.scans, 2)

    @patch.object(storage, 'BROWSE_PAGE', 2)
    def test_sort_on_each_column_paginates_ties_and_keeps_directories_first(self):
        self.file('folder', -1, directory=True)
        self.file('z.txt', 2, '2025-05-01T00:00:00.123456788Z')
        self.file('X.TXT', 1, '2025-05-01T01:00:00.123456789+01:00')
        self.file('a.zip', 2, '2025-04-30T12:00:00-02:00')
        for sort, files in [
            ('name', ['a.zip', 'X.TXT', 'z.txt']), ('size', ['X.TXT', 'a.zip', 'z.txt']),
            ('type', ['X.TXT', 'z.txt', 'a.zip']), ('modified', ['a.zip', 'z.txt', 'X.TXT'])
        ]:
            for order in ('asc', 'desc'):
                with self.subTest(sort=sort, order=order):
                    first = self.browse(sort=sort, order=order)
                    second = self.browse(sort=sort, order=order, after=first['next'])
                    names = [item['name'] for item in first['entries'] + second['entries']]
                    self.assertEqual(names, ['folder'] + (files if order == 'asc' else files[::-1]))
                    self.assertIsNone(second['next'])
        cursor = self.browse(sort='size')['next']
        with self.assertRaisesRegex(ValueError, '分页'):
            self.browse(sort='size', query='txt', after=cursor)
        with self.assertRaisesRegex(ValueError, '分页'):
            self.browse(sort='size', after={**cursor, 'value': 'invalid'})

    def test_root_targets_for_remote_and_windows_sources(self):
        self.assertEqual(storage.breadcrumbs('remote/Work', 'docs/2025'), [
            {'name': 'Work', 'path': ''}, {'name': 'docs', 'path': 'docs'},
            {'name': '2025', 'path': 'docs/2025'}])
        peer = 'peer/' + '5' * 64
        self.assertEqual(storage.breadcrumbs(peer, '/C:/Users', windows_peer=True)[0], {'name': 'C:', 'path': '/C:/'})
        self.assertEqual(storage.breadcrumbs(peer, '/home/user')[0]['path'], '/')
        self.assertEqual(storage.breadcrumbs(peer, 'projects/docs')[0]['path'], '')
        endpoint = peer.partition('/')[2]
        self.node.storage.node = SimpleNamespace(
            lock=threading.Lock(), peers={endpoint: {'ssh_user': 'user'}},
            directory={endpoint: {'platform': 'windows'}}, ssh_command=lambda *_: ['ssh', '-tt', 'peer'])
        for path, parent in [('/C:/Users', '/C:/'), ('/C:/', '/C:/'), ('~', ''), ('', '')]:
            with self.subTest(path=path):
                self.location = {'source': peer, 'path': path}
                result = self.browse()
                self.assertEqual(result['parent'], parent)
                self.assertEqual(result['breadcrumbs'][-1]['path'], result['path'])
        with patch.object(storage, 'Path', PureWindowsPath):
            self.assertEqual([c['path'] for c in storage.breadcrumbs('local', 'C:/Users/jane')],
                             ['C:\\', 'C:\\Users', 'C:\\Users\\jane'])

    def test_drive_like_names_are_preserved_on_non_windows_storage(self):
        endpoint = 'c' * 64
        api = self.node.storage
        api.node = SimpleNamespace(lock=threading.Lock(), peers={endpoint: {'ssh_user': 'user'}},
                                   directory={endpoint: {'platform': 'linux'}},
                                   ssh_command=lambda *_: ['ssh', '-tt', 'peer'])
        self.location = {'source': 'peer/' + endpoint, 'path': '/C:'}
        self.assertEqual(api.location(self.location, {})[1:], ('/C:', '/', 'C:'))
        self.assertEqual(self.browse()['breadcrumbs'], [{'name': '/', 'path': '/'}, {'name': 'C:', 'path': '/C:'}])
        with patch.object(api, 'remotes', return_value=['Cloud']):
            self.location = {'source': 'remote/Cloud', 'path': 'C:'}
            self.assertEqual(api.location(self.location, {})[1:], ('C:', '', 'C:'))

    def test_listing_is_bound_to_pairing_during_scan(self):
        endpoint = 'c' * 64
        api = self.node.storage
        api.node = SimpleNamespace(lock=threading.Lock(), peers={endpoint: {'ssh_user': 'alice'}},
                                   directory={}, state=self.root, identity=self.root / 'key',
                                   ssh_command=lambda *_: ['ssh', '-tt', 'peer'])
        api.node.identity.touch()
        known_hosts = self.root / 'known_hosts'
        known_hosts.touch()
        self.location = {'source': 'peer/' + endpoint, 'path': '/home'}
        bound = api.bound_location(self.location)
        result = self.browse()
        self.assertEqual(result['connection'], bound['connection'])
        self.location = bound
        self.file('new')
        self.assertEqual(self.browse()['total'], 0)
        known_hosts.write_text('changed')
        self.assertEqual(self.browse()['total'], 1)
        original = api.query

        def changed(*args):
            original(*args)
            api.node.peers[endpoint] = {'ssh_user': 'bob'}

        with patch.object(api, 'query', changed):
            with self.assertRaisesRegex(ValueError, '连接已变更'):
                self.browse(refresh=True)
        with self.assertRaisesRegex(ValueError, '连接已变更'):
            self.browse()
        self.location = {key: value for key, value in bound.items() if key != 'connection'}
        self.assertNotEqual(self.browse()['connection'], bound['connection'])

    def test_browse_concurrency_leaves_node_slots_free_and_releases_on_failure(self):
        api = self.node.storage
        for _ in range(storage.BROWSE_CONCURRENCY):
            self.assertTrue(api.browse_slots.acquire(blocking=False))
        try:
            with self.assertRaisesRegex(ValueError, '目录查询繁忙'):
                self.browse()
        finally:
            for _ in range(storage.BROWSE_CONCURRENCY):
                api.browse_slots.release()
        with self.assertRaisesRegex(ValueError, '排序'):
            self.browse(sort='invalid')
        self.assertEqual(self.browse()['total'], 0)

    def test_windows_drive_root_matches_canonical_browse_path(self):
        from types import SimpleNamespace
        fake_windll = SimpleNamespace(kernel32=SimpleNamespace(GetLogicalDrives=lambda: 1 << 2))
        with patch('wevia_platform.WINDOWS', True), patch.object(storage, 'WINDOWS', True), patch.object(storage, 'Path', PureWindowsPath), patch(
                'ctypes.windll', fake_windll, create=True):
            roots = storage.mount_points()
            self.assertEqual(roots, [str(PureWindowsPath('C:/'))])
            result = self.node.storage.location({'source': 'local', 'path': 'c:/'}, {})[1]
            self.assertEqual(result, roots[0])
