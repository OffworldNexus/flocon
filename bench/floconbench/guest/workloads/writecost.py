"""The two write workloads of issue #124, each on its own so that a session can account for one of them.

`large-writes`: sequential 1 MiB writes, then a sync, checked by crc32c read back from storage.
`small-writes`: 4 KiB random writes at queue depth 1 and 32, and 4 KiB writes each followed by an
`fdatasync`. The same options as `fio`, so that the figures are those of the published table.
The queue depth steps start cold: each one first reads from the disk the parts of the image it
touches, and that warm-up is in its time and counters.
`small-writes-cached`: the same, but the host reads the whole storage back into its page cache
before each step, so that a step is costed without the warm-up.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from ..context import Context
from .fio import supports_direct


def _fio(ctx: Context, target: Path, size: str, name: str, *options: str) -> dict[str, Any]:
    common = [f"--filename={target}", f"--size={size}", "--output-format=json", "--randrepeat=1"]
    output = ctx.run(["fio", f"--name={name}", *common, *options])
    job: dict[str, Any] = json.loads(output[output.index("{") :])["jobs"][0]
    if job["error"]:
        raise RuntimeError(f"fio {name}: error {job['error']}")
    return job


def large(ctx: Context) -> None:
    size = ctx.pick("32M", "1G", "4G")
    target = ctx.root / "large.dat"
    with ctx.phase("large_write"):
        job = _fio(ctx, target, size, "large_write", "--rw=write", "--bs=1M", "--end_fsync=1")
    ctx.metric("large_write_1m", job["write"]["bw_bytes"] / 2**20, "MiB/s", "higher")
    checked = ["--rw=write", "--bs=1M", "--verify=crc32c", "--verify_fatal=1", "--randseed=42"]
    _fio(ctx, target, size, "large_verify", *checked, "--do_verify=0", "--end_fsync=1")
    ctx.drop_caches()
    _fio(ctx, target, size, "large_verify", *checked, "--verify_only=1")
    ctx.check(True, "large writes, crc32c read back after a cold read")


def small_cached(ctx: Context) -> None:
    small(ctx, cached=True)


def small(ctx: Context, cached: bool = False) -> None:
    size = ctx.pick("32M", "1G", "4G")
    seconds = ctx.pick(5, 30, 60)
    target = ctx.root / "small.dat"
    direct = supports_direct(ctx.root / "direct.probe")
    if not direct:
        ctx.note("O_DIRECT is refused: random jobs are buffered, QD32 is not a real queue depth")
    timed = ["--time_based", f"--runtime={seconds}", f"--direct={int(direct)}"]
    # The file exists and is full, as in `fio`: the writes overwrite stored bytes.
    _fio(ctx, target, size, "small_fill", "--rw=write", "--bs=1M", "--end_fsync=1")
    for depth in (1, 32):
        ctx.drop_caches()
        if cached:
            ctx.warm()
        with ctx.phase(f"randwrite_4k_qd{depth}"):
            job = _fio(
                ctx, target, size, f"small_randwrite_qd{depth}", "--rw=randwrite", "--bs=4k",
                "--ioengine=libaio", f"--iodepth={depth}", *timed,
            )  # fmt: skip
        ctx.metric(f"randwrite_4k_qd{depth}", job["write"]["iops"], "IOPS", "higher")
        ctx.metric(f"randwrite_4k_qd{depth}_ops", job["write"]["total_ios"], "ops", "higher")
        if depth == 1:
            p99 = job["write"]["clat_ns"]["percentile"]["99.000000"] / 1000
            ctx.metric("randwrite_4k_qd1_p99", p99, "us", "lower")
    if cached:
        ctx.warm()
    with ctx.phase("randwrite_4k_fdatasync"):
        job = _fio(
            ctx, target, size, "small_fdatasync", "--rw=randwrite", "--bs=4k", "--ioengine=psync",
            "--fdatasync=1", "--time_based", f"--runtime={seconds}",
        )  # fmt: skip
    ctx.metric("randwrite_4k_fdatasync", job["write"]["iops"], "IOPS", "higher")
    ctx.metric("randwrite_4k_fdatasync_ops", job["write"]["total_ios"], "ops", "higher")
    checked = ["--rw=randwrite", "--bs=4k", "--verify=crc32c", "--verify_fatal=1", "--randseed=42"]
    _fio(ctx, target, size, "small_verify", *checked, "--do_verify=0", "--end_fsync=1")
    ctx.drop_caches()
    _fio(ctx, target, size, "small_verify", *checked, "--verify_only=1")
    ctx.check(True, "small writes, crc32c read back after a cold read")
