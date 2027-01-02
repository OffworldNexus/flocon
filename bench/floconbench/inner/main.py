"""Entry point in the container: read a spec, run it, write one JSON file."""

from __future__ import annotations

import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path
from typing import Any

sys.path.insert(0, "/suite")

from floconbench.inner.ostest import run_os_test  # noqa: E402
from floconbench.inner.runner import run_bench  # noqa: E402
from floconbench.inner.slowdisk import run_slow_disk  # noqa: E402
from floconbench.inner.stack import run_stack  # noqa: E402


def version(*command: str) -> str | None:
    try:
        done = subprocess.run(command, capture_output=True, text=True, check=True)
    except (OSError, subprocess.CalledProcessError):
        return None
    return done.stdout.splitlines()[0] if done.stdout else None


def versions() -> dict[str, str | None]:
    return {
        "qemu": version("qemu-system-x86_64", "--version"),
        "virtiofsd": version("/usr/libexec/virtiofsd", "--version"),
        "flocon": version("/opt/flocon", "--version"),
        "fio": version("fio", "--version"),
        "container_kernel": platform.release(),
    }


def agent_disk(kind: str) -> str:
    """The guest code as a tar, given to the VM as a raw read-only disk."""
    path = "/scratch/agent.tar"
    with tarfile.open(path, "w") as tar:
        for name in ("floconbench/__init__.py", "floconbench/stall.py", "floconbench/guest"):
            tar.add(
                f"/suite/{name}",
                arcname=name,
                filter=lambda info: None if "__pycache__" in info.name else info,
            )
        if kind == "slow-disk":  # Flocon runs in the guest, which has no binary of its own
            tar.add("/opt/flocon", arcname="flocon")
    return path


def clean_scratch() -> None:
    """Root owns the files in there, the caller could not remove them."""
    for path in Path("/scratch").iterdir():
        if path.is_dir():
            shutil.rmtree(path, ignore_errors=True)
        else:
            path.unlink()


def main() -> int:
    spec: dict[str, Any] = json.loads(os.environ["FLOCON_BENCH_SPEC"])
    out = Path("/out")
    owner = (spec["uid"], spec["gid"])
    (out / "logs").mkdir(exist_ok=True)
    spec["agent_disk"] = agent_disk(spec["kind"])
    os.environ["TMPDIR"] = "/scratch"  # writes of the read-only guest disk go there
    runners = {"os-test": run_os_test, "stack": run_stack, "slow-disk": run_slow_disk}
    result = runners.get(spec["kind"], run_bench)(spec, out)
    result["versions"] = versions()
    target = out / f"{spec['id']}.json"
    target.write_text(json.dumps(result, indent=1) + "\n")
    for path in (target, out / "logs", *(out / "logs").glob(f"{spec['id']}.*")):
        os.chown(path, *owner)
    clean_scratch()
    return 0 if result["status"] == "ok" else 1


if __name__ == "__main__":
    sys.exit(main())
