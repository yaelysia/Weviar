"""Causal, two-peer, greedy verification on one authenticated duplex stream.

A may send inputs ahead of B's feedback. B never commits a prediction unless
all preceding inputs match the already verified sequence. Rejected descendants
are drained without running the suffix. Only the caller publishes results.
"""
from collections import deque
from concurrent.futures import ThreadPoolExecutor
import json
import math
from statistics import median
import struct
import threading
from time import perf_counter as clock

from channel import exact
from model_profile import SMOL
from pair_gpu import BATCH, LIMIT, OUTPUT
from proposal import ranked
import row_codec

# Each peer checks the pair, role, context, activation width and vocabulary.
HELLO = struct.Struct("!4sc16sHHII")
FRAME = struct.Struct("!4sIIHHI")  # kind, sequence, generation, position, rows, payload bytes
RECEIPT = struct.Struct("!4sIIII")
SIZE = struct.Struct("!I")
EOS = SMOL.eos


def valid_ids(ids, profile=SMOL):
    return isinstance(ids, list) and all(type(i) is int and 0 <= i < profile.vocab for i in ids)


def token_struct(n, profile):
    code = "I" if profile.vocab > 65536 else "H"
    return struct.Struct(f"!{n}{code}")


def pack_ids(ids, profile=SMOL):
    return token_struct(len(ids), profile).pack(*ids)


def read_ids(reader, n, profile):
    wire = token_struct(n, profile)
    ids = list(wire.unpack(exact(reader, wire.size)))
    if not valid_ids(ids, profile):
        raise ValueError("token outside vocabulary")
    return ids


def write_json(writer, message):
    payload = json.dumps(message, separators=(",", ":"), allow_nan=False).encode("ascii")
    if len(payload) > 32768:
        raise ValueError("oversize control message")
    writer.write(SIZE.pack(len(payload)) + payload)
    writer.flush()


def read_json(reader, *, eof=False):
    first = reader.read(1)
    if not first and eof:
        return None
    if not first:
        raise EOFError("no control message")
    n, = SIZE.unpack(first + exact(reader, 3))
    if not 1 <= n <= 32768:
        raise ValueError("invalid control length")
    message = json.loads(exact(reader, n))
    if not isinstance(message, dict):
        raise ValueError("invalid control message")
    return message


def validate(plan, context=LIMIT, profile=SMOL):
    ids, count = plan["prompt"], plan["count"]
    if not ids or not valid_ids(ids, profile) or type(count) is not int or not 1 <= count <= context-len(ids):
        raise ValueError("invalid prompt or context limit")
    if plan["mode"] not in ("serial", "batch", "stream", "auto", "fork", "oracle"):
        raise ValueError("invalid policy")
    for key, lo, hi in (("skip", 0, len(ids)-1), ("depth", 1, 64), ("chunk", 1, OUTPUT),
                        ("window", 1, 8), ("prefill", 1, BATCH), ("merge", 1, OUTPUT)):
        if type(plan[key]) is not int or not lo <= plan[key] <= hi:
            raise ValueError(f"invalid {key}")
    if type(plan["prime"]) is not bool or type(plan["compact"]) is not bool:
        raise ValueError("invalid recovery or encoding flag")
    if plan.get("vote_codec", "full") not in ("auto", "full", "half", "q8"):
        raise ValueError("invalid vote encoding")
    if "future" in plan:
        if (plan["mode"] != "oracle" or not valid_ids(plan["future"], profile)
                or len(plan["future"]) > count):
            raise ValueError("reference inputs only allowed in oracle mode")
    if "support" in plan:
        if (plan["mode"] != "oracle" or not valid_ids(plan["support"], profile)
                or len(plan["support"]) > count):
            raise ValueError("extra embeddings only allowed in oracle mode")


def common_prefix(prev, prompt):
    n = 0
    for a, b in zip(prev, prompt[:-1], strict=False):
        if a != b:
            break
        n += 1
    return n


class Verifier:
    """B owns the target projection, the committed frontier and its KV."""
    def __init__(self, stage):
        self.stage = stage
        self.profile = getattr(stage, "profile", SMOL)
        self.partition = getattr(stage, "partition", None)
        self.row = self.profile.row + (8 if self.partition else 0)
        self.cached = []

    def _ready(self, reader, seq, epoch, pos, available, compact):
        """Only a complete, contiguous follower may join the current call."""
        head = reader.peek(FRAME.size)
        if head is None:
            return None
        tag, number, branch, start, n, size = FRAME.unpack_from(head)
        row = self.row
        if ((tag, number, branch, start) != (b"ROWS", seq, epoch, pos)
                or not 1 <= n <= available or not 3*(n*row//4) < size <= n*row
                or (not compact and size != n*row)):
            return None
        tokens = token_struct(n, self.profile)
        offset = FRAME.size + tokens.size
        frame = reader.peek(offset + size)
        if frame is None:
            return None
        ids = list(tokens.unpack_from(frame, FRAME.size))
        if not valid_ids(ids, self.profile):
            return None
        try:
            # Refinement may already have buffered several following rows.
            data = row_codec.decode(bytes(frame[offset:offset+size]), n, row)
        except ValueError:
            # Deliver earlier valid receipts before the normal parser rejects it.
            return None
        reader.read(offset + size)
        return ids, data

    def _ready_votes(self, reader, seq, epoch, pos, limit, data, codec):
        """Batch only the projection. Followers stay on the wire until their turn."""
        import vote_codec
        part = self.partition
        batch = [vote_codec.prepare(part, data, codec)]
        token = token_struct(1, self.profile)
        stride = FRAME.size + token.size + len(data)
        for i in range(1, limit):
            start, end = (i-1)*stride, i*stride
            head = reader.peek(start + FRAME.size)
            if head is None or FRAME.unpack_from(head, start) != (
                    b"ROWS", seq+i, epoch, pos+i, 1, len(data)):
                break
            frame = reader.peek(end)
            if frame is None or token.unpack_from(frame, start+FRAME.size)[0] >= self.profile.vocab:
                break
            try:
                batch.append(vote_codec.prepare(part, bytes(frame[end-len(data):end]), codec))
            except ValueError:
                break  # Reject the malformed follower only after ACKing valid rows.
        return vote_codec.decide_many(part, batch)

    def _refine(self, reader, writer, seq, epoch, pos, plan, previews):
        """Fetch one exact row without confusing its descendants with replies."""
        writer.write(RECEIPT.pack(b"MORE", seq, pos, 0, 0))
        writer.flush()
        queued = bytearray()
        for i in range(plan["depth"]+1):
            head = exact(reader, FRAME.size)
            tag, number, branch, start, n, size = FRAME.unpack(head)
            if tag == b"WIDE":
                if ((number, branch, start, n) != (seq, epoch, pos, 1)
                        or not 3*(self.row//4) < size <= self.row):
                    raise ValueError("invalid exact vote")
                row = row_codec.decode(bytes(exact(reader, size)), 1, self.row)
                reader.unread(queued)
                return row
            # Only later, already submitted, one-row votes may precede WIDE.
            # Reinsert them in order. No suffix work, ACK or publication here.
            if ((tag, number, branch, start, n) != (b"ROWS", seq+i+1, epoch, pos+i+1, 1)
                    or (size not in previews and not 3*(self.row//4) < size <= self.row)):
                raise ValueError("unexpected frame before refinement")
            queued += head
            queued += exact(reader, token_struct(1, self.profile).size + size)
        raise ValueError("excessive queue before refinement")

    def run(self, plan, reader, writer, publish):
        row = self.row
        prompt, limit, skip = plan["prompt"], plan["count"], plan["skip"]
        merge = min(plan.get("merge", 1), OUTPUT, plan["depth"])
        codec = plan.get("vote_codec", "full")
        previews, votes = {}, {}
        if codec != "full":
            if not self.partition:
                raise ValueError("vote preview requires split vocabulary")
            import vote_codec
            kinds = ("q8", "half") if codec == "auto" else (codec,)
            previews = {vote_codec.size(self.profile, kind): kind for kind in kinds}
        if merge > 1 or previews:
            from ready_rows import ReadyRows
            reader = ReadyRows(reader)
        merged_batches = merged_frames = peak_merge = 0
        if self.partition:
            # The projection shard owns no KV. Supply any missing inputs in
            # the request direction, before the decoder sends its first vote.
            self.partition.reset()
            rows = self.partition.supply(prompt + plan.get("support", []))
            if rows:
                writer.write(rows)
                writer.flush()
            skip = len(prompt)-1
        elif skip > common_prefix(self.cached, prompt):
            raise ValueError("unverified KV prefix")
        if not skip and not self.partition:
            self.stage.reset()
        self.cached = list(prompt[:skip])
        seq = epoch = 0
        pos = skip
        incoming = len(prompt)
        out = []
        rejected = False
        while True:
            tag, number, branch, start, n, size = FRAME.unpack(exact(reader, FRAME.size))
            done = len(out) == limit or (out and out[-1] == self.profile.eos)
            if number != seq:
                raise ValueError("invalid frame order")
            if tag == b"DONE":
                if not done or n or size or start != pos or branch != epoch:
                    raise ValueError("invalid end position")
                stats = read_json(reader)
                if merge > 1:
                    stats.update(merged_batches=merged_batches, merged_frames=merged_frames,
                                 peak_merge=peak_merge)
                return stats
            fork = tag == b"FORK"
            width = 1 if fork else n
            partial = previews.get(size) if tag == b"ROWS" and n == 1 else None
            if (tag not in (b"PREF", b"ROWS", b"FORK") or not 1 <= n <= BATCH or start+width > LIMIT
                    or (fork and (n != 2 or plan["mode"] != "fork"))
                    or (not partial and (not 3*(n*row//4) < size <= n*row
                                         or (not plan["compact"] and size != n*row)))):
                raise ValueError("invalid activation frame")
            ids = [] if tag == b"PREF" else read_ids(reader, n, self.profile)
            data = bytes(exact(reader, size))
            if not partial:
                data = row_codec.decode(data, n, row)
            tick = clock()
            result = []
            sizes = [width]
            if tag == b"PREF":
                if branch or start != pos or start+n > len(prompt) or out:
                    raise ValueError("noncontiguous prompt")
                result = self.stage.decide(pos, data, int(pos+n == len(prompt)))
                self.cached.extend(prompt[pos:pos+n])
                pos += n
            else:
                if not out or n > OUTPUT or start < len(prompt) or start+width >= len(prompt)+limit:
                    raise ValueError("invalid verification range")
                if branch == epoch+1 and rejected and not done:
                    epoch, rejected = branch, False
                    incoming = pos
                    if fork or ids[0] != out[-1]:
                        raise ValueError("repair did not resume at the verified token")
                # Count even discarded frames: a stale generation can drain
                # only its contiguous, already-in-flight tail.
                if branch != epoch or start != incoming or start+width > pos+plan["depth"]:
                    raise ValueError("invalid generation or speculative range")
                incoming += width
                if not rejected and not done:
                    if pos != start:
                        raise ValueError("invalid frontier")
                    if fork:
                        # Two mutually exclusive rows share one position. Only
                        # a row for the token B selected can enter the KV cache.
                        if ids[0] == ids[1]:
                            raise ValueError("identical fork inputs")
                        index = int(ids[1] == out[-1])
                        data = data[index*row:(index+1)*row]
                        ids, n = [ids[index]], 1
                        # Only the primary can have children in this epoch.
                        # The backup still earns a full target step right now.
                        rejected = bool(index)
                    # A prediction can be invalidated by the previous frame's
                    # last token before this frame even starts computation.
                    if ids[0] != out[-1]:
                        rejected = True
                    else:
                        if not fork and not partial and n < merge:
                            blocks = [data]
                            cap = min(merge, len(prompt)+limit-1-start)
                            while n < cap:
                                extra = self._ready(reader, seq+len(sizes), epoch, incoming,
                                                    cap-n, plan["compact"])
                                if extra is None:
                                    break
                                more, block = extra
                                blocks.append(block)
                                sizes.append(len(more))
                                ids.extend(more)
                                n += len(more)
                                incoming += len(more)
                            if len(sizes) > 1:
                                data = b"".join(blocks)
                                merged_batches += 1
                                merged_frames += len(sizes)-1
                                peak_merge = max(peak_merge, n)
                        if partial:
                            # A MORE request must never overtake another frame's
                            # ACK. Use a cached verdict only at the live frontier.
                            if seq not in votes:
                                cap = min(merge, len(prompt)+limit-1-start)
                                batch = self._ready_votes(reader, seq, epoch, start, cap, data, partial)
                                votes.update(enumerate(batch, seq))
                                if len(batch) > 1:
                                    merged_batches += 1
                                    peak_merge = max(peak_merge, len(batch))
                            else:
                                merged_frames += 1
                            decision = votes[seq]
                            if decision is None:
                                # Count the recomputation but not network wait
                                # as time spent computing on the verifier.
                                before = clock()
                                data = self._refine(reader, writer, seq, epoch, start, plan, previews)
                                tick += clock()-before
                                predictions = self.stage.decide(start, data, 1)
                            else:
                                predictions = [decision]
                        else:
                            predictions = self.stage.decide(start, data, n)
                        for j, token in enumerate(predictions):
                            result.append(token)
                            if token == self.profile.eos:
                                break
                            if j+1 < n and ids[j+1] != token:
                                rejected = True
                                break
                        self.cached.extend(ids[:len(result)])
                        pos += len(result)
            votes.pop(seq, None)  # Includes discarded descendants and frames after EOS.
            micros = round((clock()-tick)*1e6)
            if result:
                if not valid_ids(result, self.profile) or len(out)+len(result) > limit:
                    raise ValueError("invalid target prediction")
                out.extend(result)
            # Preserve original frame boundaries. After a mismatch or EOS the
            # remaining frames still receive empty receipts. Charge compute once.
            for width in sizes:
                part, result = result[:width], result[width:]
                extra = self.partition.supply(part) if self.partition else b""
                writer.write(RECEIPT.pack(b"ACK1", seq, start, len(part), micros)
                             + pack_ids(part, self.profile) + extra)
                writer.flush()
                if part:
                    publish(part)
                seq += 1
                start += width
                micros = 0


class Prefix:
    """A owns the prefix model, recoverable boundary rows and per-peer estimates."""
    def __init__(self, stage, lens=None):
        self.stage = stage
        self.profile = getattr(stage, "profile", SMOL)
        self.lens = lens
        self.cached = []
        self.partition = getattr(stage, "partition", None)
        self.row = self.profile.row + (8 if self.partition else 0)
        self.boundary = (None if self.partition else
                         bytearray(getattr(stage, "context", LIMIT) * self.profile.row))
        self.observed = 0
        self.rate = self.delay = self.guess_cost = None
        self.turn = self.service = None
        self.spacing = deque(maxlen=9)

    def run(self, plan, reader, writer, publish):
        # A single reader can unblock B's receipts during a large prefix or
        # write. All CUDA work and publication stay on the calling thread.
        inbox = ThreadPoolExecutor(max_workers=1)
        try:
            return _Request(self, plan, reader, writer, inbox).run(publish)
        except BaseException:
            # A consumer can reject a result while the reader is already
            # waiting for a speculative reply. Unblock it before joining.
            if hasattr(reader, "abort"):
                reader.abort()
            raise
        finally:
            inbox.shutdown(cancel_futures=True)


class _Request:
    """One ordered sequence. Each in-flight frame belongs to a particular path."""
    def __init__(self, owner, plan, reader, writer, inbox):
        self.a, self.plan = owner, plan
        self.reader, self.writer, self.inbox = reader, writer, inbox
        self.profile = owner.profile
        self.row = owner.row
        self.partition = owner.partition
        self.codec = self.plan.get("vote_codec", "full")
        self.agreement = .95
        if self.codec != "full" and not self.partition:
            raise ValueError("vote preview requires split vocabulary")
        self.writing = threading.Lock()
        self.token_bytes = token_struct(1, self.profile).size
        self.mode = plan["mode"]
        self.prompt = plan["prompt"]
        self.stop = len(self.prompt) + plan["count"] - 1
        self.future = plan.get("future")
        if (self.future is not None) != (self.mode == "oracle"):
            raise ValueError("only the benchmark supplies future proposals")

        self.stats = dict(frames=0, sent_bytes=0, received_bytes=0, prefix_us=0, suffix_us=0,
                          wait_us=0, write_us=0, predicted=0, wasted=0, discarded_frames=0, peak_rows=0,
                          rollbacks=0, lens_us=0, lens_rows=0, saved_bytes=0, forks=0, second_hits=0,
                          reused=plan["skip"], rebuilt=0, replayed=0, backoff=False)
        if self.partition:
            self.stats.update(previews=0, half_rows=0, refinements=0, refinement_bytes=0)
        self.seq = self.epoch = 0
        self.pending = deque()
        self.last_arrival = None
        self.rates = []
        # history ends in the last committed ID. Its KV is not committed until
        # the next target output. path also includes unverified descendants.
        self.history = self.prompt.copy()
        self.path = self.history.copy()
        self.pos = len(self.prompt)
        self.scores = {}
        self.fork = self.repair = None
        self.last_row = self.last_guess = None
        self.draft = (owner.lens or self.partition) if self.mode in ("auto", "stream", "fork") else None
        self.adaptive = self.mode in ("auto", "fork")
        self.late = 0
        self._check_cost()

    def _check_cost(self):
        a = self.a
        if self.partition or not (self.draft and self.adaptive and a.delay is not None and a.guess_cost is not None):
            return
        # The real target may return before even one proposal. Don't let a
        # slow CPU predictor delay mandatory input rows for the entire request.
        if a.delay < .6*a.guess_cost or (self.late >= 2 and self.stats["lens_rows"] < self.late):
            self.draft = None
            a.observed = 0
            self.stats["backoff"] = True

    def _capacity(self, frontier):
        """Budget speculative rows, never the mandatory one at frontier."""
        if self.mode == "serial" or self.stats["backoff"]:
            return 1
        depth = self.plan["depth"]
        if not self.adaptive:
            return depth
        delay, rate = self.a.delay, self.a.rate
        ahead = max(1, int(.85 * delay * rate / self.row)) if delay and rate else 3
        if not rate and self.a.turn and len(self.a.spacing) >= 2:
            # Local prefill has no long packet from which to learn bandwidth.
            # A train of real replies tells us how fast this end-to-end
            # pipeline drains. Use an unqueued turn to avoid self-inflation.
            interval = max(.0001, median(self.a.spacing))
            ahead = max(1, math.ceil(self.a.turn / interval))
        # Charge all rejected descendants. A short exploration allowance
        # prevents one early miss from making a good link look unusable.
        confirmed = max(0, frontier-len(self.prompt))
        credit = 4 + confirmed//2 - self.stats["wasted"]
        if self.partition:
            # Broaden only after observed progress. Once a stream is warm,
            # a whole bandwidth-delay product can be useful immediately.
            ramp = depth if len(self.a.spacing) >= 4 else confirmed
            # Leave the initial four probes available after a single lost
            # window. An early cold word should not serialize the sequence.
            credit += min(depth-1, ramp)
        elif not rate and self.stats["predicted"] <= self.stats["wasted"]:
            ahead = min(1, ahead)
        return min(depth, 1 + min(ahead, max(0, credit)))

    def _row_cost(self):
        # One unnecessary row competes with the correction on the same pipe.
        # Estimate its serialization time as a fraction of a feedback cycle.
        # Rate is measured in uncompressed row equivalents per second.
        if self.a.delay and self.a.rate:
            return min(1., self.row/(self.a.delay*self.a.rate))
        return 0.

    def _observe(self, start, data):
        self.last_guess = None
        self.last_row = data[-self.row:]
        if self.draft is not None and not self.partition:
            tick = clock()
            self.draft.observe(start, data)
            self.a.observed = start + len(data)//self.row
            self.stats["lens_us"] += round((clock()-tick)*1e6)

    def _receipt(self, number, branch, pos, n, sent, original):
        tag, got, start, length, micros = RECEIPT.unpack(exact(self.reader, RECEIPT.size))
        cost = 0
        if tag == b"MORE":
            if not original or (got, start, length, micros) != (number, pos, 0, 0):
                raise ValueError("unexpected request for full vote")
            data = row_codec.encode(original, self.row) if self.plan["compact"] else original
            frame = FRAME.pack(b"WIDE", number, branch, pos, 1, len(data)) + data
            with self.writing:
                self.writer.write(frame)
                self.writer.flush()
            cost = len(frame)
            tag, got, start, length, micros = RECEIPT.unpack(exact(self.reader, RECEIPT.size))
        if (tag, got, start) != (b"ACK1", number, pos) or length > min(n, OUTPUT):
            raise ValueError("invalid verification receipt")
        result = read_ids(self.reader, length, self.profile)
        inputs = self.partition.receive(self.reader, result) if self.partition else None
        now = clock()
        return (branch, pos, n, result, now-sent, micros/1e6), inputs, now, cost

    def _receive(self):
        tick = clock()
        ack, inputs, now, cost = self.pending.popleft().result()
        self.stats["wait_us"] += round((clock()-tick)*1e6)
        self.stats["received_bytes"] += RECEIPT.size + self.token_bytes*len(ack[3])
        if inputs is not None:
            self.partition.adopt(*inputs)
            self.stats["received_bytes"] += len(inputs[1])
            self.stats["cold_outputs"] += len(inputs[0])
        if cost:
            self.stats["refinements"] += 1
            self.stats["refinement_bytes"] += cost
            self.stats["received_bytes"] += RECEIPT.size
            self.stats["sent_bytes"] += cost
        self.stats["suffix_us"] += round(ack[5]*1e6)
        if self.partition and ack[3] and ack[5] and not cost:
            sample = ack[5]
            previous = self.a.service
            self.a.service = .8*previous + .2*sample if previous else sample
        if not self.a.rate and self.adaptive:
            if ack[2] == 1 and ack[3] and ack[0] == self.epoch:
                if self.last_arrival is not None:
                    self.a.spacing.append(now-self.last_arrival)
                self.last_arrival = now
                previous = self.a.turn
                self.a.turn = min(ack[4], previous*1.04) if previous else ack[4]
            else:
                self.last_arrival = None
        return ack

    def _vote_format(self):
        if self.codec != "auto":
            return self.codec
        # If the remote projection dominates a whole feedback turn, prioritize
        # cheap, easily merged raw votes. Shorter messages cannot save the
        # time spent scanning the remote matrix.
        if self.a.turn and self.a.service and self.a.turn < 4*self.a.service:
            return "full"
        # Unfamiliar words and ambiguous cold scores often arrive together.
        # Prefer a tighter bound rather than paying another round trip.
        if self.stats["refinements"] or self.agreement < .8:
            return "half"
        return "q8"

    def _submit(self, pos, ids, prefill=False, second=None):
        a, row, stats = self.a, self.row, self.stats
        tick = clock()
        if second is not None:
            # Evaluate the backup first. The primary overwrites its KV.
            backup = a.stage.prefix(pos, [second])
        reused = max(0, min(stats["replayed"]-pos, len(ids)))
        data = bytes(a.boundary[pos*row:(pos+reused)*row]) if reused else b""
        if reused < len(ids):
            data += a.stage.prefix(pos+reused, ids[reused:])
        stats["prefix_us"] += round((clock()-tick)*1e6)
        if len(data) != len(ids)*row:
            raise ValueError("wrong prefix width")
        if a.boundary is not None:
            a.boundary[pos*row:(pos+len(ids))*row] = data
        tag = b"PREF" if prefill else b"ROWS"
        wire_ids, raw = ids, data
        if second is not None:
            tag = b"FORK"
            wire_ids, raw = ids + [second], data + backup
        body = b"" if prefill else pack_ids(wire_ids, self.profile)
        payload = original = None
        codec = self._vote_format()
        if codec != "full" and not prefill and len(wire_ids) == 1:
            import vote_codec
            payload = vote_codec.encode(raw, self.profile, codec)
            if payload is not None:
                stats["previews"] += 1
                stats["half_rows"] += int(codec == "half")
                original = raw
        if payload is None:
            payload = row_codec.encode(raw, row) if self.plan["compact"] else raw
        stats["saved_bytes"] += len(raw) - len(payload)
        header = FRAME.pack(tag, self.seq, self.epoch, pos, len(wire_ids), len(payload))
        frame = header + body + payload
        sent = clock()
        with self.writing:
            self.writer.write(frame)
            self.writer.flush()
        stats["write_us"] += round((clock()-sent)*1e6)
        self.pending.append(self.inbox.submit(self._receipt, self.seq, self.epoch, pos, len(ids), sent, original))
        self.seq += 1
        stats["frames"] += 1
        stats["sent_bytes"] += len(frame)
        # The current row must be on its way to B before local guessing.
        self._observe(pos, data)

    def _init_cache(self):
        """Only confirmed scratch rows are reusable after transport loss."""
        a, plan, row = self.a, self.plan, self.row
        skip = plan["skip"]
        replay = common_prefix(a.cached, self.prompt) if plan.get("replay") else 0
        self.stats["replayed"] = replay
        if plan["prime"]:
            # B has confirmed these positions. A may have missed the last
            # receipts, or lost the entire worker. Rebuild only the deficit.
            kept = min(skip, common_prefix(a.cached, self.prompt))
            if not kept:
                a.stage.reset()
            a.observed = min(kept, a.observed)
            for pos in range(kept, skip, BATCH):
                end = min(skip, pos+BATCH)
                a.boundary[pos*row:end*row] = a.stage.prefix(pos, self.prompt[pos:end])
            self.stats["rebuilt"] = skip-kept
        elif skip > common_prefix(a.cached, self.prompt):
            raise ValueError("stale local KV prefix")
        elif not skip and not replay:
            a.stage.reset()
        a.observed = min(a.observed, skip)
        a.cached = list(self.prompt[:skip])
        # A new worker or previous serial request may have skipped draft KV.
        if self.draft:
            for i in range(a.observed, skip, BATCH):
                self._observe(i, bytes(a.boundary[i*row:min(i+BATCH, skip)*row]))

    def _prefill_progress(self, n, elapsed, worker):
        # A tiny final chunk tells us little about sustainable transfer rate.
        if n >= 8:
            self.rates.append(n * self.row / max(.000001, elapsed-worker))

    def _prefill(self):
        if self.partition:
            pos = self._local_prefill()
        else:
            self._init_cache()
            pos = self.plan["skip"]
        while pos < len(self.prompt) or len(self.pending) > 1:
            while pos < len(self.prompt) and len(self.pending) < self.plan["window"]:
                block = self.prompt[pos:pos+self.plan["prefill"]]
                self._submit(pos, block, True)
                pos += len(block)
            # Keep the last prompt block in flight. It can already be used
            # for predicting the first token before receiving B's reply.
            if pos == len(self.prompt) and len(self.pending) == 1:
                break
            _, _, n, result, elapsed, worker = self._receive()
            if result:
                raise ValueError("unexpected early prediction")
            self._prefill_progress(n, elapsed, worker)
        self.a.cached = self.prompt[:-1]
        s = self.stats
        s["prefill_bytes"] = s["sent_bytes"] + s["received_bytes"] + RECEIPT.size + self.token_bytes

    def _local_prefill(self):
        """A owns every attention layer. Only the final row needs a remote vote."""
        part, plan, a = self.partition, self.plan, self.a
        part.reset()
        keys, data = part.receive(self.reader, self.prompt + plan.get("support", []))
        part.adopt(keys, data)
        self.stats.update(cold_inputs=len(keys), cold_outputs=0, received_bytes=len(data))
        # Set a per-prompt prior, never using benchmark-only future IDs.
        distinct = set(self.prompt)
        cold = sum(1 for t in distinct if t in part.cache)
        self.agreement = max(.5, min(.95, 1-cold/len(distinct)))
        kept = common_prefix(a.cached, self.prompt)
        if not plan.get("replay") and not plan["prime"]:
            if plan["skip"] > kept:
                raise ValueError("stale decoder prefix")
            kept = plan["skip"]
        if not kept:
            a.stage.reset()
        self.stats["reused"] = kept
        self.stats["rebuilt"] = max(0, plan["skip"]-kept)
        a.cached = self.prompt[:kept]
        end = len(self.prompt)-1
        tick = clock()
        for start in range(kept, end, BATCH):
            a.stage._inputs(start, self.prompt[start:min(end, start+BATCH)])
        self.stats["prefix_us"] += round((clock()-tick)*1e6)
        return end

    def _predict(self):
        if self.last_guess is None:
            tick = clock()
            if self.mode == "fork" and hasattr(self.draft, "candidates"):
                self.last_guess = self.draft.candidates(self.last_row)
            else:
                self.last_guess = self.draft.guess(self.last_row)
            cost = clock()-tick
            self.stats["lens_us"] += round(cost*1e6)
            previous = self.a.guess_cost
            self.a.guess_cost = cost if previous is None else .8*previous + .2*cost
        return self.last_guess

    def _proposals(self, frontier, end, required):
        size = min(self.plan["chunk"], end-self.pos)
        if self.codec != "full":
            size = 1  # Defers at most depth-1 independent previews on a refinement.
        elif self.mode == "batch":
            size = min(OUTPUT, end-self.pos)
        elif self.draft and self.adaptive:
            # Each position has its own distribution. Don't skip the next
            # decision, or delay a mandatory row waiting for proposals.
            size = 1
        take = size - required
        if take <= 0:
            return [], None, False
        eos = self.profile.eos
        if self.future is not None:
            k = self.pos+required-len(self.prompt)
            guesses = self.future[k:k+take]
            if eos in guesses:
                guesses = guesses[:guesses.index(eos)]
            return guesses, None, False

        choices = ranked(self.path, take, eos=eos)
        used_lens, second = False, None
        cost = self._row_cost() if self.adaptive else 0.
        if not required and self.draft and self.last_row is not None and (self.adaptive or not choices):
            forecast = self._predict()
            token, confidence = forecast[:2]
            if self.partition:
                confidence = min(.99, max(.46, self.agreement))
            if (self.fork is None and len(forecast) == 4 and confidence >= .3 and forecast[3] <= .65
                    and cost < .25
                    and eos not in (token, forecast[2]) and end-self.pos >= 2):
                second = forecast[2]
                choices = [(token, min(.95, confidence + .25))]
                used_lens = True
            elif self.partition or (confidence >= .4 and (not choices or confidence > choices[0][1])):
                choices = [(token, confidence)] if token != eos else []
                used_lens = True

        # A later guess is useful only if its entire unconfirmed ancestry
        # survives. Scores are a scheduling heuristic, not a correctness test.
        strength = math.prod(self.scores[i] for i in range(frontier+1, self.pos))
        guesses = []
        for token, score in choices:
            strength *= score
            if self.adaptive and (score < .45 or strength < max(.33, cost)):
                break
            # Children of a fork depend on just its first ID.
            self.scores[self.pos+required+len(guesses)] = confidence if second is not None else score
            guesses.append(token)
        return guesses, second, used_lens

    def _fill(self, frontier):
        end = min(self.stop, frontier+self._capacity(frontier))
        while self.repair is None and self.pos < end:
            if self.pending and (self.mode == "batch" or self.pending[0].done()):
                break
            if len(self.pending) >= self.plan["depth"]+1:
                break  # bound stale receipts even across multiple repairs
            required = int(self.pos < len(self.path))
            guesses, second, used_lens = self._proposals(frontier, end, required)
            if not required and self.pending and self.pending[0].done():
                if self.draft and self.adaptive and self.last_guess is not None:
                    self.late += 1
                break
            block = self.path[self.pos:] + guesses
            if not block:
                break
            self.path.extend(guesses)
            self.stats["lens_rows"] += int(used_lens and bool(guesses))
            self.stats["predicted"] += len(guesses)
            if second is not None:
                self.fork = (self.pos, second)
                self.stats["forks"] += 1
                self.stats["predicted"] += 1
                self.stats["wasted"] += 1
            self._submit(self.pos, block, second=second)
            self.pos += len(block)
            self.stats["peak_rows"] = max(self.stats["peak_rows"], self.pos-frontier)

    def _adopt_second(self, idx, token):
        # B already has the right row. Repair A locally without a second
        # network turn. A matching descendant ID would still have the wrong KV.
        self.path[idx] = token
        self.stats["wasted"] += self.pos - idx - 1
        self.pos = idx+1
        del self.path[self.pos:]
        self.repair = idx
        tick = clock()
        row = self.a.stage.prefix(idx, [token])
        self.stats["prefix_us"] += round((clock()-tick)*1e6)
        self.a.boundary[idx*self.row:(idx+1)*self.row] = row
        self._observe(idx, row)
        self.stats["second_hits"] += 1

    def _feedback(self, elapsed, worker):
        sample = max(0, elapsed-worker)
        delay = self.a.delay
        # Don't let queued work inflate its own send window.
        if not delay or sample < delay:
            self.a.delay = sample
        elif not self.pending:
            self.a.delay = .8*delay + .2*sample
        if not self.pending:
            self._check_cost()

    def _commit(self, start, n, result, publish):
        if start != len(self.history)-1 or not result:
            raise ValueError("receipt skipped a committed input")
        eos = self.profile.eos
        mismatch = False
        for j, token in enumerate(result):
            idx = start+j+1
            if token == eos and j+1 < len(result):
                raise ValueError("prediction past EOS")
            if self.fork and idx == self.fork[0]:
                if token == self.fork[1]:
                    self._adopt_second(idx, token)
                self.fork = None
            if self.partition and self.adaptive and idx < len(self.path):
                # Count only verified ancestors. A cold miss invalidates its
                # descendants, but supplies no evidence about their accuracy.
                self.agreement += .06*(int(self.path[idx] == token)-self.agreement)
            if idx < len(self.path) and self.path[idx] != token:
                if j+1 < len(result):
                    raise ValueError("unverified token after divergence")
                mismatch = True
        if len(result) < n and not mismatch and result[-1] != eos:
            raise ValueError("partial verification")
        self.history.extend(result)
        self.a.cached.extend(self.path[start:start+len(result)])
        publish(result)

        if start == self.repair:
            # This receipt is for B's chosen second row, not a stale child.
            if result[-1] != eos and len(self.history)-1 < self.stop:
                self.epoch += 1
            self.repair = None
            self.scores.clear()
        if mismatch or result[-1] == eos:
            self.stats["wasted"] += self.pos - (len(self.history)-1)
            if result[-1] != eos:
                self.epoch += 1
                self.stats["rollbacks"] += 1
            self.path = self.history.copy()
            self.pos = len(self.history)-1
            self.last_row = self.fork = None
            self.scores.clear()
        elif len(self.path) < len(self.history):
            self.path.append(self.history[-1])

    def run(self, publish):
        started = clock()
        self._prefill()
        while True:
            frontier = len(self.history)-1
            first = frontier == len(self.prompt)-1
            done = (not first and self.history[-1] == self.profile.eos) or frontier >= self.stop
            if done and not self.pending:
                break
            if not done:
                self._fill(frontier)
            branch, start, n, result, elapsed, worker = self._receive()
            if branch != self.epoch or done:
                if result:
                    raise ValueError("stale output after invalidation")
                self.stats["discarded_frames"] += 1
                continue
            if first:
                if start+n != len(self.prompt) or len(result) != 1:
                    raise ValueError("invalid final prefill receipt")
                self._prefill_progress(n, elapsed, worker)
                if self.rates:
                    self.a.rate = max(self.rates)
                self.stats["first_us"] = round((clock()-started)*1e6)
                start, n = frontier, 1
            elif n == 1:
                self._feedback(elapsed, worker)
            self._commit(start, n, result, publish)

        s = self.stats
        s["elapsed_us"] = round((clock()-started)*1e6)
        s["decode_bytes"] = s["sent_bytes"] + s["received_bytes"] - s["prefill_bytes"]
        self.writer.write(FRAME.pack(b"DONE", self.seq, self.epoch, len(self.history)-1, 0, 0))
        write_json(self.writer, s)
        return s
