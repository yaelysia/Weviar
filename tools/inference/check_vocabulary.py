"""Check disjoint greedy projection, ambiguous refinements and missing input rows."""
import argparse
from contextlib import closing
from io import BytesIO
from pathlib import Path
from unittest.mock import patch

import numpy as np

from flow import FRAME, RECEIPT, Verifier, pack_ids, read_ids, write_json
from model_profile import QWEN
from vocabulary import Partition, load
from vocab_split import budget
import vote_codec


def check_rows(a, b):
    # Compare packed access for every AVX lane and the cold-shard error
    # budget. A cold input repeated in the prompt should cross only once.
    for part in (a, b):
        original = np.stack([np.frombuffer(part.get([int(i)]), "<u2")
                             for i in part.ids[:16]])
        weights = np.left_shift(original, 16, dtype=np.uint32).view("<f4")
        if part is b:
            exact = np.linalg.norm(weights.astype(np.float64), axis=1)
            if np.any(part.norms[:16] < exact) or not np.allclose(part.norms[:16], exact):
                raise AssertionError("weight bounds assigned to the wrong AVX lane")
        hot, cold = int(a.ids[0]), int(b.ids[0])
        x = np.eye(1, part.profile.width, dtype=np.float32)
        if not np.array_equal(part.linear(x, part.table)[0, :16], weights[:, 0]):
            raise AssertionError("wrong packed input embedding")
    request = [hot, cold, cold]
    rows = b.supply(request)
    assert len(rows) == b.stride and not b.supply(request)
    a.adopt(*a.receive(BytesIO(rows), request))
    assert a.get([cold]) == b.get([cold])
    a.reset()
    b.reset()


def check_cold_guesses(a):
    # Cross the expansion block boundary and then restart with different IDs.
    p = a.profile
    vector = np.eye(1, p.width, dtype="<f4").tobytes()
    def offered(top):
        return vector + vote_codec.VOTE.pack(0, top)
    def adopt(start, values):
        weights = np.zeros((len(values), p.width), "<f4")
        weights[:, 0] = values
        a.adopt(list(range(start, start+len(values))), (weights.view("<u4") >> 16).astype("<u2").tobytes())
    adopt(20, [2] + [1]*31)
    assert a.guess(offered(1))[0] == 20 and a.guess(offered(2))[0] == 0
    adopt(52, [2])
    assert a.guess(offered(1))[0] == 20
    adopt(53, [3])
    assert a.guess(offered(1))[0] == 53
    a.reset()
    assert a.guess(offered(1))[0] == 0
    adopt(99, [2])
    assert a.guess(offered(1))[0] == 99
    a.reset()


def check_bound(a, b):
    random = np.random.default_rng(42)
    p = b.profile
    for codec in ("half", "q8"):
        certified = 0
        for _ in range(48):
            row = random.normal(0, 1, size=p.width).astype("<f4")
            row[0] *= 65
            raw = a.vote(row.tobytes())
            encoded = vote_codec.encode(raw, p, codec)
            assert len(encoded) == vote_codec.size(p, codec)
            restored = vote_codec._restore(encoded, p, codec)
            error, = vote_codec.ERROR.unpack_from(encoded, len(encoded)-12)
            assert np.linalg.norm(row.astype(np.float64)-restored) <= error
            decision = vote_codec.decide(b, encoded, codec)
            if decision is not None:
                assert decision == b.decide(0, raw, 1)[0]
                certified += 1
        assert certified
    # The same ID cannot be both the remote winner and a cold-shard row.
    invalid = bytes(p.row) + vote_codec.VOTE.pack(int(b.ids[0]), 1.)
    try:
        b.decide(0, invalid, 1)
    except ValueError:
        pass
    else:
        raise AssertionError("accepted an overlapping vote")


def check_single_cold(a, b):
    # If the only prompt ID also wins, sending its embedding twice would
    # leave a stale payload before the next request.
    token = int(b.ids[0])
    row = b.get([token])
    vector = np.left_shift(np.frombuffer(row, "<u2"), 16, dtype=np.uint32)
    raw = a.vote(vector.tobytes())
    wire, replies, emitted = BytesIO(), BytesIO(), []
    wire.write(FRAME.pack(b"PREF", 0, 0, 0, 1, len(raw)) + raw)
    wire.write(FRAME.pack(b"DONE", 1, 0, 1, 0, 0))
    write_json(wire, {})
    wire.seek(0)
    plan = dict(prompt=[token], count=1, skip=0, depth=1, compact=False)
    Verifier(b).run(plan, wire, replies, emitted.extend)
    replies.seek(0)
    assert emitted == [token] and replies.read(b.stride) == row
    assert RECEIPT.unpack(replies.read(RECEIPT.size))[:4] == (b"ACK1", 0, 0, 1)
    assert read_ids(replies, 1, b.profile) == emitted and not replies.read()


def check_refinement(a, b):
    # Every projection is tied. The exact comparison must pick the smallest
    # global ID, even when the next preview is queued before the first repair.
    p = b.profile
    raw = a.vote(bytes(p.row))
    approx = vote_codec.encode(raw, p, "q8")
    assert vote_codec.decide(b, approx, "q8") is None
    malformed = bytearray(approx)
    offset = 2*(p.width//vote_codec.BLOCK)
    malformed[offset:offset+vote_codec.BLOCK] = bytes(vote_codec.BLOCK)
    try:
        vote_codec.decide(b, malformed, "q8")
    except ValueError:
        pass
    else:
        raise AssertionError("accepted a preview missing its outliers")
    for case in ("exact", "lost", "wrong"):
        wire, output, published = BytesIO(), BytesIO(), []
        wire.write(FRAME.pack(b"PREF", 0, 0, 0, 1, len(raw)) + raw)
        for i in (1, 2):
            wire.write(FRAME.pack(b"ROWS", i, 0, i, 1, len(approx)) + pack_ids([0], p) + approx)
        for i in (1, 2):
            wire.write(FRAME.pack(b"WIDE", i+int(case == "wrong"), 0, i, 1, len(raw)))
            if case == "lost":
                wire.write(raw[:16])
                break
            wire.write(raw)
        if case != "lost":
            wire.write(FRAME.pack(b"DONE", 3, 0, 3, 0, 0))
            write_json(wire, {})
            wire.write(b"next")
        wire.seek(0)
        plan = dict(prompt=[0], count=3, skip=0, depth=4, compact=True, merge=4, vote_codec="q8")
        try:
            Verifier(b).run(plan, wire, output, published.extend)
        except (EOFError, ValueError):
            if case == "exact" or published != [0]:
                raise
        else:
            assert case == "exact" and published == [0, 0, 0] and wire.read() == b"next"
            assert output.getvalue().count(b"MORE") == 2


def check_ready_votes(a, b):
    # Synthetic hot row 0 wins against every cold row. A zero vector ties
    # and requires a WIDE repair before committing the same global ID.
    p = b.profile
    vector = np.left_shift(np.frombuffer(a.get([0]), "<u2"), 16, dtype=np.uint32)
    raw, tie = a.vote(vector.tobytes()), a.vote(bytes(p.row))
    q, half = (vote_codec.encode(raw, p, kind) for kind in ("q8", "half"))
    unclear = vote_codec.encode(tie, p, "q8")
    for wrong in (False, True):
        wire, replies, emitted = BytesIO(), BytesIO(), []
        wire.write(FRAME.pack(b"PREF", 0, 0, 0, 1, len(raw)) + raw)
        if wrong:
            # A speculative miss invalidates even the cached ambiguous votes.
            # They must receive empty receipts without requesting repairs.
            rows = [q, unclear, unclear, q, q]
            repairs, count = (), 4
        else:
            rows = [q, unclear, q, half, vote_codec.encode(tie, p, "half"), raw, raw, raw]
            repairs, count = (2, 5), 9
        for seq, payload in enumerate(rows, 1):
            branch = int(wrong and seq >= 4)
            wire.write(FRAME.pack(b"ROWS", seq, branch, seq-2*branch, 1, len(payload)))
            wire.write(pack_ids([int(wrong and seq == 2)], p) + payload)
        for seq in repairs:
            wire.write(FRAME.pack(b"WIDE", seq, 0, seq, 1, len(tie)) + tie)
        wire.write(FRAME.pack(b"DONE", len(rows)+1, int(wrong), count, 0, 0))
        write_json(wire, {})
        wire.write(b"next")
        wire.seek(0)
        plan = dict(prompt=[0], count=count, skip=0, depth=8, compact=True, merge=4, vote_codec="auto")
        with patch.object(b, "linear", wraps=b.linear) as project:
            stats = Verifier(b).run(plan, wire, replies, emitted.extend)
        assert [len(call.args[0]) for call in project.call_args_list] == (
            [1, 3, 2] if wrong else [1, 3, 1, 2, 1, 3])
        assert stats["peak_merge"] == 3 and emitted == [0]*count and wire.read() == b"next"
        replies.seek(0)
        for seq in range(len(rows)+1):
            if seq in repairs:
                assert RECEIPT.unpack(replies.read(RECEIPT.size)) == (b"MORE", seq, seq, 0, 0)
            tag, number, _, n, _ = RECEIPT.unpack(replies.read(RECEIPT.size))
            assert (tag, number) == (b"ACK1", seq)
            assert read_ids(replies, n, p) == ([] if wrong and seq in (2, 3) else [0])
        assert not replies.read()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kernel", required=True, type=Path)
    parser.add_argument("--pair", type=Path, help="also check a provisioned AVX pair")
    args = parser.parse_args()
    rnd = np.random.default_rng(17)
    def shard(role):
        table = rnd.normal(size=(16, QWEN.width)).astype("<f4").view("<u4") >> 16
        ids = np.arange(16, dtype=np.int32)+(16 if role == "b" else 0)
        return Partition(QWEN, bytes(16), role, 64, ids, BytesIO(table.astype("<u2").tobytes()),
                         args.kernel, 1)
    with closing(shard("a")) as a, closing(shard("b")) as b:
        check_rows(a, b)
        check_cold_guesses(a)
        with patch.object(a, "project_cold", None):
            check_cold_guesses(a)
        check_bound(a, b)
        check_single_cold(a, b)
        check_refinement(a, b)
        check_ready_votes(a, b)
    print("Packed rows, interval decisions, mixed batches and ordered refinements passed")
    if args.pair:
        def stage(role):
            return closing(load(args.pair / role, role, "avx", None, 2, args.kernel, 1024))
        with stage("a") as core, stage("b") as b:
            a = core.partition
            plan = budget(core.profile, a.slots, backend="avx")
            assert core.pair == b.pair and np.all((a.index >= 0) != (b.index >= 0))
            assert core.resident_bytes + a.resident_bytes == plan["a_pool_bytes"]
            assert b.resident_bytes == plan["b_pool_bytes"]
            assert core.weight_bytes - 2*(sum(s[0] for s in core.profile.layer.values() if len(s) == 1)
                * core.profile.layers + core.profile.width) + a.weight_bytes + b.weight_bytes == core.profile.full_bytes
            check_rows(a, b)
            print("Paired, disjoint, complete vocabulary and matching AVX pools", plan)


if __name__ == "__main__":
    main()
