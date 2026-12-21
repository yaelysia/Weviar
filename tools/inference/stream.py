"""Interactive two-stage inference. Run a local or Weviar SSH worker, in either direction."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import threading
from time import perf_counter as clock

# Embedded Windows Python does not include the script directory by default.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from channel import deadline, exact
from flow import (HELLO, LIMIT, Prefix, Verifier, common_prefix, read_json, validate,
                  write_json)
from model_profile import SMOL, QWEN


def engine(stage, lens=None):
    return Prefix(stage, lens) if stage.role == "a" else Verifier(stage)


def hello(stage):
    p = getattr(stage, "profile", SMOL)
    tag = b"WVV3" if getattr(stage, "partition", None) else b"WVS4"
    return HELLO.pack(tag, stage.role.encode(), stage.pair, getattr(stage, "context", LIMIT),
                      p.width, p.vocab, p.eos)


def serve(stage, reader, writer, lens=None, *, standby=False):
    worker = engine(stage, lens)
    writer.write(hello(stage))
    writer.flush()
    if standby:
        from standby import retain
        return retain(worker, requests)
    requests(worker, reader, writer)


def requests(worker, reader, writer):
    while True:
        plan = read_json(reader, eof=True)
        if plan is None:
            return
        validate(plan, getattr(worker.stage, "context", LIMIT), worker.profile)
        worker.run(plan, reader, writer, lambda tokens: None)


class PeerClosed(Exception):
    """Only transport failures permit the session to replace a worker."""


class Exchange:
    """Bound idle time, including a blocked write, independently of answer length."""
    def __init__(self, proc, timeout, resume=False, spare=None):
        self.proc, self.timeout = proc, timeout
        self.finished = threading.Event()
        self.sent = self.received = 0
        self.resume, self.retained = resume, None
        self.spare = spare
        self.reading = self.switched = False
        self.progress = None
        self.gap = 0
        self.probes = 0
        self.probing = threading.Event()

    def __enter__(self):
        self.activity = clock()
        self.watch = threading.Thread(target=self._expire, daemon=True)
        self.watch.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self.finished.set()
        # A completed request must not wait for a stalled spare. Only a
        # transport failure can still use a successful in-flight probe.
        if exc_type is not PeerClosed and self.probing.is_set():
            self._discard_spare()
        self.watch.join()

    def _discard_spare(self):
        # A partial probe response cannot be mistaken for a handover receipt.
        spare, self.spare = self.spare, None
        if spare is not None:
            with contextlib.suppress(OSError):
                spare.kill()

    def abort(self):
        # Do not close a buffered reader owned by a pending receipt thread.
        with contextlib.suppress(OSError):
            self.proc.kill()

    def committed(self):
        now = clock()
        if self.progress is not None:
            self.gap = max(now-self.progress, .8*self.gap)
        self.progress = now

    def _expire(self):
        while not self.finished.is_set():
            activity = self.activity
            age = clock() - activity
            remaining = self.timeout - age
            if remaining <= 0:
                self.abort()
                return
            if self.spare is not None and self.probes < 2:
                # Do not interrupt model loading, long prefill or ordinary
                # compute. Check only an idle read after verified progress.
                limit = max(.75, 3*self.gap)
                if (self.progress is not None and self.reading
                        and age >= limit and clock()-self.progress >= limit):
                    from standby import responsive
                    spare = self.spare
                    self.probing.set()
                    if self.finished.is_set():
                        self.probing.clear()
                        return
                    self.probes += 1
                    ok = responsive(spare, timeout=min(remaining, 2))
                    self.probing.clear()
                    if not ok:
                        self._discard_spare()
                    elif self.reading and self.activity == activity and not self.finished.is_set():
                        self.switched = True
                        self.abort()
                        return
                    continue
                remaining = min(remaining, max(.1, limit-age))
            self.finished.wait(remaining)

    def read(self, n):
        if self.resume:
            # The resume request and the first computation travel together.
            # Consume the retained frontier before the first new frame.
            from standby import retained
            self.resume = False
            self.retained = retained(self)
            if self.retained > LIMIT:
                raise ValueError("worker resumed outside its KV pool")
        try:
            stream = self.proc.stdout
            self.reading = True
            data = getattr(stream, "read1", stream.read)(n)
        except (EOFError, OSError) as e:
            raise PeerClosed from e
        finally:
            self.reading = False
        if n and not data:
            raise PeerClosed("peer stopped during inference")
        self.received += len(data)
        self.activity = clock()
        return data

    def read_nowait(self, n):
        from ready_rows import read_nowait
        try:
            data = read_nowait(self.proc.stdout, n)
        except (OSError, EOFError) as e:
            raise PeerClosed from e
        if data:
            self.received += len(data)
            self.activity = clock()
        return data

    def write(self, buf):
        view = memoryview(buf)
        try:
            while view:
                n = self.proc.stdin.write(view[:8192])
                if not n:
                    raise PeerClosed("short write")
                self.sent += n
                self.activity = clock()
                view = view[n:]
        except (EOFError, OSError) as e:
            raise PeerClosed from e

    def flush(self):
        try:
            self.proc.stdin.flush()
            self.activity = clock()
        except (EOFError, OSError) as e:
            raise PeerClosed from e


class Session:
    """Commit to the local consumer once. A worker can be replaced between frames."""
    def __init__(self, stage, launch, *, lens=None, timeout=120, reserve=None):
        self.worker = engine(stage, lens)
        self.remote = "b" if stage.role == "a" else "a"
        self.launch = launch
        self.reserve = reserve
        self.spare = None
        self.prepare_ms = 0
        self.proc = None
        self.timeout = timeout
        self.previous = []

    @staticmethod
    def _stop(proc):
        if proc is not None:
            with contextlib.suppress(OSError):
                proc.stdin.close()
            with contextlib.suppress(OSError):
                proc.stdout.close()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()

    def close(self):
        self._stop(self.spare)
        self._stop(self.proc)
        self.spare = self.proc = None
        self.previous = []

    def connect(self):
        self.close()
        self.prepare_ms = 0
        self.proc = self.launch()
        try:
            # Authenticate the spare while the first SSH command loads the
            # model. The spare receives no inputs until the handshake finishes.
            if self.reserve:
                with contextlib.suppress(OSError):
                    self.spare = self.reserve()
            with deadline(self.proc, self.timeout):
                data = exact(self.proc.stdout, HELLO.size)
            magic, role, pair, context, *shape = HELLO.unpack(data)
            p = self.worker.profile
            if (magic != hello(self.worker.stage)[:4] or role != self.remote.encode() or pair != self.worker.stage.pair
                    or shape != [p.width, p.vocab, p.eos]
                    or not 1 <= context <= LIMIT):
                raise ValueError("wrong peer role, partition or protocol")
            self.context = min(context, getattr(self.worker.stage, "context", LIMIT))
            if self.reserve:
                from standby import prepare
                started = clock()
                if not prepare(self.proc, self.spare, self.timeout):
                    self._stop(self.spare)
                    self.spare = None
                    print("备用 SSH 不可用，本次保留主通道。", file=sys.stderr)
                self.prepare_ms = round((clock()-started)*1000, 2)
        except BaseException:
            self.close()
            raise

    def generate(self, prompt, count, *, mode="auto", depth=8, chunk=2, window=3, prefill=64,
                 reuse=False, on_tokens=None, future=None, compact=True, merge=1, vote_codec="full"):
        if vote_codec != "full" and not self.worker.partition:
            raise ValueError("vote preview requires split vocabulary")
        if self.proc is None:
            self.connect()
        result, points, attempts = [], [], []
        retained = None
        traffic = []
        start = clock()

        def publish(ids):
            if on_tokens is not None:
                on_tokens(list(ids))
            result.extend(ids)
            points.append((clock(), len(result)))
            link.committed()

        # At most one warm replacement and one rebuild on the original
        # authenticated peer, even if the spare fails during the handover.
        for attempt in range(3):
            ids = prompt + result
            warm = attempt == 1 and self.spare is not None and self.spare.poll() is None
            if warm:
                self.proc, self.spare = self.spare, None
            elif attempt:
                self.connect()
            if attempt and (warm or self.remote == "a"):
                # Only B decides outputs. It must have processed every token
                # already committed here. A can reconstruct missing KV from IDs.
                # Without an output we don't assume the request reached B.
                skip = common_prefix(self.worker.cached, ids)
                if warm and not result:
                    skip = 0
            else:
                skip = common_prefix(self.previous, ids) if reuse else 0
            plan = dict(prompt=ids, count=count-len(result), mode=mode, depth=depth,
                        chunk=chunk, window=window, prefill=prefill, skip=skip, compact=compact, merge=merge,
                        prime=bool(attempt and skip and self.remote == "a"))
            if self.worker.partition:
                plan["vote_codec"] = vote_codec
            if future is not None:
                plan["future"] = future[len(result):]
                if getattr(self.worker.stage, "partition", None):
                    # Both shards know which additional input rows to stage
                    # for this control. B does not receive their order.
                    plan["support"] = sorted(set(plan["future"]))
            validate(plan, self.context, self.worker.profile)
            if (mode == "oracle") != (future is not None):
                raise ValueError("only oracle measurements require future inputs")
            try:
                # A benchmark can hand A the answer as a proposal. B's decision
                # function never takes a reference, only target-model activations.
                remote_plan = plan.copy()
                if self.remote == "b":
                    remote_plan.pop("future", None)
                    if attempt and not warm:
                        plan["replay"] = True
                link = Exchange(self.proc, self.timeout, warm, self.spare)
                traffic.append(link)
                try:
                    with link:
                        if warm:
                            link.write(b"R")
                        write_json(link, remote_plan)
                        stats = self.worker.run(plan, link, link, publish)
                finally:
                    if self.spare is not None and link.spare is None:
                        self._stop(self.spare)
                        self.spare = None
                retained = link.retained
                if not result or (len(result) != count and result[-1] != self.worker.profile.eos):
                    raise ValueError("peer ended without completing the request")
                attempts.append(stats)
                self.previous = (prompt + result)[:-1]
                break
            except PeerClosed:
                # Do not wait for an obsolete SSH command to exit while its
                # remote worker is waiting for the new transport to attach.
                if self.proc.poll() is None:
                    with contextlib.suppress(OSError):
                        self.proc.kill()
                self._stop(self.proc)
                self.proc = None
                self.previous = []
                attempts.append(None)
                if len(result) == count or (result and result[-1] == self.worker.profile.eos):
                    self.close()
                    break
                if attempt and not warm:
                    self.close()
                    raise
            except BaseException:
                self.close()
                raise
        gaps = [b[0]-a[0] for a, b in zip(points, points[1:], strict=False)]
        return dict(ids=result, generated=len(result), first_ms=round((points[0][0]-start)*1000, 2),
                    last_ms=round((points[-1][0]-start)*1000, 2),
                    total_ms=round((clock()-start)*1000, 2),
                    worst_gap_ms=round(max(gaps, default=0)*1000, 2),
                    commits=[[n, round((at-start)*1000, 2)] for at, n in points],
                    recoveries=len(attempts)-1, stats=attempts[-1],
                    retained_rows=retained,
                    probes=sum(io.probes for io in traffic), switched=any(io.switched for io in traffic),
                    session_bytes=sum(io.sent+io.received for io in traffic))


def load_stage(path, role, backend, mib, threads, lens_path=None, kernel=None, context=LIMIT):
    if not 1 <= threads <= 32:
        raise ValueError("invalid CPU thread count")
    for var in ("OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS", "OMP_NUM_THREADS"):
        os.environ[var] = str(threads)
    if mib is not None and not 1 <= mib <= 2048:
        raise ValueError("invalid memory budget")
    if lens_path and role != "a":
        raise ValueError("the proposal head belongs at A")
    if backend in ("cuda", "avx"):
        from pair_gpu import _header, check_context
        check_context(context)
        with (Path(path) / "stage.safetensors").open("rb") as source:
            split = _header(source)["__metadata__"].get("projection") == "split"
        if split:
            if lens_path:
                raise ValueError("the local vocabulary already supplies the draft")
            if kernel is None:
                ext = ".dll" if sys.platform == "win32" else ".so"
                kernel = Path(__file__).resolve().with_name("lite_avx" + ext)
            from vocabulary import load
            return load(path, role, backend, mib, threads, kernel, context), None
    if mib is None:
        from pair_gpu import profile_of
        from placement import default_mib
        with (Path(path) / "stage.safetensors").open("rb") as source:
            mib = default_mib(profile_of(source), backend if backend in ("avx", "cuda") else "cpu", role)
    if backend == "cuda":
        from placement import Stage
        stage = Stage(path, role, mib=mib, context=context)
    elif backend == "avx":
        from lite import Stage
        if kernel is None:
            ext = ".dll" if sys.platform == "win32" else ".so"
            kernel = Path(__file__).resolve().with_name("lite_avx" + ext)
        stage = Stage(path, role, cpu_mib=mib, kernel=kernel, threads=threads, context=context)
    else:
        if backend == "torch":
            import torch
            from placement import CPUStage as Stage
            torch.set_num_threads(threads)
        else:
            from lite import Stage
        stage = Stage(path, role, cpu_mib=mib, context=context)
    if not lens_path:
        return stage, None
    try:
        from proposal_lens import load_lens
        layers = stage.layers if hasattr(stage, "layers") else stage.stage.model.layers
        lens = load_lens(lens_path, cut=len(layers), stage=stage, kernel=kernel, threads=threads)
    except BaseException:
        stage.close()
        raise
    return stage, lens


def worker_command(role, *, path, backend, mib=None, threads=2, ssh_config=None,
                   remote_root=None, lens=None, context=LIMIT, lens_avx=False):
    if (role not in ("a", "b") or backend not in ("avx", "cuda", "numpy", "torch")
            or type(threads) is not int or type(context) is not int
            or (mib is not None and type(mib) is not int)):
        raise ValueError("invalid worker configuration")
    args = ["worker", "--role", role, "--stage", str(path), "--backend", backend,
            "--threads", str(threads), "--context", str(context)]
    if mib is not None:
        args.extend(["--mib", str(mib)])
    if lens:
        args.extend(["--lens", str(lens)])
    if lens_avx:
        args.append("--lens-avx")
    if not ssh_config:
        return [sys.executable, "-B", "-u", str(Path(__file__).resolve()), *args]
    # No remote command, arbitrary PATH, or filename from a network frame.
    if (not remote_root or not re.fullmatch(r"(?:[A-Za-z]:)?/[\w./-]+", remote_root)
            or ".." in remote_root.split("/")
            or any(not re.fullmatch(r"[\w.][\w./-]*", field) or ".." in field.split("/")
                   for field in (str(path), str(lens or ".")))):
        raise ValueError("expected an absolute peer directory and simple shard names")
    if remote_root[1:2] == ":":
        for flag in ("--stage", "--lens"):
            if flag in args:
                i = args.index(flag)+1
                args[i] = f"{remote_root}/{args[i]}"
        command = f"{remote_root}/py/python.exe -B -u {remote_root}/stream.py "
    else:
        command = f"cd {remote_root} && exec python3 -B -u stream.py "
    return ["ssh", "-T", "-o", "BatchMode=yes", "-F", str(ssh_config), "peer",
            command + " ".join(args)]


def launch(command):
    return subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            env={**os.environ, "WEVIAR_TRAFFIC": "interactive"})


def add_stage_args(p):
    p.add_argument("--role", choices=("a", "b"), default="b")
    p.add_argument("--stage", type=Path, required=True)
    backends = ("cuda", "torch", "numpy", "avx")
    p.add_argument("--backend", choices=backends, default="numpy")
    p.add_argument("--kernel", type=Path, help="local AVX kernel built from lite_avx.c")
    p.add_argument("--threads", type=int, default=2)
    p.add_argument("--mib", type=int)
    p.add_argument("--context", type=int, default=LIMIT, help="local KV positions")
    p.add_argument("--lens")
    p.add_argument("--lens-avx", action="store_true", help="use the local AVX kernel for CPU drafting")
    p.add_argument("--peer-stage")
    p.add_argument("--peer-backend", choices=backends, default="numpy")
    p.add_argument("--peer-mib", type=int)
    p.add_argument("--peer-threads", type=int, help="override peer CPU parallelism")
    p.add_argument("--peer-context", type=int, default=LIMIT)
    p.add_argument("--peer-lens")
    p.add_argument("--peer-lens-avx", action="store_true")
    p.add_argument("--standby", action="store_true",
                   help="pre-open a second SSH session to the same Linux worker for one handover")
    p.add_argument("--ssh-config", type=Path)
    p.add_argument("--remote-root")
    p.add_argument("--depth", type=int, default=8)
    p.add_argument("--chunk", type=int, default=2)
    p.add_argument("--merge", type=int, default=4, help="max ready decode rows to verify together")
    p.add_argument("--raw", action="store_true", help="disable lossless row packing for comparison")
    p.add_argument("--vote-codec", choices=("auto", "full", "half", "q8"), default="full",
                   help="disjoint tables only. Refine ambiguous score intervals in FP32")
    p.add_argument("--reuse-prefix", action="store_true")


@contextlib.contextmanager
def open_stage(args):
    if args.lens_avx and not args.kernel:
        ext = ".dll" if sys.platform == "win32" else ".so"
        args.kernel = Path(__file__).resolve().with_name("lite_avx" + ext)
    stage, lens = load_stage(args.stage, args.role, args.backend, args.mib, args.threads,
                             args.lens, args.kernel, args.context)
    with contextlib.closing(stage), (contextlib.closing(lens) if lens else contextlib.nullcontext()):
        yield stage, lens


@contextlib.contextmanager
def open_session(args, wrap=None):
    if not args.peer_stage or bool(args.remote_root) != bool(args.ssh_config):
        raise ValueError("supply --peer-stage and, for SSH, both --remote-root and --ssh-config")
    if args.standby and not (args.ssh_config and args.remote_root.startswith("/")):
        raise ValueError("standby requires a Linux SSH peer")
    with open_stage(args) as (stage, lens):
        cmd = worker_command("a" if args.role == "b" else "b", path=args.peer_stage,
                             backend=args.peer_backend, mib=args.peer_mib,
                             threads=args.threads if args.peer_threads is None else args.peer_threads,
                             ssh_config=args.ssh_config, remote_root=args.remote_root,
                             lens=args.peer_lens, context=args.peer_context,
                             lens_avx=args.peer_lens_avx)
        def start(spare=False):
            command = cmd
            if args.standby:
                command = [*cmd[:-1], cmd[-1] + (" --join" if spare else " --standby")]
            proc = launch(command)
            return wrap(proc) if wrap else proc
        reserve = (lambda: start(True)) if args.standby else None
        with contextlib.closing(Session(stage, start, lens=lens, reserve=reserve)) as session:
            session.connect()
            yield session


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("action", choices=("run", "worker"))
    p.add_argument("--join", action="store_true", help=argparse.SUPPRESS)
    add_stage_args(p)
    p.add_argument("--prompt")
    p.add_argument("--tokens", type=int, default=64)
    p.add_argument("--mode", choices=("serial", "batch", "stream", "auto", "fork"), default="auto")
    p.add_argument("--tokenizer")
    p.add_argument("--json", action="store_true")
    args = p.parse_args()
    if args.join:
        if args.action != "worker" or args.standby:
            p.error("invalid standby role")
        from standby import join
        return join()
    if args.action == "worker":
        with open_stage(args) as (stage, lens):
            return serve(stage, sys.stdin.buffer, sys.stdout.buffer, lens, standby=args.standby)
    if not args.tokenizer:
        p.error("run needs --tokenizer")
    if not sys.stdout.isatty():
        sys.stdout.reconfigure(encoding="utf-8")
    from tokenizers import Tokenizer
    tokenizer = Tokenizer.from_file(str(Path(args.tokenizer)/"tokenizer.json"))
    with open_session(args) as session:
        profile = session.worker.profile
        if tokenizer.token_to_id("<|im_end|>") != profile.eos:
            p.error("tokenizer does not match the model")
        system = ("You are Qwen, created by Alibaba Cloud. You are a helpful assistant."
                  if profile == QWEN else "You are a helpful AI assistant named SmolLM, trained by Hugging Face")
        if args.prompt is None and sys.stdin.isatty():
            print("已就绪。每行输入一个问题，EOF 退出。", file=sys.stderr)
        for line in ([args.prompt] if args.prompt is not None else sys.stdin):
            line = line.rstrip("\r\n")
            # Single-turn chat formatting for the two pinned local tokenizers.
            text = ("<|im_start|>system\n" + system + "<|im_end|>\n<|im_start|>user\n"
                    + line + "<|im_end|>\n<|im_start|>assistant\n")
            ids = tokenizer.encode(text, add_special_tokens=False).ids
            output = []
            shown = ""
            def publish(tokens, output=output):
                nonlocal shown
                output.extend(tokens)
                decoded = tokenizer.decode(output).rstrip("\ufffd")
                if decoded.startswith(shown):
                    print(decoded[len(shown):], end="", flush=True)
                    shown = decoded
            result = session.generate(ids, args.tokens, mode=args.mode, depth=args.depth,
                                      chunk=args.chunk, reuse=args.reuse_prefix, compact=not args.raw, merge=args.merge,
                                      vote_codec=args.vote_codec,
                                      on_tokens=None if args.json else publish)
            if args.json:
                print(json.dumps(dict(result, text=tokenizer.decode(result["ids"])),
                                 ensure_ascii=False), flush=True)
            else:
                print(flush=True)


if __name__ == "__main__":
    main()
