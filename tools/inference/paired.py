"""Run A on a Linux CUDA peer and B on the calling desktop CPU."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import time

from channel import exact, serve


class PeerClosed(EOFError):
    """Only transport failures can restart the peer."""


class PeerStream:
    def __init__(self, proc):
        self.proc = proc

    @staticmethod
    def _io(operation, *args):
        try:
            return operation(*args)
        except (EOFError, BrokenPipeError, ConnectionResetError) as error:
            raise PeerClosed("inference peer disconnected") from error

    def read(self, size):
        data = self._io(self.proc.stdout.read, size)
        if size and not data:
            raise PeerClosed("inference peer stopped before completion")
        return data

    def write(self, data):
        return self._io(self.proc.stdin.write, data)

    def flush(self):
        self._io(self.proc.stdin.flush)


class Conversation:
    def __init__(self, command, stage):
        self.command = command
        self.stage = stage
        self.stage.context = min(stage.context, 1024)
        self.proc = None

    def close(self):
        if self.proc is None:
            return
        proc, self.proc = self.proc, None
        with contextlib.suppress(OSError):
            proc.stdin.close()
        proc.stdout.close()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

    def run(self, requests, publish, finished):
        current = None
        restored = False
        started = 0
        while True:
            def control(tag, reader, writer):
                nonlocal current, restored, started
                n, = struct.unpack("!I", exact(reader, 4))
                if n > 16384:
                    raise ValueError("invalid event size")
                event = json.loads(exact(reader, n))
                if tag == b"ASK1":
                    if current is None:
                        current = next(requests, None)
                        if current is None:
                            writer.write(struct.pack("!I", 0))
                            writer.flush()
                            return False
                        restored = False
                        started = time.perf_counter()
                    payload = json.dumps(current).encode("ascii")
                    writer.write(struct.pack("!I", len(payload)) + payload)
                    writer.flush()
                elif tag == b"TOK1" and current is not None:
                    if not isinstance(event, list) or not 0 < len(event) <= current["count"] or any(
                            type(i) is not int or not 0 <= i < 49152 for i in event):
                        raise ValueError("invalid committed tokens")
                    publish(list(event))
                    current["prompt"].extend(event)
                    current["count"] -= len(event)
                elif tag == b"END1" and current is not None:
                    if current["count"] and current["prompt"][-1] != 2:
                        raise ValueError("premature termination")
                    finished(event, restored, time.perf_counter()-started)
                    current = None
                else:
                    raise ValueError("invalid control transition")
                return True

            self.proc = subprocess.Popen(self.command, stdin=-1, stdout=-1,
                                         env={**os.environ, "WEVIAR_TRAFFIC": "interactive"})
            try:
                stream = PeerStream(self.proc)
                serve(self.stage, stream, stream, control)
                if current is None and self.proc.wait(timeout=10) == 0:
                    return
                raise PeerClosed("peer stopped before completion")
            except PeerClosed:
                # Only restart pure inference. The known prompt plus all
                # already delivered tokens define the next greedy step.
                if current is None or restored:
                    raise
                restored = True
                if current["count"] == 0 or current["prompt"][-1] == 2:
                    finished({}, restored, time.perf_counter()-started)
                    current = None
            finally:
                self.close()


def ssh_command(config, folder, shard="a"):
    if not re.fullmatch(r"/[a-zA-Z0-9_./-]+", folder) or not re.fullmatch(r"[a-zA-Z0-9_]+", shard):
        raise ValueError("expected an absolute Linux experiment path without spaces")
    return ["ssh", "-T", "-o", "BatchMode=yes", "-F", str(config), "peer",
            f"cd {folder} && exec python3 -B -u pair_run.py run {shard} --pipe --interactive"]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--ssh-config", required=True, type=Path)
    p.add_argument("--remote-root", required=True)
    p.add_argument("--remote-shard", default="a")
    p.add_argument("--cpu-mib", type=int, help="fixed pool for FP32 parameters and KV")
    p.add_argument("--b", required=True, type=Path)
    p.add_argument("--tokenizer", required=True, type=Path)
    p.add_argument("--prompt", help="otherwise read one independent question per line")
    p.add_argument("--tokens", type=int, default=64)
    p.add_argument("--draft", type=int, default=0)
    p.add_argument("--reuse-prefix", action="store_true",
                   help="reuse exact input prefixes within the current connection")
    p.add_argument("--window", type=int, default=3)
    p.add_argument("--threads", type=int, default=4)
    p.add_argument("--json", action="store_true")
    args = p.parse_args()
    if not (0 < args.tokens < 1024 and 0 <= args.draft <= 16 and 1 <= args.window <= 4):
        p.error("invalid generation parameters")
    import torch
    from transformers import AutoTokenizer, TextStreamer
    from shards import Stage
    torch.set_num_threads(args.threads)
    tokenizer = AutoTokenizer.from_pretrained(args.tokenizer, local_files_only=True, trust_remote_code=False)
    stage = Stage(args.b, "b", cpu_mib=args.cpu_mib, context=1024)
    answer = []
    stream = TextStreamer(tokenizer, skip_special_tokens=True)

    def prompts():
        if not args.prompt and sys.stdin.isatty():
            print("已连接。每行输入一个问题，EOF 退出。", file=sys.stderr)
        for line in ([args.prompt] if args.prompt else sys.stdin):
            ids = tokenizer.apply_chat_template([{"role": "user", "content": line.rstrip("\r\n")}],
                                                tokenize=True, add_generation_prompt=True)
            if len(ids)+args.tokens > 1024:
                raise ValueError("prompt and output exceed 1024 tokens")
            yield dict(prompt=ids, count=args.tokens, draft=args.draft, window=args.window,
                       reuse=args.reuse_prefix)

    def publish(tokens):
        answer.extend(tokens)
        if not args.json:
            stream.put(torch.tensor(tokens))

    def finished(stats, restored, elapsed):
        if args.json:
            print(json.dumps(dict(ids=answer, text=tokenizer.decode(answer, skip_special_tokens=True),
                                  restored=restored, client_ms=round(elapsed*1000, 2),
                                  last_attempt=stats)), flush=True)
        else:
            stream.end()
        answer.clear()

    command = ssh_command(args.ssh_config, args.remote_root, args.remote_shard)
    Conversation(command, stage).run(prompts(), publish, finished)


if __name__ == "__main__":
    main()
