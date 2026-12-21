"""Offline proposal comparison on synthetic prompts held out from training.

Each policy starts on the same verified greedy sequence. At each step only
prior IDs and the activation of the last known input are visible. This counts
single-window decisions, not actual packets, pipeline stalls or stream latency.
"""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
from time import perf_counter_ns
from types import SimpleNamespace

from model_profile import QWEN, SMOL, from_config
from pair_gpu import LIMIT, check_context
from proposal import propose

QUESTIONS = (
    "What is a rainbow? Please answer in one or two sentences.",
    "How can a person tell whether a mango is ripe?",
    "Why does bread rise? Explain the process step by step.",
    "Explain the difference between an earthquake and a tsunami.",
    "Tell me a bedtime story where two mice find a clock in a tree.",
    "Begin a science fiction novel with the accidental disappearance of a train.",
    "Write a humorous dialogue between a tired cook and an impatient customer.",
    "Continue the story: the ancient gate was creaking in the wind, and the little bird did not want to leave.",
    "Hi! I'd like help choosing a birthday gift for my niece.",
    "My town has a park, a library and a bakery. Suggest an afternoon plan.",
    "What should I pack for a weekend camping trip in the forest?",
    "Please draft a short apology for being late to a meeting.",
    "Calculate 8 times 6 minus 9. Explain how you did that.",
    "There are four boxes, each with 12 oranges. How many pieces of fruit are there?",
    "Can you give a simple mathematical example of an exponential function?",
    "What is the average of 1, 2, 5, and 8?",
    "Give me a Python function to find the minimum element in an array.",
    "How to create a text input in HTML? Provide only code.",
    "Show a short JavaScript function that reverses an array.",
    "Write a SQL statement to list names of all users over 21 years old.",
    "Repeat the following verbatim: There is no silver bridge between the tallest buildings in this city.",
    "Reproduce the code below unchanged:\n\ndef five_more(a):\n    return a + 5\n",
    "Repeat each line:\nBlack and white\nDay and night\nSnow and ice\nVery nice",
    "Please return the text after the colon: Friendly dogs love playing in the park and chasing tennis balls.",
)


CHINESE = (
    "介绍一下长城的历史。",
    "光合作用的基本原理是什么？",
    "请给我一些提高睡眠质量的小建议。",
    "教我用 Python 计算一个列表的平均数。",
    "请写一个关于骆驼在沙漠迷路的童话。",
    "小狐狸遇到了一只没有翅膀的鸟。请续写这个故事。",
    "写一首关于晚霞和帆船的短诗。",
    "帮我写一封邮件，询问快递什么时候能送达。",
    "如果一共有12个苹果，吃了5个，还剩多少个？",
    "一个长方形的长是9厘米，宽是5厘米，面积是多少？",
    "我想学习一种乐器，有什么适合初学者的选择？",
    "怎样用 JavaScript 判断字符串是否为空？",
    "请复述这句话，不要增添内容。冬日的第一场雪落在学校的操场上。",
    "为什么海洋中的水是咸的？",
    "把“楼下新开了一家花店”翻译成英语。",
    "请列出海豚和鱼之间的三个区别。",
)


def replay(prompt, answer, limit, policy, eos=2):
    known = list(prompt)
    rounds = waste = produced = 0
    while produced < len(answer):
        remaining = min(8, limit-produced-1)
        candidates = policy(known, remaining, produced) if produced and remaining else []
        assert len(candidates) <= remaining and eos not in candidates
        accepted = 0
        for token in candidates:
            if token != answer[produced+accepted]:
                break
            accepted += 1
        waste += len(candidates) - accepted
        rounds += 1
        known.extend(answer[produced:produced+accepted+1])
        produced += accepted + 1
    assert known[len(prompt):] == answer
    return rounds, waste


def check():
    # A repeated phrase supports speculation, a conflicting continuation
    # cannot be resolved by guessing the last occurrence unconditionally.
    assert not propose([10, 11, 12, 10], 8)
    assert not propose([10, 11, 12, 10, 11, 13, 10, 11], 8)
    assert propose([10, 11, 12, 13, 14, 10, 11, 12], 1) == [13]
    assert propose([10, 11, 12, 13, 2, 10, 11, 12], 8) == [13]
    assert propose([10, 11, 12, 2, QWEN.eos, 10, 11, 12], 8, QWEN.eos) == [2]
    assert replay([10], [20, 21, 22, 2], 8, lambda *_: [21, 99]) == (3, 3)


def check_rollback(lens, portable, prefix, rows):
    # A rejected row changes the auxiliary KV. Overwriting it at the original
    # position must give the same shortlist as a fresh NumPy-only execution.
    from pair_gpu import BATCH
    for pos in range(0, len(prefix), BATCH):
        for head in (lens, portable):
            head.observe(pos, prefix[pos:pos+BATCH].numpy().tobytes())
    for pos, step in enumerate(rows[1:4], len(prefix)):
        row = step.numpy().tobytes()
        lens.observe(pos, bytes(len(row)))
        lens.observe(pos, row)
        portable.observe(pos, row)
        a, b = lens.candidates(row), portable.candidates(row)
        assert a[::2] == b[::2] and a[0] != a[2] and a[3] >= 0
        assert max(abs(a[i]-b[i]) for i in (1, 3)) < 1e-3
        assert a[:2] == lens.guess(row)


def held_out(teacher, tokenizer, profile, questions, limit, cut):
    from proposal_train import trajectories
    batches = trajectories(teacher, tokenizer, profile, sorted(questions, key=len), limit)
    for prompts, generated, states in batches:
        for i, prompt in enumerate(prompts):
            answer = generated[i].tolist()
            if profile.eos in answer:
                answer = answer[:answer.index(profile.eos)+1]
            prefix = states[0][cut][i, -len(prompt):]
            rows = [step[cut][i, -1] for step in states[:len(answer)]]
            yield prompt, answer, prefix, rows


def evaluate(args, stack):
    import numpy as np
    import torch
    from proposal_train import load_teacher
    from pair_gpu import BATCH, InputRows, layout
    from pair_run import propose as legacy
    from proposal_lens import load_lens

    profile = from_config(json.loads((args.model / "config.json").read_text(encoding="utf8")))
    torch.set_num_threads(4 if profile == QWEN else 3)
    cut = args.cut if args.cut is not None else (20 if profile == QWEN else 21)
    threshold = args.threshold
    check_context(args.context)
    stage = SimpleNamespace(role="a", context=args.context, rows=None, profile=profile)
    if args.shard_a:
        with (args.shard_a / "stage.safetensors").open("rb") as source:
            count, _, offsets, _ = layout(source, "a", head_on_b=True, profile=profile)
            if count != cut:
                raise ValueError("wrong A split")
            stage.rows = InputRows(source, offsets, profile=profile)
            stack.callback(stage.rows.close)
    lens = load_lens(args.lens, cut=cut, stage=stage, kernel=args.kernel)
    stack.callback(lens.close)
    has_runner = hasattr(lens, "candidates")
    teacher, tokenizer = load_teacher(args.model, profile)
    calls, hits, sampled, correct, times = 0, 0, 0, 0, []
    disputed = primary = alternate = 0
    totals = {}
    questions, limit = (QUESTIONS[:16] + CHINESE, 32) if profile == QWEN else (QUESTIONS, 48)
    for prompt, answer, prefix, rows in held_out(teacher, tokenizer, profile, questions, limit, cut):
        if len(prompt)+limit > args.context:
            raise ValueError("evaluation question exceeds the context budget")

        # Each hidden state at j has seen only the prompt and answer[:j].
        # Capture only its own forecast for each position. Rejected branches
        # do not get a second proposal from an unseen activation.
        for pos in range(0, len(prompt), BATCH):
            lens.observe(pos, prefix[pos:pos+BATCH].numpy().tobytes())
        forecasts = []
        for j in range(len(answer)):
            row = rows[j].numpy().tobytes()
            start = perf_counter_ns()
            if j:
                lens.observe(len(prompt) + j - 1, row)
            if has_runner:
                token, strength, second, gap = lens.candidates(row)
                if j < len(answer)-1 and gap <= .6 and strength >= .35:
                    disputed += 1
                    primary += int(token == answer[j])
                    alternate += int(second == answer[j])
            else:
                token, strength = lens.guess(row)
            forecasts.append((token, strength))
            if not j:
                continue
            times.append((perf_counter_ns()-start)/1e6)
            hits += int(token == answer[j])
            if strength >= threshold:
                sampled += 1
                correct += int(token == answer[j])

        def combined(known, size, j, forecasts=forecasts):
            candidates = propose(known, size, profile.eos)
            if candidates:
                return candidates
            token, strength = forecasts[j]
            return [token] if token != profile.eos and strength >= threshold else []

        policies = {"history": lambda seq, k, _: propose(seq, k, profile.eos), "combined": combined}
        if profile == SMOL:
            policies["legacy"] = lambda seq, k, _: legacy(seq, k)
        for key, policy in policies.items():
            n, waste = replay(prompt, answer, limit, policy, profile.eos)
            totals.setdefault(key, [0, 0])
            totals[key][0] += n
            totals[key][1] += waste
        if not calls and has_runner and args.kernel:
            portable = load_lens(args.lens, cut=cut, stage=stage)
            check_rollback(lens, portable, prefix, rows)
            portable.close()
        calls += len(answer)

    print(json.dumps(dict(questions=len(questions), serial=calls,
                          policies={key: dict(rounds=r, wasted_rows=w) for key, (r, w) in totals.items()},
                          threshold=threshold, positions=len(times), matches=hits,
                          selected=sampled, selected_matches=correct, resident=lens.resident_bytes,
                          disputed=disputed, primary=primary, alternate=alternate,
                          median_ms=round(float(np.median(times)), 4))))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", type=Path)
    parser.add_argument("--lens", type=Path)
    parser.add_argument("--shard-a", type=Path, help="A's read-only embedding source for --full heads")
    parser.add_argument("--kernel", type=Path, help="locally built lite_avx kernel for full heads")
    parser.add_argument("--cut", type=int, choices=range(1, 30))
    parser.add_argument("--context", type=int, default=LIMIT)
    parser.add_argument("--threshold", type=float, default=.4)
    args = parser.parse_args()
    if bool(args.model) != bool(args.lens) or not 0 <= args.threshold <= 1:
        parser.error("supply --model and --lens together and use a threshold in [0, 1]")
    check()
    if args.model:
        with ExitStack() as stack:
            evaluate(args, stack)
