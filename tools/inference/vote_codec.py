"""Decide a disjoint greedy vote from a preview only when its winner is certain.

The reference is the same sequential FP32 FMA projection as lite_avx.dense.
The decoder's score is always exact. Ambiguity requires the original FP32
row, never a lower-precision decision. This is not a sampling algorithm.
"""
import math
import struct

import numpy as np

VOTE = struct.Struct("<If")  # token and actual unnormalized logit
ERROR = struct.Struct("<f")
BLOCK, OUTLIERS = 64, 3


def norm(x):
    # All operations below are on binary64 values. Pad outward for the small
    # reduction (at most 896 entries) before converting to wire precision.
    v = np.asarray(x, np.float64)
    return math.sqrt(float(np.sum(v*v))) * (1+1e-10)


def size(profile, codec):
    if codec == "q8":
        payload = profile.width + 2*(1+OUTLIERS)*(profile.width//BLOCK)
    elif codec == "half":
        payload = profile.width * 2
    else:
        raise ValueError("invalid vote codec")
    return payload + ERROR.size + VOTE.size


def _restore(raw, profile, codec):
    if codec == "half":
        return np.frombuffer(raw, "<f2", profile.width).astype(np.float32)
    n = profile.width // BLOCK
    scales = np.frombuffer(raw, "<f2", n).astype(np.float32)
    codes = np.frombuffer(raw, np.int8, profile.width, 2*n).reshape(n, BLOCK)
    large = codes == -128
    if not np.all(large.sum(axis=1) == OUTLIERS):
        raise ValueError("invalid outlier positions")
    result = codes * scales[:, None]
    result[large] = np.frombuffer(raw, "<f2", n*OUTLIERS, 2*n+profile.width)
    return result.ravel()


def encode(row, profile, codec):
    if len(row) != profile.row + VOTE.size:
        raise ValueError("expected one projection vote")
    x = np.frombuffer(row, "<f4", profile.width)
    if not np.isfinite(x).all() or np.max(np.abs(x)) > 65504:
        return None
    if codec == "q8":
        blocks = x.reshape(-1, BLOCK)
        # Keep three exceptional values in FP16. The otherwise unused -128
        # code marks their positions; values follow in original column order.
        magnitude = np.abs(blocks)
        large = np.zeros(blocks.shape, dtype=bool)
        idx = np.argpartition(magnitude, -OUTLIERS, axis=1)[:, -OUTLIERS:]
        np.put_along_axis(large, idx, True, axis=1)
        magnitude[large] = 0
        scales = np.maximum(magnitude.max(axis=1) / np.float32(127), 2.**-24).astype("<f2")
        codes = np.rint(blocks / scales.astype(np.float32)[:, None]).clip(-127, 127).astype(np.int8)
        codes[large] = -128
        raw = scales.tobytes() + codes.tobytes() + blocks[large].astype("<f2").tobytes()
    elif codec == "half":
        raw = x.astype("<f2").tobytes()
    else:
        raise ValueError("invalid vote codec")
    approx = _restore(raw, profile, codec)
    error = norm(x.astype(np.float64)-approx)
    # Avoid losing a tiny positive bound on platforms that flush subnormals.
    upper = np.nextafter(np.float32(max(1e-30, error)), np.float32(np.inf))
    return raw + ERROR.pack(upper) + row[-VOTE.size:]


def weight_norms(table):
    """Invert lite._load's lane permutation when assigning the row bounds."""
    bounds = np.empty(len(table), dtype=np.float32)
    for start in range(0, len(table), 512):
        tile = table[start:start+512].reshape(-1, table.shape[1], 16)
        x = np.left_shift(tile, 16, dtype=np.uint32).view(np.float32)
        norms = np.einsum("ikj,ikj->ij", x, x, dtype=np.float64)
        if not np.isfinite(norms).all():
            raise ValueError("non-finite vocabulary row")
        ordered = norms.reshape(-1, 2, 2, 4).transpose(0, 2, 1, 3).ravel()
        bounds[start:start+len(ordered)] = np.sqrt(ordered)*(1+1e-10)
    if bounds.max() > 1e8:
        raise ValueError("weights outside bounded projection range")
    return np.nextafter(bounds, np.float32(np.inf))


def winner(logits, ids, remote, score, bound):
    """An open interval is mandatory. Exact ties take the full vote path."""
    i = int(logits.argmax())
    best = float(logits[i])
    if not math.isfinite(best):
        raise ValueError("invalid local score")
    upper = logits + bound
    if score > float(upper.max()):
        return remote
    lower = best - bound[i]
    if lower > score:
        upper[i] = -np.inf
        if lower > float(upper.max()):
            return int(ids[i])
    return None


def prepare(part, data, codec):
    """Validate a single preview and keep its independent error budget."""
    p = part.profile
    if len(data) != size(p, codec):
        raise ValueError("wrong vote preview length")
    token, top = VOTE.unpack_from(data, len(data)-VOTE.size)
    error, = ERROR.unpack_from(data, len(data)-VOTE.size-ERROR.size)
    if (token >= p.vocab or part.index[token] >= 0 or not math.isfinite(top)
            or not 0 <= error <= 1e8):
        raise ValueError("invalid vote preview")
    y = _restore(data, p, codec)
    length = norm(y)
    if not length <= 1e8:
        raise ValueError("invalid preview magnitude")
    # Sequential FMA: |fl(w.y) - w.y| <= gamma_n ||w|| ||y|| plus
    # underflow. Budget rounding for BOTH projections. Use a full FP32
    # ulp per operation, plus an additive floor covering flushed outputs.
    u = p.width * 2.0**-23
    gamma = u / (1-u)
    return y, token, top, (1+gamma)*error + 2*gamma*length


def decide_many(part, previews):
    """Project prepared previews once. None requires that row's exact vote."""
    vectors = np.stack([item[0] for item in previews])
    logits = part.linear(vectors, part.table)
    norms = part.norms.astype(np.float64)
    return [winner(scores, part.ids, token, top, norms*scale + 1e-25)
            for scores, (_, token, top, scale) in zip(logits, previews, strict=True)]


def decide(part, data, codec):
    return decide_many(part, [prepare(part, data, codec)])[0]
