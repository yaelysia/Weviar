"""Model metadata lifecycle: isolated fixtures, no network or inference."""
import json
import threading
import time
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import bridge
import dashboard as ui
import live_updates
import model_catalog as catalog
from tests import test_dashboard as fixtures
import updater
import workbench as wb


class ModelCatalogCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id
        self.models=[{'value':'fable','displayName':'Fable 5.2','resolvedModel':'claude-fable-5-2'},
                     {'value':'claude-fable-5-1','displayName':'Fable 5.1'}]
    def tearDown(self):
        catalog.RUNNING.discard(str(catalog.path(self.project)))
        self.fixture.tearDown()
    def seed(self,**extra):
        return catalog.accept(self.project,{'models':self.models,'cli_version':'2.1.321',**extra})
    def test_fresh_cache_does_not_probe_and_sse_pushes_replacement(self):
        self.seed()
        with patch.object(wb,'rpc') as rpc,patch.object(catalog.threading,'Thread') as thread:
            self.assertEqual(catalog.refresh(self.project)['models'],self.models)
            view=live_updates.ProjectView(self.project);_,initial=view.refresh()
            self.seed(models=[{'value':'fable','displayName':'Fable next'}])
            kind,delta=view.refresh()
        rpc.assert_not_called();thread.assert_not_called()
        self.assertEqual(initial['model_catalog']['models'],self.models)
        self.assertEqual(kind,'update');self.assertEqual(delta['model_catalog']['models'][0]['displayName'],'Fable next')
    def test_cli_upgrade_invalidates_cache_and_refresh_is_deduplicated(self):
        self.seed(cli_version='2.1.319');updater.write(self.project,installed_version='2.1.321')
        with patch.object(catalog.threading,'Thread') as thread:
            first=catalog.refresh(self.project);catalog.refresh(self.project,force=True)
            thread.assert_called_once();self.assertTrue(first['refreshing'])
        catalog.RUNNING.clear()
        self.seed(cli_version='2.1.322')
        with patch.object(catalog.threading,'Thread') as thread:
            catalog.refresh(self.project);thread.assert_not_called()
    def test_changed_user_settings_and_older_records_are_read_again(self):
        import cli_updates
        settings=self.fixture.workspace/'.claude/settings.json';settings.parent.mkdir();settings.write_text('{}')
        self.seed(checked_at=time.time()+5)
        with patch.object(wb,'NODE_STATE','fixture'),patch.object(cli_updates,'HOME',self.fixture.workspace),patch.object(catalog.threading,'Thread') as thread:
            catalog.refresh(self.project);thread.assert_not_called()
            self.seed(checked_at=time.time()-60);catalog.refresh(self.project);thread.assert_called_once()
        catalog.RUNNING.clear();value=catalog.status(self.project)
        value.update(checked_at=time.time());del value['defaults'];bridge.save(catalog.path(self.project),value)
        with patch.object(catalog.threading,'Thread') as thread:
            catalog.refresh(self.project);thread.assert_called_once()
    def test_expired_or_manual_refresh_queues_without_touching_session(self):
        self.seed(checked_at=time.time()-catalog.REFRESH_SECONDS-1)
        with patch.object(catalog.threading,'Thread') as thread,patch.object(wb,'send') as send,patch.object(wb,'stop') as stop:
            catalog.refresh(self.project);thread.assert_called_once()
            catalog.RUNNING.clear();self.seed();thread.reset_mock()
            catalog.refresh(self.project,force=True);thread.assert_called_once()
        send.assert_not_called();stop.assert_not_called()
    def test_probe_records_native_models_and_failure_preserves_cache(self):
        before=wb.state(self.project)
        with patch.object(wb,'rpc',return_value={'models':self.models,'cli_version':'2.1.321','model_prompts_sent':0}) as rpc:
            catalog.perform(self.project)
        rpc.assert_called_once_with(self.project,'cli_update_models')
        self.assertEqual(wb.state(self.project),before)
        with patch.object(wb,'rpc',side_effect=OSError('SSH unavailable')):catalog.perform(self.project)
        value=catalog.status(self.project)
        self.assertEqual(value['models'],self.models);self.assertEqual(value['error'],'SSH unavailable');self.assertFalse(value['refreshing'])
        with patch.object(catalog.threading,'Thread') as thread:
            catalog.refresh(self.project);thread.assert_not_called()
            catalog.refresh(self.project,force=True);thread.assert_called_once()
    def test_empty_catalog_never_overwrites_known_models(self):
        self.seed()
        with patch.object(wb,'rpc',return_value={'models':[],'cli_version':'2.1.321'}):catalog.perform(self.project)
        self.assertEqual(catalog.status(self.project)['models'],self.models)
        self.assertIn('有效模型',catalog.status(self.project)['error'])
    def test_http_metadata_refresh_requires_csrf_and_does_not_send_or_stop(self):
        server=ui.ThreadingHTTPServer(('127.0.0.1',0),ui.Handler);thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        base='http://127.0.0.1:'+str(server.server_address[1]);payload=json.dumps({'id':self.project,'force':True}).encode()
        server.console_credential='fixture-console-credential'
        headers={'X-Wevia-Console':server.console_credential,'Origin':base.replace('http:','https:')}
        try:
            with patch.object(catalog,'refresh',return_value={'models':self.models}) as refresh,patch.object(wb,'send') as send,patch.object(wb,'stop') as stop:
                with self.assertRaises(HTTPError) as error:urlopen(Request(base+'/api/models-refresh',data=payload,headers=headers))
                self.assertEqual(error.exception.code,403);refresh.assert_not_called()
                with urlopen(Request(base+'/api/models-refresh',data=payload,headers={**headers,'X-Workspace-Token':ui.CSRF})) as response:value=json.load(response)
                self.assertEqual(value['model_catalog']['models'],self.models);refresh.assert_called_once_with(self.project,force=True)
                send.assert_not_called();stop.assert_not_called()
        finally:server.shutdown();server.server_close();thread.join()


if __name__=='__main__':unittest.main()
