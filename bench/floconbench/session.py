"""A benchmark session: many runs, one results file, one report."""

from __future__ import annotations

import json
import os
import shutil
import sys
from collections.abc import Iterator, Sequence
from pathlib import Path
from typing import Any

from . import environment
from .config import FREE_SPACE, HOME, HOST_BACKENDS, SUITE, TIMEOUTS
from .docker import Limits, run_spec
from .report import render
from .results import SCHEMA

TCG_BANNER = """
###############################################################################
#  NO /dev/kvm: the guest CPU is EMULATED (TCG).                              #
#  This run shows that things work. Its numbers say NOTHING about speed, are  #
#  marked `accel: tcg`, and will not compare with KVM results.                #
###############################################################################
"""


def warn_without_kvm(backends: Sequence[str]) -> None:
    if not Path("/dev/kvm").exists() and any(name not in HOST_BACKENDS for name in backends):
        print(TCG_BANNER, file=sys.stderr, flush=True)


def check_free(gib: float, purpose: str) -> None:
    HOME.mkdir(parents=True, exist_ok=True)
    free = shutil.disk_usage(HOME).free / 2**30
    if free < gib:
        raise SystemExit(f"{free:.0f} GiB free in {HOME}, {purpose} may need {gib}")


def check_space(profile: str) -> None:
    check_free(FREE_SPACE[profile], f"`{profile}`")


def order(
    backends: Sequence[str], workloads: Sequence[str], repeat: int
) -> Iterator[tuple[int, str, str]]:
    """Interleave the backends, starting with another one at each repeat, so
    that a slow drift of the machine does not favour any of them."""
    for turn in range(repeat):
        for workload in workloads:
            for index in range(len(backends)):
                yield turn + 1, workload, backends[(index + turn) % len(backends)]


class Session:
    def __init__(self, out: Path, limits: Limits, options: dict[str, Any]) -> None:
        self.out = out.resolve()
        self.limits = limits
        self.options = options
        # The container writes the logs as root: in a directory of the user, they
        # can still be deleted if it dies before giving them back.
        (self.out / "logs").mkdir(parents=True, exist_ok=True)
        if (self.out / "results.json").exists():
            raise SystemExit(f"{self.out} already has results")
        # Run from a copy: a session lasts hours, and an edit in the middle of it
        # must not change what the next runs do.
        self.suite = self.out / "suite"
        shutil.copytree(
            SUITE / "floconbench",
            self.suite / "floconbench",
            ignore=shutil.ignore_patterns("__pycache__"),
            dirs_exist_ok=True,
        )

    def spec(
        self, kind: str, name: str, backend: str, workload: str, **more: Any
    ) -> dict[str, Any]:
        return {
            "id": name, "kind": kind, "backend": backend, "workload": workload,
            "uid": os.getuid(), "gid": os.getgid(), "kernel": self.options["kernel"],
            "guest_memory_mib": self.options["guest_memory"], "guest_cpus": self.options["guest_cpus"],
            **more,
        }  # fmt: skip

    def execute(self, spec: dict[str, Any]) -> dict[str, Any]:
        """Run one spec. A container that dies without a result is a failure."""
        load = os.getloadavg()[0]
        status = run_spec(spec, self.out, self.suite, self.limits)
        path = self.out / f"{spec['id']}.json"
        if path.exists():
            result: dict[str, Any] = json.loads(path.read_text())
        else:
            reason = "killed, probably out of memory" if status == 137 else f"status {status}"
            result = {
                "backend": spec["backend"], "workload": spec["workload"], "status": "failed",
                "error": f"the container gave no result: {reason}", "metrics": [],
                "accel": "kvm" if Path("/dev/kvm").exists() else "tcg",
            }  # fmt: skip
        result["load_average"] = load
        # Every file stands alone, with the environment it was taken in.
        guest = {"memory_mib": self.options["guest_memory"], "cpus": self.options["guest_cpus"]}
        alone = {"schema": SCHEMA, "environment": environment.collect(self.limits, guest), **result}
        path.write_text(json.dumps(alone, indent=1) + "\n")
        return result

    def bench(
        self, backends: list[str], workloads: list[str], profile: str, repeat: int, sabotage: bool
    ) -> bool:
        guest = {"memory_mib": self.options["guest_memory"], "cpus": self.options["guest_cpus"]}
        data: dict[str, Any] = {
            "schema": SCHEMA,
            "environment": environment.collect(self.limits, guest),
            "parameters": {
                "backends": backends, "workloads": workloads, "profile": profile, "repeat": repeat,
                "kernel": self.options["kernel"],
            },
            "runs": [],
        }  # fmt: skip
        plan = list(order(backends, workloads, repeat))
        for index, (turn, workload, backend) in enumerate(plan, 1):
            print(f"== [{index}/{len(plan)}] {workload} on {backend}, repeat {turn}", flush=True)
            result = self.execute(
                self.spec(
                    "bench", f"{index:04}-{workload}-{backend}-r{turn}", backend, workload,
                    profile=profile, timeout=TIMEOUTS[profile], sabotage=sabotage,
                )
            )  # fmt: skip
            print(f"   {result['status']} {result.get('error', '')}", flush=True)
            data["runs"].append({**result, "repeat": turn})
            # Written after each run: an interrupted session keeps its results.
            (self.out / "results.json").write_text(json.dumps(data, indent=1) + "\n")
            (self.out / "report.md").write_text(render(data) + "\n")
        return all(run["status"] == "ok" for run in data["runs"])
