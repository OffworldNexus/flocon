"""Names, paths and sizes shared by the host-side modules."""

from __future__ import annotations

import os
from pathlib import Path

SUITE = Path(__file__).resolve().parent.parent
HOME = Path(
    os.environ.get("FLOCON_BENCH_HOME") or Path.home() / ".cache" / "flocon" / "bench"
).resolve()
GUEST_IMAGE = HOME / "guest" / "rootfs.ext4"

TOOLS_IMAGE = "flocon-bench"
USERLAND_IMAGE = "flocon-bench-guest"
CONTAINER_PREFIX = "flocon-bench-"

VM_BACKENDS = ("flocon", "virtiofsd-auto", "virtiofsd-always", "9p", "blk-raw", "blk-qcow2")
HOST_BACKENDS = ("host-flocon", "host-native")
FLOCON_BACKENDS = ("flocon", "host-flocon")
BACKENDS = VM_BACKENDS + HOST_BACKENDS
WORKLOADS = (
    "postgres", "packages", "source-tree", "small-files", "sqlite", "fio", "big-copy", "appends",
    "metadata", "truncate", "large-writes", "small-writes", "small-writes-cached",
)  # fmt: skip
PROBE = "fsync-probe"

# Longest run of one workload, in seconds, on KVM. The runner allows ten times
# more under emulation.
TIMEOUTS = {"smoke": 300, "standard": 1800, "full": 7200}
# What a run may leave on the scratch disk at worst, in GiB.
FREE_SPACE = {"smoke": 4, "standard": 30, "full": 90}
# Stacked images (`bench/run stack`): the most layers one overlay is asked for, and the free space its run may need.
STACK_MAX_LAYERS = 10000
STACK_FREE_GIB = 20  # the images, the directories, the big file and the copies: a floor, not yet measured at 10,000
# `bench/run slow-disk`: one disk file per scenario, removed after it. At 50 MB/s, a minute writes 3 GB at most.
SLOW_DISK_FREE_GIB = 8
