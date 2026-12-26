"""Exercise the fixed management protocol without touching real devices."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

import wevia_manage as manage
import workbench_node as wb


class ManagementTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.node = wb.Node(Path(temp.name), restore=False)
        self.addCleanup(self.node.executor.shutdown)
        self.endpoint = 'a' * 64
        self.node.receiver_status = lambda: (True, self.endpoint)

    def test_target_identity_account_and_action(self):
        body = {'recipient': self.endpoint, 'account': wb.wevia_loopback.account_name(), 'operation': 'rename',
                'params': {'name': '远端设备'}}
        with patch.object(self.node, 'operate', return_value={'accepted': True}) as action:
            self.assertEqual(manage.target_request(self.node, body)['result'], {'accepted': True})
            action.assert_called_once_with({'action': 'rename-node', 'name': '远端设备'})
            for change in ({'recipient': 'b'*64}, {'account': wb.wevia_loopback.account_name()+'-other'},
                           {'operation': 'node-manage'}, {'params': {'name': 'x', 'action': 'exit-node'}}):
                with self.assertRaises(ValueError):
                    manage.target_request(self.node, {**body, **change})
            self.assertEqual(action.call_count, 1)

    def test_remote_request_uses_authenticated_control_without_legacy_post_fallback(self):
        peer={'endpoint':self.endpoint,'ssh_user':'alice',
              'result':{'node':{'capabilities':[manage.CAPABILITY],'control_version':1}}}
        self.node.peers[self.endpoint]=peer
        connection=self.node.storage.peer_connection(self.endpoint,peer)
        name='name; $(not a shell command)'
        with patch.object(self.node,'control_request',return_value=(200,{'endpoint':self.endpoint,'result':{'accepted':True}},'')) as control, \
                patch.object(manage.subprocess,'run') as legacy:
            self.assertTrue(manage.invoke(self.node,self.endpoint,'rename',{'name':name},connection)['accepted'])
            self.assertEqual(control.call_args.args[3]['params'],{'name':name})
            self.assertEqual(control.call_args.args[3]['recipient'],self.endpoint)
            control.return_value=(403,{'error':'denied'},'')
            with self.assertRaises(ValueError):manage.invoke(self.node,self.endpoint,'rename',{'name':name},connection)
            del peer['result']['node']['control_version']
            with self.assertRaises(ValueError):manage.invoke(self.node,self.endpoint,'rename',{'name':name},connection)
            legacy.assert_not_called()

    def test_repaired_target_requires_new_selection_before_ssh(self):
        peer = {'endpoint': self.endpoint, 'ssh_user': 'alice', 'last_node': {'capabilities': [manage.CAPABILITY]}}
        self.node.peers[self.endpoint] = peer
        connection = self.node.storage.peer_connection(self.endpoint, peer)
        self.node.peers[self.endpoint] = peer.copy()  # Same endpoint and account, new pairing.
        request = {'action': 'node-manage', 'endpoint': self.endpoint, 'operation': 'restart', 'params': {}}
        with patch.object(self.node, 'ssh_command') as ssh:
            for fields in ({}, {'connection': connection}):
                with self.assertRaisesRegex(ValueError, '配对已变化'):
                    self.node.operate({**request, **fields})
            ssh.assert_not_called()

    def test_port_switch_validates_ssh_keys_before_closing_working_receiver(self):
        system = manage.system
        with patch.object(self.node, 'close_receiver') as close:
            for replies in ([''], ['[127.0.0.1]:2222 ssh-ed25519 new', ''],
                            ['[127.0.0.1]:2222 ssh-ed25519 new', '127.0.0.1 ssh-ed25519 old']):
                with self.subTest(replies=replies), patch.object(system, 'output', side_effect=replies) as scan:
                    with self.assertRaisesRegex(ValueError, '主机密钥'):
                        system.switch_port(self.node, 2222)
                    self.assertEqual(scan.call_args_list[0].args[0][-3:], ['-p', '2222', '127.0.0.1'])
            close.assert_not_called()
            self.assertIsNone(self.node.control)

    def test_partial_port_start_is_closed_before_restoring_previous_receiver(self):
        system = manage.system
        self.node.receiver_enabled = True
        calls = []
        def start(port):
            calls.append(('start', port))
            self.node.listen_port = port
            if port == 2222:
                raise OSError('failed to persist receiver')
        with patch.object(system, 'ssh_host_keys', return_value={'same key'}), \
                patch.object(system.time, 'sleep'), patch.object(self.node, 'start_receiver', side_effect=start), \
                patch.object(self.node, 'close_receiver', side_effect=lambda: calls.append(('close', self.node.listen_port))):
            self.assertTrue(system.switch_port(self.node, 2222)['accepted'])
            with self.assertRaisesRegex(RuntimeError, '恢复原端口'):
                self.node.control.result(timeout=5)
        self.assertEqual(calls, [('close', 22), ('start', 2222), ('close', 2222), ('start', 22)])

    def test_saving_disabled_receiver_port_keeps_incoming_access_disabled(self):
        self.node.receiver_status = lambda: (False, '')
        extra = {'member_gateway': True, 'future_setting': {'keep': 1}}
        wb.save(self.node.receiver, {**extra, 'enabled': False, 'port': 22})
        with patch.object(self.node, 'start_receiver') as start:
            manage.system.switch_port(self.node, 2222)
            self.assertEqual(wb.load(self.node.receiver, {}), {**extra, 'enabled': False, 'port': 2222})
            self.assertEqual(self.node.listen_port, 2222)
            self.assertIsNone(self.node.control)
            start.assert_not_called()
        wb.save_receiver(self.node.receiver, True, 2222)
        self.node.stop_receiver()
        self.assertEqual(wb.load(self.node.receiver, {}), {**extra, 'enabled': False, 'port': 2222})

    def test_restarted_node_observes_detached_updater_until_verification_finishes(self):
        update = wb.wevia_update
        folder = self.node.state / 'updates'
        folder.mkdir()
        update.write_json(folder / 'status.json', {'phase': 'switching'})
        with (folder / 'operation.lock').open('a') as lock:
            update.fcntl.flock(lock, update.fcntl.LOCK_EX | update.fcntl.LOCK_NB)
            self.assertTrue(self.node.update_in_progress('update-install'))
            with patch.object(update, 'start') as launch:
                with self.assertRaises(ValueError):
                    manage.execute(self.node, 'restart', {})
                with self.assertRaises(ValueError):
                    self.node.operate({'action': 'disable'})
                launch.assert_not_called()
        self.assertFalse(self.node.update_in_progress())

    def test_slow_receiver_recovery_keeps_restarted_node_online(self):
        update = wb.wevia_update
        pid_file = self.node.state / 'node.pid'
        pid_file.write_text('123')
        child = Mock(pid=456)
        child.poll.return_value = None
        before = {'version': update.VERSION, 'state_id': 'test-state', 'endpoint': self.endpoint}
        def launch(*_):
            pid_file.write_text(str(child.pid))
            return child
        with patch.object(update, 'health', side_effect=[before, {**before, 'endpoint': ''}]), \
                patch.object(update, 'wait_until', return_value=True), patch.object(update.time, 'sleep'), \
                patch.object(update, 'launch_node', side_effect=launch), \
                patch.object(update, 'verify_started', side_effect=RuntimeError('receiver not ready')), \
                patch.object(update, 'stop_candidate') as stop:
            with self.assertRaisesRegex(RuntimeError, '节点服务已重启'):
                update.restart(self.node.state, 123)
            stop.assert_not_called()

    def test_local_cloud_and_logs_reuse_existing_code(self):
        with patch.object(self.node.storage, 'cloud_summary', return_value={'remotes': []}):
            self.assertEqual(manage.invoke(self.node, 'local', 'cloud-summary', {}), {'remotes': []})
        (self.node.state / 'nodes.log').write_text('test', encoding='utf-8')
        self.assertEqual(manage.execute(self.node, 'logs', {'kind': 'node'})['text'], 'test')
        with self.assertRaises(ValueError):
            manage.execute(self.node, 'logs', {'kind': '../nodes.json'})

    def test_restart_uses_detached_update_worker_and_respects_copy(self):
        with patch.object(self.node.storage, 'copying', return_value=True), \
                patch.object(wb.wevia_update, 'start') as start:
            with self.assertRaises(ValueError):
                manage.execute(self.node, 'restart', {})
            start.assert_not_called()
        with patch.object(self.node.storage, 'copying', return_value=False), \
                patch.object(wb.wevia_update, 'start', return_value=Mock()) as start:
            self.assertTrue(manage.execute(self.node, 'restart', {})['accepted'])
            self.assertEqual(start.call_args.args[1], 'restart')
            self.assertEqual(self.node.update_job[0], 'update-install')


    def test_receiver_http_boundary_and_real_local_routing(self):
        from http.client import HTTPConnection
        from threading import Thread
        from contextlib import ExitStack
        with ExitStack() as stack:
            server = stack.enter_context(wb.NodeServer(('127.0.0.1', 0), wb.Handler))
            server.node = self.node
            server.trial_slot = None
            server.service_actions = lambda: None
            stack.enter_context(patch.object(wb, 'PORT', server.server_port))
            worker = Thread(target=server.serve_forever, daemon=True)
            worker.start()
            stack.callback(worker.join)
            stack.callback(server.shutdown)
            payload = {'recipient': self.endpoint, 'account': wb.wevia_loopback.account_name(),
                       'operation': 'logs', 'params': {'kind': 'node'}}
            (self.node.state/'nodes.log').write_text('receiver log', encoding='utf-8')
            def request(body=None, path='/api/node-manage', **extra):
                conn = HTTPConnection('127.0.0.1', server.server_port, timeout=8)
                try:
                    if body is None:
                        conn.request('GET', path, headers=extra)
                    else:
                        conn.request('POST', path, json.dumps(body), {
                            'Content-Type': 'application/json', 'X-Wevia-Management': '1', **extra})
                    result = conn.getresponse()
                    self.assertNotIn(self.node.csrf, str(result.headers))
                    return result.status, json.load(result)
                finally:
                    conn.close()

            self.assertEqual(request(payload), (200, {'endpoint': self.endpoint,
                             'result': {'text': 'receiver log', 'truncated': False}}))
            self.assertEqual(request(payload, Origin='http://foreign.example')[0], 403)
            self.assertEqual(request(payload, **{'X-Wevia-Management': '0'})[0], 403)
            self.assertEqual(request({**payload, 'recipient': 'b'*64})[0], 400)
            stack.enter_context(patch.object(self.node, 'panel', return_value={'csrf': self.node.csrf}))
            stack.enter_context(patch.object(wb.wevia_resources.sampler, 'snapshot', return_value=None))
            self.assertEqual(request(path='/api/nodes')[1]['csrf'], self.node.csrf)
            with patch.object(wb.wevia_loopback, 'owned_by_node_account', return_value=False) as owner:
                self.assertEqual(request(payload)[0], 403)
                self.assertEqual(request(path='/api/nodes')[0], 403)
                owner.reset_mock()
                self.assertEqual(request(path='/api/nodes', **{'X-Workbench-Node': self.node.csrf})[0], 200)
                owner.assert_not_called()

    def test_restart_keeps_active_installation_and_checks_string_pid(self):
        import wevia_update as update
        (self.node.state/'node.pid').write_text('123')
        child = Mock()
        with patch.object(update, 'health', return_value={'version':update.VERSION,'endpoint':self.endpoint}), \
                patch.object(update, 'wait_until', return_value=True), patch.object(update.time, 'sleep'), \
                patch.object(update, 'launch_node', return_value=child) as launch, \
                patch.object(update, 'verify_started') as verify:
            update.restart(self.node.state, 123)
            self.assertEqual(launch.call_args.args[0], update.ROOT)
            verify.assert_called_once_with(child,self.node.state,update.VERSION,self.endpoint,None)

    def test_system_commands_are_fixed_and_pid_reuse_is_rejected(self):
        import wevia_manage_system as system
        with patch.object(system, 'executable', side_effect=lambda name: 'npm' if name=='npm' else None):
            self.assertEqual(system.agent_command('codex','install'), ['npm','install','--global','@openai/codex@latest'])
            with self.assertRaises(ValueError):
                system.agent_command('codex; anything','install')
        with patch.object(system, 'process_rows', return_value=[{'pid': 34567,'identity':'new'}]), \
                patch.object(system.os, 'kill') as kill:
            # A mismatched identity must be rejected before opening or signalling a PID.
            with self.assertRaisesRegex(ValueError,'PID'):
                system.terminate(34567,'old')
            kill.assert_not_called()
        with self.assertRaises(ValueError):
            system.power_command('arbitrary-command')

    def test_config_change_is_bound_to_the_displayed_target_pairing(self):
        endpoint = 'b' * 64
        fields = {'peer': endpoint, 'name': 'other', 'ssh_user': 'alice'}
        def connection():
            return manage.execute(self.node, 'config', {})['peers'][0]['connection']
        with patch.object(self.node, 'start_check'), patch.object(self.node, 'local', return_value={'endpoint': self.endpoint}):
            manage.execute(self.node, 'pair-save', {**fields, 'connection': None})
            original = connection()
            with self.assertRaisesRegex(ValueError, '参数不匹配'):
                manage.execute(self.node, 'pair-forget', {'peer': endpoint})
            with self.assertRaisesRegex(ValueError, '配对已变化'):
                manage.execute(self.node, 'pair-save', {**fields, 'connection': None})
            manage.execute(self.node, 'pair-save', {**fields, 'ssh_user': 'bob', 'connection': original})
            changed = connection()
            self.assertNotEqual(original, changed)
            with self.assertRaisesRegex(ValueError, '配对已变化'):
                manage.execute(self.node, 'pair-save', {**fields, 'connection': original})
            with self.assertRaisesRegex(ValueError, '配对已变化'):
                manage.execute(self.node, 'pair-forget', {'peer': endpoint, 'connection': original})
            self.assertEqual(self.node.peers[endpoint]['ssh_user'], 'bob')
            manage.execute(self.node, 'pair-forget', {'peer': endpoint, 'connection': changed})
            manage.execute(self.node, 'pair-save', {**fields, 'ssh_user': 'bob', 'connection': None})
            with self.assertRaisesRegex(ValueError, '配对已变化'):
                manage.execute(self.node, 'pair-forget', {'peer': endpoint, 'connection': changed})
            self.assertIn(endpoint, self.node.peers)

    def test_config_and_agent_route_to_target_without_nested_management(self):
        with patch.object(self.node, 'operate', return_value={'accepted':True}) as operate:
            manage.execute(self.node,'pair-save',{'peer':'b'*64,'name':'other','ssh_user':'user','connection':None})
            operate.assert_called_once_with({'action':'save','endpoint':'b'*64,'name':'other','ssh_user':'user'})
            operate.reset_mock()
            manage.execute(self.node,'agent-install',{'agent':'codex'})
            operate.assert_called_once_with({'action':'agent-install','agent':'codex'})
        with patch.object(manage.system, 'start_job') as launch:
            with self.assertRaises(ValueError):
                manage.execute(self.node, 'agent-cli', {'agent':'power','mode':'shutdown'})
            launch.assert_not_called()

    def test_wake_packet_and_power_permission_errors(self):
        import wevia_manage_system as system
        with patch.object(system.socket, 'socket') as socket_factory:
            self.assertTrue(system.wake('00:11:22:33:44:55','192.168.1.255')['accepted'])
            sock=socket_factory.return_value.__enter__.return_value
            sock.sendto.assert_called_once_with(b'\xff'*6+bytes.fromhex('001122334455')*16, ('192.168.1.255',9))
        with self.assertRaises(ValueError):
            system.wake('invalid','192.168.1.255')
        with patch.object(system,'power_command',return_value=['power']), \
                patch.object(self.node.storage,'copying',return_value=True), \
                patch.object(system.subprocess,'Popen') as launch:
            with self.assertRaises(ValueError):
                system.start_job(self.node,'power','shutdown')
            launch.assert_not_called()


class ManagementExecutionTest(unittest.TestCase):
    def test_linux_stat_accepts_arbitrary_process_name_bytes(self):
        import wevia_manage_system as system
        ps = '123 1 0.1 20 Tue Dec  1 00:00:00 2026 example'
        stat = b'123 (a)\xff) S ' + b'0 ' * 18 + b'234 0'
        with patch.object(system, 'WINDOWS', False), patch.object(system.platform, 'system', return_value='Linux'), \
                patch.object(system, 'linux_pidfds', return_value=True), \
                patch.object(system, 'output', return_value=ps), patch.object(Path, 'read_bytes', return_value=stat):
            rows = system.processes('example')['processes']
            self.assertEqual(rows[0]['identity'], system.token(123, '234', 'example'))

    def test_codex_update_only_applies_to_selected_npm_installation(self):
        import wevia_manage_system as system
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / 'node_modules'
            package = root / '@openai/codex'
            cli = package / 'bin/codex.js'
            cli.parent.mkdir(parents=True)
            cli.touch()
            (package / 'package.json').write_text('{"bin": {"codex": "bin/codex.js"}}')
            selected = str(cli)
            with patch.object(system, 'output', return_value=str(root)), patch.object(
                    system, 'executable', side_effect=lambda name: selected if name == 'codex' else 'npm'):
                self.assertEqual(system.agent_command('codex', 'update')[-1], '@openai/codex@latest')
                selected = str(Path(tmp) / 'desktop/codex')
                with self.assertRaisesRegex(ValueError, '原安装渠道'):
                    system.agent_command('codex', 'update')

    def test_management_reads_codex_used_by_native_provider(self):
        import os
        import sys
        import wevia_manage_system as system
        provider = wb.ROOT / 'terminal-prototype/target/release' / wb.CLI_NAME
        if not provider.is_file():
            self.skipTest('本地尚未构建原生 Workbench CLI')
        with patch.object(system.wevia_codex_probe, 'PROVIDER', provider), \
                patch.dict(os.environ, WORKBENCH_CODEX=sys.executable):
            self.assertEqual(system.executable('codex'), sys.executable)
            self.assertEqual(system.version('codex')['version'], 'Python ' + sys.version.split()[0])

    def test_refresh_invalidates_the_key_of_an_inflight_probe(self):
        import wevia_codex_probe as probe
        with patch.object(probe.time, 'monotonic', return_value=1), patch.object(probe, 'probe') as call:
            probe.ready('provider')
            ongoing = call.call_args
            probe.refresh()
            probe.ready('provider')
            self.assertNotEqual(ongoing, call.call_args)

    def test_agent_timeout_stops_installer_tree_before_reporting_error(self):
        import wevia_manage_system as system
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            folder = system.job_folder(state, 'codex')
            folder.mkdir(parents=True)
            system.wevia_update.write_json(folder / 'status.json', {'id': 'test', 'phase': 'queued', 'action': 'install'})
            child = Mock()
            child.wait.side_effect = subprocess.TimeoutExpired('installer', 600)
            with patch.object(system, 'agent_command', return_value=['installer']), \
                    patch.object(system.wevia_process, 'start_agent', return_value=child), \
                    patch.object(system.wevia_process, 'stop_agent') as stop, patch('builtins.print'):
                system.run_job(state, 'codex', 'test', 'install')
                stop.assert_called_once_with(child)
                self.assertEqual(system.job_status(state, 'codex')['phase'], 'error')

    def test_reopened_node_respects_detached_power_job_then_allows_retry(self):
        import wevia_manage_system as system
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            node = wb.Node(state, restore=False)
            self.addCleanup(node.executor.shutdown)
            folder = system.job_folder(state, 'power')
            folder.mkdir(parents=True)
            system.wevia_update.write_json(folder / 'status.json', {'id': 'old', 'phase': 'running'})
            with (folder / 'operation.lock').open('a') as lock:
                system.wevia_update.fcntl.flock(lock, system.wevia_update.fcntl.LOCK_EX)
                self.assertTrue(node.update_in_progress('update-install'))
            self.assertFalse(node.update_in_progress('update-install'))

    def test_darwin_signal_binds_to_listed_kernel_pidversion(self):
        import wevia_manage_system as system
        identity = system.token(12345, 123, 'darwin')
        with patch.object(system, 'WINDOWS', False), patch.object(system.platform, 'system', return_value='Darwin'), \
                patch.object(system, 'process_rows', return_value=[{'pid': 12345, 'identity': identity}]), \
                patch.object(system, 'darwin_pidversion', side_effect=[124, 123]), \
                patch.object(system, 'darwin_libproc') as library:
            send = library.return_value.proc_signal_with_audittoken
            send.return_value = 0
            with self.assertRaisesRegex(ValueError, 'PID'):
                system.terminate(12345, identity)
            send.assert_not_called()
            self.assertTrue(system.terminate(12345, identity)['accepted'])
            audit, sig = send.call_args.args
            self.assertEqual((audit[5], audit[7], sig), (12345, 123, system.signal.SIGTERM))

    def test_process_handle_terminates_only_disposable_child(self):
        import sys
        import wevia_manage_system as system
        if sys.platform not in ('darwin', 'linux'):
            self.skipTest('Darwin audit-token / Linux pidfd integration')
        if sys.platform == 'linux' and not system.linux_pidfds():
            self.skipTest('Kernel lacks pidfds')
        child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])
        try:
            row = next(p for p in system.process_rows() if p['pid'] == child.pid)
            self.assertTrue(row['identity'])
            self.assertTrue(system.terminate(child.pid, row['identity'])['accepted'])
            self.assertEqual(child.wait(timeout=5), -system.signal.SIGTERM)
        finally:
            if child.poll() is None:
                child.kill()
            child.wait()
