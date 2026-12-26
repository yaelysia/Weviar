"""Node Claude discovery, SDK availability and the managed session environment."""
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import uuid

import native_features
import sessions
import session_service
import wevia_claude
import wevia_sdk
import wevia_update
import workbench as wb
from tests import test_dashboard as fixtures


class AgentConsoleTest(unittest.TestCase):
    def test_powershell_console_uses_current_account_proxy_and_rebinds_after_restart(self):
        import io, json
        replies = io.StringIO()
        descriptors = [FileNotFoundError(), {'instance':'first','owner':'me','port':1},
                       {'instance':'second','owner':'me','port':2}]
        with patch('wevia_console.read_descriptor',side_effect=descriptors), \
                patch('wevia_console.Proxy') as proxy, \
                patch.object(wevia_claude.capabilities,'component_ready',return_value=True):
            proxy.return_value.url = 'http://127.0.0.1:1234'
            wevia_claude.compatibility_console('.',io.StringIO('open\n'*3),replies)
            self.assertEqual(proxy.call_count,2)
            self.assertEqual(proxy.return_value.close.call_count,2)
            rows = [json.loads(line) for line in replies.getvalue().splitlines()]
            self.assertIn('error',rows[0])
            self.assertEqual(rows[1],{'url':proxy.return_value.url})
            self.assertEqual(rows[1],rows[2])

    def test_powershell_panel_serves_every_page_asset_with_its_mime_type(self):
        root=Path(wevia_claude.__file__).parent
        ps=(root/'workbench-node.ps1').read_text()
        assets=re.findall(r'(?:src|href)="/([^"]+\.(?:css|js))"',(root/'nodes.html').read_text())
        self.assertIn('vendor/markdown-it.min.js',assets)
        self.assertIn('android-control.js',assets)
        for asset in assets:
            mime='application/javascript' if asset.endswith('.js') else 'text/css'
            self.assertIn("'GET /%s' { $asset = '%s'; $type = '%s' }"%(asset,asset,mime),ps)
            self.assertTrue((root/asset).is_file())

    def test_sdk_probe_does_not_download_and_failed_install_is_not_published(self):
        with tempfile.TemporaryDirectory() as home:
            target=Path(home)/'sdk'
            with patch.object(native_features,'SDK_DIRECTORY',str(target)), \
                    patch.object(native_features,'sdk',side_effect=ImportError()), \
                    patch.object(wevia_sdk,'download') as download:
                self.assertFalse(wevia_sdk.probe()['ready'])
                download.assert_not_called()
                download.side_effect=OSError('断线')
                with self.assertRaises(OSError):
                    wevia_sdk.install()
                self.assertEqual(list(Path(home).iterdir()),[])
                target.mkdir()
                with self.assertRaises(ValueError):
                    wevia_sdk.install()
                download.assert_called_once()

    def test_running_dashboard_discovers_sdk_published_after_negative_lookup(self):
        import sys
        with tempfile.TemporaryDirectory() as home, patch.dict(sys.modules), patch.object(sys,'path',list(sys.path)):
            target=Path(home)/'sdk'
            with patch.object(native_features,'SDK_DIRECTORY',str(target)):
                sys.path.insert(0,str(target))
                sys.path_importer_cache[str(target)]=None
                sys.modules.pop('claude_agent_sdk',None)
                target.mkdir()
                (target/'claude_agent_sdk.py').write_text('list_sessions = get_session_messages = list')
                self.assertTrue(native_features.session_capabilities()['native_history'])
                self.assertEqual(Path(native_features.sdk().__file__).parent,target)
                sys.path_importer_cache.pop(str(target),None)

    def test_user_mcp_install_uses_official_cli_and_preserves_conflicting_name(self):
        url=f'http://127.0.0.1:{wevia_update.PORT}/mcp'
        with tempfile.TemporaryDirectory() as directory, patch.dict(wevia_claude.os.environ,{'CLAUDE_CONFIG_DIR':directory}), \
                patch.object(wevia_claude,'cli_path',return_value='claude'), patch.object(wevia_claude,'cli_query') as cli:
            cli.return_value.returncode=0
            with self.assertRaises(ValueError):
                wevia_claude.install_user_mcp()
            cli.assert_called_once_with('claude',['mcp','add','--scope','user','--transport','http','wevia',url])
            cli.return_value.returncode=1
            path=Path(directory)/'.claude.json'
            for address in (url,'https://example.org/mcp'):
                path.write_text(wevia_claude.json.dumps({'mcpServers':{'wevia':{'type':'http','url':address}}}))
                if address==url:
                    wevia_claude.install_user_mcp()
                else:
                    with self.assertRaises(ValueError):
                        wevia_claude.install_user_mcp()
            self.assertEqual(cli.call_count, 1)

    def test_desktop_cli_tracks_completed_updates(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for version in ('2.1.9', '2.1.10', '2.1.11'):
                folder = root / 'Claude-3p' / 'claude-code' / version / ('a' * 12)
                folder.mkdir(parents=True)
                (folder / 'claude.exe').write_bytes(b'fixture')
                if version != '2.1.11':
                    (folder / '.verified').write_text('a' * 64)
            self.assertEqual(Path(wevia_claude.desktop_cli(root)).parents[1].name, '2.1.10')

    def test_auth_requires_an_explicit_login_status(self):
        for code, json_text in ((0, '{}'), (0, '{"loggedIn":"true"}'), (1, '{"loggedIn":true}')):
            with self.subTest(code=code, auth=json_text), patch.object(wevia_claude, 'cli_path', return_value='claude'), \
                    patch.object(wevia_claude.subprocess, 'run', side_effect=[
                        subprocess.CompletedProcess([], 0, '1.0', ''),
                        subprocess.CompletedProcess([], code, json_text, '')]), \
                    patch.object(wevia_claude.capabilities, 'component_ready') as ready:
                result = wevia_claude.discover(Path('unused'), Path('unused'))
                self.assertEqual(result['label'], '无法确认登录状态')
                ready.assert_not_called()

    def test_node_runtime_uses_its_mcp_port_and_keeps_sessions_without_the_sdk(self):
        fixture = fixtures.WorkbenchCheck()
        fixture.setUp()
        self.addCleanup(fixture.tearDown)
        project = fixture.project_id
        with patch.object(wb, 'NODE_STATE', str(wb.STATE)), patch.object(wevia_update, 'PORT', 12345), \
                patch.object(wb, 'ensure_tunnel'), patch.object(wb, 'prepare'), \
                patch.object(wb, 'rpc', return_value={'started': True}) as rpc:
            route = sessions.new_draft(project)
            wb.start_remote(route)
            self.assertEqual(rpc.call_args.kwargs['mcp_url'], f'http://127.0.0.1:12345/mcp/{route}')
            self.assertEqual(rpc.call_args.kwargs['mcp_token'], wb.token(route))
            wb.update_state(route, conversation_started=True, first_prompt='已有会话')
            rpc.side_effect = ModuleNotFoundError('missing', name='claude_agent_sdk')
            result = sessions.catalog(project)
            self.assertIn('claude-agent-sdk', result['warning'])
            self.assertEqual([item['session_id'] for item in result['sessions']], [wb.state(route)['session_id']])
            rpc.side_effect = None
            rpc.return_value = {'sessions': []}
            self.assertNotIn('warning', sessions.catalog(project))

    def test_sdk_readiness_matches_the_dashboard_python(self):
        import sys
        from types import SimpleNamespace
        from unittest.mock import Mock
        for sdk, expected in ((None, False), (SimpleNamespace(), False),
                              (SimpleNamespace(list_sessions=Mock(), get_session_messages=Mock()), True)):
            with patch.dict(sys.modules, {'claude_agent_sdk': sdk}):
                self.assertEqual(native_features.session_capabilities(),
                                 {'native_history': expected, 'native_rename': False, 'native_fork': False})
        current = {'app': 'wevia-claude', 'owner': 'me', 'native_history': False,
                   'root':str(wevia_claude.ROOT), 'state':str(Path('unused').resolve()), 'version':wevia_update.VERSION}
        with patch.object(wevia_claude, 'cli_path', return_value='claude'), \
                patch.object(wevia_claude.getpass, 'getuser', return_value='me'), \
                patch('wevia_console.health', return_value=current), \
                patch.object(wevia_claude.subprocess, 'run', side_effect=[
                    subprocess.CompletedProcess([], 0, '1.0', ''),
                    subprocess.CompletedProcess([], 0, '{"loggedIn":true}', '')]):
            status = wevia_claude.discover(Path('unused'), Path('unused'))
            self.assertTrue(status['ready'])
            self.assertFalse(status['native_history'])
            self.assertIn('历史受限', status['label'])

    def test_history_and_each_sdk_mutation_are_independent(self):
        import sys
        from types import SimpleNamespace
        from unittest.mock import Mock

        project = Path('project')
        identifier = str(uuid.uuid4())
        forked = str(uuid.uuid4())
        for rename, fork in ((False, False), (True, False), (False, True), (True, True)):
            with self.subTest(rename=rename, fork=fork):
                api = SimpleNamespace(list_sessions=Mock(return_value=[SimpleNamespace(session_id=identifier)]),
                                      get_session_messages=Mock(return_value=[]))
                if rename:
                    api.rename_session = Mock()
                if fork:
                    api.fork_session = Mock(return_value=SimpleNamespace(session_id=forked))
                with patch.dict(sys.modules, {'claude_agent_sdk': api}):
                    self.assertEqual(native_features.session_capabilities(),
                                     {'native_history': True, 'native_rename': rename, 'native_fork': fork})
                    request = {'session_id': identifier, 'title': 'My session'}
                    self.assertEqual(native_features.session_operation(project, {**request, 'action': 'history'})['messages'], [])
                    for action, supported in [('rename', rename), ('fork', fork)]:
                        if supported:
                            result = native_features.session_operation(project, {**request, 'action': action})
                            self.assertEqual(result, {'renamed': True} if action == 'rename' else {'session_id': forked})
                            getattr(api, action + '_session').assert_called_once()
                        else:
                            with self.assertRaisesRegex(ValueError, action + '_session'):
                                native_features.session_operation(project, {**request, 'action': action})

    def test_inherited_route_remains_readable_without_sdk(self):
        fixture = fixtures.WorkbenchCheck()
        fixture.setUp()
        self.addCleanup(fixture.tearDown)
        route = sessions.create(fixture.project_id, fresh=False)
        session = wb.state(route)['session_id']
        with patch.object(wb, 'NODE_STATE', str(wb.STATE)), \
                patch.object(sessions, 'history', side_effect=ModuleNotFoundError('需要 SDK', name='claude_agent_sdk')):
            page = session_service.initial_history(fixture.project_id, session)
            self.assertEqual((page['messages'], page['warning']), ([], '需要 SDK'))
            with self.assertRaisesRegex(ValueError, '需要 SDK'):
                session_service.initial_history(fixture.project_id, str(uuid.uuid4()))

    def test_native_output_pagination_uses_system_temp_and_finishes_on_incomplete_bytes(self):
        with tempfile.TemporaryDirectory() as temp, patch.object(native_features.tempfile, 'gettempdir', return_value=temp):
            project = Path(temp) / 'my project'
            session = str(uuid.uuid4())
            name = re.sub(r'[^A-Za-z0-9]', '-', str(project))
            folder = Path(temp) / 'claude-fixture' / name / session / 'tasks'
            folder.mkdir(parents=True)
            (folder / 'one.output').write_bytes('abc中'.encode() + b'\xe4')
            first = native_features.task_output(project, session, 'one', 0, 4)
            self.assertEqual((first['text'], first['next_offset'], first['eof']), ('abc', 3, False))
            second = native_features.task_output(project, session, 'one', first['next_offset'], 4)
            self.assertEqual((second['text'], second['next_offset'], second['eof']), ('中�', 7, True))
