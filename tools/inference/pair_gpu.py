"""Small, fixed-shape SmolLM2-135M stage. Requires a CUDA driver, no torch on B."""
import ctypes as C
import json
import math
from pathlib import Path
import struct
import sys

H, D, M, VOCAB, KV = 576, 64, 1536, 49152, 192
LIMIT, BATCH, OUTPUT = 1024, 64, 17
ROW = H * 4
MIB = 1 << 20
LAYER = {
    "input_layernorm": [H], "post_attention_layernorm": [H],
    "self_attn.q_proj": [H, H], "self_attn.k_proj": [KV, H],
    "self_attn.v_proj": [KV, H], "self_attn.o_proj": [H, H],
    "mlp.gate_proj": [M, H], "mlp.up_proj": [M, H], "mlp.down_proj": [H, M],
}
LAYER_BYTES = 2 * sum(map(math.prod, LAYER.values()))
FULL_BYTES = 30 * LAYER_BYTES + 2 * H * (VOCAB + 1)
U = C.c_uint64


def layout(file, role):
    """Only the exact packed BF16 layout emitted by shards.split is supported."""
    header, = struct.unpack("<Q", file.read(8))
    if not 0 < header < MIB:
        raise ValueError("invalid header size")
    data = json.loads(file.read(header))
    meta = data.pop("__metadata__")
    cfg = json.loads(meta["config"])
    cut = int(meta["cut"])
    expected = dict(model_type="llama", num_hidden_layers=30, intermediate_size=M,
                    hidden_size=H, vocab_size=VOCAB, num_attention_heads=9,
                    num_key_value_heads=3, rope_theta=100000, rms_norm_eps=1e-5,
                    tie_word_embeddings=True, hidden_act="silu", rope_scaling=None)
    if (meta["role"] != role or not 0 < cut < 30 or cfg.get("rope_interleaved")
            or any(cfg.get(k) != value for k, value in expected.items())):
        raise ValueError("this kernel requires a SmolLM2-135M shard")
    count = cut if role == "a" else 30-cut
    shapes = {f"layers.{i}.{key}.weight": v for i in range(count) for key, v in LAYER.items()}
    shapes.update({"embed_tokens.weight": [VOCAB, H]} if role == "a" else {"norm.weight": [H]})
    offsets = {}
    cursor = 0
    for key, info in sorted(data.items(), key=lambda x: x[1]["data_offsets"][0]):
        shape = shapes.pop(key)
        end = cursor + 2 * math.prod(shape)
        if (info["shape"] != shape or info["dtype"] != "BF16"
                or info["data_offsets"] != [cursor, end]):
            raise ValueError(f"unexpected tensor layout: {key}")
        offsets[key.removesuffix(".weight")] = cursor
        cursor = end
    pair = bytes.fromhex(meta["pair"])
    if shapes or len(pair) != 16 or cursor + 8 + header != Path(file.name).stat().st_size:
        raise ValueError("incomplete or unexpected shard")
    return count, pair, offsets, cursor


def checked(code):
    if code:
        raise RuntimeError(f"CUDA driver error {code}")


class Device:
    """One contiguous device arena. The application budget excludes driver/context costs."""
    def __init__(self, budget):
        self.driver = d = (C.WinDLL("nvcuda.dll") if sys.platform == "win32"
                           else C.CDLL("libcuda.so.1"))
        checked(d.cuInit(0))
        self.context = U()
        checked(d.cuDevicePrimaryCtxRetain(C.byref(self.context), 0))
        checked(d.cuCtxSetCurrent(self.context))
        major, minor = C.c_int(), C.c_int()
        checked(d.cuDeviceComputeCapability(C.byref(major), C.byref(minor), 0))
        if (major.value, minor.value) < (8, 6):
            raise ValueError("build needs compute capability 8.6 or later")
        self.module = U()
        ptx = Path(__file__).with_name("pair.ptx").read_bytes()
        checked(d.cuModuleLoadData(C.byref(self.module), ptx))
        self.free = U()
        checked(d.cuMemGetInfo_v2(C.byref(self.free), C.byref(U())))
        if self.free.value < budget + 256 * MIB:
            raise MemoryError("insufficient GPU headroom")
        self.base = U()
        self.capacity = budget
        self.used = 0
        self.functions = {}
        checked(d.cuMemAlloc_v2(C.byref(self.base), U(budget)))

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
        checked(self.driver.cuMemFree_v2(self.base))
        checked(self.driver.cuModuleUnload(self.module))
        checked(self.driver.cuDevicePrimaryCtxRelease_v2(0))


class Stage:
    width, context, batch = H, LIMIT, BATCH
    def __init__(self, path, role, mib=176):
        if not 1 <= mib <= 512:
            raise ValueError("invalid experiment budget")
        self.role = role
        self.pos = 0
        with (Path(path) / "stage.safetensors").open("rb") as f:
            count, self.pair, offsets, self.weight_bytes = layout(f, role)
            self.gpu = g = Device(mib * MIB)
            # Probe the very same allocator without trying to exhaust the GPU.
            try:
                g.alloc(FULL_BYTES)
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
        for i in range(count):
            w = {key: weights + offsets[f"layers.{i}.{key}"] for key in LAYER}
            self.layers.append((w, g.alloc(LIMIT*KV*4), g.alloc(LIMIT*KV*4)))
        self.x, self.y, self.q, self.attn = (g.alloc(BATCH*ROW) for _ in range(4))
        self.mid = g.alloc(BATCH*M*4)
        if role == "a":
            self.table = weights + offsets["embed_tokens"]
            self.ids = g.alloc(BATCH*4)
            self.logits = g.alloc(OUTPUT*VOCAB*4)
        else:
            self.norm = weights + offsets["norm"]

    def forward(self, pos, n):
        if not 0 <= pos <= self.pos or not 1 <= n <= BATCH or pos+n > LIMIT:
            raise ValueError("invalid context position or batch size")
        launch = self.gpu.kernel
        # Rejected branches are overwritten. No cache copy or extra round trip.
        for w, k, v in self.layers:
            launch("rms", n, 1, self.x, w["input_layernorm"], self.y)
            launch("qkv", (H+2*KV)//4, n, self.y, w["self_attn.q_proj"],
                   w["self_attn.k_proj"], w["self_attn.v_proj"], self.q, k, v, pos)
            launch("rotate", 3, n, self.q, k, pos)
            launch("attention", 9, n, self.q, k, v, self.attn, pos)
            launch("project", H//4, n, self.attn, w["self_attn.o_proj"], self.x, H)
            launch("rms", n, 1, self.x, w["post_attention_layernorm"], self.y)
            launch("mlp", M//4, n, self.y, w["mlp.gate_proj"], w["mlp.up_proj"], self.mid)
            launch("project", H//4, n, self.mid, w["mlp.down_proj"], self.x, M)
        self.pos = pos + n

    def prefix(self, pos, ids):
        if not 0 < len(ids) <= BATCH or any(i < 0 or i >= VOCAB for i in ids):
            raise ValueError("invalid token input")
        self.gpu.put(self.ids, struct.pack(f"<{len(ids)}I", *ids))
        self.gpu.kernel("embed", len(ids), 1, self.ids, self.table, self.x)
        self.forward(pos, len(ids))
        return self.gpu.get(self.x, len(ids)*ROW)

    def suffix(self, pos, data, keep):
        n, rem = divmod(len(data), ROW)
        if rem or not 0 < n <= BATCH or not 0 <= keep <= min(n, OUTPUT):
            raise ValueError("invalid activation input")
        self.gpu.put(self.x, data)
        self.forward(pos, n)
        if not keep:
            checked(self.gpu.driver.cuCtxSynchronize())
            return b""
        self.gpu.kernel("rms", keep, 1, self.x+(n-keep)*ROW, self.norm, self.y)
        return self.gpu.get(self.y, keep*ROW)

    def choose(self, data):
        n, rem = divmod(len(data), ROW)
        if rem or not 0 < n <= OUTPUT:
            raise ValueError("invalid result size")
        self.gpu.put(self.x, data)
        self.gpu.kernel("vocab", VOCAB//4, n, self.x, self.table, self.logits)
        self.gpu.kernel("best", n, 1, self.logits, self.ids)
        return list(struct.unpack(f"<{n}I", self.gpu.get(self.ids, n*4)))
