#!/usr/bin/env python3
"""Where the time and the disk writes of the write workloads go (issue #124).

Reads results files of `bench/run bench --workloads large-writes,small-writes`, and prints per
backend: the medians of the figures, then what each step costs. Runs of `small-writes-cached`,
which start each step with the image in the host's page cache, are listed apart.

A step of the random writes is costed per 4 KiB operation. The large write is costed over the
whole file (1 GiB in the standard profile): its CPU and context switches are per GiB, and its
bytes are per byte written. Columns:

- CPU: of the storage process, while the step ran;
- context switches: each one is a wait or a hand-over between threads;
- bytes to the storage layer: what the process asked the kernel to write;
- bytes read by system calls: what it asked to read, whether the host's page cache had it or not;
- bytes read from the storage layer: what had to come from the disk, because neither its own cache
  nor the host's page cache had it;
- bytes the disk wrote: sectors of the partition that holds the scratch directory, from
  /proc/diskstats, so other work on that partition counts too.

    uv run --no-project python bench/write-cost.py bench/results/NAME/results.json

Results from before the per-step counters have no step figures: the script says so.
"""

from __future__ import annotations

import json
import statistics
import sys
from pathlib import Path
from typing import Any

GIB = 1 << 30
SMALL_BYTES = 4096
FIGURES = (
    "large_write_1m",
    "randwrite_4k_qd1",
    "randwrite_4k_qd1_p99",
    "randwrite_4k_qd32",
    "randwrite_4k_fdatasync",
)
# Each small step and the metric of its operation count.
SMALL_STEPS = {
    "randwrite_4k_qd1": "randwrite_4k_qd1_ops",
    "randwrite_4k_qd32": "randwrite_4k_qd32_ops",
    "randwrite_4k_fdatasync": "randwrite_4k_fdatasync_ops",
}
# The large write is measured as one step, over the whole file.
LARGE_STEP = "large_write"
# The size of the large write per profile: the standard one is 1 GiB, see `writecost.py`.
LARGE_BYTES = {"smoke": 32 << 20, "standard": GIB, "full": 4 * GIB}


def metric(run: dict[str, Any], name: str) -> float | None:
    for found in run.get("metrics", []):
        if found["name"] == name:
            return float(found["value"])
    return None


def spread(values: list[float]) -> str:
    if not values:
        return "-"
    return f"{statistics.median(values):,.1f} ({min(values):,.1f}–{max(values):,.1f})"


def number(values: list[float], digits: int = 1) -> str:
    present = [v for v in values if v == v]  # NaN is a figure that the results do not have
    return f"{statistics.median(present):,.{digits}f}" if present else "-"


def step_costs(run: dict[str, Any], step: str, profile: str) -> dict[str, float] | None:
    """The cost of one step of one run: per 4 KiB operation, or for the large write per GiB of
    CPU and context switches and per byte written for the bytes."""
    phase = ((run.get("storage") or {}).get("phases") or {}).get(step)
    if phase is None:
        return None
    nan = float("nan")
    switches = phase.get("ctx_voluntary", 0) + phase.get("ctx_involuntary", 0)
    # A counter that an older sampler did not take is missing, not zero.
    read = phase["read_bytes"] if "read_bytes" in phase else nan
    if step == LARGE_STEP:
        size = LARGE_BYTES.get(profile, GIB)
        units = size / GIB  # CPU and switches per GiB, the bytes per byte written
        return {
            "seconds": phase["seconds"],
            "cpu": phase.get("cpu_seconds", nan) / units,
            "ctx": switches / units,
            "storage": phase.get("write_bytes", 0) / size,
            "asked": phase.get("rchar", nan) / size,
            "read": read / size,
            "disk": phase.get("disk_sectors_written", 0) * 512 / size,
            "per_byte": phase.get("disk_sectors_written", 0) * 512 / size,
        }
    ops = metric(run, SMALL_STEPS[step])
    if not ops:
        return None
    disk = phase.get("disk_sectors_written", 0) * 512 / ops
    return {
        "seconds": phase["seconds"],
        "cpu": phase.get("cpu_seconds", nan) * 1e6 / ops,
        "ctx": switches / ops,
        "storage": phase.get("write_bytes", 0) / ops,
        "asked": phase.get("rchar", nan) / ops,
        "read": read / ops,
        "disk": disk,
        "per_byte": disk / SMALL_BYTES,
    }


def label(run: dict[str, Any]) -> str:
    """The row of a run: its backend, and whether its steps started with the image cached."""
    cached = str(run.get("workload", "")).endswith("-cached")
    return f"{run['backend']}, image cached" if cached else str(run["backend"])


def main(paths: list[Path]) -> None:
    runs: list[tuple[str, dict[str, Any]]] = []
    profile = "standard"
    for path in paths:
        data = json.loads(path.read_text())
        profile = data.get("profile", profile)
        runs += [(label(r), r) for r in data["runs"] if r.get("status") == "ok"]
    backends = sorted({backend for backend, _ in runs})

    print(f"Profile `{profile}`, {len(runs)} good runs from {len(paths)} file(s).\n")
    print("## Figures: median (lowest–highest) of the runs\n")
    print("| Backend | Runs | " + " | ".join(FIGURES) + " |")
    print("| --- | ---: | " + " | ".join("---:" for _ in FIGURES) + " |")
    for backend in backends:
        rows = [run for b, run in runs if b == backend]
        cells = [
            spread([v for v in (metric(run, name) for run in rows) if v is not None])
            for name in FIGURES
        ]
        print(f"| {backend} | {len(rows)} | " + " | ".join(cells) + " |")

    print("\n## Cost of each step: median of the runs\n")
    print(
        "Random writes: per 4 KiB operation. Large write: CPU (s) and context switches per GiB; "
        "bytes are per byte written. The last column is disk bytes per byte the guest wrote.\n"
    )
    print(
        "| Backend | Step | Seconds | CPU (µs/op; s/GiB) | Context switches (per op; per GiB) "
        "| Bytes to storage layer (per op; per byte) | Bytes read by system calls (per op; per byte) "
        "| Bytes read from storage (per op; per byte) "
        "| Bytes the disk wrote (per op; per byte) | Disk bytes per byte written |"
    )
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    # A run without step counters, not a step that the run's workload does not have.
    without = sum(1 for _, run in runs if not (run.get("storage") or {}).get("phases"))
    for backend in backends:
        for step in (LARGE_STEP, *SMALL_STEPS):
            costs = []
            for b, run in runs:
                if b != backend:
                    continue
                found = step_costs(run, step, profile)
                if found is not None:
                    costs.append(found)
            if not costs:
                continue

            def column(key: str, digits: int = 1) -> str:
                return number([c[key] for c in costs], digits)

            print(
                f"| {backend} | {step} | {column('seconds', 2)} | {column('cpu', 2)} "
                f"| {column('ctx', 3)} | {column('storage', 1)} | {column('asked', 1)} "
                f"| {column('read', 1)} "
                f"| {column('disk', 1)} | {column('per_byte', 2)} |"
            )
    if without:
        print(f"\n{without} run(s) have no step counters: the results predate `phases`.")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    main([Path(arg) for arg in sys.argv[1:]])
