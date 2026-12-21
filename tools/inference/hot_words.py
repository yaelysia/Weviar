"""Offline Qwen2.5-0.5B vocabulary selection without user prompts or evaluation fixtures."""
import argparse
import json
from pathlib import Path
import re

from tokenizers import Tokenizer

from model_profile import QWEN, from_config


def balanced(tokenizer_path, size):
    """Return IDs in priority order. Smaller sets are prefixes of larger ones.

    In the pinned tokenizer only 159 of the first 32768 IDs contain Han
    characters. Give Han and other tokens roughly half the slots each. Within
    Han, allow a little more room for reusable single characters than their
    share of the vocabulary (8611 singles versus 17056 multi-character tokens).
    The resulting 19:31:50 split is a prior, not a measured frequency model.
    """
    path = Path(tokenizer_path)
    tokenizer = Tokenizer.from_file(str(path / "tokenizer.json" if path.is_dir() else path))
    specials = ("<|endoftext|>", "<|im_start|>", "<|im_end|>")
    control = [tokenizer.token_to_id(token) for token in specials]
    if control != [151643, 151644, QWEN.eos]:
        raise ValueError("expected the Qwen2.5 tokenizer")

    # Keep byte fallback, chat delimiters and common punctuation available.
    punctuation = tokenizer.encode("，。！？、；：…「」“”『』【】《》（）——\n",
                                   add_special_tokens=False).ids
    required = list(dict.fromkeys(list(range(256)) + control + punctuation))
    if type(size) is not int or not len(required) <= size <= QWEN.eos + 1:
        raise ValueError(f"expected between {len(required)} and {QWEN.eos+1} hot rows")
    weights = (.19, .31, .50)
    counts = [0, 0, 0]
    han = re.compile(r"[\u3400-\u9fff]")
    order = []
    for token in range(control[0]):
        text = tokenizer.decode([token])
        group = (0 if len(text) == 1 else 1) if han.search(text) else 2
        counts[group] += 1
        order.append((counts[group] / weights[group], token))
    # Token ID resolves ties and exhausted groups release slots to the others.
    order.sort()
    return list(dict.fromkeys(required + [token for _, token in order]))[:size]


def soft(model_path, size):
    """Rank alternatives to greedy text using the unmodified local checkpoint.

    Fit no weights. A temperature of two gives plausible runners-up more mass
    than plain greedy token counts. Pin CPU batch sizes and threads for replay.
    """
    path = Path(model_path)
    if from_config(json.loads((path / "config.json").read_text("utf8"))) != QWEN:
        raise ValueError("expected the Qwen2.5-0.5B-Instruct checkpoint")
    if type(size) is not int or not 259 <= size <= QWEN.vocab:
        raise ValueError("invalid hot vocabulary size")
    import torch
    from transformers import AutoTokenizer, GenerationConfig, Qwen2ForCausalLM
    from proposal_train import bilingual_prompts

    tokenizer = AutoTokenizer.from_pretrained(path, local_files_only=True, padding_side="left",
                                             trust_remote_code=False)
    if tokenizer.eos_token_id != QWEN.eos or tokenizer.pad_token_id != 151643:
        raise ValueError("unexpected tokenizer")
    generation = GenerationConfig(do_sample=False, max_new_tokens=28, pad_token_id=151643,
                                  eos_token_id=QWEN.eos, repetition_penalty=1.)
    threads = torch.get_num_threads()
    torch.set_num_threads(4)
    try:
        model = Qwen2ForCausalLM.from_pretrained(path, dtype=torch.float32, local_files_only=True,
                                                attn_implementation="sdpa").eval()
        prompts = bilingual_prompts(False)
        rows = []
        with torch.inference_mode():
            for i in range(0, len(prompts), 16):
                chats = [[{"role": "user", "content": text}] for text in prompts[i:i+16]]
                batch = tokenizer.apply_chat_template(chats, add_generation_prompt=True, tokenize=True,
                                                      padding=True, return_dict=True, return_tensors="pt")
                output = model.generate(**batch, generation_config=generation, use_model_defaults=False)
                for ids, mask, answer in zip(batch.input_ids, batch.attention_mask, output, strict=True):
                    tokens = answer[len(ids):].tolist()
                    if QWEN.eos in tokens:
                        tokens = tokens[:tokens.index(QWEN.eos)]
                    rows.append((ids[mask == 1].tolist(), tokens))

            scores = torch.zeros(QWEN.vocab)
            for i in range(0, len(rows), 8):
                group = rows[i:i+8]
                width = max(len(p)+len(g) for p, g in group)
                # Right padding is outside every selected causal prefix. Use
                # the final input row through the last generated position.
                ids = torch.tensor([p+g+[151643]*(width-len(p)-len(g)) for p, g in group])
                states = model.model(input_ids=ids, use_cache=False).last_hidden_state
                selected = torch.cat([x[len(p)-1:len(p)+len(g)]
                                      for x, (p, g) in zip(states, group, strict=True)])
                for block in selected.split(64):
                    scores += (model.lm_head(block)*.5).softmax(dim=-1).sum(dim=0)
            priority = list(range(256)) + [151643, 151644, QWEN.eos]
            priority.extend(token for p, g in rows for token in p+g)
            priority.extend(torch.argsort(scores, descending=True).tolist())
            return list(dict.fromkeys(priority))[:size]
    finally:
        torch.set_num_threads(threads)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("balanced", "soft"))
    parser.add_argument("model", type=Path)
    parser.add_argument("output", type=Path, help="new JSON list for vocab_split.py --ids")
    parser.add_argument("--size", type=int, default=32768)
    args = parser.parse_args()
    select = balanced if args.mode == "balanced" else soft
    result = select(args.model, args.size)
    with args.output.open("x", encoding="utf8") as stream:
        json.dump(result, stream, separators=(",", ":"))
