"""File synchronization across POSIX and metadata-less Windows filesystems."""
import base64
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import bridge
import local_changes
import sync_merge as sync
from tests import test_dashboard as fixtures
import workbench as wb


class SyncPermissionsCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp()
        self.project=self.fixture.project_id;self.local=self.fixture.workspace;self.cloud=self.fixture.cloud
        self.rpc=patch.object(wb,'rpc',side_effect=self.fixture.capture);self.rpc.start()
        self.transfer=patch.object(bridge,'transfer',side_effect=self.fixture.transfer);self.transfer.start()

    def tearDown(self):
        self.transfer.stop();self.rpc.stop();self.fixture.tearDown()

    def windows(self):
        def filesystem(root):return (True,False) if Path(root).resolve().is_relative_to(self.local) else (False,True)
        def permissions(root,files):
            for file,_ in files:
                if file.is_file():file.chmod(0o777)  # DrvFS without metadata keeps synthetic executable bits.
        return patch.object(bridge,'filesystem_permissions',side_effect=filesystem),patch.object(bridge,'user_file_permissions',side_effect=permissions)

    def test_windows_apply_updates_baseline_and_does_not_rediscover_synthetic_modes(self):
        for file in self.local.rglob('*'):
            if file.is_file():file.chmod(0o777)
        filesystem,permissions=self.windows()
        with filesystem,permissions:
            plan=sync.prepare(self.project)
            self.assertEqual([r['path'] for r in plan['files']],['src/value.txt'])
            result=sync.apply(self.project,plan['id'],plan['revision'])
            self.assertEqual(result['status'],'applied')
            self.assertEqual((self.local/'src/value.txt').read_text(),'v1')
            self.assertEqual(local_changes.current(self.project,force=True)['files'],[])
            self.assertEqual(sync.prepare(self.project)['files'],[])

    def test_identical_new_windows_files_are_not_reported_as_text_merges(self):
        for file in wb.baseline_path(self.project).rglob('*'):
            if file.is_file():file.unlink()
        for file in self.local.rglob('*'):
            if file.is_file():
                relative=file.relative_to(self.local);shutil.copy2(file,self.cloud/relative)
                file.chmod(0o777);(self.cloud/relative).chmod(0o644)
        filesystem,permissions=self.windows()
        with filesystem,permissions:
            plan=sync.prepare(self.project)
            self.assertTrue(plan['files']);self.assertTrue(all(r['resolution']=='same' for r in plan['files']))
            sync.apply(self.project,plan['id'],plan['revision'])
            self.assertEqual(local_changes.current(self.project,force=True)['files'],[])
            self.assertEqual(sync.prepare(self.project)['files'],[])

    def test_windows_normalization_never_hides_real_content_changes(self):
        filesystem,permissions=self.windows()
        with filesystem,permissions:
            plan=sync.prepare(self.project);(self.local/'src/value.txt').write_text('new private edits')
            with self.assertRaisesRegex(ValueError,'本机文件在预览后有新改动'):
                sync.apply(self.project,plan['id'],plan['revision'])
            self.assertEqual((self.local/'src/value.txt').read_text(),'new private edits')

    def test_linux_mode_only_changes_are_visible_and_received_files_are_user_only(self):
        (self.cloud/'src/value.txt').write_bytes((self.local/'src/value.txt').read_bytes())
        (self.cloud/'src/value.txt').chmod(0o755)
        plan=sync.prepare(self.project)
        self.assertEqual(plan['files'][0]['resolution'],'permissions')
        sync.apply(self.project,plan['id'],plan['revision'])
        self.assertEqual((self.local/'src/value.txt').stat().st_mode & 0o777,0o700)
        self.assertEqual(local_changes.current(self.project,force=True)['files'],[])
        (self.cloud/'src/value.txt').write_text('new text');(self.cloud/'src/value.txt').chmod(0o644)
        plan=sync.prepare(self.project);sync.apply(self.project,plan['id'],plan['revision'])
        self.assertEqual((self.local/'src/value.txt').stat().st_mode & 0o777,0o600)

    def test_fingerprint_cache_reprojects_execution_bits_when_baseline_changes(self):
        file=self.local/'src/value.txt';file.chmod(0o777)
        values,cache=local_changes.fingerprints({'src/value.txt':file},{},modes={'src/value.txt':'0'*64+':-'})
        self.assertTrue(values['src/value.txt'].endswith(':-'))
        values,_=local_changes.fingerprints({'src/value.txt':file},cache,modes={'src/value.txt':'0'*64+':x'})
        self.assertTrue(values['src/value.txt'].endswith(':x'))

    def test_filesystem_detection_distinguishes_drvfs_metadata_and_native_linux(self):
        for kind,options,expected in (('9p','rw,aname=drvfs;path=C:\\;uid=1000',(True,False)),
                                      ('9p','rw,aname=drvfs;path=C:\\;metadata;uid=1000',(True,True)),
                                      ('ext4','rw',(False,True))):
            with self.subTest(kind=kind,options=options),patch.object(bridge,'filesystem_mounts',return_value=[(Path('/'),kind,options)]):
                self.assertEqual(bridge.filesystem_permissions.__wrapped__(str(self.local)),expected)

    @unittest.skipUnless(bridge.filesystem_permissions(str(wb.ROOT))[0],'Requires the existing Windows workspace under WSL')
    def test_real_drvfs_apply_and_current_windows_user_acl(self):
        output=wb.ROOT/'output'/'permission-checks';output.mkdir(parents=True,exist_ok=True)
        with tempfile.TemporaryDirectory(prefix='files-',dir=output) as folder:
            windows=Path(folder);shutil.copytree(self.local,windows,dirs_exist_ok=True)
            unicode_name='src/中文 [test] $(literal).txt'
            for directory in (windows,self.cloud):(directory/unicode_name).write_text('literal path\n')
            project=wb.register(str(windows))['id'];wb.update_state(project,prepared=True)
            shutil.copytree(self.local,wb.baseline_path(project),dirs_exist_ok=True)
            plan=sync.prepare(project);sync.apply(project,plan['id'],plan['revision'])
            self.assertEqual((windows/'src/value.txt').read_text(),'v1')
            self.assertEqual((windows/unicode_name).read_text(),'literal path\n')
            self.assertEqual(local_changes.current(project,force=True)['files'],[])
            self.assertEqual(sync.prepare(project)['files'],[])
            path=bridge.command(['wslpath','-w',str(windows/'src/value.txt')]).stdout.decode().strip()
            payload=base64.b64encode(path.encode()).decode()
            script="""$p=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__PATH__'))
$a=[IO.File]::GetAccessControl($p)
$sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$rules=@($a.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier]))
@{protected=$a.AreAccessRulesProtected;owner=$a.GetOwner([Security.Principal.SecurityIdentifier]).Value;user=$sid;rules=@($rules|ForEach-Object{@{sid=$_.IdentityReference.Value;allow=$_.AccessControlType.ToString()}})}|ConvertTo-Json -Depth 5 -Compress
""".replace('__PATH__',payload)
            result=subprocess.run(['/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe','-NoProfile','-NonInteractive','-EncodedCommand',base64.b64encode(script.encode('utf-16le')).decode()],capture_output=True,check=True)
            acl=json.loads(result.stdout.decode('utf-8-sig'))
            self.assertTrue(acl['protected']);self.assertEqual(acl['owner'],acl['user'])
            self.assertEqual(acl['rules'],[{'sid':acl['user'],'allow':'Allow'}])


if __name__=='__main__':unittest.main()
