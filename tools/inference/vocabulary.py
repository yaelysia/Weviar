"""Disjoint vocabulary projection and on-demand BF16 input rows.

The decoder needs only the prompt embeddings and one row per confirmed cold
token. Its local winner is a useful guess. Only the other shard can compare
that score with every missing logit. The two sets together contain exactly
the original input/output matrix.
"""
import ctypes as C
import json
from pathlib import Path

import numpy as np

from channel import exact
from lite import _avx, _expand, _load
from model_profile import from_config
from pair_gpu import BATCH, _header, layout
from vocab_split import budget
from vote_codec import VOTE, weight_norms


def load(path, role, backend, mib, threads, kernel, context):
    with (Path(path) / "stage.safetensors").open("rb") as f:
        meta = _header(f)["__metadata__"]
        if meta.get("projection") != "split":
            return None
        if role not in ("a", "b") or backend not in ("avx", "cuda") or (role == "b" and backend != "avx"):
            raise ValueError("partition requires an AVX table, optionally a CUDA decoder")
        p = from_config(json.loads(meta["config"]))
        bits = bytes.fromhex(meta["hot"])
        if len(bits)*8 != p.vocab:
            raise ValueError("invalid row ownership mask")
        hot = np.unpackbits(np.frombuffer(bits, np.uint8)).astype(bool)
        plan = budget(p, int(hot.sum()), context, backend)
        bound = plan[role + "_mib"]
        if mib is not None and mib < bound:
            raise MemoryError(f"shard {role} requires at least {bound} MiB")
        ids = np.flatnonzero(hot if role == "a" else ~hot).astype(np.int32)
        f.seek(0)
        _, pair, offsets, _ = layout(f, role, profile=p, slots=len(ids))
        f.seek(offsets["embed_tokens"], 1)
        part = Partition(p, pair, role, context, ids, f, kernel, threads)
        if role == "b":
            return part
        if backend == "avx":
            from lite import Stage
            return Stage(path, role, cpu_mib=bound, kernel=kernel, threads=threads,
                         context=context, partition=part)
        from pair_gpu import Stage
        return Stage(path, role, mib=bound, context=context, partition=part)


class Partition:
    """One BF16 AVX table. No mapped copy, full matrix or learned draft head."""
    def __init__(self, profile, pair, role, context, ids, source, kernel, threads):
        self.profile, self.pair, self.role, self.context = profile, pair, role, context
        self.partition = self
        self.ids, self.slots = ids, len(ids)
        self.index = np.full(profile.vocab, -1, np.int32)
        self.index[ids] = np.arange(len(ids))
        self.linear = _avx(kernel, threads)
        self.stride = profile.width*2
        self.weight_bytes = len(ids) * self.stride
        self.table = _load(source, np.empty(self.weight_bytes, np.uint8),
                           (len(ids), profile.width), True)
        self.resident_bytes = self.weight_bytes + self.index.nbytes + ids.nbytes
        if role == "a":
            # The existing pool reserves one BF16 row per context position.
            self.cold_rows = bytearray(self.stride*context)
            self.resident_bytes += len(self.cold_rows)
            library = C.CDLL(str(Path(kernel).resolve(strict=True)))
            self.project_cold = getattr(library, "vocabulary_rows", None)
            if self.project_cold is not None:
                self.project_cold.argtypes = [C.c_void_p]*3 + [C.c_int]*3
                self.project_cold.restype = C.c_int
        else:
            self.norms = weight_norms(self.table)
            self.resident_bytes += self.norms.nbytes
        self.reset()

    def reset(self):
        self.offered = set()
        self.cache = {}
        self.cold_ids = []

    def close(self):
        self.reset()
        self.cold_rows = self.project_cold = None
        self.table = self.linear = self.ids = self.index = self.partition = self.norms = None

    def _row(self, token):
        # Inverse of lite._load, one row from a 16-wide packed AVX tile.
        slot = int(self.index[token])
        if slot < 0:
            start = self.cache[token] * self.stride
            return memoryview(self.cold_rows)[start:start+self.stride]
        tile = self.table.reshape(-1, self.profile.width, 2, 2, 4)[slot//16]
        return tile[:, (slot//4)%2, slot//8%2, slot%4].tobytes()

    def get(self, ids):
        if not 1 <= len(ids) <= BATCH or any(not 0 <= i < self.profile.vocab for i in ids):
            raise ValueError("invalid embedding input")
        return b"".join(self._row(i) for i in ids)

    def _new(self, ids):
        # The receipt reader is single-threaded. Only the computation thread
        # adopts complete rows. A partial read cannot create a cached input.
        keys = []
        for i in ids:
            if i not in self.offered and (self.index[i] < 0) == (self.role == "a"):
                self.offered.add(i)
                keys.append(i)
        if len(self.offered) > self.context:
            raise ValueError("too many remote embeddings")
        return keys

    def supply(self, ids):
        return b"".join(self._row(i) for i in self._new(ids))

    def receive(self, reader, ids):
        keys = self._new(ids)
        data = bytes(exact(reader, len(keys)*self.stride)) if keys else b""
        return keys, data

    def adopt(self, keys, data):
        if self.role != "a" or len(data) != len(keys)*self.stride or len(keys) + len(self.cache) > self.context:
            raise ValueError("invalid cold embedding batch")
        start = len(self.cache)*self.stride
        self.cold_rows[start:start+len(data)] = data
        for key in keys:
            self.cache[key] = len(self.cold_ids)
            self.cold_ids.append(key)

    def _winners(self, hidden):
        logits = self.linear(hidden, self.table)
        index = logits.argmax(axis=1)
        scores = logits[np.arange(len(index)), index]
        if not np.isfinite(scores).all():
            raise ValueError("invalid projection")
        return self.ids[index], scores

    def vote(self, hidden):
        rows = np.frombuffer(hidden, "<f4").reshape(-1, self.profile.width)
        tokens, scores = self._winners(rows)
        stride = self.profile.row
        return b"".join(hidden[i*stride:(i+1)*stride] + VOTE.pack(token, score)
                        for i, (token, score) in enumerate(zip(tokens, scores, strict=True)))

    def decide(self, pos, data, keep):
        # B is stateless with respect to KV. Its table alone is insufficient
        # for generation. A sends one score plus the normalized hidden state.
        rows = np.frombuffer(data, "<f4").reshape(-1, self.profile.width+2)
        if len(rows) != keep or not keep:
            raise ValueError("expected a vote for each requested position")
        other = rows[:, -2].view("<u4")
        scores = rows[:, -1]
        if (np.any(other >= self.profile.vocab) or np.any(self.index[other] >= 0)
                or not np.isfinite(scores).all()):
            raise ValueError("invalid remote vocabulary vote")
        local, mine = self._winners(rows[:, :-2])
        win = (scores > mine) | ((scores == mine) & (other < local))
        return np.where(win, other, local).tolist()

    def guess(self, row):
        token, top = VOTE.unpack_from(row, self.profile.row)
        # A confirmed remote word may recur in a name, quotation or code.
        # Evaluate these request-local rows too, for drafting only. B still
        # verifies its entire set using the original packed projection.
        if self.cache:
            # Rank the BF16 rows directly. This reduction is for drafts only:
            # the verifier still computes final logits with the packed table.
            width = self.profile.width
            hidden = np.frombuffer(row, "<f4", width)
            n = len(self.cold_ids)
            if self.project_cold is not None and n >= 32:
                weights = np.frombuffer(self.cold_rows, "<u2", n * width)
                scores = np.empty(n, np.float32)
                if self.project_cold(scores.ctypes.data, hidden.ctypes.data, weights.ctypes.data, 1, width, n):
                    raise ValueError("unsupported native vocabulary shape")
                j = int(scores.argmax())
                return (self.cold_ids[j] if scores[j] > top else token), 1.
            # Small batches and older kernels use bounded expansion.
            rows = memoryview(self.cold_rows)
            block = min(32, len(self.cold_ids))
            scratch = np.empty(block * width, np.float32)
            for start in range(0, len(self.cold_ids), block):
                stop = min(start + block, len(self.cold_ids))
                packed = rows[start*self.stride:stop*self.stride]
                known = _expand(packed, scratch[:(stop-start)*width]).reshape(-1, width)
                scores = np.einsum("ij,j->i", known, hidden)
                j = int(scores.argmax())
                if scores[j] > top:
                    token, top = self.cold_ids[start+j], scores[j]
        return token, 1.  # The sender estimates coverage using confirmed votes.
