"""Disk snapshot ordering and cache reuse must preserve the browse contract."""
import gc
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import wevia_storage as storage
import wevia_directory_disk as disk


class DiskListingTest(unittest.TestCase):
    def test_indexed_page_is_one_ordered_range_query(self):
        entries = (storage.BrowseEntry(f'{i:04}', f'{i:04}', False, '', i, None, '', False)
                   for i in range(520))
        index = disk.DiskIndex.read(entries, storage.modification_key)
        view = index.view('', 'size', True)
        queries = []
        for db in (view.db, index.db):
            db.set_trace_callback(queries.append)
        self.assertEqual([e['size'] for e in view.page(None, 0, 201)], list(range(519,318,-1)))
        self.assertEqual(len(queries), 1)
        self.assertEqual([e['size'] for e in view.page(None, 0, 600)], list(range(519,-1,-1)))

    def test_all_sorts_boundaries_duplicates_and_literal_search(self):
        rows = [dict(Name='same' if n<7 else f'{n%19:02}-Straße%.txt', IsDir=n%7==0, Size=n-40,
                     ModTime='2026-12-10T08:00:00.123456789+08:00', ID='id' if n%3 else '') for n in range(85)]
        listing = '\n'.join(map(json.dumps, rows)).splitlines()
        index = disk.DiskIndex.read(storage.listing_entries(listing), storage.modification_key)
        self.assertIsNotNone(index)
        for sort in ('name', 'type', 'size', 'modified'):
            for descending in (False, True):
                for query in ('', 'ss', '%', 'same'):
                    view = index.view(query, sort, descending)
                    expected = list(storage.listing_entries(listing))
                    def key(row):
                        value = row.size if sort=='size' else row.extension if sort=='type' else storage.modification_key(row.modified) if sort=='modified' else row.folded
                        return (value,row.folded,row.name,row.object_id)
                    expected = [row for row in expected if query in row.folded]
                    expected.sort(key=key, reverse=descending)
                    expected.sort(key=lambda row:not row.directory)
                    self.assertEqual(view.page(None,0,100), [row._asdict() for row in expected])
                    for row in expected[::7]:
                        value, folded, name, object_id = key(row)
                        boundary=dict(directory=row.directory,value=value,folded=folded,name=name,id=object_id)
                        for consumed in (0,1,999):
                            indexed=view.page(boundary,consumed,7)
                            saved=view.db
                            view.db=None
                            try:
                                self.assertEqual(indexed,view.page(boundary,consumed,7))
                            finally:
                                view.db=saved

    def test_failed_view_budget_reuses_base_and_reaps_only_unlocked_cache(self):
        with tempfile.TemporaryDirectory() as name:
            root=Path(name)
            stale=root/'wevia-directory-stale'
            stale.mkdir(mode=0o700)
            owner=disk._create_owner(stale/'owner.lock')
            if __import__('os').name == 'nt':
                self.assertTrue(disk._windows_owned(owner))
            disk.fcntl.flock(owner,disk.fcntl.LOCK_EX)
            disk._reap_stale(root)
            self.assertTrue(stale.exists())
            owner.close()
            disk._reap_stale(root)
            self.assertFalse(stale.exists())
        rows=storage.listing_entries([json.dumps(dict(Name='entry',Size=1,IsDir=False))])
        index=disk.DiskIndex.read(rows,storage.modification_key)
        with patch.object(disk,'SNAPSHOT_BYTES',1):
            view=index.view('','name',False)
        self.assertIsNone(view.db)
        self.assertEqual(view.page(None,0,2)[0]['name'],'entry')

    def test_over_memory_listing_enumerates_once_and_closes_files(self):
        with tempfile.TemporaryDirectory() as name:
            api=storage.Storage(SimpleNamespace(state=Path(name)))
            calls=[]
            def listing(operation,paths,flags,env,out):
                calls.append(operation)
                out.write('[\n'+',\n'.join(json.dumps(dict(Name=f'{n:05}.txt',Size=n,IsDir=False)) for n in range(650))+'\n]')
            with patch.object(api,'query',listing), patch.object(api,'load_snapshot',return_value=False) as memory_build, patch.object(storage.wevia_native_storage.native,'library',return_value=None):
                location=dict(source='local',path=name)
                first=api.browse(location)
                second=api.browse(location,first['next'])
                self.assertEqual(second['entries'][0]['name'],'00200.txt')
                self.assertEqual(len(calls),1)
                snapshot=next(iter(api.browse_cache.values()))
                directory=Path(snapshot.entries.directory.name)
                self.assertTrue(directory.exists())
                self.assertLessEqual(sum(p.stat().st_size for p in directory.iterdir()),disk.SNAPSHOT_BYTES)
                self.assertEqual(api.browse_build_bytes,0)
                del snapshot
                memory_build.reset_mock()
                api.close()
                gc.collect()
                self.assertFalse(directory.exists())

    def test_third_disk_snapshot_reclaims_the_oldest_idle_directory(self):
        with tempfile.TemporaryDirectory() as name:
            root=Path(name)
            folders=[root/str(n) for n in range(3)]
            for folder in folders:
                folder.mkdir()
            api=storage.Storage(SimpleNamespace(state=root))
            self.addCleanup(api.close)
            calls=[]
            def listing(operation,paths,flags,env,out):
                calls.append(paths)
                out.write('[\n{"Name":"entry","Size":1,"IsDir":false}\n]')
            with patch.object(api,'query',listing), patch.object(api,'load_snapshot',lambda *args:False), patch.object(storage.wevia_native_storage.native,'library',return_value=None):
                paths=[]
                for folder in folders:
                    page=api.browse(dict(source='local',path=str(folder)))
                    self.assertEqual(page['entries'][0]['name'],'entry')
                    paths.append(Path(next(reversed(api.browse_cache.values())).entries.directory.name))
                self.assertEqual(len(calls),3)
                self.assertFalse(paths[0].exists())
                self.assertTrue(all(path.exists() for path in paths[1:]))
                self.assertEqual(len(api.browse_cache),2)
                api.close()
                self.assertTrue(all(not path.exists() for path in paths))


if __name__ == '__main__':
    unittest.main()
