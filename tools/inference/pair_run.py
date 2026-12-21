"""Driver for the two GPU experiment. stdout of each worker is strictly binary."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import struct
from collections import deque
import subprocess
import sys
import time

# The embeddable Windows runtime omits the script directory from sys.path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from channel import Remote, deadline, exact, serve_frames
from model_profile import SMOL
from pair_gpu import BATCH, LIMIT, OUTPUT, ROW, Stage


def emit(**fields):
    print(json.dumps(fields), file=sys.stderr, flush=True)


def propose(ids, size):
    # Prefer the longest recent continuation and never speculate past EOS.
    for n in range(min(len(ids)-1, 5), 0, -1):
        for i in range(len(ids)-n-1, -1, -1):
            if ids[i:i+n] == ids[-n:]:
                out = ids[i+n:i+n+size]
                return out[:out.index(2)] if 2 in out else out
    return []


def generate(a, b, prompt, count, draft, publish=None, window=3, reuse=0):
    if (not isinstance(prompt, list) or not prompt
            or any(type(v) is not int for v in (count, draft, window, reuse))
            or count < 1 or len(prompt)+count > LIMIT or not 0 <= draft < OUTPUT
            or any(type(t) is not int or not 0 <= t < SMOL.vocab for t in prompt)
            or not 1 <= window <= 4 or not 0 <= reuse < len(prompt)):
        raise ValueError("invalid generation limits")
    stats = dict(calls=0, worker_us=0, sent_bytes=0, received_bytes=0, recoveries=0,
                 accepted=0, proposed=0, reused_positions=reuse)
    ids = list(prompt)
    history = bytearray((len(prompt)+count)*ROW)
    start = time.perf_counter()
    points, waiting = [], 0.0

    def request(pos, end, keep, batch=None):
        nonlocal waiting
        # A can compute later prefix blocks before B returns its earlier
        # acknowledgements. Keep the last verification group together.
        pending = deque()
        start_pos = pos
        with deadline(b.proc, b.timeout):
            while pos < end:
                stop = end if end-pos <= BATCH else min(pos+BATCH, end-keep)
                if batch is not None:
                    history[pos*ROW:stop*ROW] = a.prefix(pos, batch[pos-start_pos:stop-start_pos])
                before = time.perf_counter()
                pending.append(b.send(pos, bytes(history[pos*ROW:stop*ROW]),
                                      keep if stop == end else 0, stats))
                if len(pending) >= window or stop == end:
                    answer = b.receive(pending.popleft(), stats, raw=True)
                waiting += time.perf_counter() - before
                pos = stop
            while pending:
                before = time.perf_counter()
                answer = b.receive(pending.popleft(), stats, raw=True)
                waiting += time.perf_counter() - before
        return answer

    pos = reuse
    while len(ids) - len(prompt) < count:
        k = min(draft, len(prompt)+count-len(ids)-1)
        options = propose(ids, k) if k and len(ids) > len(prompt) else []
        batch = ids[pos:] + options
        end = pos + len(batch)
        try:
            result = request(pos, end, len(options)+1, batch)
        except (OSError, EOFError):
            if stats["recoveries"] or isinstance(b.proc, Pipe) or reuse:
                raise
            stats["recoveries"] += 1
            # A may not have computed all blocks when a write failed.
            for offset in range(0, len(batch), BATCH):
                block = batch[offset:offset+BATCH]
                addr = (pos+offset)*ROW
                history[addr:addr+len(block)*ROW] = a.prefix(pos+offset, block)
            b.connect()
            result = request(0, end, len(options)+1)
        preds = a.choose(result)
        accepted = next((j for j, token in enumerate(options) if token != preds[j]), len(options))
        confirmed = preds[:accepted+1]
        stats["proposed"] += len(options)
        stats["accepted"] += accepted
        ids.extend(confirmed)
        pos = len(ids)-1
        points.append(time.perf_counter())
        if publish:
            publish(confirmed)
        if confirmed[-1] == 2:
            break
    dt = points[-1]-start
    gaps = [1000*(y-x) for x, y in zip(points, points[1:], strict=False)]
    stats.update(generated=len(ids)-len(prompt), elapsed_ms=round(dt*1000, 2),
                 first_ms=round(1000*(points[0]-start), 2),
                 worst_gap_ms=round(max(gaps, default=0), 2),
                 exchange_ms=round(waiting*1000, 2), window=window)
    # With overlap, the worker can run concurrently with the local stage.
    if window == 1 or len(prompt) <= BATCH:
        stats["wire_and_io_ms"] = round(1000*waiting-stats["worker_us"]/1000, 2)
    return ids[len(prompt):], stats


class Pipe:
    """A measurement relay can connect the two independent SSH streams."""
    stdin = sys.stdout.buffer
    stdout = sys.stdin.buffer

    def kill(self):
        os._exit(124)

    def poll(self):
        return 0


def interactive(stage, remote):
    # Client requests contain only token IDs and decoding bounds. This
    # reverse-direction mode works with a client behind a NAT.
    def output(tag, obj):
        data = json.dumps(obj).encode("ascii")
        Pipe.stdin.write(tag + struct.pack("!I", len(data)) + data)
        Pipe.stdin.flush()
    previous = []
    while True:
        output(b"ASK1", {})
        n, = struct.unpack("!I", exact(Pipe.stdout, 4))
        if n == 0:
            return
        if n > 16384:
            raise ValueError("prompt too large")
        row = json.loads(exact(Pipe.stdout, n))
        # Retain only the previous *input* prefix within this one process.
        # Recompute the last position even for identical questions; no
        # previously generated answer is eligible for reuse.
        current = row["prompt"]
        reuse = 0
        if row.get("reuse"):
            for x, y in zip(previous, current[:-1], strict=False):
                if x != y:
                    break
                reuse += 1
        _, stats = generate(stage, remote, row["prompt"], row["count"], row["draft"],
                            lambda ids: output(b"TOK1", ids), row["window"], reuse)
        previous = current if row.get("reuse") else []
        output(b"END1", stats)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("role", choices=("worker", "run"))
    p.add_argument("folder", type=Path)
    p.add_argument("--arena-mib", type=int, default=176)
    p.add_argument("--cases", type=Path, help="JSONL containing synthetic input ids, no answers")
    p.add_argument("--prompt")
    p.add_argument("--draft", type=int, default=0)
    p.add_argument("--tokens", type=int, default=32)
    p.add_argument("--pipe", action="store_true")
    p.add_argument("--interactive", action="store_true")
    p.add_argument("--ssh-config")
    p.add_argument("--remote-root", help="Windows experiment directory without spaces")
    args = p.parse_args()
    role = "b" if args.role == "worker" else "a"
    with contextlib.closing(Stage(args.folder, role, args.arena_mib)) as stage:
        emit(stage=role, arena=stage.gpu.capacity, used=stage.gpu.used, weights=stage.weight_bytes,
             full_weights=stage.profile.full_bytes, full_fits=stage.full_fits)
        if role == "b":
            serve_frames(stage, sys.stdin.buffer, sys.stdout.buffer, raw=True)
            return
        if args.pipe:
            launch = Pipe
        else:
            import re
            if not args.ssh_config or not re.fullmatch(r"[A-Za-z]:/[\w./-]+", args.remote_root or ""):
                p.error("supply --ssh-config and --remote-root or use --pipe")
            root = args.remote_root
            def launch():
                return subprocess.Popen(["ssh", "-T", "-o", "BatchMode=yes", "-F", args.ssh_config,
                                         "peer", root+"/py/python.exe", "-B", "-u",
                                         root+"/pair_run.py", "worker", root, "--arena-mib", str(args.arena_mib)],
                                        stdin=-1, stdout=-1, env={**os.environ, "WEVIAR_TRAFFIC": "interactive"})
        with contextlib.closing(Remote(stage, launch)) as remote:
            started = time.perf_counter()
            remote.connect()
            emit(ready_ms=round((time.perf_counter()-started)*1000, 2))
            if args.interactive and args.pipe:
                interactive(stage, remote)
            elif args.cases:
                for line in args.cases.read_text(encoding="utf8").splitlines():
                    row = json.loads(line)
                    ids, stats = generate(stage, remote, row["prompt"], row["count"], row["draft"],
                                          window=row.get("window", 3))
                    emit(case=row["name"], draft=row["draft"], ids=ids, **stats)
            else:
                from tokenizers import Tokenizer
                tokenizer = Tokenizer.from_file(str(args.folder / "tokenizer.json"))
                if tokenizer.token_to_id("<|im_end|>") != SMOL.eos:
                    raise ValueError("tokenizer does not match SmolLM2")
                prompts = [args.prompt] if args.prompt else sys.stdin
                if args.pipe and not args.prompt:
                    p.error("stdin is occupied by the pipe")
                for prompt in prompts:
                    message = ("<|im_start|>system\nYou are a helpful AI assistant named SmolLM, trained by Hugging Face"
                               "<|im_end|>\n<|im_start|>user\n" + prompt.rstrip("\r\n") +
                               "<|im_end|>\n<|im_start|>assistant\n")
                    result, stats = generate(stage, remote, tokenizer.encode(message).ids,
                                             args.tokens, args.draft)
                    print(tokenizer.decode(result), file=sys.stderr if args.pipe else sys.stdout, flush=True)
                    emit(**stats)


if __name__ == "__main__":
    main()
