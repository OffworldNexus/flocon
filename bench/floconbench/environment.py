"""What a result depends on besides the code. No host or user name in there."""

from __future__ import annotations

import datetime
import hashlib
import os
import platform
import subprocess
from pathlib import Path
from typing import Any

from .config import HOME, SUITE, TOOLS_IMAGE, USERLAND_IMAGE
from .docker import Limits, image_id


def output(*command: str) -> str | None:
    try:
        done = subprocess.run(command, capture_output=True, text=True, check=True)
    except (OSError, subprocess.CalledProcessError):
        return None
    return done.stdout.strip()


def cpu_model() -> str:
    for line in Path("/proc/cpuinfo").read_text().splitlines():
        if line.startswith("model name"):
            return line.split(":", 1)[1].strip()
    return platform.machine()


def collect(limits: Limits, guest: dict[str, int | str]) -> dict[str, Any]:
    binary = os.environ.get("FLOCON_BIN")
    digest = None
    if binary and Path(binary).is_file():
        digest = hashlib.sha256(Path(binary).read_bytes()).hexdigest()
    memory = next(
        int(line.split()[1])
        for line in Path("/proc/meminfo").read_text().splitlines()
        if line.startswith("MemTotal")
    )
    git = ("git", "-C", str(SUITE))
    return {
        "date": datetime.datetime.now(datetime.UTC).isoformat(timespec="seconds"),
        "cpu": cpu_model(),
        "cpus": os.cpu_count(),
        "memory_kib": memory,
        "host_kernel": platform.release(),
        "kvm_device": Path("/dev/kvm").exists(),
        "storage_fs": output("findmnt", "-n", "-o", "FSTYPE,OPTIONS", "-T", str(HOME)),
        "container_limits": {"cpus": limits.cpus, "memory": limits.memory},
        "guest": guest,
        "suite_commit": output(*git, "rev-parse", "HEAD"),
        "suite_dirty": bool(output(*git, "status", "--porcelain", "--", str(SUITE))),
        # Who builds the binary knows its commit; the hash tells two binaries apart.
        "flocon_commit": os.environ.get("FLOCON_COMMIT"),
        "flocon_sha256": digest,
        "docker_images": {name: image_id(name) for name in (TOOLS_IMAGE, USERLAND_IMAGE)},
    }
