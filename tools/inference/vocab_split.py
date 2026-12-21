"""Partition the tied input/output table, with no duplicated weight rows."""
import argparse
import json
from pathlib import Path
import shutil
import uuid

from model_profile import from_config
from pair_gpu import MIB, LIMIT, check_context, cuda_bytes


def budget(p, hot, context=LIMIT, backend="cuda"):
    """Fixed parameter/KV pools and request-local cache, not whole-process RSS."""
    check_context(context)
    if not 16 <= hot <= p.vocab-16 or hot % 16:
        raise ValueError("both vocabulary shards need whole sixteen-row tiles")
    width = p.width
    base = p.full_bytes - p.table_bytes
    if backend == "cuda":
        core = cuda_bytes(base, p.layers, context, disk_rows=True, projection=False, profile=p)
    elif backend == "avx":
        vectors = p.layers*sum(s[0] for s in p.layer.values() if len(s) == 1) + width
        core = base + vectors*2 + p.layers*2*context*p.kv*4
    else:
        raise ValueError("unsupported decoder backend")
    local = hot * 2*width
    # Each table has one int32 reverse index and only its own sorted row IDs.
    a = core + local + context*2*width + 4*(p.vocab+hot)
    b = p.table_bytes-local + 4*(2*p.vocab-hot) + 4*(p.vocab-hot)
    return dict(backend=backend, context=context, hot=hot, cold=p.vocab-hot,
                full_bytes=p.full_bytes, decoder_bytes=core, local_table_bytes=local,
                a_pool_bytes=a, b_pool_bytes=b, a_mib=(a+MIB-1)//MIB, b_mib=(b+MIB-1)//MIB)


def split(source, dest, hot_ids):
    """The bitmap identifies ownership only. Each BF16 row is exported exactly once."""
    import numpy as np
    import torch
    from safetensors import safe_open
    from safetensors.torch import save_file

    cfg = json.loads((source / "config.json").read_text("utf8"))
    p = from_config(cfg)
    if (not isinstance(hot_ids, list) or len(set(hot_ids)) != len(hot_ids)
            or any(type(i) is not int or not 0 <= i < p.vocab for i in hot_ids)):
        raise ValueError("expected unique vocabulary IDs")
    budget(p, len(hot_ids))
    owned = np.zeros(p.vocab, dtype=bool)
    owned[hot_ids] = True
    metadata = dict(pair=uuid.uuid4().hex, projection="split", cut=str(p.layers),
                    hot=np.packbits(owned).tobytes().hex(), config=json.dumps(cfg))
    torch.set_num_threads(3)
    with safe_open(source / "model.safetensors", "pt") as data:
        table = data.get_tensor("model.embed_tokens.weight")
        if table.shape != (p.vocab, p.width) or table.dtype != torch.bfloat16:
            raise ValueError("unexpected embedding table")
        if sum(data.get_tensor(k).nbytes for k in data.keys()) != p.full_bytes:
            raise ValueError("unexpected model size")
        dest.mkdir(parents=True, exist_ok=False)
        try:
            for role, mask in (("a", owned), ("b", ~owned)):
                folder = dest / role
                folder.mkdir()
                weights = {"embed_tokens.weight": table[torch.from_numpy(mask)]}
                if role == "a":
                    for k in data.keys():
                        if k != "model.embed_tokens.weight":
                            weights[k.removeprefix("model.")] = data.get_tensor(k)
                save_file(weights, folder / "stage.safetensors", metadata=dict(metadata, role=role))
                del weights
            shutil.copyfile(source / "tokenizer.json", dest / "tokenizer.json")
        except BaseException:
            shutil.rmtree(dest)
            raise


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("model", type=Path)
    cli.add_argument("dest", type=Path)
    cli.add_argument("--hot", type=int, default=32768)
    cli.add_argument("--ids", type=Path, help="ordered IDs, first --hot rows are placed on A")
    cli.add_argument("--context", type=int, default=LIMIT)
    cli.add_argument("--backend", choices=("cuda", "avx"), default="cuda")
    args = cli.parse_args()
    p = from_config(json.loads((args.model / "config.json").read_text("utf8")))
    result = budget(p, args.hot, args.context, args.backend)
    ids = json.loads(args.ids.read_text("utf8")) if args.ids else list(range(args.hot))
    if not isinstance(ids, list) or len(ids) < args.hot:
        cli.error("need a list with at least --hot token IDs")
    split(args.model, args.dest, ids[:args.hot])
    print(json.dumps(result))


if __name__ == "__main__":
    main()
