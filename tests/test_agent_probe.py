import getpass
import os
from concurrent.futures import Future
from pathlib import Path
import sys
import signal
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import wevia_codex_probe as probe
import wevia_console
import workbench_node


class ProbeTest(unittest.TestCase):
    def test_provider_exit_before_initialize_is_an_unavailable_capability(self):
        if os.name == 'nt':
            from wevia_windows_job import JobProcess as launch
            target = 'wevia_windows_job.JobProcess'
        else:
            launch = probe.subprocess.Popen
            target = 'wevia_codex_probe.subprocess.Popen'

        def exited_provider(args, **kwargs):
            child = launch([sys.executable, '-c', 'raise SystemExit(127)'], **kwargs)
            child.wait(timeout=5)
            return child

        with patch(target, side_effect=exited_provider):
            self.assertFalse(probe.probe('exited-provider', 0))

    @unittest.skipIf(os.name == 'nt', '原生 POSIX 进程组')
    def test_exited_probe_leader_does_not_leave_a_live_child(self):
        with tempfile.TemporaryDirectory() as temp:
            child_pid = Path(temp) / 'child.pid'
            original = subprocess.Popen

            def launch(args, **kwargs):
                code = ("import pathlib,subprocess,sys; "
                        "p=subprocess.Popen([sys.executable,'-c','import time; time.sleep(30)']); "
                        "pathlib.Path(sys.argv[1]).write_text(str(p.pid))")
                leader = original([sys.executable, '-c', code, str(child_pid)], **kwargs)
                leader.wait(timeout=5)
                return leader

            try:
                with patch.object(probe.subprocess, 'Popen', side_effect=launch):
                    self.assertFalse(probe.probe('early-exit-with-child', 0, timeout=.25))
                pid = int(child_pid.read_text())
                status = subprocess.run(['ps', '-o', 'stat=', '-p', str(pid)], capture_output=True, text=True)
                self.assertTrue(status.returncode or status.stdout.strip().startswith('Z'), status.stdout)
            except BaseException:
                if child_pid.exists():
                    try:
                        os.kill(int(child_pid.read_text()), signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                raise

    def test_codex_cleanup_error_keeps_terminal_and_claude_available(self):
        with tempfile.TemporaryDirectory() as temp:
            node = workbench_node.Node(Path(temp), restore=False)
            try:
                terminal = Path(temp) / 'terminal-bin' / workbench_node.ARCH / workbench_node.TERMINAL_PROGRAM.name
                terminal.parent.mkdir(parents=True)
                terminal.touch()
                console = {'app': workbench_node.capabilities.CAPABILITIES[workbench_node.capabilities.CLAUDE]['application'],
                           'owner': getpass.getuser(), 'version': workbench_node.VERSION, 'root': temp}
                with patch.object(probe, 'ready', side_effect=PermissionError('Codex process group')), \
                        patch.object(workbench_node, 'ROOT', Path(temp)), \
                        patch.object(subprocess, 'run', return_value=subprocess.CompletedProcess([], 0)) as run, \
                        patch.object(wevia_console, 'health', side_effect=lambda state, **_: {**console, 'state': str(state)}):
                    self.assertEqual(node.detect_agents(), (False, True, True))
                    self.assertEqual(run.call_args.args[0], [str(terminal), 'service-info'])
                    terminal.unlink()
                    self.assertEqual(node.detect_agents(), (False, False, True))
            finally:
                node.executor.shutdown()

    def test_panel_clears_a_failed_probe_and_retries(self):
        with tempfile.TemporaryDirectory() as temp:
            node = workbench_node.Node(Path(temp), restore=False)
            try:
                failure = Future()
                failure.set_exception(OSError('provider unavailable'))
                node.agent_probe_job = failure
                self.assertNotIn('agent.codex.delegate', node.panel()['local']['capabilities'])
                self.assertIsNone(node.agent_probe_job)
                with patch.object(node, 'detect_agents', return_value=(True, False, False)):
                    node.codex_probe_until = 0
                    node.probe_agents()
                    node.agent_probe_job.result(timeout=5)
                    self.assertIn('agent.codex.delegate', node.panel()['local']['capabilities'])
            finally:
                node.executor.shutdown()

    def test_ready_requires_native_handshake_and_usable_account(self):
        # Use an actual stdio process on every OS, with a fixture account response.
        with tempfile.TemporaryDirectory() as directory:
            script = Path(directory) / 'probe.py'
            script.write_text("""
import json, sys
def receive(): return json.loads(sys.stdin.readline())
first = receive()
assert first['method'] == 'initialize'
print(json.dumps({'id':first['id'], 'result':{}}), flush=True)
assert receive()['method'] == 'initialized'
request = receive()
assert request['method'] == 'account/read'
print(json.dumps({'id':request['id'], 'result':json.loads(sys.argv[1])}), flush=True)
""")
            with patch.object(probe, 'WINDOWS', os.name == 'nt'):
                for index, (account, expected) in enumerate((
                    ('{"requiresOpenaiAuth":true,"account":null}', False),
                    ('{"requiresOpenaiAuth":true,"account":{"type":"chatgpt"}}', True),
                    ('{"requiresOpenaiAuth":false,"account":null}', True))):
                    if os.name == 'nt':
                        import wevia_windows_job
                        original = wevia_windows_job.JobProcess
                        target = 'wevia_windows_job.JobProcess'
                    else:
                        original = probe.subprocess.Popen
                        target = 'wevia_codex_probe.subprocess.Popen'
                    def launch(args, **kwargs):
                        return original([sys.executable, '-u', str(script), account], **kwargs)
                    with patch(target, side_effect=launch):
                        self.assertEqual(probe.probe('fixture', index), expected)
