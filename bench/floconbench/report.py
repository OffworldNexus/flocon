"""The markdown report of a results file."""

from __future__ import annotations

from collections.abc import Iterable, Sequence
from typing import Any

from .results import Key, Series, accel, failures, metrics, resources

TCG_WARNING = (
    "**`accel: tcg`: the CPU was emulated. These numbers prove that the suite works. They say"
    " nothing about the speed of any backend.**"
)


def table(header: Sequence[str], rows: Iterable[Sequence[str]]) -> list[str]:
    lines = ["| " + " | ".join(header) + " |"]
    lines.append("| " + " | ".join(["---", *["---:"] * (len(header) - 1)]) + " |")
    lines += ["| " + " | ".join(cell.replace("|", "\\|") for cell in row) + " |" for row in rows]
    return [*lines, ""]


def number(value: float) -> str:
    if value == 0:
        return "0"
    if abs(value) >= 1000:
        return f"{value:,.0f}"
    return f"{value:.3g}"


def cell(series: Series | None) -> str:
    if series is None:
        return "-"
    spread = series.sample.spread
    return number(series.sample.median) + (f" ±{spread / 2:.0%}" if spread is not None else "")


def render(data: dict[str, Any]) -> str:
    environment = data["environment"]
    runs = data["runs"]
    backends = list(dict.fromkeys(run["backend"] for run in runs if run["backend"]))
    backends.sort(key=data["parameters"]["backends"].index)
    workloads = list(dict.fromkeys(run["workload"] for run in runs))
    kind = accel(data)
    lines = ["# Flocon benchmark", ""]
    if "tcg" in kind:
        lines += [TCG_WARNING, ""]
    versions = runs[0].get("versions", {}) if runs else {}
    lines += [
        f"- Date: {environment['date']}, profile `{data['parameters']['profile']}`,"
        f" {data['parameters']['repeat']} repeat(s), accel `{kind}`",
        f"- Host: {environment['cpu']}, {environment['cpus']} CPUs, kernel {environment['host_kernel']},"
        f" storage on {(environment['storage_fs'] or 'unknown').split()[0]}",
        f"- Limits: {environment['container_limits']['cpus']} CPUs and"
        f" {environment['container_limits']['memory']} per container,"
        f" {environment['guest']['memory_mib']} MiB and {environment['guest']['cpus']} CPUs per guest",
        f"- Versions: {', '.join(value for value in versions.values() if value)}",
        f"- Flocon: commit {environment['flocon_commit'] or 'not given'},"
        f" binary {(environment['flocon_sha256'] or 'none')[:12]};"
        f" suite {(environment['suite_commit'] or 'unknown')[:12]}"
        + (" with local changes" if environment["suite_dirty"] else ""),
        f"- Load average at the start of each run: {load_range(runs)}",
        "",
        "Median of the runs, ± half of (max - min) / median. A failed run has no number.",
        "",
    ]
    lines += failure_section(data)
    found = metrics(data)
    for workload in workloads:
        names = dict.fromkeys(key.metric for key in found if key.workload == workload)
        if not names:
            continue
        lines += [f"## {workload}", ""]
        rows = []
        for name in names:
            series = [found.get(Key(workload, name, backend)) for backend in backends]
            first = next(entry for entry in series if entry)
            arrow = "↑" if first.better == "higher" else "↓"
            rows.append([f"{name} ({first.unit}, {arrow})", *map(cell, series)])
        lines += table(["Metric", *backends], rows)
    lines += resource_section(data, backends, workloads)
    lines += durability_section(runs, backends)
    return "\n".join(lines)


def load_range(runs: list[dict[str, Any]]) -> str:
    loads = [run["load_average"] for run in runs]
    return f"{min(loads):.1f} to {max(loads):.1f}" if loads else "unknown"


def failure_section(data: dict[str, Any]) -> list[str]:
    found = failures(data)
    if not found:
        return [f"All {len(data['runs'])} runs passed their data checks.", ""]
    lines = [f"## FAILURES: {sum(map(len, found.values()))} of {len(data['runs'])} runs", ""]
    for (workload, backend), errors in found.items():
        text = " ".join(errors[0].split())[:400]
        lines.append(f"- `{workload}` on `{backend}` ({len(errors)} time(s)): {text}")
    return [*lines, ""]


def resource_section(data: dict[str, Any], backends: list[str], workloads: list[str]) -> list[str]:
    found = resources(data)
    if not found:
        return []
    lines = [
        "## Storage process",
        "",
        "The daemon where there is one, QEMU itself for 9p and virtio-blk (which then counts the"
        " emulator too). VmHWM and PSS include the guest memory the process maps; anonymous RSS"
        " does not, so compare that one. CPU leaves out QEMU's virtual CPU threads.",
        "",
    ]
    for name in dict.fromkeys(key.metric for key in found):
        unit = next(series.unit for key, series in found.items() if key.metric == name)
        lines += [f"### {name} ({unit}, ↓)", ""]
        rows = [
            [workload, *(cell(found.get(Key(workload, name, backend))) for backend in backends)]
            for workload in workloads
        ]
        lines += table(["Workload", *backends], rows)
    return lines


def durability_section(runs: list[dict[str, Any]], backends: list[str]) -> list[str]:
    lines = ["## Backends", ""]
    rows = []
    for backend in backends:
        run = next(run for run in runs if run["backend"] == backend)
        kernel = run.get("guest", {}).get("kernel", "-")
        rows.append([backend, run.get("cache", "-"), run.get("durability", "-"), kernel])
    lines += table(["Backend", "Cache", "Guest fsync reaches the host disk", "Kernel"], rows)
    notes = dict.fromkeys(
        f"- `{run['workload']}` on `{run['backend']}`: {note}"
        for run in runs
        for note in run.get("notes", [])
    )
    return [*lines, *(["## Notes", "", *notes, ""] if notes else [])]
