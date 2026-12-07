"""Shared sampling for the node panel, with per-connection change delivery."""
from copy import deepcopy
import json
import threading
import time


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
        while True:
            with self.changed:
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
                value = deepcopy(value)
            except (OSError, ValueError, RuntimeError):
                value, active = None, True
            with self.changed:
                if value != self.current:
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
            if value is None:
                data = b': heartbeat\n\n'
            else:
                delta = value if previous is None else {key: item for key, item in value.items()
                                                        if item != previous.get(key)}
                event = 'snapshot' if previous is None else 'patch'
                data = (f'event: {event}\ndata: ' + json.dumps(delta, ensure_ascii=False) + '\n\n').encode() if delta else b': heartbeat\n\n'
                previous = value
            output.write(data)
            output.flush()
