"""Two-peer greedy Llama experiment, over a pinned Weviar SSH configuration."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

import torch
from transformers import AutoTokenizer, LlamaForCausalLM, TextStreamer
from transformers.generation.candidate_generator import PromptLookupCandidateGenerator

from channel import CHUNK, Remote, serve
from shards import Stage, split


def encode(tokenizer, prompt):
    return tokenizer.apply_chat_template([{"role": "user", "content": prompt}],
                                          add_generation_prompt=True, tokenize=True)


def tokenize(path, prompt):
    tokenizer = AutoTokenizer.from_pretrained(path, local_files_only=True, trust_remote_code=False)
    return tokenizer, encode(tokenizer, prompt)


def reference(path, ids, count, eos):
    model = LlamaForCausalLM.from_pretrained(path, local_files_only=True, dtype=torch.float32,
                                            attn_implementation="sdpa").eval()
    inputs = torch.tensor([ids])
    start = time.perf_counter()
    outputs = model.generate(inputs, attention_mask=torch.ones_like(inputs), do_sample=False,
                             max_new_tokens=count, pad_token_id=eos)
    return outputs[0, len(ids):].tolist(), time.perf_counter() - start


def blocks(remote, history, start, end, keep, stats):
    # Keep the verification block intact. A new worker can rebuild and
    # verify in a single call for short contexts.
    while end - start > CHUNK:
        n = min(CHUNK, end - keep - start)
        remote.step(start, history[:, start:start+n], 0, stats)
        start += n
    return remote.step(start, history[:, start:end], keep, stats)


def allowance(ids, stats):
    """Budget *rejected* rows against ordinary greedy activation traffic.

    Each accepted guess costs the same two rows as later decoding it and
    saves a round trip. Each miss wastes one row in each direction. Spend
    at most 1/4 of the activation rows already needed without lookahead.
    Recovery traffic and protocol headers are accounted for separately.
    """
    emitted = len(ids) - stats["prompt_tokens"]
    ordinary_rows = len(ids) - 1 + emitted
    waste = stats["proposed"] - stats["accepted"]
    left = ordinary_rows // 8 - waste
    if left <= 0:
        return 0
    # A single common word makes weak evidence for a whole continuation.
    if (ids[-2], ids[-1]) in zip(ids, ids[1:-1]):
        return min(8, left)
    return min(1 if waste else 2, left)


@torch.inference_mode()
def generate(stage, remote, prompt, count, eos, draft=0, on_tokens=None):
    if count < 1 or not prompt or len(prompt) + count > stage.context:
        raise ValueError("invalid context length")
    if draft != "auto" and not 0 <= draft <= 16:
        raise ValueError("invalid length or draft size")
    stage.reset()
    stats = dict(calls=0, sent_bytes=0, received_bytes=0, worker_us=0, proposed=0,
                 accepted=0, recoveries=0, replay_rows=0, prompt_tokens=len(prompt))
    history = torch.empty(1, len(prompt) + count, stage.width)
    ids = list(prompt)
    pos = 0
    if draft:
        lookup = PromptLookupCandidateGenerator(eos_token_id=torch.tensor([eos]),
                    num_output_tokens=8 if draft == "auto" else draft,
                    max_matching_ngram_size=5, max_length=len(ids)+count)
    started = time.perf_counter()
    while len(ids) - len(prompt) < count:
        candidates = []
        if pos and draft:
            limit = allowance(ids, stats) if draft == "auto" else draft
            if limit:
                lookup.num_output_tokens = limit
                guess, _ = lookup.get_candidates(torch.tensor([ids]))
                remaining = len(prompt) + count - len(ids)
                candidates = guess[0, len(ids):len(ids)+remaining-1].tolist()
        stats["proposed"] += len(candidates)
        batch = ids[pos:] + candidates
        end = pos + len(batch)
        keep = len(candidates) + 1
        history[:, pos:end].copy_(stage.forward(pos, ids=torch.tensor([batch])))
        try:
            normalized = blocks(remote, history, pos, end, keep, stats)
        except (OSError, EOFError):
            # Only a pure suffix computation can be repeated. A new worker
            # starts empty. No user-visible output has been committed for it.
            if stats["recoveries"]:
                raise
            stats["recoveries"] += 1
            stats["replay_rows"] = pos
            remote.connect()
            normalized = blocks(remote, history, 0, end, keep, stats)

        logits = torch.nn.functional.linear(normalized, stage.model.embed_tokens.weight)
        predictions = logits.argmax(dim=-1)[0].tolist()
        accepted = 0
        for expected, proposed in zip(predictions, candidates):
            if proposed != expected:
                break
            accepted += 1
        stats["accepted"] += accepted
        committed = predictions[:accepted+1]
        ids.extend(committed)
        # The last emitted token is the first input to the next round.
        pos = len(ids) - 1
        if "first_ms" not in stats:
            stats["first_ms"] = round(1000 * (time.perf_counter() - started), 2)
        if on_tokens:
            on_tokens(committed)
        if committed[-1] == eos:
            break
    stats["elapsed_ms"] = round(1000 * (time.perf_counter() - started), 2)
    stats["generated"] = len(ids) - len(prompt)
    return ids[len(prompt):], stats


def launch_command(args):
    if args.local_b:
        return [sys.executable, "-B", "-u", str(Path(__file__).resolve()), "worker",
                str(args.local_b), "--threads", str(args.threads)]
    # SSH executes a login-shell command. Keep it independent of prompt,
    # model metadata and any peer response.
    if not all(re.fullmatch(r"[a-zA-Z0-9_./:][a-zA-Z0-9_./:-]*", p)
               for p in [args.remote_python, args.remote_script, args.remote_b]):
        raise ValueError("use simple remote paths without shell metacharacters or spaces")
    return ["ssh", "-F", str(args.ssh_config), "-T", "-o", "BatchMode=yes", "peer",
            args.remote_python, "-B", "-u", args.remote_script, "worker", args.remote_b,
            "--threads", str(args.threads)]


def run_prompts(args, tokenizer):
    command = launch_command(args)

    def launch():
        return subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                env={**os.environ, "WEVIAR_TRAFFIC": "interactive"})

    a = Stage(args.path, "a")
    with closing(Remote(a, launch)) as remote:
        remote.connect()
        if args.lines and sys.stdin.isatty():
            print("已就绪，每行输入一个独立问题，按 EOF 退出。", file=sys.stderr)
        for text in (sys.stdin if args.lines else [args.prompt]):
            prompt = encode(tokenizer, text.rstrip("\r\n") if args.lines else text)
            if len(prompt) + args.tokens > a.context:
                if not args.lines:
                    raise ValueError("prompt and output exceed context")
                print("输入和输出预算超过上下文，已跳过该行。", file=sys.stderr)
                continue
            stream = None if args.json else TextStreamer(tokenizer, skip_special_tokens=True)
            ids, stats = generate(a, remote, prompt, args.tokens, tokenizer.eos_token_id, args.draft,
                                  (lambda tokens: stream.put(torch.tensor(tokens))) if stream else None)
            if stream:
                stream.end()
            else:
                print(json.dumps(dict(text=tokenizer.decode(ids, skip_special_tokens=True),
                                      ids=ids, **stats)), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="mode", required=True)
    pack = commands.add_parser("split")
    pack.add_argument("source", type=Path)
    pack.add_argument("dest", type=Path)
    pack.add_argument("--cut", type=int)
    worker = commands.add_parser("worker")
    run = commands.add_parser("run")
    base = commands.add_parser("reference")
    for cmd in (worker, run, base):
        cmd.add_argument("path", type=Path)
        cmd.add_argument("--threads", type=int, default=4)
    base.add_argument("--prompt", required=True)
    prompts = run.add_mutually_exclusive_group(required=True)
    prompts.add_argument("--prompt")
    prompts.add_argument("--lines", action="store_true", help="keep workers warm for independent input lines")
    for cmd in (run, base):
        cmd.add_argument("--tokens", type=int, default=32)
        cmd.add_argument("--json", action="store_true")
    destination = run.add_mutually_exclusive_group(required=True)
    destination.add_argument("--local-b", type=Path)
    destination.add_argument("--ssh-config", type=Path)
    run.add_argument("--remote-python", default="python3")
    run.add_argument("--remote-script", default="tools/inference/infer.py")
    run.add_argument("--remote-b", default="b")
    run.add_argument("--draft", type=lambda v: v if v == "auto" else int(v), default=0,
                     help="0 for greedy steps, 1..16 for fixed lookahead, auto for bounded traffic")
    args = parser.parse_args()
    if args.mode == "split":
        print(json.dumps(split(args.source, args.dest, args.cut)))
        return
    torch.set_num_threads(args.threads)
    if args.mode == "worker":
        serve(Stage(args.path, "b"), sys.stdin.buffer, sys.stdout.buffer)
        return
    if not 1 <= args.tokens <= 8192:
        parser.error("tokens must be between 1 and 8192")
    tokenizer = AutoTokenizer.from_pretrained(args.path, local_files_only=True, trust_remote_code=False)
    if args.mode == "run":
        run_prompts(args, tokenizer)
        return
    ids, seconds = reference(args.path, encode(tokenizer, args.prompt), args.tokens, tokenizer.eos_token_id)
    stats = {"elapsed_ms": round(seconds * 1000, 2)}
    text = tokenizer.decode(ids, skip_special_tokens=True)
    if args.json:
        print(json.dumps(dict(text=text, ids=ids, **stats)))
    else:
        print(text)


if __name__ == "__main__":
    main()
