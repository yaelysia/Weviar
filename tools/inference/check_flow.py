"""Exercise the real two-process flow with deterministic, dependency-free stages."""
from contextlib import closing
from io import BytesIO
import struct
import sys
from threading import Event
from time import perf_counter, sleep
from unittest.mock import patch

from flow import EOS, FRAME, RECEIPT, Verifier, pack_ids, write_json
from pair_gpu import ROW
from row_codec import encode
from stream import Session, launch, serve


class Stage:
    """Each row depends on the entire prefix. The successor of 12 is EOS."""
    pair = b"synthetic-stage!"

    def __init__(self, role):
        self.role = role
        self.reset()

    def reset(self):
        self.tokens = []

    def _append(self, pos, token):
        if pos > len(self.tokens):
            raise AssertionError("missing cached prefix")
        self.tokens[pos:] = [token]
        return sum(self.tokens)

    def prefix(self, pos, ids):
        return b"".join(struct.pack("<II", t, self._append(pos+i, t)).ljust(ROW, b"\0")
                        for i, t in enumerate(ids))

    def decide(self, pos, data, keep):
        if not isinstance(data, bytes):
            raise AssertionError("CUDA input needs an immutable byte buffer")
        for i in range(len(data)//ROW):
            token, total = struct.unpack_from("<II", data, i*ROW)
            if self._append(pos+i, token) != total:
                raise AssertionError("rollback left a stale prefix")
        return [EOS if t == 12 else t+1 for t in self.tokens[-keep:]] if keep else []


def check_tail():
    # Force a cross-frame miss, independent of which thread gets the first ACK.
    # A repeated stale row must not keep the session alive without progress.
    for duplicate in (False, True):
        a, wire, emitted = Stage("a"), BytesIO(), []
        rows = [(0, 0, 4), (0, 1, 5), (0, 2, 99)]
        if duplicate:
            rows.append(rows[-1])
        rows.append((1, 2, 6))
        for seq, (epoch, pos, token) in enumerate(rows):
            wire.write(FRAME.pack(b"ROWS" if seq else b"PREF", seq, epoch, pos, 1, ROW))
            if seq:
                wire.write(pack_ids([token]))
            wire.write(a.prefix(pos, [token]))
        wire.write(FRAME.pack(b"DONE", len(rows), 1, 3, 0, 0))
        write_json(wire, {})
        wire.seek(0)
        plan = dict(prompt=[4], count=3, skip=0, depth=2, compact=False)
        try:
            Verifier(Stage("b")).run(plan, wire, BytesIO(), emitted.extend)
        except ValueError:
            if not duplicate or emitted != [5, 6]:
                raise
        else:
            if duplicate or emitted != [5, 6, 7]:
                raise AssertionError("stale branch accepted")


def check_merge():
    # Two ready ROWS can be verified together. A miss on the next frame
    # still earns one empty receipt; a half-arrived frame must never delay
    # its predecessor. Neither case may consume the next request.
    class Pipe(BytesIO):
        def read_nowait(self, n):
            if self.partial and len(self.emitted) == 1:
                return self.read(max(0, min(n, self.split-self.tell())))
            return self.read(n)

    for partial in (False, True):
        a, receipts, emitted = Stage("a"), BytesIO(), []
        wire = Pipe()
        wire.partial, wire.emitted = partial, emitted
        rows = [(0, 0, [4]), (0, 1, [5, 6]), (0, 3, [99]), (1, 3, [7])]
        for seq, (branch, start, ids) in enumerate(rows):
            body = encode(a.prefix(start, ids))
            tag = b"ROWS" if seq else b"PREF"
            wire.write(FRAME.pack(tag, seq, branch, start, len(ids), len(body)))
            wire.write((pack_ids(ids) if seq else b"") + body)
            if seq == 2:
                wire.split = wire.tell()-1
        wire.write(FRAME.pack(b"DONE", len(rows), 1, 4, 0, 0))
        write_json(wire, {})
        wire.write(b"next")
        wire.seek(0)
        plan = dict(prompt=[4], count=4, skip=0, depth=4, merge=4, compact=True)
        stats = Verifier(Stage("b")).run(plan, wire, receipts, emitted.extend)
        assert stats["peak_merge"] == (0 if partial else 3)
        assert emitted == [5, 6, 7, 8] and wire.read() == b"next"
        receipts.seek(0)
        for seq, (pos, ids) in enumerate([(0, [5]), (1, [6, 7]), (3, []), (3, [8])]):
            header = RECEIPT.unpack(receipts.read(RECEIPT.size))
            assert header[:4] == (b"ACK1", seq, pos, len(ids))
            assert receipts.read(2*len(ids)) == pack_ids(ids)
        assert not receipts.read()


def check_forks():
    """Keep the primary's child in flight while the verifier selects the backup."""
    class Draft(Stage):
        sent = Event()

        def observe(self, pos, data):
            self.decide(pos, data, 0)
            if pos >= (2 if second == 5 else 1):
                self.sent.set()

        def candidates(self, row):
            if len(self.tokens) == 1:
                return first, .5, second, .1
            if self.tokens == [4, 9] and second == 5:
                # Even this correct token ID carries the wrong parent's KV.
                return 6, .95, 7, 1.
            return EOS, .9, 10, 1.

    def start():
        return launch([sys.executable, "-B", "-u", __file__, "b"])

    draft = Draft("a")
    with closing(Session(Stage("a"), start, lens=draft)) as session:
        session.connect()

        def delayed(n):
            nonlocal remaining
            if not draft.sent.wait(5):
                raise AssertionError("no speculative branch was sent")
            if remaining == 0:
                return b""  # Lose the connection halfway through an ACK.
            data = read(min(n, remaining))
            remaining -= len(data)
            return data

        expected = list(range(5, 13)) + [EOS]
        # Primary, neither, second, then tear the chosen row's ACK or its stale child.
        for first, second, drop in [(5, 9, 0), (9, 10, 0), (9, 5, 0), (9, 5, 1), (9, 5, 2)]:
            draft.sent.clear()
            # A cold path only gets a single probe. A fork needs evidence
            # that the second row fits within the feedback cycle.
            session.worker.delay = .08
            session.worker.rate = 1024 * 1024
            remaining = drop*(RECEIPT.size+2) + 5 if drop else 4096
            emitted = []
            read = session.proc.stdout.read1
            with patch.object(session.proc.stdout, "read1", delayed):
                result = session.generate([4], 10, mode="fork", compact=first != 5, merge=4,
                                          on_tokens=emitted.extend)
            stats = result["stats"]
            if result["ids"] != expected or emitted != expected:
                raise AssertionError("incorrect fork commits")
            if drop:
                if result["recoveries"] != 1 or stats["replayed"] != drop:
                    raise AssertionError("replay included unconfirmed rows or lost the corrected row")
            elif (stats["forks"] != 1 or stats["second_hits"] != int(second == 5)
                  or stats["rollbacks"] != int(second == 10) or bool(stats["saved_bytes"]) != (first != 5)
                  or (second == 5 and not stats["discarded_frames"])):
                raise AssertionError("wrong candidate selection or frame encoding")
            committed = [4] + expected[:-1]
            if session.worker.stage.tokens != committed or draft.tokens != committed:
                raise AssertionError("winner missing from local KV")
            boundary = Stage("a").prefix(0, committed)
            if session.worker.cached != committed or session.worker.boundary[:len(boundary)] != boundary:
                raise AssertionError("wrong branch retained for replay")


def check_invalid_fork():
    a = Stage("a")
    prefill = encode(a.prefix(0, [4]))
    start = FRAME.pack(b"PREF", 0, 0, 0, 1, len(prefill)) + prefill
    rows = encode(a.prefix(1, [5]) + a.prefix(1, [6]))
    for pos, ids, payload in [(1, [5, 5], rows), (2, [5, 6], rows), (1, [5, 6], rows[:-1])]:
        wire = BytesIO(start + FRAME.pack(b"FORK", 1, 0, pos, 2, len(payload)) + pack_ids(ids) + payload)
        plan = dict(prompt=[4], count=4, skip=0, depth=3, compact=True, mode="fork")
        emitted = []
        try:
            Verifier(Stage("b")).run(plan, wire, BytesIO(), emitted.extend)
        except ValueError as exc:
            if emitted != [5]:
                raise AssertionError("malformed fork reached the consumer") from exc
        else:
            raise AssertionError("accepted duplicate, shifted or incomplete fork")


class MissingReply(Stage):
    """Return the first token only after another frame is already in flight."""
    def decide(self, pos, data, keep):
        if pos:
            sys.stdin.buffer.read()  # No further ACK until cancellation closes this worker.
        else:
            sys.stdin.buffer.peek(1)
        return super().decide(pos, data, keep)


def check_cancel_pending():
    rejected = []

    def reject(_):
        rejected.append(perf_counter())
        raise BrokenPipeError("local consumer closed")

    def start():
        return launch([sys.executable, "-B", "-u", __file__, "missing"])

    with closing(Session(Stage("a"), start, timeout=3)) as session:
        try:
            session.generate([4], 3, mode="oracle", future=[5, 6], chunk=1, on_tokens=reject)
        except BrokenPipeError as error:
            if (str(error) != "local consumer closed" or len(rejected) != 1
                    or perf_counter() - rejected[0] >= 1.5):
                raise AssertionError("cancellation waited for a speculative ACK or retried") from error
        else:
            raise AssertionError("lost the local cancellation")


def check_pair_delivery():
    import json
    from types import SimpleNamespace
    from unittest.mock import Mock
    import paired
    from channel import serve_frames

    def event(tag, value):
        body = json.dumps(value).encode()
        return tag + struct.pack("!I", len(body)) + body

    def process(data):
        return SimpleNamespace(stdin=BytesIO(), stdout=BytesIO(data), wait=lambda timeout: 0)

    def serve_control(stage, reader, writer, control):
        serve_frames(stage, reader, writer, control=control)

    stage = SimpleNamespace(pair=bytes(16), width=1, context=1024)
    ask = event(b"ASK1", {})
    first = ask + event(b"TOK1", [7])
    end = event(b"END1", {}) + ask
    with patch.object(paired, "serve", serve_control):
        for callback, error in [("publish", BrokenPipeError("local output")), ("finished", EOFError("local finish"))]:
            request = dict(prompt=[6], count=1)
            publish = Mock(side_effect=error if callback == "publish" else None)
            finished = Mock(side_effect=error if callback == "finished" else None)
            with patch.object(paired.subprocess, "Popen", return_value=process(first + end)) as start:
                try:
                    paired.Conversation([], stage).run(iter([request]), publish, finished)
                except Exception as caught:
                    assert caught is error
                else:
                    raise AssertionError("callback failure was reported as successful delivery")
            start.assert_called_once()
            publish.assert_called_once_with([7])
            if callback == "publish":
                finished.assert_not_called()
                assert request == dict(prompt=[6], count=1)
            else:
                finished.assert_called_once()

        finished = Mock()
        received = []
        replies = [process(first), process(ask + event(b"TOK1", [8]) + end)]
        with patch.object(paired.subprocess, "Popen", side_effect=replies) as start:
            paired.Conversation([], stage).run(iter([dict(prompt=[6], count=2)]), received.extend, finished)
        assert start.call_count == 2 and received == [7, 8]
        finished.assert_called_once()
        assert finished.call_args.args[1] is True


def check_comparable_prefix():
    import json
    from contextlib import contextmanager, redirect_stdout
    from io import StringIO
    from types import SimpleNamespace
    import study
    from model_profile import SMOL

    @contextmanager
    def open_session(*_):
        start = lambda: launch([sys.executable, "-B", "-u", __file__, "b"])
        with closing(Session(Stage("a"), start)) as session:
            session.connect()
            yield session

    row = dict(name="prefix", prompt=[19, 20, 21, 4], count=9, expected=[*range(5, 13), EOS], model=SMOL.model_type)
    args = SimpleNamespace(fixture=SimpleNamespace(read_text=lambda _: json.dumps(row)), role="a",
                           reuse_prefix=True, cases=["prefix"], rounds=2, modes=["serial", "auto", "oracle"],
                           depth=8, chunk=2, raw=False, merge=4, vote_codec="full", rtt_ms=0, kib_s=0, fault=None)
    output = StringIO()
    with patch.object(study, "open_session", open_session), redirect_stdout(output):
        study.run(args)
    results = [json.loads(line) for line in output.getvalue().splitlines()]
    for mode in args.modes:
        assert [row["stats"]["reused"] for row in results if row.get("mode") == mode] == [0, 3]


def check(role):
    peer = "b" if role == "a" else "a"
    starts = 0

    def start():
        nonlocal starts
        starts += 1
        return launch([sys.executable, "-B", "-u", __file__, peer])

    with closing(Session(Stage(role), start)) as session:
        prompt = [19, 20, 21, 4]
        expected = list(range(5, 13)) + [EOS]
        # Wrong first row of the second frame, then wrong within the repair.
        # Extra predictions after EOS must never reach the consumer.
        bad = [5, 6, 99, 98, 9, 10, 11, 12, 13, 14, 15, 16]
        emitted = []
        result = session.generate(prompt, len(bad), mode="oracle", future=bad, chunk=2,
                                  depth=8, prefill=2, merge=4, on_tokens=emitted.extend)
        if emitted != expected or result["ids"] != expected or not result["stats"]["rollbacks"]:
            raise AssertionError("wrong continuation or output after EOS")

        # Reuse includes an input corrected after the first bad frame.
        result = session.generate(prompt + [5, 6, 7, 10], 5, reuse=True)
        if result["ids"] != [11, 12, EOS] or result["stats"]["reused"] != len(prompt)+3:
            raise AssertionError("incorrect committed prefix reuse")

        def interrupt(ids):
            emitted.extend(ids)
            if len(emitted) == 1:
                session.proc.kill()

        # The new worker gets no hints after the one known input is used.
        emitted.clear()
        result = session.generate(prompt, 12, mode="oracle", future=[5], merge=4, on_tokens=interrupt)
        if result["recoveries"] != 1 or emitted != expected or result["ids"] != expected:
            raise AssertionError("lost or repeated output after worker replacement")

        # A healthy exchange can take longer than the idle deadline in total.
        session.timeout = 1
        result = session.generate(prompt, 12, mode="serial", on_tokens=lambda _: sleep(.16))
        if result["ids"] != expected or result["recoveries"]:
            raise AssertionError("healthy stream expired")

        def reject(_):
            raise BrokenPipeError("consumer rejected final output")

        # A local delivery failure must neither succeed nor restart the worker.
        before = starts
        try:
            session.generate([12], 1, on_tokens=reject)
        except Exception as error:
            if "consumer rejected" not in str(error) or starts != before:
                raise
        else:
            raise AssertionError("consumer failure acknowledged as success")
    print(f"local {role}: rollback, EOS, reuse, recovery, idle deadline and consumer failure passed")


if __name__ == "__main__":
    if len(sys.argv) == 2:
        try:
            stage = MissingReply("b") if sys.argv[1] == "missing" else Stage(sys.argv[1])
            serve(stage, sys.stdin.buffer, sys.stdout.buffer)
        except (OSError, EOFError):
            pass  # The caller may reject a result before the final handshake.
    else:
        check_tail()
        check_merge()
        check_cancel_pending()
        check_pair_delivery()
        check_comparable_prefix()
        check_forks()
        check_invalid_fork()
        print("ready-row merging, fork selection, stale descendants and boundary replay passed")
        for role in ("a", "b"):
            check(role)
