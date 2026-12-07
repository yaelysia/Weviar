"""SSH execution transport checks; no models or actual network connections."""
import os
from pathlib import Path
import signal
from types import SimpleNamespace
import unittest
from unittest.mock import patch,MagicMock

import bridge
import ssh_exec
from tests import test_dashboard as fixtures
import workbench as wb


class SSHExecutionCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp()
        self.process_patch=patch.object(ssh_exec,'PROCESS',None);self.process_patch.start()
        self.config={'enabled':True,'host':'fixture-host','local_port':22222,'remote_port':18867,'alias':'workbench-local'}
        bridge.save(wb.STATE/'ssh-exec.json',self.config)

    def tearDown(self):self.process_patch.stop();self.fixture.tearDown()

    def test_tunnel_binds_only_vps_loopback_and_keeps_existing_ssh_route(self):
        with patch.object(ssh_exec,'alive',return_value=False),patch.object(ssh_exec,'server_ready',return_value=True),patch.object(ssh_exec.subprocess,'Popen',return_value=SimpleNamespace(pid=12345)) as start:
            result=ssh_exec.ensure()
        command=start.call_args.args[0]
        self.assertEqual(command[:len(bridge.SSH)],bridge.SSH)
        self.assertEqual(command[command.index('-R')+1],'127.0.0.1:18867:127.0.0.1:22222')
        self.assertIn('ExitOnForwardFailure=yes',command)
        self.assertNotIn('-N',command)
        self.assertEqual(command[-1],'cat > /dev/null')
        self.assertEqual(start.call_args.kwargs['stdin'],ssh_exec.subprocess.PIPE)
        self.assertEqual(result['phase'],'connecting');self.assertTrue(start.call_args.kwargs['start_new_session'])

    def test_connected_tunnel_is_adopted_without_spawning_duplicate(self):
        bridge.save(wb.STATE/'ssh-exec-process.json',{'pid':12345})
        (wb.STATE/'ssh-exec-tunnel.log').write_text('debug1: remote forward success for: listen 127.0.0.1:18867\n')
        with patch.object(ssh_exec,'alive',return_value=True),patch.object(ssh_exec.subprocess,'Popen') as start:
            self.assertEqual(ssh_exec.ensure()['phase'],'connected')
        start.assert_not_called()

    def test_successful_startup_remains_connected_after_log_grows(self):
        bridge.save(wb.STATE/'ssh-exec-process.json',{'pid':12345})
        log=wb.STATE/'ssh-exec-tunnel.log'
        log.write_text('debug1: remote forward success for: listen 127.0.0.1:18867\n'+'channel data\n'*1000)
        with patch.object(ssh_exec,'alive',return_value=True),patch.object(ssh_exec.subprocess,'Popen') as start:
            self.assertEqual(ssh_exec.ensure()['phase'],'connected')
            log.write_text('channel data\n'*10000)
            self.assertEqual(ssh_exec.ensure()['phase'],'connected')
        start.assert_not_called()

    def test_exited_tunnel_reconnects_without_restarting_native_sessions(self):
        bridge.save(wb.STATE/'ssh-exec-process.json',{'pid':12345})
        with patch.object(ssh_exec,'alive',return_value=False),patch.object(ssh_exec,'server_ready',return_value=True),patch.object(ssh_exec.time,'time',return_value=100),patch.object(ssh_exec.subprocess,'Popen') as start:
            self.assertEqual(ssh_exec.ensure()['phase'],'reconnecting');start.assert_not_called()
        with patch.object(ssh_exec,'alive',return_value=False),patch.object(ssh_exec,'server_ready',return_value=True),patch.object(ssh_exec.time,'time',return_value=106),patch.object(ssh_exec.subprocess,'Popen',return_value=SimpleNamespace(pid=54321)) as start:
            self.assertEqual(ssh_exec.ensure()['pid'],54321);start.assert_called_once()

    def test_inactive_server_does_not_create_a_broken_forward(self):
        with patch.object(ssh_exec,'alive',return_value=False),patch.object(ssh_exec,'server_ready',return_value=False),patch.object(ssh_exec.subprocess,'Popen') as start:
            self.assertEqual(ssh_exec.ensure()['phase'],'waiting_server')
        start.assert_not_called()

    def test_stop_disables_only_this_transport(self):
        bridge.save(wb.STATE/'ssh-exec-process.json',{'pid':12345})
        with patch.object(ssh_exec,'alive',return_value=True),patch.object(ssh_exec.os,'kill') as kill:
            self.assertEqual(ssh_exec.stop()['phase'],'disabled')
        kill.assert_called_once_with(12345,signal.SIGTERM)
        self.assertFalse(wb.read(wb.STATE/'ssh-exec.json')['enabled'])

    def test_disabled_transport_never_launches_ssh(self):
        bridge.save(wb.STATE/'ssh-exec.json',{'enabled':False})
        with patch.object(ssh_exec.subprocess,'Popen') as start:self.assertEqual(ssh_exec.ensure()['phase'],'disabled')
        start.assert_not_called()

    def test_monitor_remains_available_for_a_later_manual_start(self):
        bridge.save(wb.STATE/'ssh-exec.json',{'enabled':False})
        with patch.object(ssh_exec,'MONITOR',None),patch.object(ssh_exec.threading,'Thread') as monitor:
            ssh_exec.start_monitor()
            ssh_exec.start_monitor()
            monitor.assert_called_once()
            self.assertTrue(monitor.call_args.kwargs['daemon'])
            monitor.return_value.start.assert_called_once()

    def test_service_shutdown_closes_stdin_and_keeps_transport_enabled(self):
        process=MagicMock()
        bridge.save(wb.STATE/'ssh-exec-process.json',{'pid':12345})
        with patch.object(ssh_exec,'PROCESS',process):
            self.assertEqual(ssh_exec.close()['phase'],'reconnecting')
        process.stdin.close.assert_called_once()
        process.wait.assert_called_once_with(timeout=2)
        self.assertTrue(wb.read(wb.STATE/'ssh-exec.json')['enabled'])
        self.assertEqual(wb.read(wb.STATE/'ssh-exec-process.json'),{})

    def test_service_shutdown_also_releases_an_adopted_tunnel(self):
        bridge.save(wb.STATE/'ssh-exec-process.json',{'pid':12345})
        with patch.object(ssh_exec,'alive',return_value=True),patch.object(ssh_exec.os,'kill') as kill:
            ssh_exec.close()
        kill.assert_called_once_with(12345,signal.SIGTERM)
        self.assertTrue(wb.read(wb.STATE/'ssh-exec.json')['enabled'])

    def test_external_stop_closes_service_owned_pipe_on_next_tick(self):
        process=MagicMock()
        bridge.save(wb.STATE/'ssh-exec.json',{'enabled':False})
        with patch.object(ssh_exec,'PROCESS',process),patch.object(ssh_exec.subprocess,'Popen') as start:
            self.assertEqual(ssh_exec.ensure()['phase'],'disabled')
        process.stdin.close.assert_called_once()
        start.assert_not_called()
