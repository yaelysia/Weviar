import hashlib
import hmac
import json
import os
import sqlite3
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from http.client import HTTPConnection
from pathlib import Path
from unittest.mock import patch
from uuid import uuid4

import github_events as github


class GithubEventCheck(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.state = Path(temporary.name)
        self.config = {'repository_id': 321, 'secret': 'fixture-signing-key',
                       'events': ['pull_request', 'issues', 'issue_comment', 'push']}
        (self.state / github.CONFIG).write_text(json.dumps({'owner/project': self.config}), encoding='utf-8')
        self.store = github.Store(self.state)

    def watch(self, **extra):
        return self.store.submit('route', 'session', {'repo': 'owner/project', 'event': 'pull_request', **extra})['taskId']

    def post(self, event='pull_request', data=None, delivery=None):
        self.store.accept('owner/project', self.config, delivery or str(uuid4()), event,
                          {'action': 'synchronize', 'pull_request': {'number': 42}} if data is None else data)

    def status(self, task):
        return self.store.status('route', 'session', task)

    def result(self, task):
        return json.loads(self.status(task)['result']['content'][0]['text'])

    def test_owner_access_and_idempotent_submission_reuse_original_records(self):
        key='a'*32
        task=self.watch(request_id=key,mode='continuous',purpose='fixture')
        self.assertEqual(task,github.PREFIX+key)
        self.assertEqual(self.watch(request_id=key,mode='continuous',purpose='fixture'),task)
        with self.assertRaises(ValueError):
            self.watch(request_id=key,mode='once',purpose='fixture')
        with self.assertRaises(ValueError):
            self.store.submit('other','session',{'repo':'owner/project','event':'pull_request',
                'request_id':key,'mode':'continuous','purpose':'fixture'})
        self.assertEqual(self.store.owner_list()['total'],1)
        first,second=str(uuid4()),str(uuid4())
        self.post(delivery=first)
        self.post(delivery=second)
        self.post(delivery=first)
        record=self.store.owner_status(task)
        self.assertEqual((record['phase'],record['matched'],record['session_id']),('waiting_event',2,'session'))
        restarted=github.Store(self.state)
        page=restarted.owner_events(task,limit=1)
        self.assertEqual(page['events'][0]['delivery_id'],first)
        self.assertTrue(page['more'])
        last=restarted.owner_events(task,offset=page['next_offset'],limit=1)
        self.assertEqual(last['events'][0]['delivery_id'],second)
        self.assertFalse(last['more'])
        self.assertEqual(restarted.owner_cancel(task)['phase'],'cancelled')
        self.assertIsNone(restarted.claim('route','session'))
        self.assertNotIn(self.config['secret'],json.dumps(restarted.public_configuration()))
        self.assertEqual(restarted.public_configuration()['repositories'][0]['repo'],'owner/project')

    def test_only_first_matching_delivery_finishes_once_and_cannot_replay(self):
        delivery = str(uuid4())
        self.post(delivery=delivery)
        task = self.watch(pr_number=42, actions=['synchronize'])
        self.post(delivery=delivery)
        self.post(data={'action': 'opened', 'pull_request': {'number': 42}})
        self.post(data={'action': 'synchronize', 'pull_request': {'number': 43}})
        self.assertEqual(self.status(task)['status'], 'working')
        expected = str(uuid4())
        self.post(delivery=expected)
        self.post()
        self.assertEqual(self.result(task)['delivery_id'], expected)
        self.assertEqual(self.result(task)['outcome'], 'matched')
        self.assertEqual(self.result(task)['matched'], 1)
        with self.assertRaises(ValueError):
            self.store.status('route', 'another-session', task)
        with self.assertRaises(ValueError):
            self.store.cancel('another-route', 'session', task)

    def test_continuous_restarts_preserve_order_and_deadline_cuts_off_new_events(self):
        with patch.object(github.time, 'time', return_value=1000):
            task = self.watch(mode='continuous', timeout_seconds=10, purpose='提醒我审查')
            first, second = str(uuid4()), str(uuid4())
            self.post(delivery=first)
            self.post(delivery=second)
            self.post(delivery=first)
        with patch.object(github.time, 'time', return_value=1010):
            self.post()
            self.assertEqual(self.result(task)['outcome'], 'window_ended')
            self.assertEqual(self.result(task)['matched'], 2)
        one = self.store.claim('route', 'session')
        self.assertEqual((one['delivery_id'], one['purpose']), (first, '提醒我审查'))
        restarted = github.Store(self.state)
        self.assertEqual(restarted.claim('route', 'session'), one)
        restarted.sent(one['seq'])
        two = restarted.claim('route', 'session')
        self.assertEqual(two['delivery_id'], second)
        restarted.sent(two['seq'])
        self.assertIsNone(restarted.claim('route', 'session'))

    def test_cancel_drops_queued_events_and_timeout_is_a_separate_outcome(self):
        with patch.object(github.time, 'time', return_value=1000):
            one = self.watch(timeout_seconds=5, pr_number=17)
            stream = self.watch(mode='continuous', timeout_seconds=5)
            self.post()
            self.store.cancel('route', 'session', stream)
            self.post()
        with patch.object(github.time, 'time', return_value=1005):
            self.assertEqual(self.result(one)['outcome'], 'timed_out')
            self.assertEqual(self.status(stream)['status'], 'cancelled')
            self.assertIsNone(self.store.claim('route', 'session'))

    def test_cancel_prevents_resending_claimed_events_including_after_expiry(self):
        for expired in (False, True):
            with self.subTest(expired=expired), patch.object(github.time, 'time', return_value=1000):
                task = self.watch(mode='continuous', timeout_seconds=10)
                self.post()
                claim = self.store.claim('route', 'session')
                with patch.object(github.time, 'time', return_value=1010 if expired else 1005):
                    self.assertTrue(self.store.owner_status(task)['can_cancel'])
                    self.store.owner_cancel(task)
                    restarted = github.Store(self.state)
                    self.assertIsNone(restarted.claim('route', 'session'))
                    restarted.release(claim['seq'])
                    self.assertEqual(restarted.owner_events(task)['events'][0]['delivery_state'], 'cancelled')
                    # A mailbox acknowledgement racing with cancellation records the actual delivery.
                    restarted.sent(claim['seq'])
                    self.assertEqual(restarted.owner_status(task)['delivered'], 1)

    def test_pr_comment_distinguishes_plain_issues_and_invalid_filters(self):
        task = self.watch(event='issue_comment', actions=['created'], pr_number=42)
        self.post('issue_comment', {'action': 'created', 'issue': {'number': 42}})
        self.assertEqual(self.status(task)['status'], 'working')
        self.post('issue_comment', {'action': 'created', 'issue': {'number': 42, 'pull_request': {'url': 'api'}}})
        self.assertEqual(self.result(task)['pr']['number'], 42)
        for extra in ({'event': 'push', 'pr_number': 42}, {'repo': 'other/project'}, {'event': 'check_run'}, {'actions': []}):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                self.watch(**extra)

    def test_issue_watches_match_lifecycle_actions_and_number_in_both_modes(self):
        actions = ['opened', 'closed', 'reopened']
        once = self.watch(event='issues', issue_number=17, actions=['reopened'])
        stream = self.watch(event='issues', issue_number=17, actions=actions, mode='continuous')
        self.assertEqual({watch['issue_number'] for watch in self.store.list('route', 'session')}, {17})
        self.post('issues', {'action': 'reopened', 'issue': {'number': 18}})
        self.post('issues', {'action': 'edited', 'issue': {'number': 17}})
        self.assertEqual(self.status(once)['status'], 'working')
        self.assertIsNone(self.store.claim('route', 'session'))
        for action in actions:
            self.post('issues', {'action': action, 'issue': {'number': 17}})
            delivery = self.store.claim('route', 'session')
            self.assertEqual((delivery['watch_id'], delivery['action']), (stream, action))
            self.assertEqual(delivery['issue'], {'number': 17, 'url': 'https://github.com/owner/project/issues/17'})
            self.store.sent(delivery['seq'])
        self.assertEqual(self.result(once)['action'], 'reopened')
        self.assertEqual(self.result(once)['issue']['number'], 17)
        self.assertIsNone(self.store.claim('route', 'session'))

    def test_issue_comment_filter_excludes_pr_comments(self):
        task = self.watch(event='issue_comment', issue_number=17)
        self.post('issue_comment', {'action': 'created', 'issue': {'number': 17, 'pull_request': {}}})
        self.assertEqual(self.status(task)['status'], 'working')
        self.post('issue_comment', {'action': 'created', 'issue': {'number': 17}})
        self.assertEqual(self.result(task)['issue']['number'], 17)
        for extra in ({'event': 'pull_request', 'issue_number': 17}, {'event': 'issues', 'issue_number': True},
                      {'event': 'issue_comment', 'issue_number': 17, 'pr_number': 17}):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                self.watch(**extra)

    def test_existing_pr_watch_survives_issue_filter_schema_upgrade(self):
        with closing(sqlite3.connect(self.store.path)) as db, db:
            original = github.SCHEMA.replace(', issue_number INTEGER', '').replace(', expires_at REAL', '')
            original = '\n'.join(line for line in original.splitlines() if 'github_delivery_expiry' not in line)
            db.executescript(original.replace(', native_cursor TEXT','').replace('user_version=4', 'user_version=1'))
            db.execute("INSERT INTO github_deliveries VALUES ('unmatched-before-upgrade')")
            db.execute('''INSERT INTO github_watches VALUES
                        ('github_old','route','session','owner/project',321,'pull_request','[]',42,
                         'once','',1000,2000,'working',NULL)''')
        with patch.object(github.time, 'time', return_value=1500):
            new = self.watch(event='issues', issue_number=17)
            self.post()
            self.assertEqual(self.result('github_old')['pr']['number'], 42)
            self.post('issues', {'action': 'opened', 'issue': {'number': 17}})
            self.assertEqual(self.result(new)['issue']['number'], 17)

    def test_v3_pending_watch_keeps_its_identity_and_cannot_replay_a_native_claim(self):
        with closing(sqlite3.connect(self.store.path)) as db:
            db.executescript(github.SCHEMA.replace(', native_cursor TEXT','').replace('user_version=4','user_version=3'))
            db.execute("""INSERT INTO github_watches VALUES
                ('github_old','route','session','owner/project',321,'issues','[]',NULL,NULL,
                 'continuous','',1000,2000,'working',NULL)""")
            db.execute("INSERT INTO github_deliveries VALUES ('keep',NULL)")
            db.execute("""INSERT INTO github_matches VALUES (7,'github_old','keep','{}','queued')""")
            db.commit()
        head,=self.store.native_heads()
        self.assertEqual((head['session'],head['watch_id'],head['delivery_id']),('session','github_old','keep'))
        cursor={'source':'fixture','after':120}
        self.assertTrue(self.store.begin_native(7,cursor))
        restarted=github.Store(self.state)
        self.assertFalse(restarted.begin_native(7,cursor))
        saved=json.loads(restarted.native_heads()[0]['native_cursor'])
        self.assertEqual({k:saved[k] for k in cursor},cursor)
        self.assertIn('started',saved)
        self.assertIsNone(restarted.claim('route','session'))

    def test_unmatched_ids_expire_while_watch_history_survives(self):
        with patch.object(github.time, 'time', return_value=1000):
            self.post(delivery='unmatched')
            task = self.watch()
            self.post(delivery='unmatched')
            self.assertEqual(self.status(task)['status'], 'working')
            self.post(delivery='matched')
        with patch.object(github.time, 'time', return_value=1000 + github.DELIVERY_RETENTION):
            self.post(delivery='next')
            self.assertEqual(self.result(task)['delivery_id'], 'matched')
        with self.store.connection() as db:
            self.assertEqual(dict(db.execute('SELECT id,expires_at FROM github_deliveries')),
                             {'matched': None, 'next': 1000 + 2 * github.DELIVERY_RETENTION})

    def test_concurrent_deliveries_finish_one_task_once(self):
        task = self.watch()
        with ThreadPoolExecutor(max_workers=2) as pool:
            list(pool.map(lambda identifier: self.post(delivery=identifier), (str(uuid4()), str(uuid4()))))
        self.assertEqual(self.result(task)['matched'], 1)

    def test_http_ingress_validates_signature_and_repository_before_delivery(self):
        # The receiver only listens on a numeric loopback address. Startup
        # must succeed even when hostname resolution is unavailable.
        with patch('socket.getfqdn', side_effect=AssertionError('unexpected reverse DNS')):
            server = github.receiver(self.state, 0)
        self.addCleanup(server.server_close)
        self.assertEqual(server.server_name, '127.0.0.1')
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.shutdown)
        task = self.watch()

        def deliver(event, repo_id=321, key=self.config['secret'], **fields):
            body = json.dumps({'repository': {'full_name': 'Owner/Project', 'id': repo_id},
                               **(fields or {'action': 'synchronize', 'pull_request': {'number': 42}})}).encode()
            digest = hmac.new(key.encode(), body, hashlib.sha256).hexdigest()
            client = HTTPConnection('127.0.0.1', server.server_port, timeout=3)
            try:
                client.request('POST', '/github/webhooks/owner/project', body, {'Content-Type': 'application/json',
                    'X-GitHub-Event': event, 'X-GitHub-Delivery': str(uuid4()), 'X-Hub-Signature-256': 'sha256=' + digest})
                response = client.getresponse()
                response.read()
                return response.status
            finally:
                client.close()

        self.assertEqual(deliver('pull_request', key='wrong-key'), 401)
        self.assertEqual(deliver('pull_request', repo_id=444), 403)
        self.assertEqual(deliver('ping'), 204)
        self.assertEqual(self.status(task)['status'], 'working')
        self.assertEqual(deliver('pull_request'), 204)
        self.assertEqual(self.result(task)['pr']['number'], 42)
        issue_task = self.watch(event='issues', issue_number=17)
        self.assertEqual(deliver('issues', action='closed', issue={'number': 17}), 204)
        self.assertEqual(self.result(issue_task)['issue']['number'], 17)

    @unittest.skipIf(os.name == 'nt', 'Workbench runtime uses POSIX process APIs')
    def test_mcp_continuous_delivery_preserves_session_and_quota_state(self):
        import dashboard
        import remote_session
        import workbench as wb

        route = self.state / 'projects' / 'route'
        route.mkdir(parents=True)
        with patch.object(wb, 'STATE', self.state), patch.object(dashboard, 'GITHUB_RECEIVER', object()):
            wb.update_state('route', phase='idle', cli_alive=True, session_id='session', native={'github_event_watch': True})
            def rpc(method, **params):
                meta = {'io.modelcontextprotocol/protocolVersion': dashboard.PROTOCOL,
                        'io.modelcontextprotocol/clientCapabilities': {'extensions': {dashboard.TASKS: {}}}}
                return dashboard.rpc_response('route', {'id': 1, 'method': method, 'params': {'_meta': meta, **params}})['result']

            self.assertIn(github.TOOL, rpc('tools/list')['tools'])
            task = rpc('tools/call', name=github.TOOL['name'], arguments={
                'repo': 'owner/project', 'event': 'issues', 'actions': ['closed'], 'issue_number': 17,
                'mode': 'continuous'})
            self.assertEqual(task['resultType'], 'task')
            issue_event = {'action': 'closed', 'issue': {'number': 17}}
            self.post('issues', issue_event)
            wb.update_state('route', phase='quota_wait', quota_wait={'id': 'keep'})
            with patch.object(wb, 'rpc', return_value={'queued': True}) as send:
                wb.offer_github_event('route')
                send.assert_not_called()
                self.assertEqual(wb.state('route')['quota_wait'], {'id': 'keep'})
                wb.update_state('route', phase='stopped', cli_alive=False, quota_wait=None)
                wb.offer_github_event('route')
                send.assert_not_called()
                wb.update_state('route', phase='idle', cli_alive=True)
                wb.offer_github_event('route')
                send.assert_not_called()
                wb.update_state('route', native={'github_event_watch': True, 'input_delivery_version': 2})
                wb.offer_github_event('route')
                wb.offer_github_event('route')
                send.assert_called_once()
                message = send.call_args.kwargs['message']
                self.assertEqual(json.loads(message['text'].split('\n', 1)[1])['issue']['number'], 17)
                wire = remote_session.user_input(message, wb.state('route'))
                self.assertEqual(wire['priority'], 'later')
                self.assertNotIn('origin', wire)
                self.assertEqual(wb.messages('route')[0]['origin'], 'github_event')
            self.post('issues', issue_event)
            self.assertEqual(rpc('tasks/cancel', taskId=task['taskId']), {'resultType': 'complete'})
            self.assertEqual(rpc('tasks/get', taskId=task['taskId'])['status'], 'cancelled')
            self.assertIsNone(self.store.claim('route', 'session'))
            tools, active = {}, set()
            remote_session.workspace_background_event({'type': 'assistant', 'message': {'content': [
                {'type': 'tool_use', 'id': 'tool', 'name': 'mcp__workbench__wait_for_github_event'}]}}, tools, active)
            remote_session.workspace_background_event({'type': 'system', 'subtype': 'task_started',
                'task_id': task['taskId'], 'tool_use_id': 'tool'}, tools, active)
            self.assertFalse(active)

    @unittest.skipIf(os.name == 'nt', 'Workbench runtime uses POSIX process APIs')
    def test_remote_mailbox_rechecks_the_original_session_and_deduplicates_retry(self):
        import remote_session

        checkout = self.state / 'checkout'
        lane = self.state / 'lane'
        lane.mkdir()
        (lane / 'session.json').write_text('{"session_id":"original-session","input_delivery_version":2}', encoding='utf-8')
        message = {'id': str(uuid4()), 'text': 'GitHub 通知', 'message_mode': 'queue',
                   'origin': 'github_event', 'expected_session_id': 'other-session'}
        with patch.object(remote_session, 'session_paths', return_value=(self.state, checkout, lane)), \
             patch.object(remote_session, 'alive', return_value=True) as alive:
            self.assertEqual(remote_session.dispatch({'op': 'message', 'message': message}), {'queued': False})
            message['expected_session_id'] = 'original-session'
            alive.return_value = False
            self.assertEqual(remote_session.dispatch({'op': 'message', 'message': message}), {'queued': False})
            alive.return_value = True
            receipt = {'queued': True, 'delivery_state': 'queued', 'session_id': 'original-session'}
            self.assertEqual(remote_session.dispatch({'op': 'message', 'message': message}), receipt)
            self.assertEqual(remote_session.dispatch({'op': 'message', 'message': message}), receipt)
        self.assertEqual(len(list((lane / 'inbox').glob('*.json'))), 1)


if __name__ == '__main__':
    unittest.main()
