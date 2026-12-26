"""Does a guest fsync reach the host disk? The runner traces the storage process
while the guest syncs a known number of times."""

from __future__ import annotations

import ctypes
import os

from ..context import Context

SYNCS = 20


def syncfs(fd: int) -> None:
    """What ends the timed writes of the other workloads."""
    if ctypes.CDLL(None, use_errno=True).syncfs(fd) != 0:
        raise OSError(ctypes.get_errno(), "syncfs")


def run(ctx: Context) -> None:
    for name, sync in (("fsync", os.fsync), ("fdatasync", os.fdatasync), ("syncfs", syncfs)):
        fd = os.open(ctx.root / f"{name}.probe", os.O_CREAT | os.O_RDWR, 0o600)
        os.write(fd, bytes(4096 * SYNCS))
        os.fsync(fd)
        ctx.channel.request("trace-start")
        for index in range(SYNCS):
            os.pwrite(fd, os.urandom(4096), index * 4096)
            sync(fd)
        reply = ctx.channel.request("trace-stop")
        os.close(fd)
        ctx.metric(f"host_syncs_per_{name}", reply["syncs"] / SYNCS, "syncs", "higher")
        ctx.note(f"{SYNCS} guest {name} -> host {reply['calls']}")
