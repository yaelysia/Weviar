"""Optional CPU proposal from A's last hidden row. B always makes the decision."""
import math
from pathlib import Path
import struct

import numpy as np

from model_profile import SMOL, QWEN

# Header fields: layout, cut, ID count (WVL1) or extra layer count, calibration.
HEADER = struct.Struct("<4sHH3f")
FORMAT = {SMOL: b"WVA1", QWEN: b"WVA2"}
MAX_IDS = 4096


def features(logits):
    """Features for calibrating agreement with the full greedy model."""
    best = logits.argmax(axis=-1)
    score = np.take_along_axis(logits, np.expand_dims(best, -1), axis=-1)
    shifted = logits - score
    gap = -np.partition(shifted, -2, axis=-1)[..., -2]
    uncertainty = np.log(np.exp(shifted).sum(axis=-1))
    return best, np.minimum(gap, 10.0), uncertainty


def top_two(logits, coefficients):
    """Return first ID, estimated agreement, runner-up ID and raw logit gap."""
    if not np.isfinite(logits).all():
        raise ValueError("non-finite proposal")
    best = int(logits.argmax())
    shifted = logits - logits[best]
    uncertainty = math.log(float(np.exp(shifted).sum()))
    shifted[best] = -np.inf
    second = int(shifted.argmax())
    gap = max(0., -float(shifted[second]))
    a, b, c = coefficients
    score = a + b * min(10., gap) + c * uncertainty
    confidence = 1.0 / (1.0 + math.exp(-max(-40, min(40, score))))
    return best, confidence, second, gap


def load_lens(path, *, cut, stage, kernel=None, threads=2):
    """Only opt-in auxiliary heads use A's input table or maintain a CPU KV."""
    with Path(path).open("rb") as source:
        if source.read(4) in FORMAT.values():
            from proposal_tail import WideLens
            return WideLens(path, cut=cut, stage=stage, kernel=kernel, threads=threads)
    if getattr(stage, "profile", SMOL) != SMOL:
        raise ValueError("use a full-vocabulary draft head with this checkpoint")
    return Lens(path, cut=cut)


class Lens:
    def __init__(self, path, cut=21):
        with Path(path).open("rb") as stream:
            info = stream.read(HEADER.size)
            if len(info) != HEADER.size:
                raise ValueError("missing lens header")
            tag, actual, count, *calib = HEADER.unpack(info)
            if (tag != b"WVL1" or not 1 <= cut < SMOL.layers or cut != actual
                    or not 2 <= count <= MAX_IDS or not np.isfinite(calib).all()):
                raise ValueError("invalid or mismatched proposal head")
            self.ids = np.fromfile(stream, "<u2", count)
            weights = np.fromfile(stream, "<f2", count * (SMOL.width + 1))
            if (len(self.ids) != count or self.ids.max() >= SMOL.vocab or len(np.unique(self.ids)) != count
                    or len(weights) != count * (SMOL.width + 1) or stream.read(1) or not np.isfinite(weights).all()):
                raise ValueError("invalid lens vocabulary or weights")
        self.coefficients = calib
        self.weights = weights.reshape(count, SMOL.width+1).astype(np.float32)
        self.resident_bytes = self.weights.nbytes + self.ids.nbytes

    def observe(self, pos, data):
        pass  # This head is stateless.

    def close(self):
        self.weights = self.ids = None

    def guess(self, row):
        """Return one proposed ID and estimated agreement, never a verified token."""
        if len(row) != SMOL.row:
            raise ValueError("expected one fp32 prefix row")
        x = np.frombuffer(row, "<f4")
        x = x / np.sqrt(np.mean(x*x) + SMOL.eps)
        # A vector-matrix product this small should not enlist a BLAS thread pool.
        logits = np.einsum("ij,j->i", self.weights[:, :-1], x) + self.weights[:, -1]
        best, confidence, _, _ = top_two(logits, self.coefficients)
        return int(self.ids[best]), confidence
