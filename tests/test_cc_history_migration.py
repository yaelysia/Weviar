import json
from pathlib import Path
import tempfile
import unittest
import uuid

from cc_history_migration import stage


class PickerMigration(unittest.TestCase):
    def test_changes_only_the_first_main_user_source_and_never_overwrites(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sid = str(uuid.uuid4())
            path = root/(sid+'.jsonl')
            out = root/'staged'
            out.mkdir()
            header = json.dumps({'sessionId':sid,'type':'user','isSidechain':True,'entrypoint':'sdk-cli'}).encode()
            line = ('{"sessionId":"'+sid+'","type":"user","message":{"entrypoint":"sdk-cli","text":"中文"}, '
                    '"entrypoint" : "sdk-cli", "turnOrigin":"sdk"}').encode()
            tail = json.dumps({'sessionId':sid,'type':'assistant','entrypoint':'sdk-cli'}).encode()
            raw = b'\r\n'.join([header,line,tail,line])
            path.write_bytes(raw)
            self.assertEqual(stage(path)['messages'],{'user':2,'assistant':1})
            report = stage(path,out)
            saved = out/path.name
            expected = raw.replace(b'"entrypoint" : "sdk-cli"',b'"entrypoint" : "cli"',1)
            self.assertEqual(report['changed_line'],2)
            self.assertEqual(saved.read_bytes(),expected)
            self.assertEqual(path.read_bytes(),raw)
            self.assertIsNone(stage(saved)['changed_line'])
            with self.assertRaises(ValueError):
                stage(path,out)
            self.assertEqual(saved.read_bytes(),expected)

    def test_invalid_tail_or_ambiguous_source_leaves_no_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sid = str(uuid.uuid4())
            path = root/(sid+'.jsonl')
            out = root/'staged'
            out.mkdir()
            row = json.dumps({'type':'user','sessionId':sid,'entrypoint':'sdk-cli'}).encode()
            for content in (row+b'\n{',row[:-1]+b',"entrypoint":"sdk-cli"}',
                            row+b'\n'+row.replace(sid.encode(),str(uuid.uuid4()).encode())):
                with self.subTest(content=content):
                    path.write_bytes(content)
                    with self.assertRaises(ValueError):
                        stage(path,out)
                    self.assertEqual(path.read_bytes(),content)
                    self.assertEqual(list(out.iterdir()),[])
