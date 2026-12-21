"""Fit a small draft head to local SmolLM2 or Qwen2.5 weights on synthetic prompts.

The offline teacher is never loaded in the split inference process. Calibration
uses separate prompts. Both stages can discard every proposed ID.
"""
import argparse
from collections import Counter
import json
from pathlib import Path

import numpy as np
import torch
from torch.nn import functional as F

from transformers import AutoModelForCausalLM, AutoTokenizer, GenerationConfig

from infer import encode
from model_profile import QWEN, from_config
from proposal_lens import HEADER, FORMAT, features


def prompts(calibration, small):
    if calibration:
        subjects = ("planes", "wild herbs", "fresh water", "museums", "guitars", "computers",
                    "lightning", "chocolate")
        tasks = ("Write an engaging article about {}.", "Why do people like {}?",
                 "List four facts about {}.", "How would you use {} in a simple example?",
                 "What happens if we never have {} again?", "Give me a joke about {}.")
        return [task.format(s) for task in tasks for s in subjects]
    subjects = ("mountain ranges", "giant pandas", "sourdough bread", "diplomacy",
                "school supplies", "robotics", "the history of electricity", "electric bicycles",
                "computer programming", "time travel", "the planets", "ocean currents",
                "fantasy novels", "different types of cats", "storm clouds", "paintings")
    tasks = ("What do you know about {}?", "Provide three examples of {}.",
             "Teach me a quick lesson on {}.", "Write a short poem about {}.",
             "Write an essay on {}.", "Give me a fun story about {}.",
             "Tell me something unexpected about {}.", "Translate '{}' to Spanish.",
             "Give a definition of {} in a single sentence.", "Explain {} to a five year old.",
             "Design a lesson plan for {}.",
             "Imagine that you had to describe {} to someone unfamiliar with it.",
             "I found a book on {} in the library. What should I expect to learn?",
             "Write a Python script about {}.", "What are the downsides of {}?",
             "Answer briefly: do you know about {}?")
    texts = [task.format(s) for task in tasks for s in subjects]
    if small:
        return texts
    for nouns, templates in (
        (("weather balloons", "bicycle brakes", "city traffic", "abstract art", "electric cars", "sustainable agriculture",
          "thermostats", "tropical rainforests", "alloy metals", "laser pointers", "history books", "cinema",
          "DNA sequencing", "constellations", "ancient Egypt", "classical music", "air travel", "mixed fractions",
          "Roman aqueducts", "geography", "brass instruments", "lattice structures", "electric motors", "nonprofit organizations",
          "machine translation", "financial statements", "social psychology", "optical illusions", "geometry", "bird songs",
          "string theory", "renewable energy"),
         ("I am curious about {}. Could you explain the basic concepts?",
          "Describe {} in a single sentence.",
          "What are the differences between {} and other things?",
          "I need a presentation on {}. Can you write a detailed outline?",
          "Make up a fictional adventure involving {}.",
          "Can you give an example of {} and walk me through it?",
          "I want to learn about {}. Help me get started!",
          "Explain how to improve my understanding of {}.",
          "List five important terms related to {}.",
          "You are writing a short encyclopedia entry on {}. Write it now.",
          "How did {} evolve over time?",
          "Do you know any interesting facts about {}?",
          "What is the impact of {} on society?",
          "Write a brief story involving {} in the style of a children's book.",
          "Suggest two books related to {}.",
          "Describe the significance of {}.")),
        (("check for duplicates", "combine strings", "filter empty values", "calculate the sum of a list",
          "compute the greatest common divisor", "insert an item", "generate random numbers", "draw a circle",
          "print prime numbers", "format a date", "remove spaces", "capitalize words", "parse a file",
          "load a CSV", "convert numbers to strings", "measure the duration of a calculation"),
         ("Show a short Python example to {}.",
          "Can you write JavaScript code to {}?",
          "Use Java to {}.",
          "How would you {} in C? Please give a complete solution.",
          "Write a simple tutorial on how to {}.",
          "Create an algorithm to {}.",
          "What is the shortest way to {} in Python?",
          "I don't know how to {} in TypeScript. Can you help me?")),
        (("a blue dragon", "a young cartographer", "a sleepy librarian", "a curious detective",
          "a friendly giant", "a luminous jewel", "a mysterious letter", "a busy airport",
          "a lonely rabbit", "a singing spider", "an abandoned tower", "a snowy village",
          "a talking train", "a broken smartphone", "a tiny rabbit", "a lazy robot"),
         ("Write a short story about {}.",
          "Imagine {} being discovered by a sailor.",
          "Compose a limerick about {}.",
          "Give a bedtime story about {} and a mountain.",
          "How did {} end up on a remote island? Tell an amusing story.",
          "Write the opening scene of a play involving {}.",
          "Describe {} in vivid detail.",
          "Write the next paragraph: Once upon a time, there was {}.")),
    ):
        texts.extend(template.format(n) for template in templates for n in nouns)
    return texts


def bilingual_prompts(calibration):
    if calibration:
        zh = ("明信片", "油画", "纸飞机", "大象")
        en = ("ancient pottery", "willow trees", "park benches", "porcelain")
        zh_tasks = ("用一句话描述{}。", "请列出与{}有关的三件事。")
        en_tasks = ("Tell me about {}.", "What is unusual about {}?")
    else:
        zh = ("岩石", "交通信号灯", "宇航员", "童话故事", "电动车", "冰雪", "社区活动", "计算机程序")
        en = ("fresh vegetables", "roller coasters", "science fiction", "football",
              "electric motors", "time travel", "orchestras", "robots")
        zh_tasks = ("请解释{}的基本概念。", "围绕{}写一个有趣的短故事。",
                    "写一首关于{}的小诗。", "请列出三条有关{}的知识。")
        en_tasks = ("What is the purpose of {}?", "Write a story about {}.",
                    "List three facts about {}.", "Teach me a lesson on {}.")
    return [task.format(s) for subjects, tasks in ((zh, zh_tasks), (en, en_tasks))
            for task in tasks for s in subjects]


def load_teacher(path, profile):
    tokenizer = AutoTokenizer.from_pretrained(path, local_files_only=True, trust_remote_code=False)
    teacher = AutoModelForCausalLM.from_pretrained(
        path, local_files_only=True, trust_remote_code=False, use_safetensors=True,
        dtype=torch.float32, attn_implementation="sdpa").eval()
    if (teacher.get_output_embeddings().weight.shape != (profile.vocab, profile.width)
            or tokenizer.eos_token_id != profile.eos):
        raise ValueError("unexpected vocabulary or tokenizer")
    return teacher, tokenizer


@torch.no_grad()
def trajectories(model, tokenizer, profile, texts, limit):
    # Qwen's generation_config enables a repetition penalty even in greedy mode.
    # Force exactly the same plain argmax decision used by both target stages.
    eos = profile.eos
    cfg = GenerationConfig(do_sample=False, repetition_penalty=1., eos_token_id=eos, pad_token_id=eos)
    batch_size = 16 if profile == QWEN else 8
    for start in range(0, len(texts), batch_size):
        batch = [encode(tokenizer, text) for text in texts[start:start+batch_size]]
        n = max(map(len, batch))
        inputs = torch.tensor([[eos] * (n-len(p)) + p for p in batch])
        mask = torch.tensor([[0] * (n-len(p)) + [1] * len(p) for p in batch])
        result = model.generate(inputs, attention_mask=mask, generation_config=cfg, max_new_tokens=limit,
                                return_dict_in_generate=True, output_hidden_states=True)
        yield batch, result.sequences[:, n:], result.hidden_states


def examples(model, tokenizer, profile, depth, calibration, small):
    """Extract aligned prefix and final activations at generated positions only."""
    if profile == QWEN:
        texts, limit = bilingual_prompts(calibration), 32 if calibration else 40
    else:
        texts, limit = prompts(calibration, small), 48 if calibration else 64
    rows = []
    for _, generated, states in trajectories(model, tokenizer, profile, sorted(texts, key=len), limit):
        if len(states) == 1:
            continue
        targets = generated[:, 1:]
        active = generated[:, :-1] != profile.eos
        features_at = [torch.stack([step[layer][:, -1] for step in states[1:]], dim=1)
                       for layer in (depth, -1)]
        rows.append(tuple(x[active] for x in (*features_at, targets)))
    if not rows:
        raise ValueError("teacher generated no continuation")
    return tuple(torch.cat(values) for values in zip(*rows, strict=True))


def normalized(x, profile):
    return x / torch.sqrt(x.square().mean(dim=-1, keepdim=True) + profile.eps)


def train_head(dataset, table, profile, *, small=False, full=False, prior=None):
    x, final, tokens = dataset
    x = normalized(x, profile)
    # Fit an affine tuned lens, then distill the teacher on frequent candidates.
    # The portable version folds in the selected rows. The full version
    # reuses A's own BF16 input table so it can propose rare words too.
    design = torch.column_stack((x, torch.ones(len(x))))
    penalty = torch.eye(x.shape[1] + 1) * ((.1 if prior is not None else .01) * len(x))
    penalty[-1, -1] = 0
    # The smaller bilingual training set is underdetermined for rare tokens.
    # Learn a residual around the teacher's terminal normalization scale.
    if prior is not None:
        final = final - x*prior
    fit = torch.linalg.solve(design.T @ design + penalty, design.T @ final)
    if prior is not None:
        fit[:-1] += torch.diag(prior)
        return None, fit.numpy().astype("<f2")
    ids = torch.tensor([i for i, _ in Counter(tokens.tolist()).most_common(2048)])
    subset = table[ids]
    head, bias = torch.nn.Parameter(fit[:-1]), torch.nn.Parameter(fit[-1])
    optimizer = torch.optim.AdamW([head, bias], lr=.0003)
    temperature = 1.5
    for _ in range(10 if small else 8):
        for batch in torch.randperm(len(x)).split(256 if small else 512):
            optimizer.zero_grad()
            soft = (final[batch] @ subset.T / temperature).softmax(dim=-1)
            logits = (x[batch] @ head + bias) @ subset.T
            F.cross_entropy(logits / temperature, soft).backward()
            optimizer.step()
    if full:
        return None, torch.vstack((head, bias)).detach().numpy().astype("<f2")
    weights = torch.column_stack((subset @ head.T, subset @ bias)).detach().numpy().astype("<f2")
    return ids.numpy().astype("<u2"), weights


def calibrate(dataset, ids, weights, table, profile):
    """Logistic regression on the margin and log normalizer of the draft."""
    x, _, expected = dataset
    matrix = torch.from_numpy(weights.astype(np.float32))
    batches = []
    for rows in normalized(x, profile).split(32):
        if ids is None:
            scores = (rows @ matrix[:-1] + matrix[-1]) @ table.T
        else:
            scores = rows @ matrix[:, :-1].T + matrix[:, -1]
        batches.append(features(scores.numpy()))
    best, gap, uncertainty = (np.concatenate(part) for part in zip(*batches, strict=True))
    truth = (best if ids is None else ids[best]) == expected.numpy()
    design = np.column_stack((np.ones(len(gap)), gap, uncertainty))
    coef = np.zeros(3)
    for _ in range(12):
        p = 1 / (1 + np.exp(-design @ coef))
        hessian = (design.T * (p * (1 - p))) @ design
        coef -= np.linalg.solve(hessian + np.eye(3), design.T @ (p - truth) + coef)
    return coef


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--cut", type=int, choices=range(1, 30), help="default 21 (SmolLM2) or 20 (Qwen2.5)")
    parser.add_argument("--full", action="store_true", help="reuse the entire input embedding table")
    parser.add_argument("--extra", type=int, choices=range(4), default=0,
                        help="export this many layers following the cut to A's CPU (implies --full)")
    parser.add_argument("--small", action="store_true", help="use 256 SmolLM2 prompts instead of 1024")
    args = parser.parse_args()
    p = from_config(json.loads((args.model / "config.json").read_text(encoding="utf8")))
    if args.cut is None:
        args.cut = 20 if p == QWEN else 21
    depth = args.cut + args.extra
    if depth >= p.layers:
        parser.error("at least one layer must remain exclusive to B")
    if args.output.exists():
        parser.error("choose a new output path")
    torch.set_num_threads(4 if p == QWEN else 3)
    torch.manual_seed(0)
    teacher, tokenizer = load_teacher(args.model, p)
    table = teacher.get_output_embeddings().weight.detach()
    train = examples(teacher, tokenizer, p, depth, False, args.small)
    calibration = examples(teacher, tokenizer, p, depth, True, args.small)
    prior = teacher.model.norm.weight.detach() if p == QWEN else None
    ids, weights = train_head(train, table, p, small=args.small, full=args.full or args.extra > 0, prior=prior)
    coef = calibrate(calibration, ids, weights, table, p)
    with args.output.open("xb") as out:
        if ids is None:
            out.write(HEADER.pack(FORMAT[p], args.cut, args.extra, *coef))
            weights.tofile(out)
            for i in range(args.cut, depth):
                state = teacher.model.layers[i].state_dict()
                for key, shape in p.layer.items():
                    param = state[key if key.endswith(".bias") else key + ".weight"]
                    if list(param.shape) != shape:
                        raise ValueError("unexpected layer shape")
                    param.bfloat16().view(torch.uint16).numpy().astype("<u2").tofile(out)
        else:
            out.write(HEADER.pack(b"WVL1", args.cut, len(ids), *coef))
            ids.tofile(out)
            weights.tofile(out)
    print(f"cut={args.cut} depth={depth} train={len(train[0])} calibration={len(calibration[0])}")


if __name__ == "__main__":
    main()
