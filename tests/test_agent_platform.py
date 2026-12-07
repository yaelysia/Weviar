"""Exercise the dependency-free paths used by the packaged Claude dashboard."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import cli_updates
import updater
from tests import test_dashboard as fixtures


class AgentPlatformTest(unittest.TestCase):
    def test_dashboard_imports_when_iana_data_is_missing(self):
        script = ("import zoneinfo;from unittest.mock import patch;"
                  "m=patch.object(zoneinfo,'ZoneInfo',side_effect=zoneinfo.ZoneInfoNotFoundError);m.start();"
                  "import dashboard,usage_ledger;from datetime import datetime;"
                  "assert datetime.now(usage_ledger.TZ).utcoffset().total_seconds()==8*3600")
        subprocess.run([sys.executable, '-B', '-c', script], check=True)

    def test_dead_job_poll_preserves_final_status_published_by_worker(self):
        with tempfile.TemporaryDirectory() as root, patch.object(cli_updates, 'DIRECTORY', Path(root)):
            folder = cli_updates.job_path('a' * 32)
            cli_updates.save(folder / 'status.json', {'phase': 'installing', 'pid': 12, 'process_stamp': 'a'})
            def finished(pid):
                cli_updates.save(folder / 'status.json', {'phase': 'complete'})
                return None
            with patch.object(cli_updates, 'process_stamp', side_effect=finished):
                self.assertEqual(cli_updates.status(folder.name)['phase'], 'complete')

    def test_windows_health_cleanup_uses_the_child_handle(self):
        child = Mock()
        child.poll.return_value = None
        with patch.object(cli_updates, 'WINDOWS', True):
            cli_updates.terminate(child, 2)
        child.terminate.assert_called_once_with()
        child.wait.assert_called_once_with(timeout=2)

    def test_unknown_installer_ends_monitoring(self):
        fixture = fixtures.WorkbenchCheck()
        fixture.setUp()
        self.addCleanup(fixture.tearDown)
        with patch.object(updater.wb(), 'rpc', side_effect=ValueError('更新任务不存在')) as rpc:
            updater.monitor(fixture.project_id, 'f' * 32)
        self.assertEqual(updater.status(fixture.project_id)['phase'], 'error')
        rpc.assert_called_once()

    @unittest.skipUnless(os.name == 'nt', 'Windows 目录句柄')
    def test_windows_cache_leaves_nested_junction_target_intact(self):
        from wevia_windows_cache import remove_tree
        with tempfile.TemporaryDirectory() as root:
            target = Path(root) / 'outside'
            target.mkdir()
            keep = target / 'keep'
            keep.write_text('keep')
            cache = Path(root) / 'cache'
            cache.mkdir()
            subprocess.run(['cmd', '/c', 'mklink', '/J', str(cache / 'linked'), str(target)], check=True,
                           capture_output=True)
            remove_tree(cache)
            self.assertFalse(cache.exists())
            self.assertTrue(keep.is_file())
