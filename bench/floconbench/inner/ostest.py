"""Full-OS test: a Debian whose root is the storage under test, killed mid-load."""

from __future__ import annotations

import time
import traceback
from pathlib import Path
from typing import Any

from .backends import BACKENDS, Backend, HostBackend
from .runner import DISK_SIZES, converse
from .vm import Vm, accelerator, tail


class Report:
    def __init__(self) -> None:
        self.steps: list[dict[str, Any]] = []

    def add(self, name: str, ok: bool, detail: str, seconds: float) -> None:
        self.steps.append({"name": name, "ok": ok, "detail": detail, "seconds": seconds})
        print(f"[{'ok' if ok else 'FAIL'}] {name} ({seconds:.1f} s): {detail[:600]}", flush=True)

    @property
    def ok(self) -> bool:
        return bool(self.steps) and all(step["ok"] for step in self.steps)


def lost_transactions(acked: dict[str, int], found: dict[str, dict[str, int]]) -> list[str]:
    """Compare what the runner saw acknowledged with what survived the kill.

    Each client numbers its commits 1, 2, 3... and waits for each one, so what
    is there must be an unbroken prefix at least as long as what was
    acknowledged. A little more is normal: committed, but killed before saying so.
    """
    problems = []
    for client, last in sorted(acked.items()):
        entry = found.get(client, {"contiguous": 0, "highest": 0, "corrupt": 0})
        if entry["contiguous"] < last:
            problems.append(f"{client}: {last} acknowledged, only 1..{entry['contiguous']} present")
        if entry["highest"] != entry["contiguous"]:
            problems.append(f"{client}: hole before {entry['highest']}")
        if entry["corrupt"]:
            problems.append(f"{client}: {entry['corrupt']} corrupt entries")
    return problems


def run_os_test(spec: dict[str, Any], out: Path) -> dict[str, Any]:
    logs = out / "logs" / spec["id"]
    backend = BACKENDS[spec["backend"]](Path("/scratch"), logs)
    if isinstance(backend, HostBackend):
        raise SystemExit("os-test needs a VM backend")
    accel = accelerator()
    report = Report()
    result: dict[str, Any] = {
        "backend": backend.name,
        "accel": accel,
        "durability": backend.durability,
        "cache": backend.cache,
        "steps": report.steps,
    }
    test = OsTest(spec, backend, logs, report, scale=10 if accel == "tcg" else 1)
    try:
        test.build()
        acked = test.install_and_kill()
        result["acknowledged"] = acked
        test.verify(acked)
        result["disk_bytes"] = backend.disk_bytes()
    except Exception as error:
        traceback.print_exc()
        report.add("the test itself", False, f"{type(error).__name__}: {error}", 0)
        result["console_tail"] = tail(test.console, 4000)
    finally:
        if test.vm is not None:
            test.vm.kill()
        backend.kill()
    result["status"] = "ok" if report.ok else "failed"
    return result


class OsTest:
    def __init__(
        self, spec: dict[str, Any], backend: Backend, logs: Path, report: Report, scale: int
    ) -> None:
        self.spec = spec
        self.backend = backend
        self.logs = logs
        self.report = report
        self.scale = scale
        self.console = logs.with_suffix(".build.console.log")
        self.vm: Vm | None = None

    def machine(self, phase: str, parameters: dict[str, str], boot_from_test: bool) -> Vm:
        self.console = self.logs.with_suffix(f".{phase}.console.log")
        self.vm = Vm(
            self.backend, parameters, memory_mib=self.spec["guest_memory_mib"],
            cpus=self.spec["guest_cpus"], console=self.console,
            agent_disk=Path(self.spec["agent_disk"]), kernel=self.spec["kernel"],
            boot_from_test=boot_from_test,
        )  # fmt: skip
        return self.vm

    def build(self) -> None:
        """Extract the Debian root through the mounted file system, in a VM."""
        start = time.monotonic()
        self.backend.create(DISK_SIZES["smoke"])
        self.backend.start()
        parameters = {
            "workload": "os-build",
            "fstype": self.backend.fstype,
            "source": "/dev/vdb" if self.backend.fstype == "ext4" else self.backend.source,
            "options": self.backend.options,
        }
        vm = self.machine("build", parameters, boot_from_test=False)
        link = vm.start()
        assert vm.process is not None
        pid = self.backend.daemon.pid if self.backend.daemon else vm.process.pid
        outcome: dict[str, Any] = {}
        converse(link, self.backend, pid, outcome, 600 * self.scale)
        vm.wait(60 * self.scale)
        self.backend.stop()
        self.report.add(
            "build the root", True, "; ".join(outcome["checks"] + outcome["notes"]),
            time.monotonic() - start,
        )  # fmt: skip

    def install_and_kill(self) -> dict[str, int]:
        """First boot, up to the SIGKILL of QEMU and of the daemon under load."""
        self.backend.start()
        vm = self.machine("install", {"phase": "install"}, boot_from_test=True)
        link = vm.start()
        acked: dict[str, int] = {}
        clients: list[str] = []
        load_start = 0.0
        for message in link.messages(900 * self.scale):
            match message:
                case {"type": "step"}:
                    self.step(message)
                case {"type": "load-started"}:
                    clients = message["clients"]
                    load_start = time.monotonic()
                case {"type": "ack", "client": client, "seq": seq}:
                    acked[client] = seq
                case {"type": "abort"}:
                    raise RuntimeError("the first boot failed, nothing to kill")
            wanted = self.spec["kill_after_acks"]
            if (
                clients
                and time.monotonic() - load_start >= self.spec["kill_after_seconds"]
                and all(acked.get(client, 0) >= wanted for client in clients)
            ):
                break
        else:
            raise RuntimeError("the guest died before the kill")
        # The daemon first: QEMU gets no chance to pass on anything else.
        self.backend.kill()
        vm.kill()
        # Acknowledgements already in the socket count: the guest did send them.
        for message in link.messages(30):
            if message["type"] == "ack":
                acked[message["client"]] = message["seq"]
        link.close()
        seconds = time.monotonic() - load_start
        self.report.add("SIGKILL under load", True, f"acknowledged: {acked}", seconds)
        return acked

    def verify(self, acked: dict[str, int]) -> None:
        """Second boot, on what the kill left."""
        self.backend.start()
        vm = self.machine("verify", {"phase": "verify"}, boot_from_test=True)
        link = vm.start()
        finished = False
        compared = False
        for message in link.messages(900 * self.scale):
            match message:
                case {"type": "step"}:
                    self.step(message)
                case {"type": "ledgers", "found": found}:
                    compared = True
                    problems = lost_transactions(acked, found)
                    total = sum(acked.values())
                    self.report.add(
                        "acknowledged transactions survive", not problems,
                        "; ".join(problems) or f"all {total} acknowledged commits are there", 0,
                    )  # fmt: skip
                case {"type": "verified"}:
                    finished = True
                    break
        if not finished or not compared:
            self.report.add("second boot", False, "the ledgers were never compared", 0)
        start = time.monotonic()
        code = vm.wait(180 * self.scale)
        link.close()
        text = f"QEMU status {code}, daemon {self.backend.stop()}"
        self.report.add("clean shutdown", code == 0, text, time.monotonic() - start)
        start = time.monotonic()
        try:
            self.report.add("offline check", True, self.backend.check(), time.monotonic() - start)
        except Exception as error:
            self.report.add("offline check", False, str(error), time.monotonic() - start)

    def step(self, message: dict[str, Any]) -> None:
        self.report.add(message["name"], message["ok"], message["detail"], message["seconds"])
