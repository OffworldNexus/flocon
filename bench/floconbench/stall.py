"""`bench/run slow-disk`: what the writers see when the disk is slower than the cache.

Pure functions only: the host renders the report with them, and the guest computes the figures from the operations it
timed. The five scenarios are described in `SCENARIOS`; their code is in `guest/slowdisk.py`. The guest carries this
file too, so it imports nothing but the standard library.
"""

from __future__ import annotations

import statistics
from collections.abc import Iterable, Sequence
from typing import Any

SCENARIOS: dict[str, str] = {
    "steady": "4 KiB random rewrites, 32 at once, over 128 MiB",
    "light-heavy": "8 writers of 1 MiB beside one writer of 4 KiB that pauses 50 ms after each write",
    "reads-creates": "32 random rewrites beside reads, file creations, lookups and read-ahead",
    "outside-reader": "32 random rewrites while another program holds a read transaction on the image for a while",
    "tiny-creates": "16 threads: 1-byte writes, file creations and attribute changes",
}

# Operations that change the file system. The freeze is seen by them; reads and lookups are not writes.
CHANGING = frozenset({"write", "light", "heavy", "tiny", "create", "xattr"})

Op = tuple[str, float, float, int]  # kind, start, end (monotonic seconds), bytes


def delay_table(sectors: int, device: str, flush_ms: int) -> str:
    """The device-mapper table of a disk whose flushes cost `flush_ms`. dm-delay takes a device, an offset and a delay
    for reads, for writes and for flushes: only the flushes are delayed, as on a disk with a write cache."""
    return f"0 {sectors} delay {device} 0 0 {device} 0 0 {device} 0 {flush_ms}"


def io_max_line(device: str, write_bps: int) -> str:
    """One line of a cgroup's `io.max`: the bytes written per second on the device `major:minor`, 0 for no limit."""
    return f"{device} wbps={write_bps or 'max'}"


def percentile(sorted_values: Sequence[float], share: float) -> float:
    if not sorted_values:
        return 0.0
    return sorted_values[min(len(sorted_values) - 1, int(len(sorted_values) * share))]


def per_second(ends: Iterable[float], begin: float, end: float) -> list[int]:
    """Completions counted in each second of the window, from its start."""
    series = [0] * (int(end - begin) + 1)
    for at in ends:
        series[min(int(at - begin), len(series) - 1)] += 1
    return series


def interior(series: list[int]) -> list[int]:
    """The first and last seconds of a window are not whole: the median and the range leave them out."""
    return series[1:-1] if len(series) > 2 else series


def summarize(ops: Sequence[Op], begin: float, end: float) -> dict[str, Any]:
    """The figures of one scenario. `begin` and `end` are the window, in monotonic seconds; every operation has
    completed by `end`."""
    window = max(end - begin, 1e-9)
    classes: dict[str, Any] = {}
    for kind in sorted({op[0] for op in ops}):
        mine = [op for op in ops if op[0] == kind]
        latencies = sorted((op[2] - op[1]) * 1e3 for op in mine)
        series = per_second((op[2] for op in mine), begin, end)
        inside = interior(series)
        classes[kind] = {
            "n": len(mine),
            "mib": round(sum(op[3] for op in mine) / 2**20, 2),
            "per_s": series,
            "per_s_min": min(inside),
            "per_s_median": statistics.median(inside),
            "per_s_max": max(inside),
            "per_s_mean": round(len(mine) / window, 1),
            "p50_ms": round(percentile(latencies, 0.5), 2),
            "p99_ms": round(percentile(latencies, 0.99), 2),
            "max_ms": round(latencies[-1], 1) if latencies else 0.0,
        }
    changing = sorted((op for op in ops if op[0] in CHANGING), key=lambda op: op[2])
    waits = [(op[2] - op[1], op[0]) for op in changing]
    longest_wait, wait_kind = max(waits, default=(0.0, "-"))
    # The longest stretch in which no change completed, from the start of the window to its end.
    marks = [begin, *(op[2] for op in changing), end]
    gap_at, gap = max(
        ((before, after - before) for before, after in zip(marks, marks[1:], strict=False)),
        key=lambda g: g[1],
    )
    return {
        "window_s": round(window, 2),
        "classes": classes,
        "changing_per_s": per_second((op[2] for op in changing), begin, end),
        "longest_wait_ms": round(longest_wait * 1e3, 1),
        "longest_wait_kind": wait_kind,
        "longest_gap_s": round(gap, 2),
        "longest_gap_from_s": round(gap_at - begin, 2),
    }


def machine(load: Sequence[float], mem_available_mib: int, cpus: int, containers: int, ours: int) -> dict[str, Any]:
    return {
        "load_average": [round(value, 2) for value in load],
        "cpus": cpus,
        "mem_available_mib": mem_available_mib,
        "containers_running": containers,
        "containers_flocon_bench": ours,
    }


def render(doc: dict[str, Any]) -> str:
    """The Markdown of a session: the operations of each scenario, its stall, and the figures second by second."""
    env = doc["environment"]
    ok = [run for run in doc["runs"] if run.get("status") == "ok"]
    lines = [
        "# Slow disk: writes per second and the longest wait",
        "",
        f"Flocon commit `{env.get('flocon_commit')}`, suite commit `{env.get('suite_commit')}`"
        f"{' (dirty)' if env.get('suite_dirty') else ''}, "
        f"binary sha256 `{(env.get('flocon_sha256') or 'unknown')[:16]}`.",
        "",
        *uncommitted(doc.get("uncommitted", {})),
        f"Disk: {doc['parameters']['disk']}. {doc['parameters']['seconds']} s per scenario, after the files are "
        "written and the image is complete.",
        "",
        f"Machine before: {describe(doc['before'])}",
        "",
        f"Machine after: {describe(doc['after'])}",
        "",
    ]
    rows = [
        [
            run["workload"], kind, f"{cls['n']}", f"{cls['mib']}",
            f"{cls['per_s_min']} / {cls['per_s_median']} / {cls['per_s_max']}",
            f"{cls['p50_ms']}", f"{cls['p99_ms']}", f"{cls['max_ms']}",
        ]
        for run in ok
        for kind, cls in run["stall"]["classes"].items()
    ]  # fmt: skip
    header = ["Scenario", "Operations", "Done", "MiB", "Per second: min / median / max", "p50 ms", "p99 ms", "Max ms"]
    lines += table(header, rows)
    header = [
        "Scenario", "Longest wait", "Longest gap with no change", "Largest log file", "In the image after",
        "Disk measured: writes; a write and its flush", "Load at start", "Check",
    ]  # fmt: skip
    rows = []
    for run in doc["runs"]:
        if run.get("status") != "ok":
            rows.append([run["workload"], f"**failed**: {run.get('error', '')}", *[""] * (len(header) - 2)])
            continue
        figures, disk = run["stall"], run["disk"]
        rows.append([
            run["workload"],
            f"{figures['longest_wait_ms']} ms ({figures['longest_wait_kind']})",
            f"{figures['longest_gap_s']} s, from {figures['longest_gap_from_s']} s",
            f"{max(run['log_mib'], default=0)} MiB",
            f"{run['in_image_s']} s",
            f"{disk['write_mb_s']} MB/s; {disk['flush_p50_ms']} ms",
            f"{run['load_average']:.2f}",
            run["check"],
        ])  # fmt: skip
    lines += ["", *table(header, rows), "", "## Over time", ""]
    for run in ok:
        figures, asked = run["stall"], doc["parameters"]["seconds"]
        notes = [f"In this run, {note}." for note in run.get("notes", [])]
        # An operation in progress at the stop is waited for: its wait is real, and the window is longer for it.
        if figures["window_s"] > asked + 1:
            notes.append(
                f"The writers were told to stop at {asked} s; the last operation returned at {figures['window_s']} s, "
                "and the figures include that time."
            )
        lines += [
            f"**{run['workload']}**: {SCENARIOS.get(run['workload'], '')}",
            "",
            *notes,
            "",
            "Changes completed in each second from the start of the window, then the size of the log file in MiB "
            "(SQLite does not shrink the file when it starts the log over):",
            "",
            "```",
            " ".join(map(str, figures["changing_per_s"])),
            "",
            " ".join(map(str, run["log_mib"])),
            "```",
            "",
        ]
        # In the total, the few writes of the light writer cannot be told from the others.
        if light := figures["classes"].get("light"):
            lines += ["The light writer alone:", "", "```", " ".join(map(str, light["per_s"])), "```", ""]
    return "\n".join(lines) + "\n"


def uncommitted(files: dict[str, str]) -> list[str]:
    """Which code made the figures, when it is not that of the commit: `git ls-tree` of a later commit finds it."""
    if not files:
        return []
    named = ", ".join(f"{path} `{blob}`" for path, blob in sorted(files.items()))
    return [f"Not committed when this ran (file and git blob): {named}.", ""]


def describe(state: dict[str, Any]) -> str:
    return (
        f"load {' '.join(map(str, state['load_average']))} on {state['cpus']} CPUs; "
        f"{state['mem_available_mib']} MiB available; {state['containers_running']} containers running "
        f"({state['containers_flocon_bench']} of them ours)"
    )


def table(header: list[str], rows: list[list[str]]) -> list[str]:
    return [
        "| " + " | ".join(header) + " |",
        "| " + " | ".join("---" for _ in header) + " |",
        *("| " + " | ".join(row) + " |" for row in rows),
    ]
