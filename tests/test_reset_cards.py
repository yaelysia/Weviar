"""Read-only reset metadata and remote browser routing; no model or redemption."""
import io
import json
import re
import subprocess
import tempfile
from pathlib import Path
from contextlib import redirect_stdout
from types import SimpleNamespace
import unittest
from unittest.mock import Mock,patch

import subscription
import remote_browser


class ResetCardsCheck(unittest.TestCase):
    def setUp(self):
        # Old standalone browser routing reads the deployment alias from STATE.
        # The regression fixture must not depend on the developer's deployment.
        import workbench
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        local_state = patch.object(workbench,'STATE',Path(directory.name))
        local_state.start()
        self.addCleanup(local_state.stop)

    def test_node_viewer_uses_execution_account_service_and_configured_url(self):
        with tempfile.TemporaryDirectory() as directory:
            state=Path(directory)
            with self.assertRaises(ValueError):
                remote_browser.node_browser(state,'direct')
            url='http://127.0.0.1:16082/vnc.html'
            (state/'browser-viewer.json').write_text(json.dumps({'direct':url}))
            with patch.object(remote_browser.bridge,'command') as command:
                self.assertEqual(remote_browser.node_browser(state,'direct')['url'],url)
                self.assertEqual(command.call_args_list[0].args[0],['systemctl','start','claude-browser.service'])
                remote_browser.node_browser(state)
                self.assertEqual(command.call_args.args[0],['systemctl','stop','claude-browser.service'])
            (state/'browser-viewer.json').write_text(json.dumps({'direct':'http://example.org'}))
            with self.assertRaises(ValueError):
                remote_browser.node_viewers(state)

    def test_vnc_password_file_legacy_des_bit_order(self):
        key=re.search(r"'-K','([a-f0-9]+)'",remote_browser.REMOTE).group(1)
        result=subprocess.run(['openssl','enc','-d','-des-ecb','-nopad','-K',key,'-provider','legacy'],
            input=bytes.fromhex('5615a1b78547e09d'),capture_output=True,check=True,timeout=5)
        self.assertEqual(result.stdout,b'fixture!')
    def query(self,raw):
        opener=SimpleNamespace(open=Mock(return_value=io.BytesIO(json.dumps(raw).encode())))
        output=io.StringIO()
        with patch('pathlib.Path.read_text',return_value=json.dumps({'claudeAiOauth':{'accessToken':'fake-test'}})),patch('urllib.request.build_opener',return_value=opener),redirect_stdout(output):
            exec(subscription.USAGE_QUERY,{})
        req=opener.open.call_args.args[0]
        self.assertEqual(req.get_method(),'GET');self.assertIn('cedar_ember=1',req.full_url)
        return json.loads(output.getvalue())
    def test_supported_cards_preserve_count_expiry_and_usage(self):
        grant={'label':'Fable','resets_left':1,'resets_total':1,'ends_at':'2026-11-17T07:59:59Z','gives_back_weekly':True,'private_field':'not-for-ui'}
        value=self.query({'five_hour':{'utilization':100},'cedar_ember':{'eligible':True,'grants':[grant,{'resets_left':True},None]}})
        self.assertEqual(value['usage']['five_hour']['utilization'],100)
        self.assertEqual(len(value['limit_resets']['grants']),1)
        self.assertEqual(value['limit_resets']['grants'][0]['resets_left'],1)
        self.assertEqual(value['limit_resets']['grants'][0]['ends_at'],grant['ends_at'])
        self.assertNotIn('private_field',value['limit_resets']['grants'][0])
    def test_unsupported_surface_is_not_reported_as_zero_cards(self):
        value=self.query({'cedar_ember':{'eligible':False,'ineligible_reason':'surface','grants':[]}})
        self.assertFalse(value['limit_resets']['eligible']);self.assertEqual(value['limit_resets']['ineligible_reason'],'surface')
        self.assertIsNone(self.query({})['limit_resets'])
    def test_open_uses_vps_browser_and_loopback_tunnel(self):
        with patch.object(remote_browser.bridge,'command',return_value=SimpleNamespace(stdout=b'{"password":"fixture-only"}')) as command,patch.object(remote_browser,'tunnel_pid',return_value=123),patch.object(remote_browser,'tunnel_ready'):
            value=remote_browser.open_browser()
        self.assertTrue(value['url'].startswith('http://127.0.0.1:16082/workbench-vnc.html'))
        self.assertIn('view_only=0', value['url'].split('#')[0])
        self.assertIn('quality=4', value['url'].split('#')[0])
        self.assertNotIn('password=',value['url'].split('#')[0])
        self.assertTrue(value['url'].endswith('#password=fixture-only'))
        self.assertIn('window.history.replaceState',remote_browser.REMOTE)
        self.assertIn('https://claude.ai/settings/usage',remote_browser.REMOTE)
        self.assertEqual(command.call_args.args[0][-3:],['-T','workbench-vps','python3 -u -B -'])
        self.assertIn('ProxyCommand=none',command.call_args.args[0])
        self.assertEqual(command.call_args.kwargs['data'], remote_browser.REMOTE.encode())
        self.assertIn(b'claude-browser.service',command.call_args.kwargs['data'])
        compile(remote_browser.REMOTE,'remote-browser','exec')

    def test_proxy_uses_separate_loopback_endpoint_and_configured_ssh_alias(self):
        with patch.object(remote_browser.bridge,'command',return_value=SimpleNamespace(stdout=b'{"password":"fixture-only"}')) as command,patch.object(remote_browser,'tunnel_pid',return_value=124),patch.object(remote_browser,'tunnel_ready') as ready:
            value=remote_browser.open_browser('proxy')
        self.assertTrue(value['url'].startswith('http://127.0.0.1:16081/workbench-vnc.html'))
        self.assertEqual(command.call_args.args[0][-3:],['-T','workbench-vps-proxy','python3 -u -B -'])
        self.assertNotIn('ProxyCommand=none',command.call_args.args[0])
        ready.assert_called_once_with('proxy')

    def test_close_cleans_up_both_tunnels_even_if_remote_stop_fails(self):
        pid_files={'direct':Mock(),'proxy':Mock()}
        pids={'direct':123,'proxy':124}
        with patch.object(remote_browser.bridge,'command',side_effect=subprocess.TimeoutExpired(['ssh'],30)),patch.object(remote_browser,'tunnel_pid',side_effect=pids.__getitem__),patch.object(remote_browser,'pid_path',side_effect=pid_files.__getitem__),patch.object(remote_browser.os,'kill') as kill:
            with self.assertRaises(subprocess.TimeoutExpired):
                remote_browser.close_browser()
        self.assertEqual([args.args[0] for args in kill.call_args_list],[123,124])
        for pid_file in pid_files.values():
            pid_file.unlink.assert_called_once_with(missing_ok=True)

    def test_open_reports_remote_error_without_dumping_script(self):
        error=subprocess.CalledProcessError(1, ['ssh', 'workbench-vps'], stderr=b'Traceback\nRuntimeError: Chrome window missing\n')
        with patch.object(remote_browser.bridge,'command',side_effect=error):
            with self.assertRaisesRegex(RuntimeError, '^启动 VPS 浏览器失败：RuntimeError: Chrome window missing$'):
                remote_browser.open_browser()

    def test_ignores_full_screen_window_without_pointer_input(self):
        namespace={}
        exec(remote_browser.REMOTE.split('# Keep the vendor viewer unchanged.')[0],namespace)
        choose=namespace['choose_browser']
        windows={1:(1279,799,2,4),2:(1280,800,2,0),3:(390,700,2,4),4:(1280,800,0,4)}
        self.assertEqual(choose(windows,2,1280,800),1)
        self.assertIsNone(choose({key:value for key,value in windows.items() if key!=1},2,1280,800))


if __name__=='__main__':unittest.main()
