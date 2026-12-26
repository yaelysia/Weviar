"""Prepare independent greedy references, then study one sustained two-device session."""
import argparse
import json
import math
from pathlib import Path
from time import perf_counter as clock

from stream import add_stage_args, open_session
from link_lab import Link


def references(path, texts, tokens, limit=None):
    # Full weights exist only in this offline process. Running the comparison
    # needs only the token fixtures and the two separately deployed stages.
    import torch
    from transformers import AutoTokenizer, GenerationConfig, LlamaForCausalLM, Qwen2ForCausalLM
    from model_profile import SMOL, from_config

    torch.set_num_threads(4)
    profile = from_config(json.loads((path / "config.json").read_text("utf8")))
    tokenizer = AutoTokenizer.from_pretrained(path, local_files_only=True, trust_remote_code=False)
    cls = LlamaForCausalLM if profile == SMOL else Qwen2ForCausalLM
    model = cls.from_pretrained(path, local_files_only=True, dtype=torch.float32,
                                attn_implementation="sdpa").eval()
    generation = GenerationConfig(do_sample=False, repetition_penalty=1., max_new_tokens=tokens,
                                  pad_token_id=tokenizer.pad_token_id, eos_token_id=profile.eos)
    with torch.inference_mode():
        for name, prompt in texts.items():
            ids = tokenizer.apply_chat_template([{"role": "user", "content": prompt}],
                                                add_generation_prompt=True, tokenize=True)
            if limit is not None and len(ids)+tokens > limit:
                # Only the short-context allocation test truncates fixtures.
                ids = ids[:1] + ids[-(limit-tokens-1):]
                name += "_short"
            inputs = torch.tensor([ids])
            result = model.generate(inputs, attention_mask=torch.ones_like(inputs),
                                    generation_config=generation, use_model_defaults=False)
            row = dict(name=name, model=profile.model_type, prompt=ids, count=tokens,
                       expected=result[0, len(ids):].tolist())
            yield row


def prepare(args):
    from check import PROMPTS
    texts = dict(PROMPTS, follow=PROMPTS["long"].replace("What does the fox jump over?",
                                                       "What color is the fox?"),
                 en1="Imagine a quiet lighthouse on a frozen lake. Continue this story.",
                 en3="We are exploring an abandoned city below the sea. Write a possible ending.",
                 zh1="请写一段关于冬天的小故事。", zh3="请用一句话解释什么是网络。",
                 python="Write a Python function that counts the vowels in its input string.",
                 json="Give a JSON object with three fruits, their colors, and their shapes.")
    if args.challenge:
        # Out-of-domain cases. The hot-row selector sees none of these.
        texts.update(
            japanese="日本語で秋の京都を描写する短い旅行日記を書いてください。",
            arabic="اكتب قصة قصيرة عن رحلة في الصحراء العربية.",
            russian="Напишите начало рассказа о путешествии к морю на поезде.",
            names="给天文爱好者介绍昴星团和猎户座大星云，提到它们各自的编号。",
            markup="Give a tiny HTML table with two rows of invented European place names and distances.",
            reuse="Repeat the string below exactly once.\nq@74-BVG_X?p15 9128/7{A}: [xb_q]!",
        )
    with args.output.open("x", encoding="utf8") as out:
        for row in references(args.model, texts, args.tokens):
            print(json.dumps(row), file=out, flush=True)


def trial(session, row, mode, args):
    expected = row["expected"]
    seen = []
    fault_at = None
    during = 0

    def commit(tokens):
        nonlocal fault_at, during
        seen.extend(tokens)
        for pos in range(len(seen)-len(tokens), len(seen)):
            if pos >= len(expected) or seen[pos] != expected[pos]:
                raise AssertionError(f"{row['name']}: wrong commit at position {pos}")
        if fault_at is not None and (clock() - fault_at)*1000 < args.pause_ms:
            during += len(tokens)
        if args.fault and fault_at is None and args.at <= len(seen) < len(expected):
            fault_at = clock()
            if args.fault == "kill":
                session.proc.kill()
            else:
                if args.fault == "shared":
                    if not session.spare:
                        raise ValueError("shared fault requires an active standby")
                    session.spare.blackout(args.pause_ms, "both")
                    session.proc.blackout(args.pause_ms, "both")
                else:
                    session.proc.blackout(args.pause_ms, args.fault)

    oracle = expected if mode == "oracle" else None
    result = session.generate(row["prompt"], row["count"], mode=mode, depth=args.depth,
                              chunk=args.chunk, future=oracle, on_tokens=commit,
                              reuse=args.reuse_prefix, compact=not args.raw, merge=args.merge,
                              vote_codec=args.vote_codec)
    if seen != expected or result.pop("ids") != seen:
        raise AssertionError("missing, duplicated or incorrect output")
    if args.fault and fault_at is None:
        raise AssertionError("request completed before fault injection")
    if args.fault == "kill" and not result["recoveries"]:
        raise AssertionError("no worker replacement observed")
    if args.fault and args.fault != "kill":
        result["confirmed_during_pause"] = during
    return result


def run(args):
    cases = {r["name"]: r for r in map(json.loads, args.fixture.read_text("utf8").splitlines())}
    # Prefix reuse is a per-session optimization. A mode must see the same
    # ordered request history, including the initially empty cache.
    groups = [[mode] for mode in args.modes] if args.reuse_prefix else [args.modes]
    for modes in groups:
        measure_session(args, cases, modes)


def measure_session(args, cases, modes):
    impair = args.rtt_ms or args.kib_s or args.fault in ("up", "down", "both", "shared")
    def wrap(proc):
        return Link(proc, rtt_ms=args.rtt_ms, up_kib_s=args.kib_s)
    start = clock()
    with open_session(args, wrap if impair else None) as session:
        print(json.dumps(dict(ready_s=round(clock()-start, 3), modes=modes, model=session.worker.profile.model_type,
                              local_role=args.role, context=session.context, rtt_added_ms=args.rtt_ms,
                              kib_s=args.kib_s, fault=args.fault, standby_ms=session.prepare_ms,
                              vote_codec=args.vote_codec, depth=args.depth, merge=args.merge,
                              partitioned=bool(session.worker.partition))), flush=True)
        for i in range(args.rounds):
            for name in args.cases:
                row = cases[name]
                if row["model"] != session.worker.profile.model_type:
                    raise ValueError("reference for a different model")
                for mode in (modes[::-1] if i%2 else modes):
                    result = trial(session, row, mode, args)
                    print(json.dumps(dict(case=name, mode=mode, cycle=i, reuse_prefix=args.reuse_prefix, **result)), flush=True)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    commands = p.add_subparsers(required=True)
    build = commands.add_parser("prepare")
    build.set_defaults(func=prepare)
    build.add_argument("model", type=Path)
    build.add_argument("output", type=Path)
    build.add_argument("--tokens", type=int, default=32)
    build.add_argument("--challenge", action="store_true", help="include out-of-domain vocabulary cases")
    measure = commands.add_parser("run")
    measure.set_defaults(func=run)
    measure.add_argument("fixture", type=Path)
    add_stage_args(measure)
    measure.add_argument("--cases", nargs="+", default=["question", "text", "quote", "code"])
    measure.add_argument("--modes", nargs="+", choices=("serial", "batch", "stream", "auto", "fork", "oracle"),
                         default=["serial", "auto", "oracle"])
    measure.add_argument("--rounds", type=int, default=1)
    measure.add_argument("--rtt-ms", type=float, default=0)
    measure.add_argument("--kib-s", type=float, default=0)
    measure.add_argument("--fault", choices=("kill", "up", "down", "both", "shared"))
    measure.add_argument("--at", type=int, default=4, help="inject after committing this many tokens")
    measure.add_argument("--pause-ms", type=float, default=700)
    args = p.parse_args()
    if args.func is run:
        if (args.rounds < 1 or args.at < 1 or args.pause_ms <= 0 or
                any(not math.isfinite(n) or n < 0 for n in (args.kib_s, args.rtt_ms, args.pause_ms))):
            p.error("invalid impairment or repetition")
    elif not 1 <= args.tokens < 1024:
        p.error("invalid reference length")
    args.func(args)


if __name__ == "__main__":
    main()
