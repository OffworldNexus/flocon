"""Metadata storm: create, stat, list, rename, link, unlink on empty files."""

from __future__ import annotations

import os
import time
from collections.abc import Callable

from ..context import Context, syncfs

PER_DIRECTORY = 500


def run(ctx: Context) -> None:
    count = ctx.pick(1000, 20000, 100000)
    base = ctx.root / "meta"
    directories = [base / f"d{i:04}" for i in range((count + PER_DIRECTORY - 1) // PER_DIRECTORY)]
    before = [str(directories[i // PER_DIRECTORY] / f"a{i:06}") for i in range(count)]
    # Renames cross directories, which is the harder case.
    after = [str(directories[-1 - i // PER_DIRECTORY] / f"b{i:06}") for i in range(count)]
    base.mkdir()
    for directory in directories:
        directory.mkdir()

    def storm(name: str, operation: Callable[[], None], flush: bool = True) -> None:
        start = time.monotonic()
        operation()
        if flush:
            syncfs(ctx.root)
        ctx.rate(name, count, time.monotonic() - start, "ops/s")

    def create() -> None:
        for path in before:
            os.close(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o640))

    def stat() -> None:
        for path in before:
            if os.stat(path).st_mode & 0o777 != 0o640:
                raise RuntimeError(f"wrong mode on {path}")

    def rename() -> None:
        for old, new in zip(before, after, strict=True):
            os.rename(old, new)

    def link() -> None:
        for path in after:
            os.link(path, path + ".l")

    def unlink() -> None:
        for path in after:
            os.unlink(path)
            os.unlink(path + ".l")

    storm("create", create)
    ctx.drop_caches()
    storm("stat_cold", stat, flush=False)
    storm("stat_warm", stat, flush=False)
    ctx.drop_caches()
    start = time.monotonic()
    listed = sum(1 for directory in directories for _ in os.scandir(directory))
    ctx.rate("readdir_cold", count, time.monotonic() - start, "ops/s")
    ctx.check(listed == count, "every file is listed", f"{listed} != {count}")

    storm("rename", rename)
    names = {entry.path for directory in directories for entry in os.scandir(directory)}
    ctx.check(names == set(after), "every rename happened")
    storm("link", link)
    ctx.check(all(os.stat(path).st_nlink == 2 for path in after), "link counts are right")
    storm("unlink_pair", unlink)
    left = [entry.path for directory in directories for entry in os.scandir(directory)]
    ctx.check(not left, "every file is gone", str(left[:3]))
