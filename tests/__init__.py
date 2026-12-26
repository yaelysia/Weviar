"""Regression tests for the Wevia services and interface."""
import time


def wait_for(read, ready=bool, *, seconds=12, interval=.05, what='condition'):
    """Poll an observation only. Surface read failures and retain the last result on timeout."""
    deadline = time.monotonic() + seconds
    last = None
    while time.monotonic() < deadline:
        last = read()
        if ready(last):
            return last
        time.sleep(interval)
    raise AssertionError(f'{what} not reached within {seconds}s, last={last!r}')
