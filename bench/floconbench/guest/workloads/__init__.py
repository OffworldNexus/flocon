"""Workloads: each one is a function that measures, then proves its data right."""

from __future__ import annotations

from collections.abc import Callable

from ..context import Context
from . import bigcopy, fio, fsyncprobe, metadata, packages, postgres, smallfiles, sourcetree, sqlite

WORKLOADS: dict[str, Callable[[Context], None]] = {
    "postgres": postgres.run,
    "packages": packages.run,
    "source-tree": sourcetree.run,
    "small-files": smallfiles.run,
    "sqlite": sqlite.run,
    "fio": fio.run,
    "big-copy": bigcopy.run,
    "metadata": metadata.run,
    "fsync-probe": fsyncprobe.run,
}
