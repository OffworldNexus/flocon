"""Truncate and delete: a large file of many small blocks is cut in half, then removed.

Each 4 KiB append is a block of its own, so the file holds one block per append. A truncation
plans every block past its new size before it changes a row, so the memory of a plan is paid
here: the time of each step and the peak memory of the storage process are what it measures.
"""

from __future__ import annotations

import hashlib
import os
from collections.abc import Iterable

from ..context import Context

PIECE = 4096
READ = 1 << 20


def piece(index: int) -> bytes:
    """4 KiB, different for each index: the index, repeated."""
    return index.to_bytes(8, "little") * (PIECE // 8)


def expected(indexes: Iterable[int]) -> str:
    digest = hashlib.sha256()
    for index in indexes:
        digest.update(piece(index))
    return digest.hexdigest()


def stored(path: os.PathLike[str]) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        while chunk := handle.read(READ):
            digest.update(chunk)
    return digest.hexdigest()


def run(ctx: Context) -> None:
    count = ctx.pick(4000, 100000, 400000)
    kept = count // 2
    path = ctx.root / "many-blocks.dat"

    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
    try:
        with ctx.timed("fill", flush=True):
            for index in range(count):
                if os.write(fd, piece(index)) != PIECE:
                    raise OSError(f"a write of {PIECE} bytes was short at {index}")
    finally:
        os.close(fd)

    with ctx.timed("truncate_half", flush=True):
        os.truncate(path, kept * PIECE)
    ctx.check(os.stat(path).st_size == kept * PIECE, "the size after a truncation")
    ctx.check(stored(path) == expected(range(kept)), "the bytes a truncation keeps")

    with ctx.timed("delete", flush=True):
        os.unlink(path)
    ctx.check(not path.exists(), "the file is gone")
