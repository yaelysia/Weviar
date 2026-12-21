"""Check B-side projection, batched verification and rejected KV against the full model."""
import argparse
from contextlib import closing
import json
from pathlib import Path

import torch

from check import COUNT, PROMPTS
from study import references
from model_profile import QWEN, from_config
from pair_gpu import BATCH, LIMIT, OUTPUT, layout
from placement import CPUStage, Stage, default_mib, footprint


def verify(a, b, prompt, expected):
    a.reset()
    b.reset()
    # Long prompts do not produce any decisions before the last row.
    last = len(prompt) - 1
    for pos in range(0, last, BATCH):
        hidden = a.prefix(pos, prompt[pos:min(last, pos+BATCH)])
        if b.decide(pos, hidden, 0):
            raise AssertionError("unrequested prefill result")

    # Force a wrong branch, then overwrite it with the true continuation.
    wrong = (expected[0]+1) % b.vocab
    decisions = b.decide(last, a.prefix(last, [prompt[-1], wrong]), 2)
    if len(decisions) != 2 or decisions[0] != expected[0]:
        raise AssertionError("incorrect first decision")
    actual = decisions[:1]
    while len(actual) < len(expected):
        pos = last + len(actual)
        keep = min(OUTPUT, len(expected)-len(actual))
        rows = expected[len(actual)-1:len(actual)-1+keep]
        predictions = b.decide(pos, a.prefix(pos, rows), keep)
        if len(predictions) != keep or a.pos != pos+keep or b.pos != a.pos:
            raise AssertionError("incorrect verification position or reply length")
        actual.extend(predictions)
    if actual != expected:
        raise AssertionError((actual, expected))


def check_limit(stage):
    """A short KV pool accepts its last row, refuses overflow and still permits rollback."""
    def append(pos, n):
        if stage.role == "a":
            stage.prefix(pos, [1]*n)
        else:
            stage.decide(pos, bytes(stage.profile.row*n), 0)
        if stage.pos != pos+n:
            raise AssertionError("KV position drift")

    for pos in range(stage.pos, stage.context, BATCH):
        append(pos, min(BATCH, stage.context-pos))
    try:
        append(stage.context, 1)
    except ValueError as exc:
        if stage.pos != stage.context:
            raise AssertionError("overflow changed the KV position") from exc
    else:
        raise AssertionError("accepted a row past the KV limit")
    append(stage.context-1, 1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", type=Path)
    parser.add_argument("pair", type=Path)
    backend = parser.add_mutually_exclusive_group()
    backend.add_argument("--cuda", action="store_true", help="run both stages on the local GPU")
    backend.add_argument("--cuda-a", action="store_true", help="use CUDA for A only")
    backend.add_argument("--lite", action="store_true", help="verify the NumPy CPU implementation")
    parser.add_argument("--lite-kernel", type=Path, help="use a local build of lite_avx.c on both stages")
    parser.add_argument("--cpu-mib-a", type=int)
    parser.add_argument("--cpu-mib-b", type=int)
    parser.add_argument("--a-context", type=int, default=LIMIT)
    parser.add_argument("--b-context", type=int, default=LIMIT)
    args = parser.parse_args()
    if args.cuda and args.lite_kernel:
        parser.error("--lite-kernel is for CPU only")
    torch.set_num_threads(4)
    profile = from_config(json.loads((args.model / "config.json").read_text("utf8")))
    limit = min(args.a_context, args.b_context)
    count = 20 if profile == QWEN else COUNT
    if limit <= count+1:
        parser.error("insufficient room for the verification fixture")
    if profile == QWEN:
        texts = {"zh": "只用中文回答。天空为什么是蓝色的？",
                 "code": "Write a Python function that sums all even integers in a list.",
                 "prefill": "春天的花园里有一棵桃树和一棵梨树。" * 8 + "请只列出两种树的名字。"}
    else:
        texts = {k: PROMPTS[k] for k in ("question", "text", "long")}
    samples = list(references(args.model, texts, count, limit))

    def open_stage(role, budget, context):
        path = args.pair / role
        cuda = args.cuda or (role == "a" and args.cuda_a)
        backend = "cuda" if cuda else "avx" if args.lite_kernel else "cpu"
        if budget is None:
            budget = default_mib(profile, backend, role)
        if cuda:
            stage = Stage(path, role, mib=budget, context=context)
        elif args.lite or args.lite_kernel:
            from lite import Stage as LiteStage
            stage = LiteStage(path, role, cpu_mib=budget, kernel=args.lite_kernel, context=context)
        else:
            stage = CPUStage(path, role, cpu_mib=budget, context=context)
        with (path / "stage.safetensors").open("rb") as f:
            layers, *_ = layout(f, role, head_on_b=True, profile=profile)
        used = stage.gpu.used if cuda else stage.resident_bytes
        if used != footprint(backend, role, layers, context, profile=profile):
            stage.close()
            raise AssertionError("planned and allocated bytes differ")
        print(json.dumps(dict(role=role, backend=backend, context=context, resident_bytes=used)))
        return closing(stage)

    with open_stage("a", args.cpu_mib_a, args.a_context) as a, \
            open_stage("b", args.cpu_mib_b, args.b_context) as b:
        if a.pair != b.pair:
            raise ValueError("mismatched shards")
        for sample in samples:
            verify(a, b, sample["prompt"], sample["expected"])
            print(json.dumps(dict(case=sample["name"], positions=len(sample["prompt"]),
                                  verified=len(sample["expected"]))))
        for stage in (a, b):
            if stage.context < LIMIT:
                check_limit(stage)


if __name__ == "__main__":
    main()
