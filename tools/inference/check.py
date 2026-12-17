"""Check real sharded generation against an independently loaded checkpoint."""
from contextlib import closing
import json
from pathlib import Path
import subprocess
import sys

import torch

from infer import Remote, Stage, generate, reference, tokenize

PROMPTS = {
    "question": "What is the capital of France? Answer in one sentence.",
    "text": "Write a short story about a cat who went to the moon.",
    "quote": "Repeat exactly this sentence without changing any words: A quiet river flows through the green valley under the bright morning sun.",
    "code": "Copy the following Python code exactly, without any explanations:\n\ndef add_values(first, second):\n    result = first + second\n    return result\n",
    "long": "The quick brown fox jumps over the lazy dog. " * 60 + "What does the fox jump over?",
}
COUNT = 32


class LoseReply(Remote):
    """The peer computes a step, exits and its caller never gets the answer."""
    def step(self, pos, hidden, keep, stats):
        result = super().step(pos, hidden, keep, stats)
        if stats["calls"] == 4:
            self.proc.kill()
            raise EOFError("lost reply")
        return result


def main(source, pair):
    torch.set_num_threads(4)
    golden = {}
    for name, text in PROMPTS.items():
        tokenizer, prompt = tokenize(source, text)
        answer, seconds = reference(source, prompt, COUNT, tokenizer.eos_token_id)
        golden[name] = answer
        print(json.dumps(dict(case=name, reference_ms=round(seconds*1000, 2), ids=answer)))

    a = Stage(pair / "a", "a")
    def launch():
        return subprocess.Popen([sys.executable, "-B", "-u", str(Path(__file__).with_name("infer.py")),
                                 "worker", str(pair / "b")], stdin=-1, stdout=-1)
    for channel, cases in [(Remote, PROMPTS), (LoseReply, ["long"])]:
        with closing(channel(a, launch)) as remote:
            remote.connect()
            for name in cases:
                tokenizer, prompt = tokenize(pair / "a", PROMPTS[name])
                for draft in ([0, 6, "auto"] if channel is Remote else ["auto"]):
                    emitted = []
                    actual, stats = generate(a, remote, prompt, COUNT, tokenizer.eos_token_id,
                                             draft, emitted.extend)
                    if actual != golden[name] or emitted != actual:
                        raise AssertionError((name, draft, actual, golden[name]))
                    if draft == "auto":
                        wasted = stats["proposed"] - stats["accepted"]
                        if 8 * wasted > len(prompt) + 2 * len(actual) - 1:
                            raise AssertionError("lookahead exceeded traffic budget")
                    if channel is LoseReply and not (stats["recoveries"] == 1 and stats["replay_rows"] > 512):
                        raise AssertionError("did not restore the long prefix")
                    print(json.dumps(dict(case=name, draft=draft, match=True, **stats)))


if __name__ == "__main__":
    main(*map(Path, sys.argv[1:]))
