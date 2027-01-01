"""Entry point inside the guest (or inside the container for host backends).

VM: parameters come from the kernel command line (`flocon.workload=...`).
Host: the same parameters come as `key=value` arguments.
"""

from __future__ import annotations

import os
import platform
import subprocess
import sys
import traceback
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent.parent))

from floconbench.guest import osbuild, slowdisk  # noqa: E402
from floconbench.guest.channel import Channel  # noqa: E402
from floconbench.guest.context import Context  # noqa: E402
from floconbench.guest.workloads import WORKLOADS  # noqa: E402

MOUNT = Path("/mnt/test")


def parameters() -> dict[str, str]:
    words = sys.argv[1:] or Path("/proc/cmdline").read_text().split()
    pairs = (word.split("=", 1) for word in words if word.startswith("flocon.") and "=" in word)
    return {key.removeprefix("flocon."): value for key, value in pairs}


def mount_test(params: dict[str, str]) -> None:
    options = params.get("options", "")
    command = ["mount", "-t", params["fstype"], params["source"], str(MOUNT)]
    subprocess.run(command + (["-o", options] if options else []), check=True)


def environment(params: dict[str, str]) -> dict[str, object]:
    mounts = [
        line for line in Path("/proc/mounts").read_text().splitlines() if f" {MOUNT} " in line
    ]
    memory = next(
        int(line.split()[1])
        for line in Path("/proc/meminfo").read_text().splitlines()
        if line.startswith("MemTotal")
    )
    return {
        "kernel": platform.release(),
        "cpus": os.cpu_count(),
        "memory_kib": memory,
        "mount": mounts[-1] if mounts else "",
        "transport": "socket" if "socket" in params else "virtio-serial",
    }


def main() -> int:
    params = parameters()
    in_vm = "socket" not in params
    channel = Channel.open_guest() if in_vm else Channel.open_socket(params["socket"])
    if params["workload"] == "slow-disk":
        return slowdisk.run(channel, params)  # it makes the disk and mounts Flocon itself
    try:
        if in_vm:
            mount_test(params)
        channel.send("environment", **environment(params))
        context = Context(
            MOUNT, params.get("profile", "smoke"), channel, params.get("sabotage") == "1"
        )
        workload = (
            osbuild.run if params["workload"] == "os-build" else WORKLOADS[params["workload"]]
        )
        channel.request("begin")
        workload(context)
        channel.request("end")
        os.chdir("/")
        if in_vm:
            subprocess.run(["umount", str(MOUNT)], check=True)
        channel.send(
            "result",
            ok=True,
            metrics=context.metrics,
            checks=context.checks,
            notes=context.notes,
        )
        return 0
    except BaseException as error:
        traceback.print_exc()
        channel.send("result", ok=False, error=f"{type(error).__name__}: {error}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
