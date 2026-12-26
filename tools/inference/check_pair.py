"""Opt-in two-host test. Runs only with an explicitly supplied Weviar SSH config."""
import argparse
import json
import sys
from pathlib import Path
import time

import torch
from transformers import AutoTokenizer

from paired import Conversation, ssh_command
from shards import Stage


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--ssh-config", type=Path, required=True)
    p.add_argument("--remote-root", required=True)
    p.add_argument("--remote-shard", default="a")
    p.add_argument("--cpu-mib", type=int)
    p.add_argument("--b", type=Path, required=True)
    p.add_argument("--tokenizer", type=Path, required=True)
    p.add_argument("--interrupt", action="store_true", help="stop this test's SSH child after five tokens")
    args = p.parse_args()
    torch.set_num_threads(4)
    tokenizer = AutoTokenizer.from_pretrained(args.tokenizer, local_files_only=True, trust_remote_code=False)
    stage = Stage(args.b, "b", cpu_mib=args.cpu_mib, context=1024)
    direct = Conversation(ssh_command(args.ssh_config, args.remote_root, args.remote_shard), stage)
    print(json.dumps(dict(cpu_pool_bytes=stage.resident_bytes)), file=sys.stderr)
    doc = "The quick brown fox jumps over the lazy dog. " * 60
    prompts = dict(story="Write a short story about a cat who went to the moon.",
                   first=doc + "What does the fox jump over?",
                   second=doc + "What color is the fox?",
                   changed=doc.replace("brown", "red") + "What color is the fox?")
    trials = [("story", 1, False), ("first", 1, False), ("first", 3, False),
              ("second", 3, False), ("first", 3, True), ("second", 3, True),
              ("changed", 3, True), ("changed", 3, False), ("first", 1, False)]
    if args.interrupt:
        trials.append(("story", 3, False))
    baseline, output, times = {}, [], []
    index = 0
    started = 0

    def inputs():
        nonlocal index, started
        for index, (name, window, reuse) in enumerate(trials):
            ids = tokenizer.apply_chat_template([{"role": "user", "content": prompts[name]}],
                                                tokenize=True, add_generation_prompt=True)
            started = time.perf_counter()
            yield dict(prompt=ids, count=32, draft=0, window=window, reuse=reuse)

    def publish(ids):
        times.append(time.perf_counter())
        output.extend(ids)
        if args.interrupt and index == len(trials)-1 and len(output) == 5:
            direct.proc.kill()

    def finished(stats, restored, seconds):
        name, window, reuse = trials[index]
        if baseline.setdefault(name, output[:]) != output:
            raise AssertionError("generation changed after scheduling or recovery")
        if restored != (args.interrupt and index == len(trials)-1):
            raise AssertionError("unexpected recovery status")
        print(json.dumps(dict(name=name, window=window, reuse=reuse, restored=restored,
              ids=output, first=round((times[0]-started)*1000, 2), elapsed=round(seconds*1000, 2),
              max_gap=round(max((b-a for a, b in zip(times, times[1:])), default=0)*1000, 2),
              last_attempt=stats)), flush=True)
        output.clear()
        times.clear()

    direct.run(inputs(), publish, finished)
    if index+1 != len(trials) or output or baseline["first"] == baseline["second"]:
        raise AssertionError("incomplete run or identical answers to different questions")


if __name__ == "__main__":
    main()
