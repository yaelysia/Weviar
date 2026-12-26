import json
import unittest
from unittest.mock import patch
import subprocess

import mutagen_backend as backend


class TransportProgressCheck(unittest.TestCase):
    def tearDown(self):backend.FLUSHES.clear();backend.COMPLETED.clear()

    def test_wrapper_resolves_native_and_absolute_clients_before_execution(self):
        import os, tempfile
        from pathlib import Path
        with tempfile.TemporaryDirectory() as root, patch.object(Path,'home',return_value=Path(root)), \
                patch.object(backend,'settings',return_value={'remote_agent':'agent'}):
            client = Path(root)/'ssh'
            client.write_text('#!/bin/sh\necho "$@"\n')
            client.chmod(0o700)
            for name in ('ssh',str(client)):
                with patch.dict(os.environ, PATH=root), patch.object(backend.bridge,'SSH',[name,'-C']):
                    wrapper = Path(backend.environment()['MUTAGEN_SSH_PATH'])/'ssh'
                    self.assertEqual(subprocess.check_output([wrapper,'-V']).strip(),b'-C -V')

    def test_large_transfer_is_polled_without_cancelling_or_restarting_flush(self):
        state={'name':'cache','status':'staging-beta','successfulCycles':1,
               'alpha':{'connected':True},'beta':{'connected':True,'stagingProgress':{'receivedSize':12,'expectedSize':100}}}
        commands=[]
        def run(*args,**kwargs):
            commands.append(args)
            return json.dumps([state]) if args[:2]==('sync','list') else ''
        clock=[0]
        def sleep(seconds):clock[0]+=seconds
        with patch.object(backend,'run',side_effect=run),patch.object(backend.time,'monotonic',side_effect=lambda:clock[0]),patch.object(backend.time,'sleep',side_effect=sleep):
            with self.assertRaises(backend.TransferPending) as caught:backend.flush('cache',revision='one')
        self.assertEqual(caught.exception.progress['receivedSize'],12)
        state.update(status='watching',successfulCycles=2)
        with patch.object(backend,'run',side_effect=run):
            backend.flush('cache',revision='one');backend.flush('cache',revision='one')
        self.assertEqual([c for c in commands if c[:2]==('sync','flush')],[('sync','flush','cache','--skip-wait')])
        self.assertNotIn('cache',backend.FLUSHES)

    def idle_state(self,cycles=0):
        return {'identifier':'native-session','name':'cache','status':'watching','successfulCycles':cycles,
                'alpha':{'connected':True},'beta':{'connected':True}}

    def test_failed_flush_request_does_not_leave_a_permanent_pending_latch(self):
        state=self.idle_state();requests=[]
        backend.COMPLETED['cache']={'revision':'old','identifier':'native-session','cycle':0}
        def run(*args,**kwargs):
            if args[:2]==('sync','list'):return json.dumps([state])
            requests.append(args)
            if len(requests)==1:raise subprocess.SubprocessError('temporarily unable to synchronize')
            state['successfulCycles']+=1;return ''
        with patch.object(backend,'run',side_effect=run):
            with self.assertRaises(subprocess.SubprocessError):backend.flush('cache','revision')
            self.assertNotIn('cache',backend.FLUSHES)
            self.assertNotIn('cache',backend.COMPLETED)
            backend.flush('cache','revision')
        self.assertEqual(len(requests),2)

    def test_idle_unacknowledged_request_is_reissued_automatically(self):
        state=self.idle_state();requests=[];clock=[0]
        def run(*args,**kwargs):
            if args[:2]==('sync','list'):return json.dumps([state])
            requests.append(args)
            if len(requests)>1:state['successfulCycles']+=1
            return ''
        with patch.object(backend,'run',side_effect=run),patch.object(backend.time,'monotonic',side_effect=lambda:clock[0]),patch.object(backend.time,'sleep',side_effect=lambda seconds:clock.__setitem__(0,clock[0]+seconds)):
            with self.assertRaises(backend.TransferPending) as pending:backend.flush('cache','revision')
            self.assertEqual(pending.exception.progress['status'],'watching')
            clock[0]+=backend.RETRY_IDLE_SECONDS
            backend.flush('cache','revision')
        self.assertEqual(len(requests),2)

    def test_reconnected_session_counter_reset_discards_obsolete_target(self):
        state=self.idle_state(0);commands=[]
        backend.FLUSHES['cache']={'cycle':8,'revision':'revision','identifier':'native-session','last_cycle':7,'requested_at':0}
        backend.COMPLETED['cache']={'cycle':6,'revision':'revision','identifier':'native-session'}
        def run(*args,**kwargs):
            if args[:2]==('sync','list'):return json.dumps([state])
            commands.append(args);state['successfulCycles']+=1;return ''
        with patch.object(backend,'run',side_effect=run):backend.flush('cache','revision')
        self.assertEqual(len(commands),1);self.assertEqual(backend.COMPLETED['cache']['cycle'],1)

    def test_transfer_error_invalidates_previous_completion_and_pending_request(self):
        state=self.idle_state(2);state['alpha']['connected']=False
        backend.FLUSHES['cache']={'cycle':3,'revision':'revision','identifier':'native-session','last_cycle':2,'requested_at':0}
        backend.COMPLETED['cache']={'cycle':2,'revision':'revision','identifier':'native-session'}
        with patch.object(backend,'run',return_value=json.dumps([state])):
            with self.assertRaises(subprocess.SubprocessError):backend.flush('cache','revision')
        self.assertNotIn('cache',backend.FLUSHES);self.assertNotIn('cache',backend.COMPLETED)

    def test_transition_failure_is_not_reported_as_success(self):
        state={'status':'watching','successfulCycles':2,'alpha':{'connected':True},
               'beta':{'connected':True,'transitionProblems':[{'error':'disk full'}]}}
        with patch.object(backend,'run',return_value=json.dumps([state])):
            with self.assertRaisesRegex(Exception,'disk full'):backend.flush('cache')
