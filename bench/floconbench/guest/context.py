"""What a workload gets to work with: a directory, timers, checks, cache drops."""

from __future__ import annotations

import os
import subprocess
import time
from collections.abc import Iterator, Sequence
from contextlib import contextmanager
from pathlib import Path
from typing import Any

from .channel import Channel


class CheckFailed(Exception):
    """The data is not what it should be: the run has no valid number."""


def syncfs(path: Path) -> None:
    """Flush the file system under test only."""
    subprocess.run(["sync", "-f", str(path)], check=True)


class Context:
    def __init__(self, root: Path, profile: str, channel: Channel, sabotage: bool) -> None:
        self.root = root
        self.profile = profile
        self.channel = channel
        self.sabotage = sabotage
        self.metrics: list[dict[str, Any]] = []
        self.checks: list[str] = []
        self.notes: list[str] = []

    def pick[T](self, smoke: T, standard: T, full: T) -> T:
        """Choose a size for the current profile."""
        return {"smoke": smoke, "standard": standard, "full": full}[self.profile]

    def metric(self, name: str, value: float, unit: str, better: str) -> None:
        if better not in ("lower", "higher"):
            raise ValueError(better)
        self.metrics.append({"name": name, "value": value, "unit": unit, "better": better})
        self.log(f"{name}: {value:.4g} {unit}")

    def rate(self, name: str, count: float, seconds: float, unit: str) -> None:
        self.metric(name, count / max(seconds, 1e-9), unit, "higher")

    @contextmanager
    def timed(self, name: str, flush: bool = False) -> Iterator[None]:
        """Record a duration. With `flush`, writes count until they are stored."""
        start = time.monotonic()
        yield
        if flush:
            syncfs(self.root)
        self.metric(name, time.monotonic() - start, "s", "lower")

    def check(self, ok: bool, what: str, detail: str = "") -> None:
        if not ok:
            raise CheckFailed(f"{what}: {detail}" if detail else what)
        self.checks.append(what)

    def note(self, text: str) -> None:
        if text not in self.notes:
            self.notes.append(text)

    def log(self, text: str) -> None:
        self.channel.send("log", text=text)

    @contextmanager
    def phase(self, name: str) -> Iterator[None]:
        """Marks the storage process's counters before and after a step, so that its cost is
        reported under `name` (see `phases` in the results). The step itself is not timed here."""
        self.channel.request("mark", name=f"{name}:begin")
        yield
        self.channel.request("mark", name=f"{name}:end")

    def warm(self) -> None:
        """Have the host read the storage into its page cache, so that the next step finds it there."""
        self.channel.request("warm")

    def drop_caches(self) -> None:
        """Make the next reads cold in the guest, and on the host where possible."""
        syncfs(self.root)
        try:
            Path("/proc/sys/vm/drop_caches").write_text("3")
        except OSError:
            # Host backends: a container may not drop the global cache.
            for directory, _, names in os.walk(self.root):
                for name in names:
                    evict(Path(directory, name))
            self.note("no global cache drop: file pages evicted, dentries and inodes stay warm")
        self.channel.request("evict")

    def run(
        self,
        command: Sequence[str | Path],
        *,
        user: str | None = None,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
        stdin: str | None = None,
    ) -> str:
        """Run a command and return its output; its failure fails the workload."""
        done = subprocess.run(
            [str(part) for part in command],
            user=user,
            group=user,
            extra_groups=[] if user else None,
            cwd=cwd or "/",
            env={**os.environ, **(env or {})},
            input=stdin,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
        )
        if done.returncode != 0:
            shown = " ".join(str(part) for part in command)[:200]
            raise RuntimeError(f"`{shown}` exited {done.returncode}: {done.stdout[-1500:]}")
        return done.stdout


def evict(path: Path) -> None:
    """Ask the kernel to forget the clean pages of a file."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return
    try:
        os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    except OSError:
        pass
    finally:
        os.close(fd)
