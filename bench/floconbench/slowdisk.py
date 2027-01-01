"""`bench/run slow-disk`, on the host: one container and one VM per scenario, then the report.

The scenarios run in `guest/slowdisk.py`, which also makes the disk slow: there it is root, so no privilege is needed on
the host. The figures and the report are in `stall.py`.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

from . import environment, stall
from .config import CONTAINER_PREFIX
from .docker import Limits
from .results import SCHEMA
from .session import Session

KIND = "slow-disk"
BACKEND = "guest-flocon"  # Flocon mounted by FUSE in the guest, on a disk of the guest


def machine_state() -> dict[str, Any]:
    """What else is on the machine: other lanes' containers are counted, not named."""
    memory = next(
        int(line.split()[1]) // 1024
        for line in Path("/proc/meminfo").read_text().splitlines()
        if line.startswith("MemAvailable")
    )
    names = subprocess.run(
        ["docker", "ps", "--format", "{{.Names}}"], capture_output=True, text=True, check=True
    ).stdout.split()
    ours = sum(name.startswith(CONTAINER_PREFIX) for name in names)
    return stall.machine(os.getloadavg(), memory, os.cpu_count() or 0, len(names), ours)


def run(
    out: Path, limits: Limits, names: list[str], *,
    seconds: int, write_mb_s: float, flush_ms: int, guest_memory: int, guest_cpus: int,
) -> bool:  # fmt: skip
    """Run each scenario in its own VM, then write `results.json` and `slow-disk.md` in `out`."""
    session = Session(out, limits, {"kernel": "auto", "guest_memory": guest_memory, "guest_cpus": guest_cpus})
    written = f"{write_mb_s:g} MB/s written (io.max of Flocon's cgroup)" if write_mb_s else "no limit on writes"
    disk = (
        f"{written}, {flush_ms} ms for each flush (dm-delay), ext4, in a VM with {guest_cpus} CPUs and "
        f"{guest_memory} MiB, in a container with {limits.cpus:g} CPUs and {limits.memory}"
    )
    before = machine_state()
    runs: list[dict[str, Any]] = []
    for name in names:
        spec = session.spec(
            KIND, f"{KIND}-{name}", BACKEND, name,
            seconds=seconds, write_bps=int(write_mb_s * 1e6), flush_ms=flush_ms,
        )  # fmt: skip
        print(f"== {name}: {seconds} s, {disk}", flush=True)
        result = session.execute(spec)
        print(f"   {result['status']} {result.get('error', '')}", flush=True)
        runs.append(result)
    accel = "+".join(sorted({run["accel"] for run in runs}))
    doc = {
        "schema": SCHEMA,
        "environment": environment.collect(limits, {"memory_mib": guest_memory, "cpus": guest_cpus}),
        "parameters": {"scenarios": names, "seconds": seconds, "disk": f"{disk}, {accel}"},
        "before": before,
        "after": machine_state(),
        "runs": runs,
    }  # fmt: skip
    (out / "results.json").write_text(json.dumps(doc, indent=1) + "\n")
    text = stall.render(doc)
    (out / "slow-disk.md").write_text(text)
    print(text)
    if not os.environ.get("FLOCON_COMMIT"):
        print("note: FLOCON_COMMIT is unset, so the report does not name the commit", file=sys.stderr)
    return all(result["status"] == "ok" for result in runs)
