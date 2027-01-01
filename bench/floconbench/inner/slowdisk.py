"""`bench/run slow-disk`, in the container: boot one VM with a disk of its own, and wait for the guest's figures."""

from __future__ import annotations

import subprocess
import time
import traceback
from pathlib import Path
from typing import Any

from .backends import MKE2FS, Backend
from .vm import Vm, accelerator, tail

DISK_SIZE = "12G"  # sparse


class SlowDisk(Backend):
    """The disk that the guest makes slow: the guest adds the cost of a flush (dm-delay) and the limit on writes
    (io.max). The host ignores the guest's flushes (`cache=unsafe`), so what a flush costs there is not added. The
    file is still on the host's disk, and a busy host can slow a run."""

    name = "guest-flocon"
    cache = "decided by Flocon"
    durability = "not measured: the host ignores the flushes of this disk"

    @property
    def image(self) -> Path:
        return self.store / "slow.raw"

    def create(self, size: str) -> None:
        # Formatted here, as the guest has no mke2fs: dm-delay maps the whole disk, so the guest mounts it as it is.
        subprocess.run(["truncate", "-s", size, self.image], check=True)
        subprocess.run([*MKE2FS, self.image], check=True)

    def qemu_args(self) -> list[str]:
        return [
            "-drive", f"id=slow,if=none,file={self.image},format=raw,cache=unsafe",
            "-device", "virtio-blk-pci,drive=slow,serial=flocon-slow",
        ]  # fmt: skip


def run_slow_disk(spec: dict[str, Any], out: Path) -> dict[str, Any]:
    logs = out / "logs" / spec["id"]
    console = logs.with_suffix(".console.log")
    result: dict[str, Any] = {
        "backend": spec["backend"], "workload": spec["workload"], "accel": accelerator(),
        "status": "failed", "error": "", "metrics": [],
    }  # fmt: skip
    # Emulation is an order of magnitude slower.
    timeout = (spec["seconds"] + 900) * (10 if result["accel"] == "tcg" else 1)
    vm: Vm | None = None
    started = time.monotonic()
    try:
        disk = SlowDisk(Path("/scratch"), logs)
        disk.create(DISK_SIZE)
        parameters = {
            "workload": "slow-disk", "scenario": spec["workload"], "seconds": spec["seconds"],
            "write_bps": spec["write_bps"], "flush_ms": spec["flush_ms"],
        }  # fmt: skip
        vm = Vm(
            disk, parameters, memory_mib=spec["guest_memory_mib"], cpus=spec["guest_cpus"],
            console=console, agent_disk=Path(spec["agent_disk"]), kernel=spec["kernel"],
        )  # fmt: skip
        link = vm.start()
        verdict: dict[str, Any] | None = None
        try:
            for message in link.messages(timeout):
                match message:
                    case {"type": "log", "text": text}:
                        print(f"  {text}", flush=True)
                    case {"type": "environment"}:
                        result["guest"] = {k: v for k, v in message.items() if k != "type"}
                    case {"type": "result"}:
                        verdict = message
                        break
        finally:
            link.close()
        if verdict is None:
            raise RuntimeError("the guest died before giving a result")
        if not verdict["ok"]:
            raise RuntimeError(verdict["error"])
        if vm.wait(120) != 0:
            raise RuntimeError(f"QEMU failed: {vm.errors()}")
        result |= {"status": "ok", **verdict["figures"]}
    except Exception as error:  # noqa: BLE001 - the error is the result
        traceback.print_exc()
        result["error"] = f"{type(error).__name__}: {error}"[:1500]
        result["console_tail"] = tail(console, 3000)
    finally:
        if vm is not None:
            vm.kill()
    result["duration_s"] = time.monotonic() - started
    return result
