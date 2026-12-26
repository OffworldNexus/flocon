"""fio: sequential 1M, random 4k at QD1 and QD32, 4k writes with fdatasync."""

from __future__ import annotations

import json
import mmap
import os
from pathlib import Path
from typing import Any

from ..context import Context


def run(ctx: Context) -> None:
    size = ctx.pick("32M", "1G", "4G")
    seconds = ctx.pick(5, 30, 60)
    target = ctx.root / "fio.dat"
    direct = supports_direct(ctx.root / "direct.probe")
    if not direct:
        ctx.note("O_DIRECT is refused: random jobs are buffered, QD32 is not a real queue depth")
    common = [f"--filename={target}", f"--size={size}", "--output-format=json", "--randrepeat=1"]
    timed = ["--time_based", f"--runtime={seconds}", f"--direct={int(direct)}"]

    def fio(name: str, *options: str) -> dict[str, Any]:
        output = ctx.run(["fio", f"--name={name}", *common, *options])
        job: dict[str, Any] = json.loads(output[output.index("{") :])["jobs"][0]
        if job["error"]:
            raise RuntimeError(f"fio {name}: error {job['error']}")
        return job

    job = fio("seq_write", "--rw=write", "--bs=1M", "--end_fsync=1")
    ctx.metric("seq_write_1m", job["write"]["bw_bytes"] / 2**20, "MiB/s", "higher")
    ctx.drop_caches()
    job = fio("seq_read", "--rw=read", "--bs=1M")
    ctx.metric("seq_read_1m", job["read"]["bw_bytes"] / 2**20, "MiB/s", "higher")

    for mode, side in (("randread", "read"), ("randwrite", "write")):
        for depth in (1, 32):
            ctx.drop_caches()
            job = fio(
                mode, f"--rw={mode}", "--bs=4k", "--ioengine=libaio", f"--iodepth={depth}", *timed
            )
            ctx.metric(f"{mode}_4k_qd{depth}", job[side]["iops"], "IOPS", "higher")
            if depth == 1:
                p99 = job[side]["clat_ns"]["percentile"]["99.000000"] / 1000
                ctx.metric(f"{mode}_4k_qd1_p99", p99, "us", "lower")

    job = fio("fdatasync", "--rw=randwrite", "--bs=4k", "--ioengine=psync", "--fdatasync=1",
              "--time_based", f"--runtime={seconds}")  # fmt: skip
    ctx.metric("write_4k_fdatasync", job["write"]["iops"], "IOPS", "higher")

    # Checked writes in a job of their own, so that checksums cost nothing above.
    # The file is written, dropped from the caches, and read back from storage.
    checked = ["--rw=randwrite", "--bs=4k", "--verify=crc32c", "--verify_fatal=1", "--randseed=42"]
    fio("verify", *checked, "--do_verify=0", "--end_fsync=1")
    ctx.drop_caches()
    fio("verify", *checked, "--verify_only=1")
    ctx.check(True, "fio crc32c verification")


def supports_direct(path: Path) -> bool:
    try:
        fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_DIRECT, 0o600)
    except OSError:
        return False
    try:
        with mmap.mmap(-1, 4096) as page:
            return os.pwrite(fd, page, 0) == 4096
    except OSError:
        return False
    finally:
        os.close(fd)
        path.unlink()
