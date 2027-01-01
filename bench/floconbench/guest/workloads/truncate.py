"""Truncate and delete: a file of many small blocks is cut in half, then removed.

Each 4 KiB write is at its own 8 KiB offset, so no two pages touch: the writeback cache cannot
merge them, and each write is a block of its own. A cut at the start of a block covers every
block past it whole, so it erases their rows and rewrites none. The time of each step, and the
peak memory of the storage process while it plans the cut, are what this measures.
"""

from __future__ import annotations

import hashlib
import os
from pathlib import Path

from ..context import Context

PIECE = 4096
STRIDE = 8192
READ = 1 << 20
HOLE = bytes(STRIDE - PIECE)


def piece(index: int) -> bytes:
    """4 KiB, different for each index: the index, repeated."""
    return index.to_bytes(8, "little") * (PIECE // 8)


def expected(kept: int) -> str:
    """The SHA-256 of the file after a cut to `kept` writes: each kept piece, then the hole after it."""
    digest = hashlib.sha256()
    for index in range(kept):
        digest.update(piece(index))
        digest.update(HOLE)
    return digest.hexdigest()


def stored(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        while chunk := handle.read(READ):
            digest.update(chunk)
    return digest.hexdigest()


def run(ctx: Context) -> None:
    count = ctx.pick(4000, 100000, 400000)
    kept = count // 2
    path = ctx.root / "many-blocks.dat"

    fd = os.open(path, os.O_WRONLY | os.O_CREAT, 0o644)
    try:
        with ctx.timed("fill", flush=True):
            for index in range(count):
                if os.pwrite(fd, piece(index), index * STRIDE) != PIECE:
                    raise OSError(f"a write of {PIECE} bytes was short at {index}")
    finally:
        os.close(fd)

    with ctx.timed("truncate_half", flush=True):
        os.truncate(path, kept * STRIDE)
    ctx.check(os.stat(path).st_size == kept * STRIDE, "the size after a truncation")
    ctx.check(stored(path) == expected(kept), "the bytes a truncation keeps")

    with ctx.timed("delete", flush=True):
        os.unlink(path)
    ctx.check(not path.exists(), "the file is gone")
