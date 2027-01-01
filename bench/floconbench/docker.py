"""The few Docker commands the suite needs. Only touches `flocon-bench*`."""

from __future__ import annotations

import json
import os
import subprocess
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .config import (
    CONTAINER_PREFIX,
    FLOCON_BACKENDS,
    GUEST_IMAGE,
    HOME,
    HOST_BACKENDS,
    TOOLS_IMAGE,
    USERLAND_IMAGE,
)  # fmt: skip


@dataclass(frozen=True)
class Limits:
    cpus: float
    memory: str


def image_id(name: str) -> str | None:
    done = subprocess.run(
        ["docker", "image", "inspect", "-f", "{{.Id}}", name], capture_output=True, text=True
    )
    return done.stdout.strip() if done.returncode == 0 else None


def flocon_binary() -> Path:
    path = Path(os.environ.get("FLOCON_BIN", ""))
    if not path.is_file():
        raise SystemExit("set FLOCON_BIN to a flocon binary to use this backend")
    return path.resolve()


def run_spec(spec: dict[str, Any], out: Path, suite: Path, limits: Limits) -> int:
    """Run one spec in a fresh container. Returns its exit status."""
    name = f"{CONTAINER_PREFIX}{uuid.uuid4().hex[:12]}"
    scratch = HOME / "scratch" / name
    scratch.mkdir(parents=True)
    backend = spec["backend"]
    # A stack mounts overlayfs, which takes the same capability as the host backends.
    in_userland = backend in HOST_BACKENDS or spec["kind"] == "stack"
    command = [
        "docker", "run", "--rm", "--init", "--name", name,
        "--cpus", str(limits.cpus), "--memory", limits.memory, "--memory-swap", limits.memory,
        "--network", "none", "--ulimit", "nofile=1048576:1048576",
        "-v", f"{suite}:/suite:ro", "-v", f"{out}:/out", "-v", f"{scratch}:/scratch",
        "-e", f"FLOCON_BENCH_SPEC={json.dumps(spec)}", "-e", "PYTHONDONTWRITEBYTECODE=1",
    ]  # fmt: skip
    if in_userland:
        # mount(2) needs this capability, and the default AppArmor profile denies it.
        command += ["--cap-add", "SYS_ADMIN", "--security-opt", "apparmor=unconfined"]
        if Path("/dev/fuse").exists():
            command += ["--device", "/dev/fuse"]
        image = USERLAND_IMAGE
    else:
        command += ["-v", f"{GUEST_IMAGE.parent}:/guest:ro"]
        if Path("/dev/kvm").exists():
            command += ["--device", "/dev/kvm"]
        image = TOOLS_IMAGE
    if spec["workload"] == "fsync-probe":
        command += ["--cap-add", "SYS_PTRACE"]
    if spec.get("pids_limit"):
        command += ["--pids-limit", str(spec["pids_limit"])]
    if backend in FLOCON_BACKENDS or spec["kind"] == "slow-disk":
        command += ["-v", f"{flocon_binary()}:/opt/flocon:ro"]
    command += [image, "python3", "/suite/floconbench/inner/main.py"]
    try:
        return subprocess.run(command).returncode
    except BaseException:
        subprocess.run(["docker", "kill", name], capture_output=True)
        raise
    finally:
        remove_scratch(scratch)


def remove_scratch(scratch: Path) -> None:
    """Normally empty by now. After a crash root's files are left in it, which
    takes a container to remove."""
    if any(scratch.iterdir()):
        subprocess.run(
            ["docker", "run", "--rm", "--name", f"{scratch.name}-clean", "--network", "none",
             "-v", f"{scratch}:/scratch", TOOLS_IMAGE, "find", "/scratch", "-mindepth", "1", "-delete"],
            check=False,
        )  # fmt: skip
    scratch.rmdir()
