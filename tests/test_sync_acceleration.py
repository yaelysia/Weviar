"""Snapshot reuse and real private IPC; no SSH connections or model requests."""
import json
import os
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

import bridge
import local_rpc
import sync_merge as sync
import sync_tasks as tasks
from tests import test_dashboard as fixtures
import workbench as wb
import remote_session as remote


class SyncAccelerationCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id
    def tearDown(self):local_rpc.stop();self.fixture.tearDown()

    def test_exact_content_snapshot_needs_no_network_transfer(self):
        root=self.fixture.base/'candidate';root.mkdir();(root/'file').write_text('fixed snapshot')
        capture={'path':'remote','content_manifest':bridge.manifest(root)}
        with patch.object(bridge,'transfer') as transfer:
            result=sync.transfer_snapshot({'host':'fixture'},capture,root,delete=True)
        transfer.assert_not_called();self.assertEqual(result['transport'],'cached')

    def test_real_capture_returns_frozen_content_digests_instead_of_source_stat_tuples(self):
        control=self.fixture.base/'capture-control';control.mkdir()
        with patch.object(remote,'root_paths',return_value=(self.fixture.base,self.fixture.cloud,control)):
            value=remote.dispatch({'root':'fixture','op':'capture','snapshot':'s_'+'a'*24,'data_paths':[]})
        self.assertEqual(value['content_manifest'],bridge.manifest(Path(value['path'])))
        self.assertTrue(all(isinstance(digest,str) and len(digest)==66 for digest in value['content_manifest'].values()))

    def test_concurrent_atomic_saves_leave_complete_json_and_no_shared_tempfile_races(self):
        from concurrent.futures import ThreadPoolExecutor
        target=self.fixture.base/'concurrent.json'
        def writer(index):
            for part in range(15):bridge.save(target,{'writer':index,'part':part,'payload':'原样🙂'*100})
        with ThreadPoolExecutor(max_workers=8) as pool:list(pool.map(writer,range(8)))
        self.assertEqual(json.loads(target.read_text())['payload'],'原样🙂'*100)
        self.assertEqual(list(target.parent.glob('concurrent.json.*.tmp')),[])

    def test_changed_bytes_with_same_size_and_timestamp_still_download(self):
        root=self.fixture.base/'candidate';root.mkdir();file=root/'file';file.write_text('old bytes')
        before=bridge.manifest(root);info=file.stat();file.write_text('new bytes');os.utime(file,ns=(info.st_atime_ns,info.st_mtime_ns))
        with patch.object(bridge,'transfer') as transfer:
            sync.transfer_snapshot({'host':'fixture'},{'path':'remote','content_manifest':before},root,delete=True)
        transfer.assert_called_once()

    def test_matching_frozen_reference_copies_locally_and_keeps_executable_bits(self):
        reference=self.fixture.base/'reference';reference.mkdir();(reference/'script.sh').write_text('echo fixed');(reference/'script.sh').chmod(0o700)
        destination=self.fixture.base/'target';destination.mkdir();(destination/'stale').write_text('remove')
        expected=bridge.manifest(reference)
        with patch.object(bridge,'transfer') as transfer:
            result=sync.transfer_snapshot({'host':'fixture'},{'path':'remote','content_manifest':expected},destination,references=(reference,),delete=True)
        transfer.assert_not_called();self.assertEqual(result['transport'],'local_copy');self.assertEqual(bridge.manifest(destination),expected)

    def test_reference_copy_does_not_override_non_delete_transfer_semantics(self):
        reference=self.fixture.base/'reference';reference.mkdir();(reference/'file').write_text('source')
        destination=self.fixture.base/'target';destination.mkdir();(destination/'extra').write_text('keep')
        with patch.object(bridge,'transfer') as transfer:
            sync.transfer_snapshot({'host':'fixture'},{'path':'remote','content_manifest':bridge.manifest(reference)},destination,references=(reference,))
        transfer.assert_called_once();self.assertTrue((destination/'extra').exists())

    def test_real_worker_process_uses_service_rpc_without_opening_ssh(self):
        local_rpc.start();script="""import json,sys
from pathlib import Path
import local_rpc,workbench as wb
wb.STATE=Path(sys.argv[1])
print(json.dumps(local_rpc.request(sys.argv[2],'capture',{'snapshot':'fixture','unicode':'中文🙂'})))
"""
        with patch.object(wb,'rpc',return_value={'path':'frozen','manifest':{'file':'hash'}}) as rpc:
            result=subprocess.run([sys.executable,'-B','-c',script,str(wb.STATE),self.project],cwd=wb.ROOT,capture_output=True,text=True,timeout=5,check=True)
        self.assertEqual(json.loads(result.stdout)['result']['path'],'frozen')
        rpc.assert_called_once_with(self.project,'capture',snapshot='fixture',unicode='中文🙂')
        self.assertEqual(local_rpc.address().stat().st_mode&0o777,0o600)

    def test_broker_failure_is_not_replayed_via_another_ssh_request(self):
        original=wb.rpc;local_rpc.start()
        with patch.object(local_rpc,'SERVER_STATE',None),patch.object(wb,'rpc',side_effect=subprocess.SubprocessError('result uncertain')) as rpc,patch.object(bridge,'command') as ssh:
            with self.assertRaisesRegex(subprocess.SubprocessError,'uncertain'):original(self.project,'capture',snapshot='fixture')
            rpc.assert_called_once();ssh.assert_not_called()

    def test_service_absent_allows_existing_ssh_fallback_before_sending(self):
        self.assertIsNone(local_rpc.request(self.project,'release',{'snapshot':'fixture'}))

    def test_task_records_stage_durations_for_progress_and_diagnosis(self):
        with patch.object(tasks,'spawn'):task=tasks.start(self.project,'refresh')
        with patch.object(tasks.time,'time',return_value=10):tasks.write(self.project,task['id'],status='working',stage='capturing')
        with patch.object(tasks.time,'time',return_value=12.5):tasks.write(self.project,task['id'],stage='transferring')
        with patch.object(tasks.time,'time',return_value=13):tasks.write(self.project,task['id'],stage='complete',status='complete')
        self.assertEqual(tasks.status(self.project,task['id'])['timings'][-2:],[{'stage':'capturing','seconds':2.5},{'stage':'transferring','seconds':.5}])


if __name__=='__main__':unittest.main()
