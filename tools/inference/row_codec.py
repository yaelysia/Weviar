"""Independent, lossless FP32 activation frames for the two-stage experiment.

The low three bytes carry nearly full entropy. Code only the sign and upper
exponent bits in the fourth byte. An exact raw length denotes an uncoded
frame, so the surrounding protocol must supply both row and byte counts.
"""
import zlib

from model_profile import QWEN
from pair_gpu import BATCH, ROW

WIDTHS = (ROW, QWEN.row, ROW+8, QWEN.row+8)  # optional local token and logit


def encode(data: bytes, row_bytes: int = ROW) -> bytes:
    if type(row_bytes) is not int or row_bytes not in WIDTHS:
        raise ValueError("unknown activation row width")
    n, tail = divmod(len(data), row_bytes)
    if tail or not 1 <= n <= BATCH:
        raise ValueError("invalid activation frame")
    stream = zlib.compressobj(1, zlib.DEFLATED, 15, 8, zlib.Z_HUFFMAN_ONLY)
    high = stream.compress(data[3::4]) + stream.flush()
    if len(high) >= len(data) // 4:
        return data
    return b"".join((data[::4], data[1::4], data[2::4], high))


def decode(data: bytes, n: int, row_bytes: int = ROW) -> bytes:
    if type(row_bytes) is not int or row_bytes not in WIDTHS:
        raise ValueError("unknown activation row width")
    if type(n) is not int or not 1 <= n <= BATCH:
        raise ValueError("invalid activation count")
    if len(data) == n * row_bytes:
        return data
    count = n * row_bytes // 4
    if not 3*count < len(data) < 4*count:
        raise ValueError("invalid activation length")
    stream = zlib.decompressobj()
    try:
        high = stream.decompress(data[3*count:], count+1)
    except zlib.error as exc:
        raise ValueError("invalid activation coding") from exc
    if len(high) != count or not stream.eof or stream.unused_data or stream.unconsumed_tail:
        raise ValueError("incomplete or oversized activation stream")
    raw = bytearray(n * row_bytes)
    raw[::4] = data[:count]
    raw[1::4] = data[count:2*count]
    raw[2::4] = data[2*count:3*count]
    raw[3::4] = high
    return bytes(raw)


def selftest():
    # Every high byte occurs equally often. Framing must fall back to raw.
    for row in (QWEN.row, ROW):
        noisy = b"".join(bytes((0, 1, 2, i % 256)) for i in range(row))
        assert encode(noisy, row) == noisy == decode(noisy, 4, row)
        raw = b"\x15\x7f\x80\x3f" * (BATCH * row // 4)
        packed = encode(raw, row)
        assert len(packed) < len(raw) and decode(packed, BATCH, row) == raw
    low = bytes(3 * ROW // 4)
    frame = encode(bytes(ROW))
    for bad in (low, low+b"bad", bytes(ROW+1), frame[:-1], frame+b"x", frame+zlib.compress(b""),
                low+zlib.compress(bytes(ROW//4-1)), low+zlib.compress(bytes(BATCH*ROW))):
        try:
            decode(bad, 1)
        except ValueError:
            continue
        raise AssertionError("accepted malformed activation")


if __name__ == "__main__":
    selftest()
