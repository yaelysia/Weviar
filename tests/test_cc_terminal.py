import json
import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch

import cc_terminal as cc
import dashboard
import workbench as wb
import subscription


class InteractiveConsole(unittest.TestCase):
    def test_folder_browser_uses_native_names_and_only_directories(self):
        with tempfile.TemporaryDirectory() as root, patch.object(wb,'NODE_STATE',root):
            folder=Path(root).resolve()
            (folder/'含 空格').mkdir()
            (folder/'notes.txt').touch()
            listing=dashboard.project_folders(str(folder))
            self.assertEqual(listing['folders'],[{'name':'含 空格','path':str(folder/'含 空格')}])
            self.assertEqual(listing['parent'],str(folder.parent))
            with self.assertRaises(ValueError):
                wb.resolve_workspace('.')
            with self.assertRaises(ValueError):
                dashboard.project_folders(str(folder/'notes.txt'))

    def test_native_limit_wait_checks_quota_and_later_user_input(self):
        with tempfile.TemporaryDirectory() as temp:
            run=Path(temp)
            info={'run':temp,'route':'test','session':'original','terminal':'instance'}
            record=run/'record.json'
            wb.bridge.save(record,info)
            wb.bridge.save(run/'activity.json',{'session':'original','at':1})
            with patch.object(cc,'record',return_value=record),patch.object(wb,'config',return_value={
                    'auto_resume_on_limit':True,'quota_resume_prompt':'继续'}),patch.object(cc,'rpc',return_value={}) as rpc, \
                    patch.object(subscription,'query') as usage,patch.object(cc.time,'time',return_value=10):
                usage.return_value={'usage':{'five_hour':{'utilization':100,'resets_at':25}}}
                wb.bridge.save(run/'limit.json',{'session':'original','at':2,'id':'first'})
                cc.resume_limit('test',info)
                rpc.assert_not_called()
                wb.bridge.save(run/'input.json',{'at':3})
                cc.resume_limit('test',info)
                self.assertEqual(wb.read(run/'handled.json')['id'],'first')
                wb.bridge.save(run/'limit.json',{'session':'original','at':4,'id':'next'})
                cc.resume_limit('test',info)
                with patch.object(cc.time,'time',return_value=50):
                    usage.return_value={'usage':{'five_hour':{'utilization':0},'seven_day':{'utilization':20}}}
                    cc.resume_limit('test',info)
                    cc.resume_limit('test',info)
                self.assertEqual([c.args[0] for c in rpc.call_args_list],['cc-screen','cc-write'])
                self.assertIn('继续',rpc.call_args.args[2].decode())
