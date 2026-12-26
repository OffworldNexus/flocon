"""Many small files: create, read cold and warm, overwrite, delete."""

from __future__ import annotations

import hashlib
import random
import shutil
import time
from pathlib import Path

from ..context import Context

PER_DIRECTORY = 200


def content(index: int, generation: int) -> bytes:
    """0 to 16 kB, biased to small sizes, different for each file and generation."""
    rng = random.Random(index * 2 + generation)
    return rng.randbytes(int(16384 * rng.random() ** 2))


def run(ctx: Context) -> None:
    count = ctx.pick(1000, 20000, 100000)
    base = ctx.root / "small"
    paths = [base / f"d{i // PER_DIRECTORY:04}" / f"f{i:06}" for i in range(count)]

    # Contents are generated outside of the timed sections, in bounded batches.
    base.mkdir()
    ctx.rate("create", count, write_all(ctx, paths, 0, "xb"), "files/s")
    ctx.drop_caches()
    seconds, digest = read_all(paths)
    ctx.rate("read_cold", count, seconds, "files/s")
    ctx.check(digest == expected(count, 0, set()), "contents after a cold read")
    seconds, digest = read_all(paths)
    ctx.rate("read_warm", count, seconds, "files/s")
    ctx.check(digest == expected(count, 0, set()), "contents after a warm read")

    changed = list(range(0, count, 4))
    seconds = write_all(ctx, paths, 1, "wb", changed)
    ctx.rate("overwrite", len(changed), seconds, "files/s")
    if ctx.sabotage:
        paths[0].write_bytes(b"sabotage")
    ctx.drop_caches()
    ctx.check(read_all(paths)[1] == expected(count, 1, set(changed)), "contents after an overwrite")

    start = time.monotonic()
    shutil.rmtree(base)
    ctx.run(["sync", "-f", ctx.root])
    ctx.rate("delete", count, time.monotonic() - start, "files/s")
    ctx.check(not base.exists(), "the files are gone")


def write_all(
    ctx: Context, paths: list[Path], generation: int, mode: str, indexes: list[int] | None = None
) -> float:
    elapsed = 0.0
    wanted = indexes if indexes is not None else list(range(len(paths)))
    for offset in range(0, len(wanted), 1000):
        batch = [(paths[i], content(i, generation)) for i in wanted[offset : offset + 1000]]
        start = time.monotonic()
        for path, data in batch:
            if mode == "xb":
                path.parent.mkdir(exist_ok=True)
            with open(path, mode) as handle:
                handle.write(data)
        elapsed += time.monotonic() - start
    start = time.monotonic()
    ctx.run(["sync", "-f", ctx.root])
    return elapsed + time.monotonic() - start


def read_all(paths: list[Path]) -> tuple[float, str]:
    digest = hashlib.sha256()
    elapsed = 0.0
    for path in paths:
        start = time.monotonic()
        data = path.read_bytes()
        elapsed += time.monotonic() - start
        digest.update(hashlib.sha256(data).digest())
    return elapsed, digest.hexdigest()


def expected(count: int, generation: int, changed: set[int]) -> str:
    digest = hashlib.sha256()
    for index in range(count):
        data = content(index, generation if index in changed else 0)
        digest.update(hashlib.sha256(data).digest())
    return digest.hexdigest()
