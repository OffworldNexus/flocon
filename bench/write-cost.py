#!/usr/bin/env python3
"""Where the time and the disk writes of the write workloads go (issue #124).

Reads results files of `bench/run bench --workloads large-writes,small-writes`, and prints per
backend: the medians of the figures, then what each step costs. The cost of a small write is per
4 KiB operation; the cost of the large write is per GiB written. Its columns are:

- CPU: of the storage process, while the step ran;
- context switches: each one is a wait or a hand-over between threads;
- bytes to the storage layer: what the process asked the kernel to write;
- bytes the disk wrote: the sectors of the whole device, from /proc/diskstats.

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
    return f"{statistics.median(values):,.{digits}f}" if values else "-"


def step_costs(run: dict[str, Any], step: str, profile: str) -> dict[str, float] | None:
    """The cost of one step of one run, per operation (small) or per GiB (large)."""
    phase = ((run.get("storage") or {}).get("phases") or {}).get(step)
    if phase is None:
        return None
    if step == LARGE_STEP:
        units = LARGE_BYTES.get(profile, GIB) / GIB
        per_byte = LARGE_BYTES.get(profile, GIB)
        disk_per_byte = phase.get("disk_sectors_written", 0) * 512 / per_byte
        return {
            "seconds": phase["seconds"],
            "cpu": phase.get("cpu_seconds", float("nan")) / units,
            "ctx": (phase.get("ctx_voluntary", 0) + phase.get("ctx_involuntary", 0)) / units,
            "storage": phase.get("write_bytes", 0) / per_byte,
            "disk": phase.get("disk_sectors_written", 0) * 512 / per_byte,
            "amplification": disk_per_byte,
        }
    ops = metric(run, SMALL_STEPS[step])
    if not ops:
        return None
    disk = phase.get("disk_sectors_written", 0) * 512 / ops
    return {
        "seconds": phase["seconds"],
        "cpu": phase.get("cpu_seconds", float("nan")) * 1e6 / ops,
        "ctx": (phase.get("ctx_voluntary", 0) + phase.get("ctx_involuntary", 0)) / ops,
        "storage": phase.get("write_bytes", 0) / ops,
        "disk": disk,
        "amplification": disk / SMALL_BYTES,
    }


def main(paths: list[Path]) -> None:
    runs: list[tuple[str, dict[str, Any]]] = []
    profile = "standard"
    for path in paths:
        data = json.loads(path.read_text())
        profile = data.get("profile", profile)
        runs += [(r["backend"], r) for r in data["runs"] if r.get("status") == "ok"]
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
        "Per 4 KiB operation for the random writes; per GiB for the large write (its CPU, context "
        "switches and bytes are per GiB). Disk bytes per byte is what the disk wrote for each byte "
        "the guest wrote.\n"
    )
    print(
        "| Backend | Step | Seconds | CPU (µs/op; s/GiB) | Context switches | Bytes to storage layer "
        "| Bytes the disk wrote | Disk bytes per byte written |"
    )
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    without = 0
    for backend in backends:
        for step in (LARGE_STEP, *SMALL_STEPS):
            costs = []
            for b, run in runs:
                if b != backend:
                    continue
                found = step_costs(run, step, profile)
                if found is None:
                    without += 1
                else:
                    costs.append(found)
            if not costs:
                continue

            def column(key: str, digits: int = 1) -> str:
                return number([c[key] for c in costs], digits)

            print(
                f"| {backend} | {step} | {column('seconds', 2)} | {column('cpu', 2)} "
                f"| {column('ctx', 3)} | {column('storage', 1)} | {column('disk', 1)} "
                f"| {column('amplification', 2)} |"
            )
    if without:
        print(f"\n{without} step run(s) have no step counters: the results predate `phases`.")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    main([Path(arg) for arg in sys.argv[1:]])
