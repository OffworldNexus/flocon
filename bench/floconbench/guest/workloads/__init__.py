"""Workloads: each one is a function that measures, then proves its data right."""

from __future__ import annotations

from collections.abc import Callable

from ..context import Context
from . import (
    appends,
    bigcopy,
    fio,
    fsyncprobe,
    metadata,
    packages,
    postgres,
    smallfiles,
    sourcetree,
    sqlite,
    truncate,
    writecost,
)  # fmt: skip

WORKLOADS: dict[str, Callable[[Context], None]] = {
    "postgres": postgres.run,
    "packages": packages.run,
    "source-tree": sourcetree.run,
    "small-files": smallfiles.run,
    "sqlite": sqlite.run,
    "fio": fio.run,
    "big-copy": bigcopy.run,
    "appends": appends.run,
    "metadata": metadata.run,
    "truncate": truncate.run,
    "large-writes": writecost.large,
    "small-writes": writecost.small,
    "small-writes-cached": writecost.small_cached,
    "fsync-probe": fsyncprobe.run,
}
