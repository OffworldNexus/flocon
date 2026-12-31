"""Reading a results file: samples per backend, workload and metric."""

from __future__ import annotations

import json
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .stats import Sample

SCHEMA = 1

# Resources of the storage process, judged like any metric: (label, unit, scale).
RESOURCES = {
    "peak_anon_kib": ("peak anonymous RSS", "MiB", 1 / 1024),
    "vm_hwm_kib": ("VmHWM", "MiB", 1 / 1024),
    "peak_pss_kib": ("peak PSS", "MiB", 1 / 1024),
    "cpu_seconds": ("CPU", "s", 1.0),
}


@dataclass(frozen=True, order=True)
class Key:
    workload: str
    metric: str
    backend: str


@dataclass(frozen=True)
class Series:
    unit: str
    better: str
    sample: Sample


def load(path: Path) -> dict[str, Any]:
    data: dict[str, Any] = json.loads(path.read_text())
    if data.get("schema") != SCHEMA or "runs" not in data:
        raise SystemExit(f"{path} is not a results file of this version of the suite")
    return data


def accel(data: dict[str, Any]) -> str:
    kinds = {run["accel"] for run in data["runs"]} - {"host"}
    return "+".join(sorted(kinds)) or "host"


def metrics(data: dict[str, Any]) -> dict[Key, Series]:
    return collect(
        data, lambda run: [(m["name"], m["unit"], m["better"], m["value"]) for m in run["metrics"]]
    )


def resources(data: dict[str, Any]) -> dict[Key, Series]:
    def pick(run: dict[str, Any]) -> list[tuple[str, str, str, float]]:
        found = [
            (label, unit, "lower", run["storage"][key] * scale)
            for key, (label, unit, scale) in RESOURCES.items()
            if run.get("storage", {}).get(key) is not None
        ]
        if run.get("disk_bytes") is not None:
            found.append(("final size on disk", "MiB", "lower", run["disk_bytes"] / 2**20))
        if run.get("blocks") is not None:
            # Blocks that writes added or cut. An overwrite in place adds none, so this
            # follows the write sizes and the overwrites, not the calls of the workload.
            found.append(("final blocks", "blocks", "lower", float(run["blocks"])))
        return found

    return collect(data, pick)


def collect(data: dict[str, Any], pick) -> dict[Key, Series]:  # type: ignore[no-untyped-def]
    values: dict[Key, list[float]] = defaultdict(list)
    kind: dict[Key, tuple[str, str]] = {}
    for run in data["runs"]:
        if run["status"] != "ok":
            continue
        for name, unit, better, value in pick(run):
            key = Key(run["workload"], name, run["backend"])
            values[key].append(value)
            kind[key] = (unit, better)
    return {key: Series(*kind[key], Sample.of(found)) for key, found in values.items()}


def failures(data: dict[str, Any]) -> dict[tuple[str, str], list[str]]:
    found: dict[tuple[str, str], list[str]] = defaultdict(list)
    for run in data["runs"]:
        if run["status"] != "ok":
            found[run["workload"], run["backend"]].append(run.get("error", "unknown"))
    return dict(found)
