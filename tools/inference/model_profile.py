"""The two tied-embedding decoder shapes supported by the inference experiment."""
from dataclasses import dataclass
import math

D = 64


@dataclass(frozen=True)
class Profile:
    model_type: str
    layers: int
    heads: int
    kv_heads: int
    intermediate: int
    vocab: int
    eos: int
    theta: int
    eps: float

    @property
    def width(self):
        return self.heads * D

    @property
    def kv(self):
        return self.kv_heads * D

    @property
    def row(self):
        return self.width * 4

    @property
    def table_bytes(self):
        return self.width * self.vocab * 2

    @property
    def layer(self):
        h, kv, mid = self.width, self.kv, self.intermediate
        shapes = {
            "input_layernorm": [h], "post_attention_layernorm": [h],
            "self_attn.q_proj": [h, h], "self_attn.k_proj": [kv, h],
            "self_attn.v_proj": [kv, h], "self_attn.o_proj": [h, h],
            "mlp.gate_proj": [mid, h], "mlp.up_proj": [mid, h], "mlp.down_proj": [h, mid],
        }
        if self.model_type == "qwen2":
            shapes.update({"self_attn.q_proj.bias": [h], "self_attn.k_proj.bias": [kv],
                           "self_attn.v_proj.bias": [kv]})
        return shapes

    @property
    def layer_bytes(self):
        return 2 * sum(map(math.prod, self.layer.values()))

    @property
    def full_bytes(self):
        return self.layers * self.layer_bytes + self.table_bytes + 2 * self.width


SMOL = Profile("llama", 30, 9, 3, 1536, 49152, 2, 100000, 1e-5)
QWEN = Profile("qwen2", 24, 14, 2, 4864, 151936, 151645, 1000000, 1e-6)


def from_config(cfg):
    p = QWEN if cfg.get("model_type") == "qwen2" else SMOL
    expected = dict(model_type=p.model_type, num_hidden_layers=p.layers,
                    intermediate_size=p.intermediate, hidden_size=p.width, vocab_size=p.vocab,
                    num_attention_heads=p.heads, num_key_value_heads=p.kv_heads, rope_theta=p.theta,
                    rms_norm_eps=p.eps, tie_word_embeddings=True, hidden_act="silu",
                    rope_scaling=None, eos_token_id=p.eos)
    if (cfg.get("rope_interleaved") or cfg.get("use_sliding_window") or cfg.get("head_dim", D) != D
            or any(cfg.get(k) != value for k, value in expected.items())):
        raise ValueError("expected the fixed SmolLM2-135M or Qwen2.5-0.5B checkpoint")
    return p
