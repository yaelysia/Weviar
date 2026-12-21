"""Two-stage inference with local input rows and a remote decision."""
import argparse
import json
from pathlib import Path
import sys

from model_profile import QWEN, SMOL, from_config
from pair_gpu import (BATCH, H, LIMIT, MIB, InputRows, Stage as CUDAStage,
                      activation_rows, check_context, cuda_bytes, layout, profile_of)


def footprint(backend, role, count, context=LIMIT, *, profile=SMOL):
    """Bytes in the current fixed pool, excluding driver, host mappings and CPU scratch."""
    if role not in ("a", "b") or not 0 < count < profile.layers:
        raise ValueError("invalid stage")
    check_context(context)
    weights = count * profile.layer_bytes
    if role == "b":
        weights += profile.table_bytes + 2 * profile.width
    kv = count * 2 * profile.kv * context * 4
    if backend == "cpu":
        return weights * 2 + kv
    if backend == "avx":
        # Dense matrices stay BF16. RMSNorm scales and QKV biases expand to FP32.
        vectors = count * sum(s[0] for s in profile.layer.values() if len(s) == 1)
        return weights + (vectors + (profile.width if role == "b" else 0)) * 2 + kv
    if backend != "cuda":
        raise ValueError("unknown backend")
    return cuda_bytes(weights, count, context, disk_rows=role == "a",
                      projection=role == "b", profile=profile)


def default_mib(profile, backend, role):
    if profile == QWEN:
        # B also holds 17 vocabulary rows of FP32 logits in its CUDA arena.
        defaults = {"cuda": (600, 400), "avx": (600, 384), "cpu": (1200, 768)}
        return defaults[backend][0 if role == "a" else 1]
    return 320 if backend == "cpu" else 176


def plan(a="cuda", b="cuda", a_mib=None, b_mib=None, cut=None, *,
         a_context=LIMIT, b_context=LIMIT, profile=SMOL):
    """Among feasible contiguous layouts, minimize the larger pool utilization."""
    def budget(backend, role, mib):
        if mib is None:
            mib = default_mib(profile, backend, role)
        if type(mib) is not int or mib < 1 or mib > 2048:
            raise ValueError("invalid memory budget")
        return mib * MIB

    limit_a, limit_b = budget(a, "a", a_mib), budget(b, "b", b_mib)
    feasible = {}
    for n in range(1, profile.layers):
        x = footprint(a, "a", n, a_context, profile=profile)
        y = footprint(b, "b", profile.layers-n, b_context, profile=profile)
        if x <= limit_a and y <= limit_b:
            feasible[n] = (x, y)
    if not feasible:
        raise ValueError("no layer cut fits both pools")
    if cut is None:
        cut = min(feasible, key=lambda n: max(feasible[n][0]/limit_a, feasible[n][1]/limit_b))
    if cut not in feasible:
        raise ValueError(f"cut {cut} exceeds the pools; feasible cuts: {list(feasible)}")
    used_a, used_b = feasible[cut]
    return dict(cut=cut, feasible_cuts=list(feasible), extra_disk_bytes=profile.table_bytes,
                a=dict(backend=a, context=a_context, pool_bytes=limit_a, resident_bytes=used_a),
                b=dict(backend=b, context=b_context, pool_bytes=limit_b, resident_bytes=used_b))


class Stage(CUDAStage):
    """CUDA implementation. B projects the normalized rows without a host copy."""
    def __init__(self, path, role, mib=176, *, context=LIMIT):
        super().__init__(path, role, mib, head_on_b=True, context=context)

    def decide(self, pos, data, keep):
        if self.role != "b":
            raise ValueError("not a decision stage")
        self._suffix(pos, data, keep)
        return self._project(self.y, keep) if keep else []


class CPUStage:
    """FP32 reference with a fixed weight + KV pool. No torch import on CUDA peers."""
    width, context, batch = H, LIMIT, BATCH

    def __init__(self, path, role, *, cpu_mib=320, context=LIMIT):
        import torch
        from shards import Stage as TorchStage
        if sys.byteorder != "little" or type(cpu_mib) is not int or cpu_mib < 1:
            raise ValueError("expected a little-endian CPU and a positive pool size")
        check_context(context)
        self.context = context
        self.torch = torch
        self.role = role
        self.pos = 0
        self.rows = None
        with (Path(path) / "stage.safetensors").open("rb") as f:
            p = self.profile = profile_of(f)
            self.width, self.vocab, self.eos = p.width, p.vocab, p.eos
            _, self.pair, offsets, self.weight_bytes = layout(f, role, head_on_b=True, profile=p)
            self.stage = TorchStage(path, role, cpu_mib=cpu_mib, context=context, head_on_b=True)
            if self.pair != self.stage.pair:
                raise ValueError("shard replaced during load")
            if role == "a":
                self.rows = InputRows(f, offsets, p)
                self.weight_bytes -= p.table_bytes
        self.weight_bytes *= 2  # The pool stores FP32 weights, the file uses BF16.
        self.resident_bytes = self.stage.resident_bytes

    def reset(self):
        self.stage.reset()
        self.pos = 0

    def close(self):
        if self.rows is not None:
            self.rows.close()
            self.rows = None
        self.stage = None

    def _forward(self, pos, hidden):
        end = pos + hidden.shape[1]
        if not 0 <= pos <= self.pos or end > self.context:
            raise ValueError("invalid context position")
        result = self.stage.forward(pos, hidden=hidden)
        self.pos = end
        return result

    def prefix(self, pos, ids):
        if self.role != "a":
            raise ValueError("not an input stage")
        torch = self.torch
        with torch.inference_mode():
            buf = bytearray(self.rows.get(ids))
            x = torch.frombuffer(buf, dtype=torch.bfloat16).view(1, len(ids), self.width).float()
            return self._forward(pos, x).contiguous().numpy().tobytes()

    def decide(self, pos, data, keep):
        if self.role != "b":
            raise ValueError("not a decision stage")
        torch = self.torch
        n = activation_rows(data, keep, self.width)
        with torch.inference_mode():
            x = torch.frombuffer(bytearray(data), dtype=torch.float32).view(1, n, self.width)
            result = self._forward(pos, x)
            if not keep:
                return []
            table = self.stage.model.embed_tokens.weight
            return torch.nn.functional.linear(result[0, -keep:], table).argmax(-1).tolist()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    plan_parser = commands.add_parser("plan", help="show feasible placements")
    plan_parser.add_argument("--profile", choices=("smol", "qwen"), default="smol")
    split_parser = commands.add_parser("split", help="write the planned pair")
    split_parser.add_argument("model", type=Path)
    split_parser.add_argument("dest", type=Path)
    for cmd in (plan_parser, split_parser):
        cmd.add_argument("--cut", type=int, help="override the balanced cut within the given pools")
        for role in ("a", "b"):
            cmd.add_argument("--"+role, choices=("cuda", "cpu", "avx"), default="cuda")
            cmd.add_argument("--"+role+"-mib", type=int, help="override the model's pool budget")
            cmd.add_argument("--"+role+"-context", type=int, default=LIMIT,
                             help="KV capacity for CUDA or PyTorch, default 1024")
    args = parser.parse_args()
    try:
        if args.command == "split":
            profile = from_config(json.loads((args.model / "config.json").read_text(encoding="utf8")))
        else:
            profile = QWEN if args.profile == "qwen" else SMOL
        result = plan(args.a, args.b, args.a_mib, args.b_mib, args.cut,
                      a_context=args.a_context, b_context=args.b_context, profile=profile)
    except ValueError as err:
        parser.error(str(err))
    if args.command == "split":
        from shards import split
        result.update(split(args.model, args.dest, result["cut"], head_on_b=True))
    print(json.dumps(result))


if __name__ == "__main__":
    main()
