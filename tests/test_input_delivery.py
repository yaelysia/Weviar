"""Input acknowledgement failures use files and synthetic stdio, never a model."""
import base64
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
import zlib
from unittest.mock import patch
from types import SimpleNamespace
import queue

import activity
import attachments
import bridge
import remote_session as remote
import workbench as wb
from tests import test_dashboard as fixtures

SID = '11111111-1111-4111-8111-111111111111'
MID = '22222222-2222-4222-8222-222222222222'
OTHER = '33333333-3333-4333-8333-333333333333'


class InputDeliveryTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.project = self.base / 'project'; self.project.mkdir()
        self.control = self.base / 'control'; self.control.mkdir()
        self.log = self.control / 'stream.jsonl'; self.log.touch()
        self.state = {'generation': 'first', 'phase': 'idle', 'session_id': SID,
                      'input_delivery_version': 2, 'api_version': 2, 'control_offset': 0}
        remote.save(self.control / 'session.json', self.state)
        self.message = {'id': MID, 'text': '保留原始正文', 'message_mode': 'queue'}
        for handle in (patch.object(remote, 'session_paths', return_value=(self.base, self.project, self.control)),
                       patch.object(remote, 'alive', return_value=True)):
            handle.start(); self.addCleanup(handle.stop)

    def dispatch(self, op, **kwargs):
        return remote.dispatch({'root': 'fixture', 'op': op, **kwargs})

    def queued(self):
        self.dispatch('message', message=self.message)
        return self.control / 'inbox' / (MID + '.json')

    def record(self, directory='inflight'):
        return json.loads((self.control / directory / (MID + '.json')).read_text(encoding='utf-8'))

    def echo(self, session=SID, newline=True):
        event = {'type': 'user', 'uuid': MID, 'session_id': session,
                 'message': {'role': 'user', 'content': self.message['text']}}
        with self.log.open('ab') as stream:
            stream.write(json.dumps(event).encode() + (b'\n' if newline else b''))
        return event

    def test_attempt_persists_before_stdin_and_is_not_replayed_after_restart(self):
        path = self.queued()
        wire = remote.claim_input(self.control, path, self.state)
        self.assertEqual(wire['priority'], 'later')
        self.assertEqual(wire['session_id'], SID)
        self.assertFalse(path.exists())
        self.assertEqual(self.record()['text'], self.message['text'])
        remote.recover_inputs(self.control, {**self.state, 'generation': 'second'})
        self.assertEqual(self.record()['delivery']['state'], 'uncertain')
        self.assertEqual(self.dispatch('message', message=self.message)['delivery_state'], 'uncertain')
        with patch('builtins.print') as write:
            self.assertFalse(remote.submit_input(self.control, path, self.state, write))
            write.assert_not_called()

    def test_metadata_before_rename_and_partial_write_failures_keep_original(self):
        path = self.queued(); original = remote.replace_file
        def interrupted(source, target):
            if target.parent.name == 'inflight': raise OSError('rename interrupted')
            return original(source, target)
        with patch.object(remote, 'replace_file', side_effect=interrupted):
            with self.assertRaises(OSError): remote.claim_input(self.control, path, self.state)
        self.assertEqual(json.loads(path.read_text(encoding='utf-8'))['delivery']['state'], 'submitted')
        remote.recover_inputs(self.control, {**self.state, 'generation': 'second'})
        self.assertFalse(path.exists()); self.assertEqual(self.record()['text'], self.message['text'])
        other = {**self.message, 'id': OTHER}
        self.dispatch('message', message=other)
        with self.assertRaises(BrokenPipeError):
            remote.submit_input(self.control, self.control/'inbox'/(OTHER+'.json'), self.state,
                                lambda wire: (_ for _ in ()).throw(BrokenPipeError('partial write')))
        record = json.loads((self.control/'inflight'/(OTHER+'.json')).read_text(encoding='utf-8'))
        self.assertEqual(record['delivery']['state'], 'uncertain'); self.assertEqual(record['text'], other['text'])

    def test_echo_requires_same_session_and_a_complete_record(self):
        remote.claim_input(self.control, self.queued(), self.state)
        self.echo(OTHER)
        remote.read_native_output(self.control, self.state)
        self.assertEqual(self.state['session_id'], SID)
        self.assertEqual(self.record()['delivery']['state'], 'submitted')
        self.echo(newline=False)
        offset = self.state['control_offset']
        remote.read_native_output(self.control, self.state)
        self.assertEqual(self.state['control_offset'], offset)
        with self.log.open('ab') as stream: stream.write(b'\n')
        remote.read_native_output(self.control, self.state)
        self.assertFalse((self.control/'inflight'/(MID+'.json')).exists())
        receipt = self.record('sent')
        self.assertEqual(receipt['delivery']['state'], 'confirmed')
        self.assertNotIn('text', receipt)
        self.assertEqual(self.dispatch('message', message=self.message)['delivery_state'], 'confirmed')

    def test_restart_recovers_echo_before_cursor_and_confirmed_before_cleanup(self):
        remote.claim_input(self.control, self.queued(), self.state)
        event = self.echo(); original = remote.save
        def interrupted(path, data):
            if path.parent.name == 'sent': raise OSError('receipt interrupted')
            return original(path, data)
        with patch.object(remote, 'save', side_effect=interrupted):
            with self.assertRaises(OSError): remote.read_native_output(self.control, self.state)
        self.assertEqual(self.state['control_offset'], 0)
        original_body = self.record()
        remote.recover_inputs(self.control, {**self.state, 'generation': 'second'})
        self.assertEqual(self.record('sent')['delivery']['state'], 'confirmed')
        # Model the remaining copy when the process died just after receipt publication.
        remote.save(self.control/'inflight'/(MID+'.json'), original_body)
        remote.recover_inputs(self.control, self.state)
        self.assertFalse((self.control/'inflight'/(MID+'.json')).exists())
        self.assertTrue(remote.confirm_input(self.control, event, self.log.stat().st_size))

    def test_truncated_log_and_wrong_session_never_cause_replay(self):
        self.log.write_bytes(b'prior log\n')
        remote.claim_input(self.control, self.queued(), self.state)
        self.log.write_bytes(b'')
        remote.recover_inputs(self.control, {**self.state, 'generation': 'second'})
        self.assertEqual(self.record()['delivery']['state'], 'uncertain')
        message = {**self.message, 'id': OTHER}
        self.dispatch('message', message=message)
        with patch('builtins.print') as write:
            self.assertFalse(remote.submit_input(self.control, self.control/'inbox'/(OTHER+'.json'),
                                               {**self.state, 'session_id': 'other-native'}, write))
            write.assert_not_called()

    def test_retries_and_claims_are_serialized_and_legacy_receipts_stay_unverified(self):
        failures = []; barrier = threading.Barrier(2)
        def retry():
            try:
                barrier.wait(); self.dispatch('message', message=self.message)
            except BaseException as error: failures.append(error)
        threads = [threading.Thread(target=retry) for _ in range(2)]
        for thread in threads: thread.start()
        for thread in threads: thread.join()
        self.assertEqual(failures, [])
        self.assertEqual(len(list((self.control/'inbox').glob('*.json'))), 1)
        wires = []
        threads = [threading.Thread(target=lambda: wires.append(remote.claim_input(
            self.control, self.control/'inbox'/(MID+'.json'), self.state))) for _ in range(2)]
        for thread in threads: thread.start()
        for thread in threads: thread.join()
        self.assertEqual(sum(wire is not None for wire in wires), 1)
        (self.control/'sent').mkdir()
        remote.save(self.control/'sent'/(OTHER+'.json'), {'id': OTHER})
        self.assertEqual(self.dispatch('message', message={**self.message, 'id': OTHER})['delivery_state'], 'legacy_unverified')
        self.assertFalse((self.control/'inbox'/(OTHER+'.json')).exists())
        self.assertNotIn('text', self.dispatch('message_status', ids=[MID, OTHER])['messages'][MID])
        with self.assertRaises(ValueError): self.dispatch('message_status', ids=[MID] * 201)

    def test_old_live_worker_rejects_before_accepting_and_start_preserves_attempted_identity(self):
        old = {**self.state}; old.pop('input_delivery_version')
        remote.save(self.control/'session.json', old)
        with self.assertRaisesRegex(ValueError, '旧版输入协议'):
            self.dispatch('message', message=self.message)
        notification = {**self.message, 'origin': 'github_event', 'expected_session_id': SID}
        self.assertEqual(self.dispatch('message', message=notification), {'queued': False})
        self.assertFalse((self.control/'inbox'/(MID+'.json')).exists())
        remote.save(self.control/'session.json', self.state)
        remote.claim_input(self.control, self.queued(), self.state)
        with patch.object(remote, 'alive', return_value=False), patch.object(remote.subprocess, 'run'):
            self.dispatch('start', id='fixture', source='', session_id=None, new_session_id=SID)
        launch = json.loads((self.control/'launch.json').read_text(encoding='utf-8'))
        self.assertEqual(launch['session_id'], SID); self.assertIsNone(launch['new_session_id'])

    def test_github_event_keeps_original_live_session_and_native_queue_priority(self):
        message = {**self.message,'origin':'github_event','expected_session_id':OTHER}
        self.assertEqual(self.dispatch('message',message=message),{'queued':False})
        message['expected_session_id']=SID
        with patch.object(remote,'alive',return_value=False):
            self.assertEqual(self.dispatch('message',message=message),{'queued':False})
        self.assertEqual(self.dispatch('message',message=message)['delivery_state'],'queued')
        wire=remote.claim_input(self.control,self.control/'inbox'/(MID+'.json'),self.state)
        self.assertEqual(wire['priority'],'later'); self.assertNotIn('origin',wire)

    @unittest.skipIf(os.name == 'nt', 'synthetic stdio fixture uses alarm and Unix subprocess groups')
    def test_real_cli_without_echo_retains_body_and_restart_does_not_resend(self):
        self.queued()
        received = self.control/'received.jsonl'
        script = """import json, signal, sys
signal.alarm(2)
request=json.loads(sys.stdin.readline())
print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':request['request_id'],'response':{}}}),flush=True)
message=json.loads(sys.stdin.readline())
with open(sys.argv[1],'a') as out: out.write(json.dumps(message)+'\\n')
"""
        original = subprocess.Popen
        def launch(args, **kwargs): return original([sys.executable, '-u', '-c', script, str(received)], **kwargs)
        config = {'root':'fixture', 'session_id':SID, 'mcp_url':'http://127.0.0.1:1', 'system_prompt':''}
        with patch.object(remote.subprocess, 'Popen', side_effect=launch):
            remote._worker(config)
            self.assertEqual(self.record()['delivery']['state'], 'uncertain')
            self.assertEqual(self.record()['text'], self.message['text'])
            remote._worker(config)
        self.assertEqual(len(received.read_text(encoding='utf-8').splitlines()), 1)

    @unittest.skipIf(os.name == 'nt', 'synthetic subprocess launcher uses Unix groups')
    def test_cli_that_only_initializes_cannot_discard_unread_input(self):
        self.queued()
        script = """import json, sys, time
request=json.loads(sys.stdin.readline())
print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':request['request_id'],'response':{}}}),flush=True)
time.sleep(.8)
"""
        original = subprocess.Popen
        with patch.object(remote.subprocess, 'Popen', side_effect=lambda args, **kw: original([sys.executable,'-u','-c',script],**kw)):
            remote._worker({'root':'fixture','session_id':SID,'mcp_url':'http://127.0.0.1:1','system_prompt':''})
        self.assertEqual(self.record()['text'], self.message['text'])
        self.assertEqual(self.record()['delivery']['state'], 'uncertain')
        self.assertFalse((self.control/'sent'/(MID+'.json')).exists())


class ControllerReceiptTest(fixtures.ProjectCase):
    def setUp(self):
        super().setUp()
        self.route = self.project
        wb.update_state(self.route, session_id=SID)

    def test_original_message_and_attachments_survive_unknown_until_same_session_confirmation(self):
        attachment = attachments.upload(self.route, 'input.txt', base64.b64encode(b'original bytes').decode())
        with patch.object(wb, 'ensure_watch'):
            item = wb.send(self.route, 'original input', attachment_ids=[attachment['id']])
        outbox = wb.folder(self.route)/'outbox'/(item['id']+'.json')
        original = wb.read(outbox)
        wb.await_input(self.route, original, {'delivery_state':'submitted','session_id':SID})
        outbox.unlink()
        with self.assertRaisesRegex(ValueError, '已用于消息'): attachments.discard(self.route, attachment['id'])
        def status(state, session=SID):
            return {'messages':{item['id']:{'delivery_state':state,'session_id':session}}}
        with patch.object(wb, 'rpc', return_value=status('uncertain')): wb.refresh_input_receipts(self.route)
        receipt = wb.folder(self.route)/'awaiting-cli'/item['id']
        self.assertEqual(wb.read(receipt)['message'], original)
        self.assertEqual(activity.with_input_receipts(self.route, wb.messages(self.route))[-1]['delivery_state'], 'uncertain')
        with patch.object(wb, 'rpc', return_value=status('confirmed', OTHER)): wb.refresh_input_receipts(self.route)
        self.assertTrue(receipt.exists())
        self.assertTrue((attachments.path(self.route, attachment['id'])/'draft').exists())
        with patch.object(wb, 'rpc', return_value=status('confirmed')): wb.refresh_input_receipts(self.route)
        self.assertFalse(receipt.exists())
        self.assertFalse((attachments.path(self.route, attachment['id'])/'draft').exists())
        self.assertTrue(activity.with_input_receipts(self.route, wb.messages(self.route))[-1]['cli_confirmed'])

    def test_batch_cursor_reaches_all_receipts_and_old_empty_markers_show_unknown(self):
        base = wb.folder(self.route)/'awaiting-cli'; base.mkdir()
        for n in range(201): (base/f'00000000-0000-4000-8000-{n:012d}').touch()
        first = '00000000-0000-4000-8000-000000000000'
        row = {'id':first,'kind':'user','delivery':'queued'}
        self.assertEqual(activity.with_input_receipts(self.route,[row])[0]['delivery_state'],'legacy_unverified')
        sizes = []
        def query(route, operation, ids):
            self.assertEqual(operation,'message_status'); sizes.append(len(ids))
            return {'messages':{key:{'delivery_state':'legacy_unverified'} for key in ids}}
        with patch.object(wb, 'rpc', side_effect=query):
            cursor = wb.refresh_input_receipts(self.route)
            self.assertTrue(cursor)
            self.assertEqual(wb.refresh_input_receipts(self.route,cursor),'')
        self.assertEqual(sizes,[200,1])

    def test_unpublished_receipt_leaves_durable_outbox_for_retry(self):
        with patch.object(wb, 'ensure_watch'): item=wb.send(self.route,'retain if local receipt fails')
        stopped=threading.Event()
        def fail(*args): stopped.set(); raise OSError('receipt publication failed')
        with patch.object(wb.live,'STOPPING',stopped), patch.object(wb,'start_remote'), \
             patch.object(wb,'ensure_tunnel'), patch.object(wb,'rpc',return_value={'queued':True}), \
             patch.object(wb,'await_input',side_effect=fail):
            wb.watch(self.route)
        self.assertTrue((wb.folder(self.route)/'outbox'/(item['id']+'.json')).is_file())

    def test_stopped_cli_receipts_restart_only_the_observer(self):
        wb.await_input(self.route, {'id':MID,'text':'retained'}, {'delivery_state':'submitted','session_id':SID})
        wb.update_state(self.route, phase='stopped', cli_alive=False)
        with patch.object(wb,'WATCHERS',{}), patch.object(wb,'ensure_watch') as observe, patch.object(wb,'start_remote') as start, \
             patch.object(wb,'ensure_tunnel',return_value=False):
            wb.reconcile_connections()
        observe.assert_called_once_with(self.route); start.assert_not_called()

    def test_old_follow_channel_uses_new_single_request_source(self):
        channel=SimpleNamespace(status={'rpc_api_version':6},frames=queue.Queue(),roundtrip=unittest.mock.Mock())
        response={'messages':{}}
        with patch.object(wb,'NODE_STATE',None), patch('local_rpc.request',return_value=None), \
             patch.object(wb.live,'control_channel',return_value=channel), \
             patch.object(bridge,'command',return_value=SimpleNamespace(stdout=json.dumps(response).encode())) as command:
            self.assertEqual(wb.rpc(self.route,'message_status',ids=[]),response)
            channel.roundtrip.assert_not_called(); command.assert_called_once()
            sent=json.loads(command.call_args.kwargs['data'])
            files = zlib.decompress(base64.b64decode(sent['_bundle'])).decode()
            self.assertEqual(files, 'remote_session\n' + (wb.ROOT / 'remote_session.py').read_text(encoding='utf-8'))
            self.assertIn("rpc_api_version':7", files)
            channel.status['rpc_api_version']=7;channel.roundtrip.return_value=response
            self.assertEqual(wb.rpc(self.route,'message_status',ids=[]),response)
            channel.roundtrip.assert_called_once(); self.assertEqual(command.call_count,1)

    def test_native_stream_does_not_confirm_another_session(self):
        wb.await_input(self.route, {'id':MID,'text':'retained'}, {'delivery_state':'submitted','session_id':SID})
        path=wb.folder(self.route)/'stream.jsonl'
        receipt=wb.folder(self.route)/'awaiting-cli'/MID
        def echo(session):
            with path.open('a') as stream:
                stream.write(json.dumps({'type':'user','uuid':MID,'session_id':session,'message':{'role':'user','content':'retained'}})+'\n')
        echo(OTHER); wb.parse_stream(self.route); self.assertTrue(receipt.is_file())
        echo(SID); wb.parse_stream(self.route); self.assertFalse(receipt.exists())


if __name__ == '__main__': unittest.main()
