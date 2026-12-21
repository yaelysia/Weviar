"""Optional deeper draft on A. An auxiliary prefix never confirms any output."""
import ctypes as C
import math
from pathlib import Path

import numpy as np

from lite import Stage, _avx, _blas, _expand, _load
from model_profile import D, SMOL
from pair_gpu import activation_rows
from proposal_lens import HEADER, FORMAT, top_two


class WideLens(Stage):
    """A tiny projection adapter, optionally after up to three extra CPU layers.

    The extra layers have their own KV and never affect either target stage.
    The vocabulary comes from A's own read-only input rows. AVX scans the
    mapping in place. The portable path expands only bounded tiles.
    """
    def __init__(self, path, *, cut, stage, kernel=None, threads=2):
        if stage.role != "a" or stage.rows is None:
            raise ValueError("expected A with mapped input embeddings")
        self.pos = 0
        self.context = stage.context
        self.profile = p = getattr(stage, "profile", SMOL)
        self.width, self.vocab = p.width, p.vocab
        self.linear = _blas if kernel is None else _avx(kernel, threads)
        with Path(path).open("rb") as stream:
            info = stream.read(HEADER.size)
            if len(info) != HEADER.size:
                raise ValueError("missing proposal header")
            tag, actual, extra, *self.coefficients = HEADER.unpack(info)
            if (tag != FORMAT[p] or cut != actual or not 1 <= cut <= cut+extra < p.layers
                    or extra > 3 or not np.isfinite(self.coefficients).all()):
                raise ValueError("invalid layer range for the proposal head")
            elements = (p.width+1) * p.width
            expected = HEADER.size + 2*elements + extra*p.layer_bytes
            if stream.seek(0, 2) != expected:
                raise ValueError("wrong proposal data size")
            stream.seek(HEADER.size)
            self.transform = np.fromfile(stream, "<f2", elements).reshape(p.width+1, p.width).astype("f")
            if not np.isfinite(self.transform).all():
                raise ValueError("invalid proposal transform")

            def weight(shape):
                packed = kernel is not None and len(shape) == 2
                buf = np.empty(math.prod(shape) * (2 if packed else 4), np.uint8)
                return _load(stream, buf, shape, packed)
            self.layers = [{key: weight(shape) for key, shape in p.layer.items()} for _ in range(extra)]

        self.cache = np.empty((extra, 2, p.kv_heads, self.context, D), np.float32)
        angles = np.arange(self.context, dtype=np.float32)[:, None, None] / (
            float(p.theta) ** (np.arange(0, D, 2, np.float32) / D))
        self.cos, self.sin = np.cos(angles), np.sin(angles)
        self.last = self.source = self.vocabulary = None
        self.rows = stage.rows
        if kernel is not None:
            lib = C.CDLL(str(Path(kernel).resolve(strict=True)))
            self.vocabulary = lib.vocabulary if p == SMOL else lib.vocabulary_dims
            self.vocabulary.argtypes = [C.c_void_p]*3 + [C.c_int]*(1 if p == SMOL else 3)
            self.vocabulary.restype = None if p == SMOL else C.c_int
            self.threads = threads
        self.resident_bytes = (sum(x.nbytes for x in (self.cache, self.transform, self.cos, self.sin))
                               + sum(t.nbytes for layer in self.layers for t in layer.values()))

    def observe(self, pos, data):
        if self.layers:
            n = activation_rows(data, 0, width=self.width)
            rows = np.frombuffer(data, "<f4").reshape(n, self.width)
            # _forward overwrites from pos, including after a rejected branch.
            self.last = self._forward(pos, rows.copy())[-1].copy()
            self.source = bytes(data[-self.profile.row:])

    def guess(self, row):
        return self.candidates(row)[:2]

    def candidates(self, row):
        if len(row) != self.profile.row or (self.layers and row != self.source):
            raise ValueError("proposal context does not match the last input")
        x = self.last if self.layers else np.frombuffer(row, "<f4")
        x = x / np.sqrt(np.mean(x*x) + self.profile.eps)
        x = np.einsum("i,ij->j", x, self.transform[:-1]) + self.transform[-1]
        logits = np.empty(self.vocab, np.float32)
        if self.vocabulary is not None:
            x = np.ascontiguousarray(x, dtype=np.float32)
            dims = () if self.profile == SMOL else (self.width, self.vocab)
            data = np.frombuffer(self.rows.table, "<u2", self.vocab*self.width, self.rows.start)
            try:
                if self.vocabulary(logits.ctypes.data, x.ctypes.data, data.ctypes.data, self.threads, *dims):
                    raise ValueError("unsupported native vocabulary shape")
            finally:
                # An exception traceback must not keep A's mmap exported.
                del data
        else:
            # Copy a bounded tile so a failed expansion cannot hold a view
            # of A's mapping. The full FP32 table is never resident.
            end = self.rows.start + self.profile.table_bytes
            for offset in range(0, self.vocab, 512):
                start = self.rows.start + offset*self.width*2
                block = self.rows.table[start:min(end, start+512*self.width*2)]
                tile = _expand(block).reshape(-1, self.width)
                logits[offset:offset+len(tile)] = np.einsum("ij,j->i", tile, x)
        return top_two(logits, self.coefficients)

    def close(self):
        # A owns the mapping, and closes it when its target stage shuts down.
        self.rows = self.vocabulary = self.transform = self.layers = self.cache = None
        self.cos = self.sin = self.last = self.source = self.linear = None
