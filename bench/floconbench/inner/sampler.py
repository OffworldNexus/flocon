"""Memory and CPU of the storage process, sampled from /proc.

A vhost-user daemon and QEMU both map the guest memory, so their VmHWM contains
it. Anonymous RSS does not (guest memory is a shared memfd for every backend):
that is the number to compare.
"""

from __future__ import annotations

import os
import threading
import time
from pathlib import Path

TICKS = os.sysconf("SC_CLK_TCK")


class Sampler(threading.Thread):
    def __init__(self, pid: int | None, interval: float = 0.2) -> None:
        super().__init__(daemon=True)
        self.pid = pid
        self.interval = interval
        self.peaks: dict[str, int] = {}
        self.begin: dict[str, float] = {}
        self.finish: dict[str, float] = {}
        self._halt = threading.Event()

    def run(self) -> None:
        turn = 0
        while not self._halt.is_set():
            # smaps_rollup walks the page tables: sample it ten times less.
            self.sample(rollup=turn % 10 == 0)
            turn += 1
            self._halt.wait(self.interval)

    def sample(self, rollup: bool = True) -> dict[str, int]:
        now = read_fields(
            Path(f"/proc/{self.pid}/status"), ("VmHWM", "RssAnon", "RssFile", "RssShmem")
        )
        if rollup:
            now |= read_fields(Path(f"/proc/{self.pid}/smaps_rollup"), ("Pss", "Pss_Anon"))
        for key, value in now.items():
            self.peaks[key] = max(self.peaks.get(key, 0), value)
        return now

    def mark_begin(self) -> None:
        self.begin = {"cpu": cpu_seconds(self.pid), "time": time.monotonic(), **self.sample()}

    def mark_end(self) -> None:
        self.finish = {"cpu": cpu_seconds(self.pid), "time": time.monotonic(), **self.sample()}

    def stop(self) -> dict[str, float | int | None]:
        self._halt.set()
        self.join()
        if self.pid is None:
            return {}
        cpu = self.finish["cpu"] - self.begin["cpu"] if self.begin and self.finish else None
        return {
            "vm_hwm_kib": self.peaks.get("VmHWM"),
            "peak_anon_kib": self.peaks.get("RssAnon"),
            "anon_at_begin_kib": self.begin.get("RssAnon"),
            "anon_at_end_kib": self.finish.get("RssAnon"),
            "peak_file_kib": self.peaks.get("RssFile"),
            "peak_shmem_kib": self.peaks.get("RssShmem"),
            "peak_pss_kib": self.peaks.get("Pss"),
            "peak_pss_anon_kib": self.peaks.get("Pss_Anon"),
            "cpu_seconds": cpu,
        }


def read_fields(path: Path, names: tuple[str, ...]) -> dict[str, int]:
    try:
        lines = path.read_text().splitlines()
    except OSError:
        return {}
    pairs = (line.split(":", 1) for line in lines if ":" in line)
    return {key: int(value.split()[0]) for key, value in pairs if key in names}


def cpu_seconds(pid: int | None) -> float:
    """CPU time of a process, without the virtual CPUs of QEMU: those run the
    guest. Threads that ended are in the total of the process."""
    total = stat_seconds(Path(f"/proc/{pid}/stat"))
    for thread in Path(f"/proc/{pid}/task").glob("*"):
        try:
            name = (thread / "comm").read_text()
        except OSError:
            continue
        if name.startswith("CPU "):
            total -= stat_seconds(thread / "stat")
    return total


def stat_seconds(path: Path) -> float:
    try:
        fields = path.read_text().rpartition(")")[2].split()
    except OSError:
        return 0.0
    return (int(fields[11]) + int(fields[12])) / TICKS
