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
        self.marks: dict[str, dict[str, float]] = {}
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
        self.begin = {
            "cpu": cpu_seconds(self.pid),
            "time": time.monotonic(),
            **self.sample(),
            **accounts(self.pid),
        }

    def mark_end(self) -> None:
        self.finish = {
            "cpu": cpu_seconds(self.pid),
            "time": time.monotonic(),
            **self.sample(),
            **accounts(self.pid),
        }

    def mark(self, name: str) -> None:
        """A named counter reading, taken by the workload around one of its steps."""
        self.marks[name] = {
            "time": time.monotonic(),
            "cpu": cpu_seconds(self.pid),
            **accounts(self.pid),
        }

    def phases(self) -> dict[str, dict[str, float]]:
        """Between each `<step>:begin` and `<step>:end` mark: the seconds, the CPU of the storage
        process, and the deltas of `ACCOUNTED`. A step without both marks is left out."""
        found = {}
        for name in self.marks:
            step, _, edge = name.rpartition(":")
            if edge != "begin" or f"{step}:end" not in self.marks:
                continue
            begin, end = self.marks[name], self.marks[f"{step}:end"]
            found[step] = {
                "seconds": end["time"] - begin["time"],
                # The same clock as the kernel's scheduler events (CLOCK_MONOTONIC, in ns): they
                # place each wait of a thread in its step.
                "begin_ns": round(begin["time"] * 1e9),
                "end_ns": round(end["time"] * 1e9),
                "cpu_seconds": end["cpu"] - begin["cpu"],
                **{key: end[key] - begin[key] for key in ACCOUNTED if key in begin and key in end},
            }
        return found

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
            **self.deltas(),
            "phases": self.phases(),
        }

    def deltas(self) -> dict[str, int]:
        """What the storage process and its disk did between the two marks: the bytes it
        wrote and asked the kernel to write, its context switches (each one a wait or a
        hand-over between threads), and the sectors the disk wrote. Empty when a mark is
        missing. The disk is the whole device: on a machine with other work, it counts that too."""
        if not self.begin or not self.finish:
            return {}
        return {
            key: self.finish[key] - self.begin[key]
            for key in ACCOUNTED
            if key in self.begin and key in self.finish
        }


# Counters of the storage process, and of the partition its files are on: what a write costs
# below the system calls. `write_bytes` is what reaches the storage layer, `read_bytes` what
# had to come from the disk (neither the process nor the host's page cache held it), `wchar`
# and `rchar` what it asked for by system calls: reads the page cache served are in `rchar`
# only. Their deltas are the cost of a workload, per byte or per operation.
ACCOUNTED = (
    "wchar",
    "write_bytes",
    "syscw",
    "rchar",
    "read_bytes",
    "syscr",
    "ctx_voluntary",
    "ctx_involuntary",
    "disk_sectors_written",
)


def accounts(pid: int | None) -> dict[str, int]:
    """The counters of `ACCOUNTED` at this moment. Disk sectors are 512 bytes each."""
    if pid is None:
        return {}
    found = read_fields(
        Path(f"/proc/{pid}/io"),
        ("wchar", "write_bytes", "syscw", "rchar", "read_bytes", "syscr"),
    )
    for thread in Path(f"/proc/{pid}/task").glob("*"):
        status = read_fields(
            thread / "status", ("voluntary_ctxt_switches", "nonvoluntary_ctxt_switches")
        )
        found["ctx_voluntary"] = found.get("ctx_voluntary", 0) + status.get(
            "voluntary_ctxt_switches", 0
        )
        found["ctx_involuntary"] = found.get("ctx_involuntary", 0) + status.get(
            "nonvoluntary_ctxt_switches", 0
        )
    sectors = disk_sectors_written(Path("/scratch"))
    if sectors is not None:
        found["disk_sectors_written"] = sectors
    return found


def disk_sectors_written(path: Path) -> int | None:
    """Sectors written to the partition that holds `path`, from /proc/diskstats. It is the
    partition, not the whole disk: the device of the file system is what `st_dev` names."""
    try:
        device = os.stat(path).st_dev
    except OSError:
        return None
    major, minor = os.major(device), os.minor(device)
    try:
        lines = Path("/proc/diskstats").read_text().splitlines()
    except OSError:
        return None
    for line in lines:
        fields = line.split()
        if len(fields) > 9 and (int(fields[0]), int(fields[1])) == (major, minor):
            return int(fields[9])
    return None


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
