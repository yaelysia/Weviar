"""Two fixed-shape decoder kernels. Only the CUDA driver and Python stdlib are needed."""
from contextlib import ExitStack
import ctypes as C
import json
import math
import mmap
from pathlib import Path
import struct
import sys

from model_profile import QWEN, SMOL, from_config

# The original single-model tools still use the SmolLM2-135M constants.
H, M, VOCAB, KV = SMOL.width, SMOL.intermediate, SMOL.vocab, SMOL.kv
LIMIT, BATCH, OUTPUT = 1024, 64, 17
ROW = SMOL.row
MIB = 1 << 20
LAYER = SMOL.layer
TABLE_BYTES, LAYER_BYTES, FULL_BYTES = SMOL.table_bytes, SMOL.layer_bytes, SMOL.full_bytes
U = C.c_uint64


def check_config(cfg, profile=SMOL):
    if from_config(cfg) != profile:
        raise ValueError("unexpected model profile")


def _header(file):
    length = file.read(8)
    if len(length) != 8:
        raise ValueError("truncated shard header")
    header, = struct.unpack("<Q", length)
    if not 0 < header < MIB:
        raise ValueError("invalid header size")
    return json.loads(file.read(header))


def profile_of(file):
    """Peek at the validated fixed configuration. The caller can still parse the shard."""
    pos = file.tell()
    try:
        return from_config(json.loads(_header(file)["__metadata__"]["config"]))
    finally:
        file.seek(pos)


def layout(file, role, *, head_on_b=False, profile=SMOL, slots=None):
    """Only the exact packed BF16 layout emitted by shards.split is supported."""
    data = _header(file)
    meta = data.pop("__metadata__")
    check_config(json.loads(meta["config"]), profile)
    cut = int(meta["cut"])
    split = slots is not None
    owner = "split" if split else ("b" if head_on_b else "a")
    valid_cut = cut == profile.layers if split else 0 < cut < profile.layers
    if (role not in ("a", "b") or meta["role"] != role or not valid_cut
            or meta.get("projection", "a") != owner):
        raise ValueError("unexpected stage role, cut or projection owner")
    count = cut if role == "a" else profile.layers-cut
    layer = profile.layer
    shapes = {f"layers.{i}.{key}" + ("" if key.endswith(".bias") else ".weight"): v
              for i in range(count) for key, v in layer.items()}
    if role == "a" or head_on_b or split:
        shapes["embed_tokens.weight"] = [slots if split else profile.vocab, profile.width]
    if role == ("a" if split else "b"):
        shapes["norm.weight"] = [profile.width]
    offsets = {}
    cursor = 0
    for key, info in sorted(data.items(), key=lambda x: x[1]["data_offsets"][0]):
        shape = shapes.pop(key, None)
        if shape is None:
            raise ValueError(f"unexpected tensor: {key}")
        end = cursor + 2 * math.prod(shape)
        if (info["shape"] != shape or info["dtype"] != "BF16"
                or info["data_offsets"] != [cursor, end]):
            raise ValueError(f"unexpected tensor layout: {key}")
        offsets[key.removesuffix(".weight")] = cursor
        cursor = end
    pair = bytes.fromhex(meta["pair"])
    if shapes or len(pair) != 16 or cursor + file.tell() != Path(file.name).stat().st_size:
        raise ValueError("incomplete or unexpected shard")
    return count, pair, offsets, cursor


class InputRows:
    """Map the first BF16 tensor read-only. Only index the requested rows."""
    def __init__(self, file, offsets, profile=SMOL):
        if offsets["embed_tokens"] != 0:
            raise ValueError("disk embeddings must precede all layers")
        self.profile = profile
        self.start = file.tell()
        self.table = mmap.mmap(file.fileno(), self.start + profile.table_bytes, access=mmap.ACCESS_READ)

    def get(self, ids):
        if not 0 < len(ids) <= BATCH or any(type(i) is not int or not 0 <= i < self.profile.vocab for i in ids):
            raise ValueError("invalid token input")
        stride = 2 * self.profile.width
        return b"".join(self.table[self.start+i*stride:self.start+(i+1)*stride] for i in ids)

    def close(self):
        self.table.close()


def activation_rows(data, keep, width=H):
    n, rem = divmod(len(data), width*4)
    if rem or not 0 < n <= BATCH or type(keep) is not int or not 0 <= keep <= min(n, OUTPUT):
        raise ValueError("invalid activation input")
    return n


def check_context(context):
    # pair.cu reserves 1024 attention scores per block, independently of KV.
    if type(context) is not int or not 1 <= context <= LIMIT:
        raise ValueError(f"expected a context from 1 to {LIMIT}")


def cuda_bytes(weights, count, context, *, disk_rows, projection, profile=SMOL):
    """Short KV changes only the number of positions, never their precision."""
    # K and V rows are multiples of 256 bytes for both profiles.
    size = ((weights + 255) & ~255) + count * 2 * profile.kv * context * 4
    size += BATCH * (4 * profile.row + 4 * profile.intermediate)
    if disk_rows:
        size += BATCH * (2 * profile.width + 4)
    if projection:
        size += BATCH * 4 + OUTPUT * profile.vocab * 4
    return size


def checked(code):
    if code:
        raise RuntimeError(f"CUDA driver error {code}")


def release_cuda(function, *args):
    checked(function(*args))


class Device:
    """One contiguous device arena. The application budget excludes driver/context costs."""
    def __init__(self, budget, profile=SMOL):
        with ExitStack() as release:
            self._open(budget, profile, release)
            self._release = release.pop_all()

    def _open(self, budget, profile, release):
        self.embedding = "qwen_embed" if profile == QWEN else "embed"
        ptx = Path(__file__).with_name("qwen.ptx" if profile == QWEN else "pair.ptx").read_bytes()
        self.driver = d = (C.WinDLL("nvcuda.dll") if sys.platform == "win32"
                           else C.CDLL("libcuda.so.1"))
        checked(d.cuInit(0))
        previous = U()
        checked(d.cuCtxGetCurrent(C.byref(previous)))
        self.context = U()
        checked(d.cuDevicePrimaryCtxRetain(C.byref(self.context), 0))
        release.callback(release_cuda, d.cuDevicePrimaryCtxRelease_v2, 0)
        checked(d.cuCtxSetCurrent(self.context))
        release.callback(release_cuda, d.cuCtxSetCurrent, previous)
        major, minor = C.c_int(), C.c_int()
        checked(d.cuDeviceComputeCapability(C.byref(major), C.byref(minor), 0))
        if (major.value, minor.value) < (8, 6):
            raise ValueError("build needs compute capability 8.6 or later")
        self.module = U()
        checked(d.cuModuleLoadData(C.byref(self.module), ptx))
        release.callback(release_cuda, d.cuModuleUnload, self.module)
        # The two PTX builds have different QKV arguments. Check the matching
        # entry point before either role can launch a kernel.
        self.functions = {self.embedding: U()}
        checked(d.cuModuleGetFunction(C.byref(self.functions[self.embedding]), self.module,
                                      self.embedding.encode("ascii")))
        self.free = U()
        checked(d.cuMemGetInfo_v2(C.byref(self.free), C.byref(U())))
        if self.free.value < budget + 256 * MIB:
            raise MemoryError("insufficient GPU headroom")
        self.base = U()
        self.capacity = budget
        self.used = 0
        checked(d.cuMemAlloc_v2(C.byref(self.base), U(budget)))
        release.callback(release_cuda, d.cuMemFree_v2, self.base)

    def alloc(self, size):
        start = (self.used + 255) & ~255
        if start + size > self.capacity:
            raise MemoryError(f"arena requires {start+size} bytes, budget {self.capacity}")
        self.used = start + size
        return self.base.value + start

    def put(self, dest, data):
        checked(self.driver.cuMemcpyHtoD_v2(U(dest), data, U(len(data))))

    def get(self, src, n):
        data = C.create_string_buffer(n)
        checked(self.driver.cuMemcpyDtoH_v2(data, U(src), U(n)))
        return data.raw

    def kernel(self, name, gx, gy, *args):
        if name not in self.functions:
            f = U()
            checked(self.driver.cuModuleGetFunction(C.byref(f), self.module, name.encode("ascii")))
            self.functions[name] = f
        # All kernels use pointer or positive 32-bit integer arguments.
        # The driver reads exactly the size specified in the kernel signature.
        values = (U * len(args))(*args)
        params = (C.c_void_p * len(args))(*(C.addressof(values)+8*i for i in range(len(args))))
        checked(self.driver.cuLaunchKernel(self.functions[name], gx, gy, 1, 128, 1, 1,
                                          0, None, params, None))

    def close(self):
        self._release.close()


class Stage:
    width, context, batch = H, LIMIT, BATCH
    def __init__(self, path, role, mib=176, *, head_on_b=False, context=LIMIT, partition=None):
        if type(mib) is not int or not 1 <= mib <= 2048:
            raise ValueError("invalid experiment budget")
        check_context(context)
        self.context = context
        self.role = role
        self.pos = 0
        self.rows = None
        self.partition = partition
        with ExitStack() as release:
            self._load(path, role, mib, head_on_b, context, release)
            self._release = release.pop_all()

    def _load(self, path, role, mib, head_on_b, context, release):
        with (Path(path) / "stage.safetensors").open("rb") as f:
            p = self.profile = profile_of(f)
            part = self.partition
            if part is None and not head_on_b and p != SMOL:
                raise ValueError("the original projection protocol only supports SmolLM2")
            self.width, self.vocab, self.eos = p.width, p.vocab, p.eos
            count, self.pair, offsets, self.weight_bytes = layout(
                f, role, head_on_b=head_on_b, profile=p, slots=part.slots if part else None)
            disk_rows = (head_on_b or part is not None) and role == "a"
            if disk_rows:
                skip = part.weight_bytes if part else p.table_bytes
                self.weight_bytes -= skip
            required = cuda_bytes(self.weight_bytes, count, context, disk_rows=disk_rows,
                                  projection=part is None and role == ("b" if head_on_b else "a"), profile=p)
            reserved = required + (part.resident_bytes if part else 0)
            if reserved > mib * MIB:
                raise MemoryError(f"stage needs {reserved} bytes for {context} positions")
            if disk_rows:
                start = f.tell()
                if part is not None:
                    if role != "a" or part.pair != self.pair or offsets["embed_tokens"] != 0:
                        raise ValueError("inconsistent vocabulary shard")
                    self.rows = part
                    release.callback(part.close)
                else:
                    self.rows = InputRows(f, offsets, p)
                    release.callback(self.rows.close)
                # Mapping the file can also move its underlying cursor on Windows.
                f.seek(start + skip)
                offsets = {k: off - skip for k, off in offsets.items() if k != "embed_tokens"}
            self.gpu = g = Device(required if part else mib * MIB, p)
            release.callback(g.close)
            # Probe the very same allocator without trying to exhaust the GPU.
            try:
                g.alloc(p.full_bytes)
            except MemoryError:
                self.full_fits = False
            else:
                g.used = 0
                self.full_fits = True
            weights = g.alloc(self.weight_bytes)
            addr = 0
            while addr < self.weight_bytes:
                chunk = f.read(min(MIB, self.weight_bytes-addr))
                if not chunk:
                    raise EOFError("truncated weights")
                g.put(weights+addr, chunk)
                addr += len(chunk)
        self.layers = []
        keys = p.layer
        qkv = ("self_attn.q_proj", "self_attn.k_proj", "self_attn.v_proj")
        if p == QWEN:
            qkv += tuple(key + ".bias" for key in qkv)
        for i in range(count):
            w = {key: weights + offsets[f"layers.{i}.{key}"] for key in keys}
            w["qkv"] = tuple(w[name] for name in qkv)
            self.layers.append((w, g.alloc(context*p.kv*4), g.alloc(context*p.kv*4)))
        self.x, self.y, self.q, self.attn = (g.alloc(BATCH*p.row) for _ in range(4))
        self.mid = g.alloc(BATCH*p.intermediate*4)
        if role == "b" or part is not None:
            self.norm = weights + offsets["norm"]
        if self.rows is not None:
            self.table = g.alloc(BATCH*2*p.width)
            self.ids = g.alloc(BATCH*4)
            g.put(self.ids, struct.pack(f"<{BATCH}I", *range(BATCH)))
        elif role == "a" or head_on_b:
            self.table = weights + offsets["embed_tokens"]
            self.ids = g.alloc(BATCH*4)
            self.logits = g.alloc(OUTPUT*p.vocab*4)

    def reset(self):
        self.pos = 0

    def close(self):
        self._release.close()

    def _span(self, pos, n):
        if (type(pos) is not int or not 0 <= pos <= self.pos or type(n) is not int
                or not 1 <= n <= BATCH or pos+n > self.context):
            raise ValueError("invalid context position or batch size")

    def forward(self, pos, n):
        self._span(pos, n)
        launch = self.gpu.kernel
        p = self.profile
        h, kv, mid = p.width, p.kv, p.intermediate
        # Rejected branches are overwritten. No cache copy or extra round trip.
        for w, k, v in self.layers:
            launch("rms", n, 1, self.x, w["input_layernorm"], self.y)
            launch("qkv", (h+2*kv)//4, n, self.y, *w["qkv"], self.q, k, v, pos)
            launch("rotate", (h+kv)//256, n, self.q, k, pos)
            launch("attention", p.heads, n, self.q, k, v, self.attn, pos)
            launch("project", h//4, n, self.attn, w["self_attn.o_proj"], self.x, h)
            launch("rms", n, 1, self.x, w["post_attention_layernorm"], self.y)
            launch("mlp", mid//4, n, self.y, w["mlp.gate_proj"], w["mlp.up_proj"], self.mid)
            launch("project", h//4, n, self.mid, w["mlp.down_proj"], self.x, mid)
        self.pos = pos + n

    def _inputs(self, pos, ids):
        if self.role != "a":
            raise ValueError("not an input stage")
        self._span(pos, len(ids))
        if self.rows is not None:
            self.gpu.put(self.table, self.rows.get(ids))
        elif any(type(i) is not int or not 0 <= i < self.vocab for i in ids):
            raise ValueError("invalid token input")
        else:
            self.gpu.put(self.ids, struct.pack(f"<{len(ids)}I", *ids))
        self.gpu.kernel(self.gpu.embedding, len(ids), 1, self.ids, self.table, self.x)
        self.forward(pos, len(ids))

    def prefix(self, pos, ids):
        self._inputs(pos, ids)
        if self.partition is not None:
            self.gpu.kernel("rms", len(ids), 1, self.x, self.norm, self.y)
            return self.partition.vote(self.gpu.get(self.y, len(ids)*self.profile.row))
        return self.gpu.get(self.x, len(ids)*self.profile.row)

    def _suffix(self, pos, data, keep):
        if self.role != "b" or not isinstance(data, bytes):
            raise ValueError("expected packed activation bytes at B")
        n = activation_rows(data, keep, self.width)
        self._span(pos, n)
        self.gpu.put(self.x, data)
        self.forward(pos, n)
        if not keep:
            checked(self.gpu.driver.cuCtxSynchronize())
            return
        self.gpu.kernel("rms", keep, 1, self.x+(n-keep)*self.profile.row, self.norm, self.y)

    def suffix(self, pos, data, keep):
        self._suffix(pos, data, keep)
        return self.gpu.get(self.y, keep*self.profile.row) if keep else b""

    def choose(self, data):
        if not hasattr(self, "logits") or not isinstance(data, bytes):
            raise ValueError("expected result bytes at the projection owner")
        n, rem = divmod(len(data), self.profile.row)
        if rem or not 0 < n <= OUTPUT:
            raise ValueError("invalid result size")
        self.gpu.put(self.x, data)
        return self._project(self.x, n)

    def _project(self, src, n):
        self.gpu.kernel("vocab", self.vocab//4, n, src, self.table, self.logits)
        self.gpu.kernel("best", n, 1, self.logits, self.ids)
        return list(struct.unpack(f"<{n}I", self.gpu.get(self.ids, n*4)))
