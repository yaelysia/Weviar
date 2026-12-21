"""SmolLM2-135M and Qwen2.5-0.5B CPU stage. NumPy is the only runtime dependency.

Set OPENBLAS_NUM_THREADS before importing NumPy. Supplying the path to a
locally built lite_avx.so or lite_avx.dll keeps matrices in BF16.
The pool includes all resident parameters and FP32 KV. Activations, the disk
mapping for input rows and BLAS scratch are separate.
"""
import math
from pathlib import Path
import sys

import numpy as np

from model_profile import D
from pair_gpu import (BATCH, LIMIT, MIB, OUTPUT, InputRows, activation_rows,
                      check_context, layout, profile_of)


def _expand(buf, target=None):
    # BF16 is exactly the upper 16 bits of these FP32 values.
    out = None if target is None else target.view(np.uint32)
    return np.left_shift(np.frombuffer(buf, np.uint16), 16, dtype=np.uint32, out=out).view(np.float32)


def _load(f, storage, shape, packed):
    # Read bounded blocks. Each shape and source extent was checked by layout.
    out = storage.view(np.uint16 if packed else np.float32).reshape(shape)
    if packed and out.shape[0] % 16:
        raise ValueError("AVX projection needs whole tiles")
    rows = max(16, MIB // (2*out[0].size*16) * 16)
    for start in range(0, len(out), rows):
        part = out[start:start+rows]
        data = f.read(2 * part.size)
        if len(data) != 2 * part.size:
            raise EOFError("short stage file")
        if packed:
            # The AVX2 unpack operations consume each sixteen rows as
            # four groups in the order 0, 2, 1, 3 for each input column.
            raw = np.frombuffer(data, np.uint16).reshape(-1, 2, 2, 4, shape[1])
            part.reshape(-1, shape[1], 2, 2, 4)[:] = raw.transpose(0, 4, 2, 1, 3)
        else:
            _expand(data, part.reshape(-1))
    return out


def _avx(kernel, threads):
    import ctypes as C
    library = C.CDLL(str(Path(kernel).resolve(strict=True)))
    if not library.supported():
        raise ValueError("kernel requires AVX2 and FMA")
    if type(threads) is not int or not 1 <= threads <= 32:
        raise ValueError("invalid kernel thread count")
    dense = library.dense
    dense.argtypes = [C.c_void_p]*3 + [C.c_int]*4
    dense.restype = None

    def linear(x, w):
        x = np.ascontiguousarray(x, dtype=np.float32)
        width, depth = w.shape
        if (w.dtype != np.uint16 or not w.flags.c_contiguous or width % 16
                or x.ndim != 2 or x.shape[1] != depth):
            raise ValueError("invalid packed projection")
        y = np.empty((len(x), width), np.float32)
        dense(y.ctypes.data, x.ctypes.data, w.ctypes.data, depth, width, len(x), threads)
        return y
    return linear


def _blas(x, w):
    return x @ w.T


def _rms(x, scale, eps):
    return x * (1 / np.sqrt(np.mean(x*x, axis=1, keepdims=True) + eps)) * scale


def _rotate(x, cos, sin):
    a, b = np.split(x, 2, axis=-1)
    a[:], b[:] = a*cos - b*sin, b*cos + a*sin


def _attention(q, k, v, cache, pos, cos, sin, mask):
    n, width = q.shape
    heads, group = k.shape[1] // D, width // k.shape[1]
    end = pos + n
    q = q.reshape(n, width//D, D)
    k = k.reshape(n, heads, D)
    _rotate(q, cos, sin)
    _rotate(k, cos, sin)
    # Consecutive queries share a KV head. Never expand the cache to the
    # query head count. Rejected speculative rows are overwritten.
    keys, values = cache
    keys[:, pos:end] = k.transpose(1, 0, 2)
    values[:, pos:end] = v.reshape(n, heads, D).transpose(1, 0, 2)
    q = q.reshape(n, heads, group, D).transpose(1, 0, 2, 3).reshape(heads, -1, D)
    scores = q @ keys[:, :end].transpose(0, 2, 1)
    scores *= 1 / math.sqrt(D)
    if mask is not None:
        scores.reshape(heads, n, group, end)[..., pos:] += mask
    scores -= scores.max(axis=-1, keepdims=True)
    np.exp(scores, out=scores)
    scores /= scores.sum(axis=-1, keepdims=True)
    out = scores @ values[:, :end]
    return out.reshape(heads, n, group, D).transpose(1, 0, 2, 3).reshape(n, width)


class Stage:
    batch = BATCH

    def __init__(self, path, role, *, cpu_mib=320, head_on_b=True, kernel=None, threads=2,
                 context=LIMIT, partition=None):
        if sys.byteorder != "little" or type(cpu_mib) is not int or cpu_mib < 1:
            raise ValueError("expected a little-endian CPU and a positive pool size")
        check_context(context)
        self.context = context
        self.partition = partition
        self.role, self.pos, self.rows = role, 0, None
        self.linear = _blas if kernel is None else _avx(kernel, threads)
        with (Path(path) / "stage.safetensors").open("rb") as f:
            self.profile = p = profile_of(f)
            self.width, self.vocab, self.eos = p.width, p.vocab, p.eos
            count, self.pair, offsets, size = layout(f, role, head_on_b=head_on_b, profile=p,
                                                     slots=partition.slots if partition else None)
            base = f.tell()
            skip = p.table_bytes if head_on_b and role == "a" else 0
            if partition is not None:
                if role != "a" or partition.pair != self.pair:
                    raise ValueError("inconsistent vocabulary shard")
                skip = partition.weight_bytes
            shapes = p.layer
            # AVX stores dense matrices in BF16. Norms and QKV biases stay FP32.
            vectors = count * sum(s[0] for s in shapes.values() if len(s) == 1)
            if role == "b" or partition is not None:
                vectors += p.width
            self.weight_bytes = (size - skip) * 2 if kernel is None else size - skip + 2*vectors
            self.resident_bytes = self.weight_bytes + count * 2 * context * p.kv * 4
            needed = self.resident_bytes + (partition.resident_bytes if partition else 0)
            if needed > cpu_mib * MIB:
                raise MemoryError(f"weights and KV need {needed} bytes")
            pool = np.empty(self.resident_bytes, np.uint8)
            if role == "a" and (skip or kernel is not None):
                self.rows = partition or InputRows(f, offsets, profile=p)
            cursor = 0

            def tensor(key, shape):
                nonlocal cursor
                packed = kernel is not None and len(shape) == 2
                stop = cursor + math.prod(shape) * (2 if packed else 4)
                f.seek(base + offsets[key])
                out = _load(f, pool[cursor:stop], shape, packed)
                cursor = stop
                return out

            self.layers = [{key: tensor(f"layers.{i}.{key}", shape)
                            for key, shape in shapes.items()} for i in range(count)]
            self.norm = tensor("norm", (p.width,)) if role == "b" or partition else None
            self.table = None
            if not partition and role == ("b" if head_on_b else "a"):
                self.table = tensor("embed_tokens", (p.vocab, p.width))
        self.cache = pool[cursor:].view(np.float32).reshape(count, 2, p.kv_heads, context, D)
        freq = 1 / (np.float32(p.theta) ** (np.arange(0, D, 2, np.float32) / D))
        angles = np.arange(context, dtype=np.float32)[:, None, None] * freq
        self.cos, self.sin = np.cos(angles), np.sin(angles)

    def reset(self):
        self.pos = 0

    def close(self):
        if self.rows is not None:
            self.rows.close()
            self.rows = None
        self.layers = self.cache = self.table = self.norm = None
        self.linear = self.cos = self.sin = None

    def _forward(self, pos, x):
        n = len(x)
        end = pos + n
        if not 0 <= pos <= self.pos or end > self.context:
            raise ValueError("missing or oversized KV prefix")
        cos, sin = self.cos[pos:end], self.sin[pos:end]
        mask = np.triu(np.full((n, n), -np.inf, np.float32), 1)[:, None, :] if n > 1 else None
        linear = self.linear
        for w, cache in zip(self.layers, self.cache, strict=True):
            y = _rms(x, w["input_layernorm"], self.profile.eps)
            q, k, v = (linear(y, w[f"self_attn.{key}_proj"]) for key in "qkv")
            if "self_attn.q_proj.bias" in w:
                q += w["self_attn.q_proj.bias"]
                k += w["self_attn.k_proj.bias"]
                v += w["self_attn.v_proj.bias"]
            a = _attention(q, k, v, cache, pos, cos, sin, mask)
            x += linear(a, w["self_attn.o_proj"])
            y = _rms(x, w["post_attention_layernorm"], self.profile.eps)
            gate = linear(y, w["mlp.gate_proj"])
            mid = gate / (1 + np.exp(-gate)) * linear(y, w["mlp.up_proj"])
            x += linear(mid, w["mlp.down_proj"])
        self.pos = end
        return x

    def _inputs(self, pos, ids):
        if self.role != "a" or not 0 < len(ids) <= BATCH:
            raise ValueError("expected a batch of input IDs at A")
        if self.rows is not None:
            x = _expand(self.rows.get(ids)).reshape(-1, self.width)
        else:
            if any(type(i) is not int or not 0 <= i < self.vocab for i in ids):
                raise ValueError("invalid token ID")
            x = self.table[list(ids)]
        return self._forward(pos, x)

    def prefix(self, pos, ids):
        hidden = self._inputs(pos, ids)
        if self.partition is not None:
            return self.partition.vote(_rms(hidden, self.norm, self.profile.eps).tobytes())
        return hidden.tobytes()

    def _suffix(self, pos, data, keep):
        if self.role != "b":
            raise ValueError("expected activations at B")
        n = activation_rows(data, keep, width=self.width)
        x = self._forward(pos, np.frombuffer(data, np.float32).reshape(n, self.width).copy())
        return _rms(x[-keep:], self.norm, self.profile.eps) if keep else x[:0]

    def suffix(self, pos, data, keep):
        return self._suffix(pos, data, keep).tobytes()

    def _project(self, x):
        if self.table is None:
            raise ValueError("projection lives on the other stage")
        return self.linear(x, self.table).argmax(axis=1).tolist() if len(x) else []

    def decide(self, pos, data, keep):
        return self._project(self._suffix(pos, data, keep))

    def choose(self, data):
        n, rem = divmod(len(data), self.profile.row)
        if rem or not 0 < n <= OUTPUT:
            raise ValueError("invalid projection input")
        return self._project(np.frombuffer(data, np.float32).reshape(n, self.width))
