import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


@unittest.skipUnless(os.name == 'nt', 'Windows Job Object')
class AgentJobTest(unittest.TestCase):
    def test_closing_job_stops_descendants_after_leader_exits(self):
        from wevia_windows_process import kernel
        from wevia_windows_job import JobProcess
        with tempfile.TemporaryDirectory() as temp:
            pidfile = Path(temp) / 'pid'
            # Python launchers can introduce another process. Record the PID of
            # the sleeping interpreter itself and retain a waitable handle to it.
            grandchild = 'import os,time;print(os.getpid(),flush=True);time.sleep(60)'
            program = ('import subprocess,sys;from pathlib import Path;'
                       'child=subprocess.Popen([sys.executable,"-c",sys.argv[2]],stdout=subprocess.PIPE);'
                       'Path(sys.argv[1]).write_bytes(child.stdout.readline())')
            parent = JobProcess([sys.executable, '-c', program, str(pidfile), grandchild])
            try:
                self.assertEqual(parent.wait(timeout=8), 0)
                handle = kernel.OpenProcess(0x100000, False, int(pidfile.read_text()))  # SYNCHRONIZE
                self.assertTrue(handle)
                try:
                    self.assertEqual(kernel.WaitForSingleObject(handle, 0), 258)  # WAIT_TIMEOUT
                    parent.close_job()
                    self.assertEqual(kernel.WaitForSingleObject(handle, 5000), 0)
                finally:
                    kernel.CloseHandle(handle)
            finally:
                parent.close_job()
