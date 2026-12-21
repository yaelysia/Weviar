"""Cheap prompt-only proposals for greedy split inference.

No request state, tokenizer, model, or reference answer is consulted. A proposal
is never an output. Only the target model can commit tokens.
"""
from collections import Counter

# Chat boundaries. Low IDs in the Qwen tokenizer can be ordinary punctuation.
_BOUNDARIES = {2: {0, 1, 2}, 151645: {151643, 151644, 151645}}


def ranked(ids, limit, eos=2):
    """Return (id, strength) pairs. Strength is a heuristic, not a probability.

    Prefer a consistent continuation of the longest suffix. The caller can
    pass a speculative branch, but a call cannot use its own guesses as votes.
    """
    boundaries = _BOUNDARIES[eos]
    if limit <= 0 or len(ids) < 3 or ids[-1] in boundaries:
        return []
    best, matches = 1, []
    for end in range(len(ids) - 1, 0, -1):
        if ids[end-1] != ids[-1]:
            continue
        n = 1
        while (n < min(end, 16) and ids[end-n-1] == ids[-n-1]
               and ids[-n-1] not in boundaries):
            n += 1
        if n > best:
            best, matches = n, []
        if n == best:
            matches.append(end)

    if not matches or (best == 1 and len(matches) < 2):
        return []
    # Once the next target response confirms a copy, the common suffix grows
    # and the next window can be wider. Avoid sending eight rows on a bigram.
    cap = min(limit, 2 ** max(0, min(4, best-2)))
    out = []
    for step in range(cap):
        votes = Counter(ids[i] for i in matches)
        token, count = votes.most_common(1)[0]  # ties prefer the most recent
        if token in boundaries or count * 2 <= len(matches):
            break
        strength = (1 - 1/(best+count-1)) * (count/len(matches)) * .90**step
        out.append((token, strength))
        matches = [i+1 for i in matches if ids[i] == token and i+1 < len(ids)]
        if not matches:
            break
    return out


def propose(ids, limit, eos=2):
    """Bound the number of speculative activation rows before target verification."""
    return [token for token, _ in ranked(ids, limit, eos)]
