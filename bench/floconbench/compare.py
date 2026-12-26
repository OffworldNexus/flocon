"""`bench/run compare`: two results files, one table, one verdict."""

from __future__ import annotations

from typing import Any

from .report import cell, table
from .results import Series, accel, failures, metrics, resources
from .stats import judge

REFUSED = 2


def refusal(base: dict[str, Any], new: dict[str, Any]) -> str | None:
    """Why these two files cannot be compared, if they cannot."""
    kinds = accel(base), accel(new)
    if kinds[0] != kinds[1]:
        return f"one ran with accel `{kinds[0]}`, the other with `{kinds[1]}`"
    profiles = base["parameters"]["profile"], new["parameters"]["profile"]
    if profiles[0] != profiles[1]:
        return f"the profiles differ: `{profiles[0]}` and `{profiles[1]}`"
    return None


def warnings(base: dict[str, Any], new: dict[str, Any]) -> list[str]:
    old, now = base["environment"], new["environment"]
    names = (
        "cpu",
        "cpus",
        "host_kernel",
        "storage_fs",
        "container_limits",
        "guest",
        "docker_images",
    )
    found = [
        f"`{name}` differs: {old[name]} / {now[name]}" for name in names if old[name] != now[name]
    ]
    if "tcg" in accel(base):
        found.append("both ran under emulation (`tcg`): the speed ratios mean nothing")
    return found


def describe(data: dict[str, Any]) -> str:
    environment = data["environment"]
    commit = environment["flocon_commit"] or "not given"
    binary = (environment["flocon_sha256"] or "none")[:12]
    return f"{environment['date']}, Flocon commit {commit}, binary {binary}"


def compare(base: dict[str, Any], new: dict[str, Any], min_change: float) -> tuple[str, bool]:
    """Return the markdown, and whether something got worse."""
    lines = ["# Benchmark comparison", ""]
    lines += [f"- Warning: {text}" for text in warnings(base, new)]
    lines += [
        f"- Base: {describe(base)}",
        f"- New: {describe(new)}",
        "",
    ]
    worse = False
    broken = {pair: errors for pair, errors in failures(new).items() if pair not in failures(base)}
    for (workload, backend), errors in broken.items():
        worse = True
        lines.append(
            f"- **BROKEN**: `{workload}` on `{backend}`: {' '.join(errors[0].split())[:300]}"
        )
    if broken:
        lines.append("")

    counts: dict[str, int] = {}
    for title, pick in (("Speed", metrics), ("Storage process", resources)):
        rows = []
        old, now = pick(base), pick(new)
        for key in (key for key in old if key in now):
            row, verdict = compare_series(old[key], now[key], min_change)
            counts[verdict] = counts.get(verdict, 0) + 1
            rows.append([f"{key.workload} / {key.metric} / {key.backend}", *row])
        if rows:
            header = ["Metric", "Unit", "Base", "New", "New / base", "Needed", "Verdict"]
            lines += [f"## {title}", "", *table(header, rows)]
        gone = sorted(
            {(key.workload, key.backend) for key in old}
            - {(key.workload, key.backend) for key in now}
        )
        if title == "Speed" and gone:
            lines += ["Only in base: " + ", ".join(f"{w} on {b}" for w, b in gone), ""]
    worse = worse or "REGRESSION" in counts
    total = ", ".join(f"{count} {verdict}" for verdict, count in sorted(counts.items()))
    blind = sum(counts.values()) - sum(counts.get(name, 0) for name in ("same", "improved"))
    if worse:
        headline = "WORSE"
    elif blind or not counts:
        headline = f"No regression proven, but {blind} metric(s) could not be judged"
    else:
        headline = "No regression"
    lines += [f"**{headline}** ({total or 'nothing in common'})", ""]
    return "\n".join(lines), worse


def compare_series(old: Series, new: Series, min_change: float) -> tuple[list[str], str]:
    change = judge(old.sample, new.sample, old.better, min_change)
    arrow = "↑" if old.better == "higher" else "↓"
    needed = "-" if change.threshold == float("inf") else f"±{change.threshold:.0%}"
    row = [
        f"{old.unit} {arrow}",
        cell(old),
        cell(new),
        f"{change.ratio:.2f}",
        needed,
        change.verdict,
    ]
    return row, change.verdict
