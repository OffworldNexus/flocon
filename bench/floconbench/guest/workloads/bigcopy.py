"""One large file: write, copy with and without kernel offload, read back."""

from __future__ import annotations

import hashlib
import random
import time
from pathlib import Path

from ..context import Context, syncfs

CHUNK = 1 << 20


def run(ctx: Context) -> None:
    mebibytes = ctx.pick(32, 1024, 4096)
    source = ctx.root / "big.src"

    # A pool of random chunks, each stamped with its index: cheap and unique.
    pool = [random.Random(seed).randbytes(CHUNK - 8) for seed in range(16)]
    digest = hashlib.sha256()
    elapsed = 0.0
    with open(source, "wb") as handle:
        for index in range(mebibytes):
            chunk = index.to_bytes(8, "big") + pool[index % 16]
            digest.update(chunk)
            start = time.monotonic()
            handle.write(chunk)
            elapsed += time.monotonic() - start
    start = time.monotonic()
    syncfs(ctx.root)
    ctx.rate("write", mebibytes, elapsed + time.monotonic() - start, "MiB/s")
    expected = digest.hexdigest()

    # --reflink=auto lets cp use copy_file_range; --reflink=never moves the bytes.
    for name, reflink in (("copy_offload", "auto"), ("copy_plain", "never")):
        target = ctx.root / f"big.{name}"
        ctx.drop_caches()
        start = time.monotonic()
        ctx.run(["cp", f"--reflink={reflink}", "--sparse=never", source, target])
        syncfs(ctx.root)
        ctx.rate(name, mebibytes, time.monotonic() - start, "MiB/s")
        ctx.drop_caches()
        ctx.check(sha256(target) == expected, f"{name}: sha256 of the copy")

    ctx.drop_caches()
    start = time.monotonic()
    ctx.run(["dd", f"if={source}", "of=/dev/null", "bs=1M", "status=none"])
    ctx.rate("read_cold", mebibytes, time.monotonic() - start, "MiB/s")
    ctx.check(sha256(source) == expected, "sha256 of the source")


def sha256(path: Path) -> str:
    with open(path, "rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()
