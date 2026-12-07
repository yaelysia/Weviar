"""Shared sampling for the node panel, with per-connection change delivery."""
from copy import deepcopy
import json
import threading
import time

import wevia_native_panel


HEARTBEAT = b': heartbeat\n\n'


class SourceFrame:
    """Development checkouts can run without the packaged native library."""
    def __init__(self, value):
        self.value = deepcopy(value)

    @classmethod
    def capture(cls, value, previous):
        return previous if previous is not None and previous.value == value else cls(value)

    def event(self, previous):
        delta = self.value if previous is None else {
            k: v for k, v in self.value.items() if v != previous.value.get(k)}
        if not delta:
            return HEARTBEAT
        kind = 'snapshot' if previous is None else 'patch'
        return (f'event: {kind}\ndata: ' + json.dumps(delta, ensure_ascii=False) + '\n\n').encode()


class PanelEvents:
    def __init__(self, node):
        self.node = node
        self.changed = threading.Condition()
        self.clients = 0
        self.closed = False
        self.thread = None
        self.next_sample = 0
        self.current = None
        self.revision = 0

    def subscribe(self):
        with self.changed:
            if self.closed or self.clients >= 6:
                return False
            self.clients += 1
            if self.thread is None:
                self.thread = threading.Thread(target=self.sample, daemon=True, name='wevia-panel-events')
                self.thread.start()
            self.next_sample = 0
            self.changed.notify_all()
            return True

    def unsubscribe(self):
        with self.changed:
            self.clients -= 1
            self.changed.notify_all()

    def wake(self):
        with self.changed:
            self.next_sample = 0
            self.changed.notify_all()

    def close(self):
        with self.changed:
            self.closed = True
            self.changed.notify_all()

    def sample(self):
        from wevia_manage import system
        from wevia_resources import sampler
        capture = None
        while True:
            with self.changed:
                if not self.clients or self.closed:
                    # The sampler alone owns the baseline. Retire it and the
                    # last publication only after any in-flight capture ends.
                    self.current = value = capture = None
                self.changed.wait_for(lambda: self.clients or self.closed)
                if self.closed:
                    return
                delay = self.next_sample - time.monotonic()
                if delay > 0:
                    self.changed.wait(delay)
                    continue
                # A mutation completed while sampling can request the next tick immediately.
                self.next_sample = float('inf')
            try:
                value = self.node.panel()
                value['local_resources'] = sampler.snapshot()
                value['storage_status'] = self.node.storage.status()
                value['management_jobs'] = {kind: system.job_status(self.node.state, kind)
                                            for kind in sorted(system.JOB_KINDS)}
                active = (value['busy'] or any(peer['checking'] for peer in value['peers'])
                          or value['update'].get('phase') in ('checking', 'downloading', 'switching')
                          or any(job['phase'] == 'running' for job in value['storage_status']['jobs'])
                          or any(job.get('phase') in system.ACTIVE for job in value['management_jobs'].values()))
                capture = capture or wevia_native_panel.capture_function() or SourceFrame.capture
                value = capture(value, self.current)
            except (OSError, TypeError, ValueError, RuntimeError):
                value, active = None, True
            with self.changed:
                if value is not self.current:
                    self.current = value
                    self.revision += 1
                    self.changed.notify_all()
                if self.next_sample == float('inf'):
                    self.next_sample = time.monotonic() + (1 if active else 5)

    def stream(self, output):
        revision, previous = -1, None
        while True:
            with self.changed:
                self.changed.wait_for(lambda: self.revision != revision or self.closed, timeout=12)
                if self.closed:
                    return
                revision, value = self.revision, self.current
            data = HEARTBEAT if value is None or value is previous else value.event(previous)
            if value is not None:
                previous = value
            output.write(data)
            output.flush()
