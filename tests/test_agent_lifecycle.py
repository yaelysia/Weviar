"""Process cleanup checks using isolated local stdio subprocesses."""
import os
import signal
import subprocess
import sys
import time
import unittest
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

import codex_app_server
from codex_app_server import close_process_group


@unittest.skipIf(os.name == 'nt', 'Unix non-reaping wait; Windows uses existing Job tests')
class AgentLifecycleTest(unittest.TestCase):
    def test_darwin_observer_never_uses_reaping_waitid_fallback(self):
        for outcome in ([], [SimpleNamespace(flags=0, data=0)], ProcessLookupError()):
            with self.subTest(outcome=type(outcome).__name__):
                # Real kqueue has close(), but no context-manager protocol.
                queue = SimpleNamespace(control=MagicMock(), close=MagicMock())
                if isinstance(outcome, BaseException): queue.control.side_effect = outcome
                else: queue.control.return_value = outcome
                child = SimpleNamespace(pid=12345, returncode=None, wait=MagicMock())
                with patch.object(codex_app_server.sys, 'platform', 'darwin'), \
                     patch.multiple(codex_app_server.select, kqueue=MagicMock(return_value=queue),
                                    kevent=MagicMock(), KQ_FILTER_PROC=1, KQ_EV_ADD=2, KQ_EV_ONESHOT=4,
                                    KQ_NOTE_EXIT=8, KQ_EV_ERROR=16, create=True), \
                     patch.object(codex_app_server.os, 'killpg') as terminate:
                    close_process_group(child, timeout=.25)
                terminate.assert_called_once_with(child.pid, signal.SIGKILL)
                child.wait.assert_called_once_with()
                self.assertEqual(queue.control.call_args.args[1:], (1, .25))
                queue.close.assert_called_once_with()

    def test_darwin_observer_closes_queue_when_observation_fails(self):
        queue = SimpleNamespace(control=MagicMock(side_effect=OSError('observe failed')),
                                close=MagicMock())
        child = SimpleNamespace(pid=12345, returncode=None, wait=MagicMock())
        with patch.object(codex_app_server.sys, 'platform', 'darwin'), \
             patch.multiple(codex_app_server.select, kqueue=MagicMock(return_value=queue),
                            kevent=MagicMock(), KQ_FILTER_PROC=1, KQ_EV_ADD=2, KQ_EV_ONESHOT=4,
                            KQ_NOTE_EXIT=8, KQ_EV_ERROR=16, create=True), \
             patch.object(codex_app_server.os, 'killpg') as terminate:
            with self.assertRaisesRegex(OSError, 'observe failed'):
                close_process_group(child, timeout=.25)
        queue.close.assert_called_once_with()
        terminate.assert_not_called()
        child.wait.assert_not_called()

    def test_exited_leader_keeps_exit_status_and_loses_no_descendants(self):
        program = ('import subprocess,sys;'
                   'p=subprocess.Popen([sys.executable,"-c","import time;time.sleep(60)"],'
                   'stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL);'
                   'print(p.pid,flush=True);sys.exit(7)')
        child = subprocess.Popen([sys.executable, '-u', '-c', program], start_new_session=True,
                                 stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
        pid = int(child.stdout.readline())
        try:
            close_process_group(child)
            self.assertEqual(child.returncode, 7)
            deadline = time.monotonic() + 3
            while True:
                status = subprocess.run(['ps', '-o', 'stat=', '-p', str(pid)], capture_output=True, text=True)
                if status.returncode or not status.stdout.strip() or status.stdout.strip().startswith('Z'):
                    pid = None
                    break
                if time.monotonic() >= deadline:
                    self.fail('same-group descendant survived')
                time.sleep(.02)
        finally:
            if child.returncode is None:
                os.killpg(child.pid, signal.SIGKILL); child.wait()
            if pid is not None:
                try: os.kill(pid, signal.SIGKILL)
                except ProcessLookupError: pass
            child.stdout.close()

    def test_timeout_stops_running_leader(self):
        child = subprocess.Popen([sys.executable, '-c', 'import time;time.sleep(60)'], start_new_session=True)
        close_process_group(child, timeout=.05)
        self.assertEqual(child.returncode, -signal.SIGKILL)

    def test_reaped_leader_is_never_signalled(self):
        child = subprocess.Popen([sys.executable, '-c', 'pass'], start_new_session=True)
        child.wait()
        from unittest.mock import patch
        with patch('codex_app_server.os.killpg') as kill:
            with self.assertRaises(ChildProcessError): close_process_group(child)
            kill.assert_not_called()


if __name__ == '__main__': unittest.main()
