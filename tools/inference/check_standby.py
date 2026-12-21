"""Linux-only test of two authenticated-pipe lifetimes, without SSH or a network."""
from contextlib import closing
import sys
import threading

from check_flow import Stage
from link_lab import Link
from standby import join
from stream import Session, launch, serve


def relay(role):
    """Losing this transport closes its pipes, not the model process."""
    proc = launch([sys.executable, "-B", "-u", __file__, "stage", role])

    def send():
        with proc.stdin:
            while part := sys.stdin.buffer.read1(32768):
                proc.stdin.write(part)
                proc.stdin.flush()
    threading.Thread(target=send, daemon=True).start()
    while part := proc.stdout.read1(32768):
        sys.stdout.buffer.write(part)
        sys.stdout.buffer.flush()
    proc.wait()


def check_silence():
    def pipe(*args):
        return Link(launch([sys.executable, "-B", "-u", __file__, *args]))

    for stalled_spare in (False, True):
        with closing(Session(Stage("a"), lambda: pipe("pipe", "b"), timeout=6,
                             reserve=lambda: pipe("join"))) as s:
            emitted = []
            def pause(ids, emitted=emitted, stalled_spare=stalled_spare):
                emitted.extend(ids)
                if len(emitted) == 1:
                    # Either the spare can take over, or its P reply gets
                    # stuck and the original stream finishes on its own.
                    s.proc.blackout(1050 if stalled_spare else 5000, "down")
                    if stalled_spare:
                        s.spare.blackout(5000, "down")
            result = s.generate([4], 2, mode="serial", on_tokens=pause)
            if (emitted != [5, 6] or result["probes"] != 1 or result["switched"] == stalled_spare
                    or result["recoveries"] != int(not stalled_spare)
                    or result["total_ms"] - result["last_ms"] > 1000 or s.spare is not None):
                raise AssertionError("wrong takeover or slow probe delayed completion")
            if s.generate([7], 2, mode="serial")["ids"] != [8, 9]:
                raise AssertionError("bad probe poisoned the next request")


def check(role):
    peer_role = "a" if role == "b" else "b"
    def primary():
        return launch([sys.executable, "-B", "-u", __file__, "pipe", peer_role])

    def backup():
        return launch([sys.executable, "-B", "-u", __file__, "join"])

    with closing(Session(Stage(role), primary, timeout=6, reserve=backup)) as s:
        tokens = []
        def publish(ids):
            tokens.extend(ids)
            if len(tokens) == 4:
                s.proc.kill()
        result = s.generate([20, 11, 4], 10, mode="serial", on_tokens=publish)
        shared = result["retained_rows"]
        stats = result["stats"]
        if (result["recoveries"] != 1 or not shared
                or stats["rebuilt"] != max(0, stats["reused"]-shared) or stats["replayed"]
                or tokens != list(range(5, 13))+[2]):
            raise AssertionError("warm worker or committed progress lost")
        # Continue the same live request stream without another rendezvous.
        if s.generate([20, 11, 8], 3, reuse=True)["ids"] != [9, 10, 11]:
            raise AssertionError("replacement did not stay usable")
    with closing(Session(Stage(role), primary, timeout=6, reserve=backup)) as s:
        s.connect()
        live = (s.proc, s.spare)
    if any(p.poll() is None for p in live):
        raise AssertionError("unused standby leaked a child")
    def unavailable():
        raise OSError("synthetic reserve failure")
    with closing(Session(Stage(role), primary, timeout=6, reserve=unavailable)) as s:
        if s.generate([7], 2, mode="serial")["ids"] != [8, 9]:
            raise AssertionError("a failed standby interrupted healthy work")
    print(role, "standby and second request passed")


if __name__ == "__main__":
    if len(sys.argv) == 1:
        check_silence()
        for side in ("a", "b"):
            check(side)
    elif sys.argv[1] == "join":
        join()
    elif sys.argv[1] == "pipe":
        relay(sys.argv[2])
    else:
        serve(Stage(sys.argv[2]), sys.stdin.buffer, sys.stdout.buffer, standby=True)
