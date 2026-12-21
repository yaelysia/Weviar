"""Offline provisioning of two tied-embedding shards and a local decoder reference."""
import json
import math
from pathlib import Path
import re
import shutil
import uuid

import torch
from safetensors import safe_open
from safetensors.torch import save_file
from transformers import DynamicCache, LlamaConfig, LlamaModel
from transformers.cache_utils import Cache, DynamicLayer


def layer(key):
    match = re.fullmatch(r"model\.layers\.(\d+)\..+", key)
    if match:
        return int(match.group(1))
    if key == "model.embed_tokens.weight":
        return -1
    if key == "model.norm.weight":
        return float("inf")
    raise ValueError(f"unexpected tensor {key}")


def split(source: Path, dest: Path, cut=None, *, head_on_b=False):
    """A looks up input rows. With a remote head, also put the tied matrix on B."""
    config = json.loads((source / "config.json").read_text(encoding="utf8"))
    if config["model_type"] == "qwen2" and head_on_b:
        from model_profile import from_config
        from_config(config)
    elif config["model_type"] != "llama" or not config["tie_word_embeddings"]:
        raise ValueError("expected a tied-embedding Llama or remote-head Qwen2 checkpoint")
    count = config["num_hidden_layers"]
    pair = uuid.uuid4().hex
    with safe_open(source / "model.safetensors", "pt") as data:
        sizes = {key: data.get_tensor(key).nbytes for key in data.keys()}
        total = sum(sizes.values())
        def prefix_size(n):
            return sum(size for key, size in sizes.items() if layer(key) < n)
        duplicate = sizes["model.embed_tokens.weight"] if head_on_b else 0
        if cut is None:
            # A only stages input rows when B owns the output projection.
            cut = min(range(1, count), key=lambda n: abs(2 * (prefix_size(n) - duplicate) - total))
        if not 0 < cut < count:
            raise ValueError("both peers must own at least one layer")
        dest.mkdir(parents=True, exist_ok=False)
        try:
            for role in ("a", "b"):
                tensors = {}
                for key in sizes:
                    i = layer(key)
                    if (i < cut) != (role == "a") and not (head_on_b and i == -1):
                        continue
                    name = key.removeprefix("model.")
                    if role == "b" and 0 <= i < count:
                        name = name.replace(f"layers.{i}.", f"layers.{i - cut}.", 1)
                    tensors[name] = data.get_tensor(key)
                folder = dest / role
                folder.mkdir()
                metadata = dict(pair=pair, role=role, config=json.dumps(config), cut=str(cut))
                if head_on_b:
                    metadata["projection"] = "b"
                save_file(tensors, folder / "stage.safetensors", metadata=metadata)
            tokens = "generation_config.json" if config["model_type"] == "qwen2" else "special_tokens_map.json"
            for name in ("tokenizer.json", "tokenizer_config.json", "config.json", tokens):
                shutil.copyfile(source / name, dest / "a" / name)
        except BaseException:
            shutil.rmtree(dest)
            raise
    return dict(cut=cut, layers=count, bytes_a=prefix_size(cut), bytes_b=total-prefix_size(cut)+duplicate)


class ResidentLayer(DynamicLayer):
    """An append/crop KV cache backed by a fixed slot, with no per-step cat."""
    def __init__(self, slot):
        super().__init__()
        self.slot = slot
        self.is_initialized = True
        self.device, self.dtype = slot.device, slot.dtype
        self.reset()

    def reset(self):
        self.keys, self.values = self.slot[:, :, :, :0, :].unbind()

    def update(self, key_states, value_states, cache_kwargs=None):
        pos = self.get_seq_length()
        end = pos + key_states.shape[-2]
        if end > self.slot.shape[-2]:
            raise MemoryError("KV reservation exhausted")
        self.slot[0, :, :, pos:end].copy_(key_states)
        self.slot[1, :, :, pos:end].copy_(value_states)
        self.keys, self.values = self.slot[:, :, :, :end, :].unbind()
        return self.keys, self.values


def resident_load(model, data, budget_mib, context, *, disk_rows=False):
    """Pack all CPU parameters and KV into one buffer. PyTorch temporaries are separate."""
    config = model.config
    head_dim = getattr(config, "head_dim", config.hidden_size // config.num_attention_heads)
    shape = (config.num_hidden_layers, 2, 1, config.num_key_value_heads, context, head_dim)
    tensors = model.state_dict()
    total = sum(p.numel() for p in tensors.values())
    needed = total + math.prod(shape)
    if needed * 4 > budget_mib * (1 << 20):
        raise MemoryError(f"CPU weight + KV pool needs {needed*4} bytes, limit is {budget_mib} MiB")
    pool = torch.empty(needed, dtype=torch.float32)
    offset = 0
    if set(data.keys()) != set(tensors) | ({"embed_tokens.weight"} if disk_rows else set()):
        raise ValueError("unexpected weight layout")
    for key, param in tensors.items():
        slot = pool[offset:offset+param.numel()].view(param.shape)
        weight = data.get_tensor(key)
        if weight.shape != param.shape:
            raise ValueError(f"shape mismatch for {key}")
        tensors[key] = slot.copy_(weight)
        offset += param.numel()
    model.load_state_dict(tensors, strict=True, assign=True)
    layers = [ResidentLayer(slot) for slot in pool[total:].view(shape).unbind()]
    return Cache(layers=layers), pool.nbytes


class Stage:
    def __init__(self, path, role, *, cpu_mib=None, context=8192, head_on_b=False):
        with safe_open(Path(path) / "stage.safetensors", "pt") as data:
            meta = data.metadata()
            if meta["role"] != role or meta.get("projection", "a") != ("b" if head_on_b else "a"):
                raise ValueError(f"expected shard {role}")
            self.pair = bytes.fromhex(meta["pair"])
            params = json.loads(meta["config"])
            config_type, model_type = LlamaConfig, LlamaModel
            if params["model_type"] == "qwen2":
                from transformers import Qwen2Config, Qwen2Model
                config_type, model_type = Qwen2Config, Qwen2Model
            cut = int(meta["cut"])
            params["num_hidden_layers"] = cut if role == "a" else params["num_hidden_layers"] - cut
            config = config_type.from_dict(params)
            self.width = config.hidden_size
            self.context = min(config.max_position_embeddings, context, 8192)
            config._attn_implementation = "sdpa"
            # No allocation of an unused vocabulary or any layers of the other peer.
            with torch.device("meta"):
                model = model_type(config)
            model.rotary_emb = type(model.rotary_emb)(config, device="cpu")
            if role == "a":
                model.norm = torch.nn.Identity()
            if role != ("b" if head_on_b else "a"):
                model.embed_tokens = None
            disk_rows = head_on_b and role == "a"
            self.resident_bytes = None
            if cpu_mib is None:
                model.load_state_dict({k: data.get_tensor(k).float() for k in data.keys()
                                       if not (disk_rows and k == "embed_tokens.weight")},
                                      strict=True, assign=True)
            else:
                self.cache, self.resident_bytes = resident_load(model, data, cpu_mib, self.context,
                                                                disk_rows=disk_rows)
        self.model = model.eval()
        self.reset()

    def reset(self):
        if self.resident_bytes is None:
            self.cache = DynamicCache(config=self.model.config)
        else:
            self.cache.reset()

    def forward(self, position, *, ids=None, hidden=None):
        if not 0 <= position <= self.cache.get_seq_length():
            raise ValueError("missing KV prefix")
        if position < self.cache.get_seq_length():
            self.cache.crop(position)
        return self.model(input_ids=ids, inputs_embeds=hidden, past_key_values=self.cache,
                          use_cache=True).last_hidden_state
