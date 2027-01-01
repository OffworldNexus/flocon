"""One workload on one backend, from an empty file system to a JSON result."""

from __future__ import annotations

import re
import socket
import subprocess
import sys
import time
import traceback
from pathlib import Path
from typing import Any

from .backends import BACKENDS, Backend, HostBackend
from .sampler import Sampler
from .vm import Link, Vm, accelerator, tail

DISK_SIZES = {"smoke": "3G", "standard": "24G", "full": "80G"}


class Tracer:
    """Counts the sync system calls of a process with strace."""

    CALLS = "fsync,fdatasync,sync_file_range,syncfs,msync"

    def __init__(self, pid: int | None, output: Path) -> None:
        self.pid = pid
        self.output = output
        self.strace: subprocess.Popen[bytes] | None = None

    def start(self) -> None:
        self.output.unlink(missing_ok=True)
        self.strace = subprocess.Popen(
            ["strace", "-f", "-p", str(self.pid), "-e", f"trace={self.CALLS}", "-o", self.output],
            stderr=subprocess.PIPE,
        )
        assert self.strace.stderr is not None
        line = self.strace.stderr.readline().decode()
        if "attached" not in line:
            raise RuntimeError(f"strace: {line}")

    def stop(self) -> dict[str, Any]:
        assert self.strace is not None
        self.strace.terminate()
        self.strace.wait()
        calls: dict[str, int] = {}
        for name in re.findall(r"^\d+ +(\w+)\(", self.output.read_text(), re.MULTILINE):
            calls[name] = calls.get(name, 0) + 1
        return {
            "calls": calls,
            "syncs": sum(calls.get(name, 0) for name in ("fsync", "fdatasync", "syncfs")),
        }


def run_bench(spec: dict[str, Any], out: Path) -> dict[str, Any]:
    logs = out / "logs" / spec["id"]
    backend = BACKENDS[spec["backend"]](Path("/scratch"), logs)
    on_host = isinstance(backend, HostBackend)
    result: dict[str, Any] = {
        "backend": backend.name,
        "workload": spec["workload"],
        "accel": "host" if on_host else accelerator(),
        "durability": backend.durability,
        "cache": backend.cache,
        "mount_options": backend.options,
        "status": "failed",
        "metrics": [],
        "checks": [],
        "notes": [],
    }
    # Emulation is an order of magnitude slower.
    timeout = spec["timeout"] * (10 if result["accel"] == "tcg" else 1)
    vm: Vm | None = None
    agent: subprocess.Popen[bytes] | None = None
    started = time.monotonic()
    try:
        backend.create(DISK_SIZES[spec["profile"]])
        backend.start()
        parameters = {
            "workload": spec["workload"],
            "profile": spec["profile"],
            "fstype": backend.fstype,
            "source": "/dev/vdb" if backend.fstype == "ext4" else backend.source,
            "options": backend.options,
            "sabotage": "1" if spec.get("sabotage") else "0",
        }
        if on_host:
            agent, link = start_host_agent(parameters, logs)
            storage_pid = backend.daemon.pid if backend.daemon else None
        else:
            vm = Vm(
                backend, parameters, memory_mib=spec["guest_memory_mib"], cpus=spec["guest_cpus"],
                console=logs.with_suffix(".console.log"), agent_disk=Path(spec["agent_disk"]),
                kernel=spec["kernel"],
            )  # fmt: skip
            link = vm.start()
            result["guest_kernel_flavour"] = vm.kernel
            assert vm.process is not None
            storage_pid = backend.daemon.pid if backend.daemon else vm.process.pid
        if storage_pid is not None:
            result["storage_process"] = Path(f"/proc/{storage_pid}/comm").read_text().strip()
        converse(link, backend, storage_pid, result, timeout)
        if vm is not None:
            if vm.wait(timeout / 4) != 0:
                raise RuntimeError(f"QEMU failed: {vm.errors()}")
        elif agent is not None:
            agent.wait(60)
        result["daemon_exit"] = backend.stop()
        result["disk_bytes"] = backend.disk_bytes()
        result["offline_check"] = backend.check()
        result["blocks"] = backend.blocks()
    except Exception as error:
        traceback.print_exc()
        result["status"] = "failed"
        result["error"] = f"{type(error).__name__}: {error}"
    finally:
        if vm is not None:
            vm.kill()
        if agent is not None and agent.poll() is None:
            agent.kill()
        backend.kill()
    if result["status"] != "ok":
        # A run that fails has no number, whatever it measured before.
        result["metrics"] = []
        result["console_tail"] = tail(logs.with_suffix(".console.log"), 3000)
    result["duration_s"] = time.monotonic() - started
    result["container_memory"] = container_memory()
    return result


def converse(
    link: Link, backend: Backend, pid: int | None, result: dict[str, Any], timeout: float
) -> None:
    """Serve the agent's requests until it gives its verdict. `pid` is the
    process that does the storage: None when that is the host kernel."""
    sampler = Sampler(pid)
    sampler.start()
    tracer = Tracer(pid, Path("/scratch/trace.txt"))
    verdict: dict[str, Any] | None = None
    try:
        for message in link.messages(timeout):
            match message:
                case {"type": "log", "text": text}:
                    print(f"  {text}", flush=True)
                case {"type": "environment"}:
                    result["guest"] = {k: v for k, v in message.items() if k != "type"}
                case {"type": "request", "what": "begin"}:
                    backend.evict()
                    sampler.mark_begin()
                    link.reply()
                case {"type": "request", "what": "end"}:
                    sampler.mark_end()
                    link.reply()
                case {"type": "request", "what": "evict"}:
                    backend.evict()
                    link.reply()
                case {"type": "request", "what": "warm"}:
                    backend.warm()
                    link.reply()
                case {"type": "request", "what": "mark", "name": name}:
                    sampler.mark(name)
                    link.reply()
                case {"type": "request", "what": "trace-start"}:
                    tracer.start()
                    link.reply()
                case {"type": "request", "what": "trace-stop"}:
                    link.reply(**tracer.stop())
                case {"type": "result"}:
                    verdict = message
                    break
    finally:
        result["storage"] = sampler.stop()
        link.close()
    if verdict is None:
        raise RuntimeError("the guest died before giving a result")
    if not verdict["ok"]:
        raise RuntimeError(verdict["error"])
    result.update(
        status="ok",
        metrics=verdict["metrics"],
        checks=verdict["checks"],
        notes=verdict["notes"],
    )


def start_host_agent(
    parameters: dict[str, str], logs: Path
) -> tuple[subprocess.Popen[bytes], Link]:
    path = Path("/run/agent.sock")
    path.unlink(missing_ok=True)
    with socket.socket(socket.AF_UNIX) as server:
        server.bind(str(path))
        server.listen(1)
        server.settimeout(60)
        script = Path(__file__).resolve().parent.parent / "guest" / "agent.py"
        words = [f"flocon.{key}={value}" for key, value in parameters.items()]
        with open(logs.with_suffix(".agent.log"), "wb") as log:
            agent = subprocess.Popen(
                [sys.executable, script, f"flocon.socket={path}", *words], stdout=log, stderr=log
            )
        link, _ = server.accept()
    link.settimeout(None)
    return agent, Link(link)


def container_memory() -> dict[str, int]:
    """Peak and OOM kills of the whole container."""
    found: dict[str, int] = {}
    try:
        found["peak_bytes"] = int(Path("/sys/fs/cgroup/memory.peak").read_text())
        for line in Path("/sys/fs/cgroup/memory.events").read_text().splitlines():
            key, value = line.split()
            if key == "oom_kill":
                found["oom_kills"] = int(value)
    except (OSError, ValueError):
        pass
    return found
