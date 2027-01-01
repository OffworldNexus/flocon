"""The slow disk, in the guest: one scenario of `bench/run slow-disk`, on Flocon mounted by FUSE.

The image is on a disk of its own: ext4 on a dm-delay device, so that each flush costs time, and Flocon runs in a cgroup
whose `io.max` limits the bytes it writes per second, its writeback and its log included. The disk is measured first,
from inside that cgroup. The files are written and the image is complete before the window starts, so the figures are
those of the window alone.

Writers are threads of this process, each with one operation in progress. N threads on one file are not a queue of depth
N for Flocon: its FUSE mount lets the kernel send one direct write of a file at a time, and the others wait in the
kernel. Writes to different files, reads and changes of names go side by side.
"""

from __future__ import annotations

import gc
import itertools
import json
import mmap
import os
import random
import shutil
import sqlite3
import subprocess
import threading
import time
import traceback
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

from ..stall import delay_table, io_max_line, summarize
from .channel import Channel

MNT = Path("/mnt/test")
DATA = Path("/run/slow")
IMAGE = DATA / "image.flocon"
CARRIED = Path("/run/agent/flocon")  # the binary under test, on a file system that the initramfs mounts noexec
FLOCON = Path("/tmp/flocon")
FLOCON_LOG = Path("/run/flocon.log")
CGROUPS = Path("/sys/fs/cgroup")
CGROUP = CGROUPS / "flocon"
DISK_SERIAL = "flocon-slow"
PAGE = 4096
MIB = 2**20
# Files written before the window, in MiB.
LAYOUTS: dict[str, dict[str, int]] = {
    "steady": {"a": 128},
    "light-heavy": {"light": 16, "heavy": 256},
    "reads-creates": {"a": 128, "other": 16},
    "outside-reader": {"a": 128},
    "tiny-creates": {"a": 64},
}
# Run in Flocon's cgroup: what the disk does for a process that writes through the page cache, as SQLite does.
PROBE = """
import json, os, statistics, sys, time
fd = os.open(sys.argv[1], os.O_CREAT | os.O_WRONLY, 0o600)
chunk = os.urandom(1 << 20)
start = time.monotonic()
for _ in range(100):
    os.write(fd, chunk)
os.fsync(fd)
write = 100 * (1 << 20) / 1e6 / (time.monotonic() - start)
flushes = []
for i in range(50):
    start = time.monotonic()
    os.pwrite(fd, chunk[:4096], i * 4096)
    os.fdatasync(fd)
    flushes.append((time.monotonic() - start) * 1e3)
os.unlink(sys.argv[1])
print(json.dumps({"write_mb_s": round(write, 1), "flush_p50_ms": round(statistics.median(flushes), 2)}))
"""


class Run:
    """The operations of one window. Threads run until `stop`; a failure of one stops them all."""

    def __init__(self) -> None:
        self.ops: list[tuple[str, float, float, int]] = []
        self.stop = threading.Event()
        self.threads: list[threading.Thread] = []
        self.descriptors: list[int] = []  # closed after the writers, or the mount stays busy
        self.errors: list[str] = []
        self.notes: list[str] = []  # what happened in the window, for the report
        self.begin = time.monotonic()

    def open(self, path: Path, flags: int) -> int:
        fd = os.open(path, flags)
        self.descriptors.append(fd)
        return fd

    def spawn(self, target: Callable[..., None], *args: Any) -> None:
        thread = threading.Thread(target=self._guard, args=(target, *args), daemon=True)
        thread.start()
        self.threads.append(thread)

    def _guard(self, target: Callable[..., None], *args: Any) -> None:
        try:
            target(*args)
        except Exception as error:  # noqa: BLE001 - reported as the scenario's failure
            self.errors.append(f"{target.__name__}: {error!r}")
            self.stop.set()

    def op(self, kind: str, nbytes: int, call: Callable[..., Any], *args: Any) -> None:
        start = time.monotonic()
        call(*args)
        self.ops.append((kind, start, time.monotonic(), nbytes))

    def finish(self) -> None:
        self.stop.set()
        for thread in self.threads:
            thread.join(timeout=600)
            if thread.is_alive():
                raise RuntimeError("a writer did not return within 10 minutes")
        for fd in self.descriptors:
            os.close(fd)


def random_page() -> mmap.mmap:
    """A page that O_DIRECT accepts, with bytes that do not compress to nothing."""
    page = mmap.mmap(-1, PAGE)
    page.write(os.urandom(PAGE))
    return page


def rewrites(run: Run, fd: int, blocks: int, kind: str) -> None:
    page, rng = random_page(), random.Random()
    while not run.stop.is_set():
        run.op(kind, PAGE, os.pwrite, fd, page, rng.randrange(blocks) * PAGE)


def heavy(run: Run, fd: int, size: int, blocks: Iterator[int]) -> None:
    """One of several writers of one sequential stream: they take the next block from `blocks`."""
    buffer = mmap.mmap(-1, MIB)
    buffer.write(os.urandom(MIB))
    while not run.stop.is_set():
        run.op("heavy", MIB, os.pwrite, fd, buffer, next(blocks) * MIB % size)


def light(run: Run, fd: int, blocks: int) -> None:
    page, rng = random_page(), random.Random()
    while not run.stop.is_set():
        run.op("light", PAGE, os.pwrite, fd, page, rng.randrange(blocks) * PAGE)
        time.sleep(0.05)


def prober(run: Run, other: int) -> None:
    """Reads that bypass the cache, creations and lookups of names that do not exist."""
    page, rng, made = random_page(), random.Random(), 0
    os.makedirs(MNT / "made", exist_ok=True)

    def read() -> None:
        os.preadv(other, [page], rng.randrange(16 * MIB // PAGE) * PAGE)

    def create() -> None:
        nonlocal made
        made += 1
        os.close(os.open(MNT / "made" / f"f{made}", os.O_CREAT | os.O_WRONLY, 0o644))

    def lookup() -> None:
        os.path.exists(MNT / "made" / f"missing{made}")

    while not run.stop.is_set():
        run.op("read", PAGE, read)
        run.op("create", 0, create)
        run.op("lookup", 0, lookup)
        time.sleep(0.02)


def read_ahead(run: Run) -> None:
    """Reads through the cache of the kernel, which reads ahead with requests of its own."""
    while not run.stop.is_set():
        fd = os.open(MNT / "other", os.O_RDONLY)
        os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        try:
            for _ in range(16):
                if run.stop.is_set():
                    break
                run.op("readahead", MIB, os.read, fd, MIB)
                time.sleep(0.02)
        finally:
            os.close(fd)


def tiny(run: Run, index: int, size: int) -> None:
    """One byte written at random, a file created, and an attribute set: each changes pages for few bytes."""
    rng, made = random.Random(index), 0
    # Direct, so that each byte reaches Flocon when it is written: the mount's writeback cache keeps the others.
    fd = os.open(MNT / "a", os.O_WRONLY | os.O_DIRECT)
    directory = MNT / f"d{index}"
    os.makedirs(directory, exist_ok=True)

    def write() -> None:
        os.pwrite(fd, b"x", rng.randrange(size))

    def create() -> None:
        nonlocal made
        made += 1
        os.close(os.open(directory / str(made), os.O_CREAT | os.O_WRONLY, 0o644))

    def attribute() -> None:
        os.setxattr(directory, f"user.{rng.randrange(50)}", os.urandom(64))

    try:
        while not run.stop.is_set():
            run.op("tiny", 1, write)
            run.op("create", 0, create)
            run.op("xattr", 0, attribute)
    finally:
        os.close(fd)


def outside_reader(run: Run, seconds: int) -> None:
    """Another program holds a read transaction on the image, as a backup does: the log cannot start over meanwhile.
    It starts after a third of the window and holds for a third."""
    run.stop.wait(seconds / 3)
    db = sqlite3.connect(IMAGE, isolation_level=None)
    try:
        db.execute("begin")
        db.execute("select count(*) from inode").fetchone()
        held = time.monotonic() - run.begin
        run.stop.wait(seconds / 3)
        db.execute("commit")
        until = time.monotonic() - run.begin
        run.notes.append(f"another program held a read transaction from {held:.0f} s to {until:.0f} s")
    finally:
        db.close()


def log_size(run: Run, sizes: list[int]) -> None:
    """The write-ahead log, once a second, in MiB: it says how far the disk is behind."""
    log = Path(f"{IMAGE}-wal")
    while True:
        try:
            sizes.append(round(log.stat().st_size / MIB))
        except FileNotFoundError:
            sizes.append(0)
        if run.stop.wait(1):
            return


def start_writers(name: str, run: Run, seconds: int) -> None:
    """Start the writers of one scenario; they run until `run.finish`."""
    if name in ("steady", "reads-creates", "outside-reader"):
        fd = run.open(MNT / "a", os.O_RDWR | os.O_DIRECT)
        for _ in range(32):
            run.spawn(rewrites, run, fd, 128 * MIB // PAGE, "write")
        if name == "reads-creates":
            run.spawn(prober, run, run.open(MNT / "other", os.O_RDONLY | os.O_DIRECT))
            run.spawn(read_ahead, run)
        elif name == "outside-reader":
            run.spawn(outside_reader, run, seconds)
    elif name == "light-heavy":
        heavy_fd = run.open(MNT / "heavy", os.O_WRONLY | os.O_DIRECT)
        light_fd = run.open(MNT / "light", os.O_WRONLY | os.O_DIRECT)
        blocks = itertools.count()
        for _ in range(8):
            run.spawn(heavy, run, heavy_fd, 256 * MIB, blocks)
        run.spawn(light, run, light_fd, 16 * MIB // PAGE)
    elif name == "tiny-creates":
        for index in range(16):
            run.spawn(tiny, run, index, 64 * MIB)  # the offsets of the one-byte writes, in bytes
    else:
        raise ValueError(f"no scenario {name}")


def command(*words: str | Path) -> str:
    done = subprocess.run(
        [str(word) for word in words], capture_output=True, text=True, errors="replace",
        env={**os.environ, "DM_DISABLE_UDEV": "1"},  # no udev in this guest: dmsetup makes the nodes itself
    )  # fmt: skip
    if done.returncode != 0:
        raise RuntimeError(f"{Path(words[0]).name} exited {done.returncode}: {(done.stdout + done.stderr)[-600:]}")
    return done.stdout


def in_cgroup(*words: str | Path) -> str:
    """Run a command in Flocon's cgroup; a daemon that it starts stays there."""
    return command("bash", "-c", f'echo $$ > {CGROUP}/cgroup.procs; exec "$@"', "bash", *words)


def slow_disk(flush_ms: int) -> str:
    """Put dm-delay on the disk with the serial `flocon-slow`, formatted already, and mount it. Returns the
    `major:minor` of the slow device."""
    name = next(
        path.parent.name
        for path in Path("/sys/block").glob("vd*/serial")
        if path.read_text().strip() == DISK_SERIAL
    )
    sectors = int(Path(f"/sys/block/{name}/size").read_text())
    try:
        command("dmsetup", "--noudevsync", "create", "slow", "--table", delay_table(sectors, f"/dev/{name}", flush_ms))
    except RuntimeError as error:
        raise RuntimeError(f"no dm-delay in the guest? `bench/run image` builds it in. {error}") from error
    DATA.mkdir()
    command("mount", "/dev/mapper/slow", DATA)
    device = os.stat("/dev/mapper/slow").st_rdev
    return f"{os.major(device)}:{os.minor(device)}"


def make_cgroup() -> None:
    if not (CGROUPS / "cgroup.controllers").exists():
        command("mount", "-t", "cgroup2", "none", CGROUPS)
    # With the memory controller, the writeback of the daemon's pages counts against its io.max too.
    (CGROUPS / "cgroup.subtree_control").write_text("+io +memory")
    CGROUP.mkdir()


def limit(device: str, write_bps: int) -> None:
    (CGROUP / "io.max").write_text(io_max_line(device, write_bps))


def mount() -> None:
    # The guest has neither a journal nor syslog: the daemon's messages go to a file.
    in_cgroup(FLOCON, "--log-level", "warn", "--log-file", FLOCON_LOG, "mount", IMAGE, MNT, "--daemonize")
    if not os.path.ismount(MNT):
        raise RuntimeError("flocon did not mount")


def unmount() -> float:
    """`flocon umount` returns once the image is complete and alone. Returns the seconds it took."""
    start = time.monotonic()
    command(FLOCON, "--log-level", "warn", "--log-file", FLOCON_LOG, "umount", MNT)
    return time.monotonic() - start


def fill(name: str) -> None:
    for file, mib in LAYOUTS[name].items():
        fd = os.open(MNT / file, os.O_CREAT | os.O_WRONLY, 0o644)
        for _ in range(mib):
            os.write(fd, os.urandom(MIB))
        os.fsync(fd)
        os.close(fd)


def check() -> str:
    """The file is sound SQLite, and sound Flocon."""
    found = command("sqlite3", IMAGE, "PRAGMA integrity_check; PRAGMA foreign_key_check;")
    if found.strip() != "ok":
        raise RuntimeError(f"SQLite integrity_check: {found[:600]}")
    command(FLOCON, "check", IMAGE)
    return "clean"


def scenario(channel: Channel, params: dict[str, str]) -> dict[str, Any]:
    name, seconds = params["scenario"], int(params["seconds"])
    write_bps = int(params["write_bps"])
    shutil.copy(CARRIED, FLOCON)
    device = slow_disk(int(params["flush_ms"]))
    make_cgroup()
    limit(device, write_bps)
    disk = json.loads(in_cgroup("python3", "-c", PROBE, DATA / "probe"))
    channel.send("log", text=f"disk: {disk['write_mb_s']} MB/s written, {disk['flush_p50_ms']} ms a write and flush")
    # The files are written without the limit: only the window is measured.
    limit(device, 0)
    command(FLOCON, "mkfs", IMAGE)
    mount()
    fill(name)
    unmount()  # everything is in the image: every window starts from the same state
    command("sync")
    Path("/proc/sys/vm/drop_caches").write_text("3")
    limit(device, write_bps)
    mount()
    run = Run()
    log_mib: list[int] = []
    # A collection of the recorded operations would stop the writers for longer than some waits that are measured.
    gc.disable()
    begin = run.begin = time.monotonic()
    run.spawn(log_size, run, log_mib)
    start_writers(name, run, seconds)
    run.stop.wait(seconds)  # ends early when a writer fails
    run.finish()
    end = time.monotonic()
    gc.enable()
    if run.errors:
        raise RuntimeError("; ".join(run.errors)[:800])
    channel.send("log", text="window done, completing the image")
    in_image = unmount()
    return {
        "stall": summarize(run.ops, begin, end), "log_mib": log_mib, "disk": disk, "notes": run.notes,
        "in_image_s": round(in_image, 2), "check": check(),
    }  # fmt: skip


def run(channel: Channel, params: dict[str, str]) -> int:
    try:
        channel.send("environment", kernel=os.uname().release, cpus=os.cpu_count())
        channel.send("result", ok=True, figures=scenario(channel, params))
        return 0
    except BaseException as error:  # noqa: BLE001 - the error is the result
        traceback.print_exc()
        try:
            said = FLOCON_LOG.read_text()[-600:]
        except OSError:
            said = ""
        channel.send("result", ok=False, error=f"{type(error).__name__}: {error} {said}".strip())
        return 1
