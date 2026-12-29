"""Small appends: 4 KiB at the end of a file, with and without an fdatasync per write.

A log grows by small writes, and each one of them is a block of its own in the image
the kernel sends them as it wrote them, up to the cut at 1 MiB. This is the common case
where the block model costs the most, so it is measured on its own.
"""

from __future__ import annotations

import hashlib
import os
import time
from pathlib import Path

from ..context import Context, syncfs

PIECE = 4096
READ = 1 << 20


def piece(index: int) -> bytes:
    """4 KiB, different for each index: the index, repeated."""
    return index.to_bytes(8, "little") * (PIECE // 8)


def run(ctx: Context) -> None:
    count = ctx.pick(4000, 100000, 400000)
    # One commit per write: long enough to be judged, and each write reaches the daemon as 4 KiB.
    synced = ctx.pick(200, 20000, 50000)
    plain = ctx.root / "append.log"
    durable = ctx.root / "append-synced.log"

    # Timed writes end when the file system has stored them, as the other workloads'.
    fd = os.open(plain, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
    start = time.monotonic()
    for index in range(count):
        if os.write(fd, piece(index)) != PIECE:
            raise OSError(f"a write of {PIECE} bytes was short at {index}")
    syncfs(ctx.root)
    seconds = time.monotonic() - start
    os.close(fd)
    ctx.rate("append_4k", count, seconds, "appends/s")
    ctx.rate("append_4k_bandwidth", count * PIECE / 2**20, seconds, "MiB/s")

    # Each write waits for its own commit: the price of a log that must not lose a line.
    fd = os.open(durable, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
    start = time.monotonic()
    for index in range(synced):
        if os.write(fd, piece(index)) != PIECE:
            raise OSError(f"a write of {PIECE} bytes was short at {index}")
        os.fdatasync(fd)
    seconds = time.monotonic() - start
    os.close(fd)
    ctx.rate("append_4k_fdatasync", synced, seconds, "appends/s")

    ctx.drop_caches()
    ctx.check(
        read_digest(plain) == expected_digest(count), "appended data after a cold read"
    )
    ctx.check(
        read_digest(durable) == expected_digest(synced),
        "appended data with an fdatasync after a cold read",
    )


def expected_digest(count: int) -> str:
    digest = hashlib.sha256()
    for index in range(count):
        digest.update(piece(index))
    return digest.hexdigest()


def read_digest(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        while chunk := handle.read(READ):
            digest.update(chunk)
    return digest.hexdigest()
