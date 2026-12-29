"""Overlayfs over Flocon images: the baseline of composable images (issue #32).

Every package is one Flocon image, mounted by the binary under test, and the mounts are stacked read-only with
overlayfs, with one writable layer on top. Package-sized directories, stacked the same way, are measured beside them
as a labelled comparison. This runs in the container, as root with CAP_SYS_ADMIN and /dev/fuse; `bench/run stack`
starts it and writes stack.json.

One overlay takes at most a few hundred layers, and the kernel says how many. A bigger stack is cut into overlays of
that size, under one more overlay: overlayfs takes two levels of stacking, and the rows say which.
"""

from __future__ import annotations

import ctypes
import errno
import math
import os
import random
import stat
import statistics
import subprocess
import time
import traceback
from collections.abc import Callable, Iterable, Sequence
from pathlib import Path
from typing import Any

from ..config import STACK_MAX_LAYERS

SCRATCH = Path("/scratch")
FLOCON = Path("/opt/flocon")  # the binary under test, mounted read-only by bench/run stack
LOG = Path("/out/logs/flocon.log")  # the messages of every command and daemon: kept with the results
SHARED_DIR = "usr/bin"  # every image adds files here: the directory that all of them share
SHARED_LIBS = "usr/lib/shared"
SHARED_NAMES = 64  # libcommon-NN.so is in every 64th image, with another content: duplicates
SHARED_SIZE = 16 * 1024
FILES_MEDIAN = 20  # files of an image, median; Debian's packages are about this
FILES_MAX = 200
SIZE_MEDIAN = 3000  # bytes, median of a file; most files are small, a few are large
SIZE_MAX = 2 << 20
CHANGES = 1000  # files of the writable layer that get a new first byte
SAMPLE = 200  # names looked up and read, at most, in the shared directory
WRITABLE_MAX = 1000  # the writable layer goes on the largest stack of up to this many images
BIG_MIB = (1, 16, 256, 1024)
MEMORY_STOP = 0.9  # new mounts stop when anonymous and kernel memory reach this share of the container's limit
MOUNT_TIMEOUT = 600
METACOPY_NO_DATA = 64 << 10  # a metadata-only copy-up adds at most this to the disk
MIB = 2**20

# The numbers are the same on x86-64 and arm64, which both use the generic table.
SYS_MOVE_MOUNT, SYS_FSOPEN, SYS_FSCONFIG, SYS_FSMOUNT = 429, 430, 431, 432
FSOPEN_CLOEXEC = FSMOUNT_CLOEXEC = 1
FSCONFIG_SET_STRING, FSCONFIG_CMD_CREATE = 1, 6
MOVE_MOUNT_F_EMPTY_PATH = 0x4
AT_FDCWD = -100
OPTION_PAGE = 4095  # the mount(2) option string must fit in one page, with its end

LIBC = ctypes.CDLL(None, use_errno=True)
LIBC.syscall.restype = ctypes.c_long
LIBC.umount2.argtypes = [ctypes.c_char_p, ctypes.c_int]
LIBC.umount2.restype = ctypes.c_int
LIBC.mount.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_ulong, ctypes.c_char_p]
LIBC.mount.restype = ctypes.c_int


class MountError(OSError):
    """A mount that overlayfs or the kernel refused, with the reason."""


class Checks:
    """What the run must prove. A failed check fails the run, as a failed verification fails a benchmark."""

    def __init__(self) -> None:
        self.items: list[dict[str, Any]] = []

    def add(self, name: str, ok: bool, detail: str = "") -> bool:
        self.items.append({"name": name, "ok": bool(ok), "detail": detail})
        return bool(ok)

    def add_once(self, name: str, ok: bool, detail: str = "") -> None:
        """One record for a check that every repeat makes: a failure replaces a pass, never the reverse."""
        for item in self.items:
            if item["name"] == name:
                if item["ok"] and not ok:
                    item.update(ok=False, detail=detail)
                return
        self.add(name, ok, detail)

    def all_ok(self) -> bool:
        return all(item["ok"] for item in self.items)


# --- Overlayfs mounts ----------------------------------------------------------------------------


def _log(fd: int) -> str:
    """What overlayfs said about the mount context, such as the reason it refused an option."""
    try:
        os.set_blocking(fd, False)
        text = os.read(fd, 4096).decode(errors="replace")
    except OSError:
        return ""
    return "; ".join(line[1:] for line in text.splitlines() if line)


def _check(value: int, what: str, fd: int | None = None) -> int:
    if value < 0:
        error = ctypes.get_errno()
        detail = _log(fd) if fd is not None else ""
        raise MountError(error, f"{what}: {os.strerror(error)}" + (f" ({detail})" if detail else ""))
    return value


def _configure(fd: int, key: str, value: str) -> None:
    _check(
        LIBC.syscall(SYS_FSCONFIG, fd, FSCONFIG_SET_STRING, key.encode(), value.encode(), 0),
        f"{key}", fd,
    )  # fmt: skip


def mount_overlay(
    target: Path,
    lowers: Sequence[Path],
    upper: Path | None = None,
    work: Path | None = None,
    options: Sequence[str] = (),
) -> None:
    """Mount overlayfs at `target`, the first lower layer on top. Without an upper it is read-only."""
    fd = _check(LIBC.syscall(SYS_FSOPEN, b"overlay", FSOPEN_CLOEXEC), "fsopen")
    try:
        for option in options:
            key, _, value = option.partition("=")
            _configure(fd, key, value)
        for lower in lowers:
            _configure(fd, "lowerdir+", str(lower))
        if upper is not None and work is not None:
            _configure(fd, "upperdir", str(upper))
            _configure(fd, "workdir", str(work))
        _check(LIBC.syscall(SYS_FSCONFIG, fd, FSCONFIG_CMD_CREATE, None, None, 0), "create", fd)
        mount_fd = _check(LIBC.syscall(SYS_FSMOUNT, fd, FSMOUNT_CLOEXEC, 0), "fsmount", fd)
    finally:
        os.close(fd)
    try:
        _check(
            LIBC.syscall(SYS_MOVE_MOUNT, mount_fd, b"", AT_FDCWD, os.fsencode(target), MOVE_MOUNT_F_EMPTY_PATH),
            "move_mount",
        )
    finally:
        os.close(mount_fd)


def option_string(lowers: Sequence[Path]) -> bytes:
    return b"lowerdir=" + b":".join(os.fsencode(lower) for lower in lowers)


def mount_option(target: Path, lowers: Sequence[Path]) -> None:
    """The old way: mount(2) with all the layers in one option string. The string is refused above one page here,
    before the kernel is asked: the answer would be an unrelated error."""
    data = option_string(lowers)
    if len(data) > OPTION_PAGE:
        raise MountError(errno.E2BIG, f"mount: option of {len(data)} bytes is over one page ({OPTION_PAGE})")
    if LIBC.mount(b"overlay", os.fsencode(target), b"overlay", 0, data) != 0:
        error = ctypes.get_errno()
        raise MountError(error, f"mount: {os.strerror(error)} (option of {len(data)} bytes)")


def unmount(target: Path) -> None:
    _check(LIBC.umount2(os.fsencode(target), 0), f"umount {target.name}")


def unmount_all(points: Sequence[Path]) -> None:
    for point in points:
        unmount(point)


def mount_middles(lowers: Sequence[Path], scratch: Path, limit: int) -> tuple[list[Path], list[Path]]:
    """The lower layers of a top overlay. A stack that one overlay cannot take is cut into overlays of `limit` layers,
    and those are the lowers of the top one. Returns (the lowers of the top overlay, the middle mount points, which
    the caller unmounts after the top one)."""
    if len(lowers) <= limit:
        return list(lowers), []
    middles: list[Path] = []
    try:
        for index, start in enumerate(range(0, len(lowers), limit)):
            point = scratch / f"middle-{index:03}"
            point.mkdir(parents=True, exist_ok=True)
            mount_overlay(point, lowers[start : start + limit])
            middles.append(point)
    except BaseException:
        unmount_all(list(reversed(middles)))
        raise
    return list(middles), list(middles)


def mount_stack(
    lowers: Sequence[Path],
    mnt: Path,
    scratch: Path,
    limit: int,
    upper: Path | None = None,
    work: Path | None = None,
) -> list[Path]:
    """Mount `mnt` over the lowers, through middle overlays when there are too many. Returns the middle overlays."""
    tops, middles = mount_middles(lowers, scratch, limit)
    try:
        mount_overlay(mnt, tops, upper, work)
    except BaseException:
        unmount_all(list(reversed(middles)))
        raise
    return middles


def unmount_stack(top: Path, middles: Sequence[Path]) -> None:
    """The top overlay first, then the middle ones it reads."""
    unmount(top)
    unmount_all(list(reversed(middles)))


def largest(works: Callable[[int], bool], ceiling: int) -> int:
    """The largest count, up to `ceiling`, that `works`: a binary search, for `works` that holds up to some count
    and not above it. Zero when even one does not work."""
    if works(ceiling):
        return ceiling
    low, high = 0, ceiling
    while high - low > 1:
        middle = (low + high) // 2
        if works(middle):
            low = middle
        else:
            high = middle
    return low


# --- Flocon images -------------------------------------------------------------------------------


def flocon(*arguments: str | Path, timeout: float = MOUNT_TIMEOUT) -> None:
    """One command of the binary under test. Its failure is the run's failure, with the words it said.

    The container has neither a journal nor syslog, and a daemon refuses to start without one of them: its messages go
    to a file in the output, which the run keeps."""
    done = subprocess.run(
        [str(FLOCON), "--log-level", "warn", "--log-file", str(LOG), *map(str, arguments)],
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if done.returncode != 0:
        raise RuntimeError(f"flocon {arguments[0]} failed: {(done.stderr or done.stdout).strip()[-400:]}")


def image_path(root: Path, index: int) -> Path:
    return root / "images" / f"{index:05}.flocon"


def point_path(root: Path, index: int) -> Path:
    return root / "points" / f"{index:05}"


def mount_flocon(image: Path, point: Path) -> float:
    """Mount in the background: the command returns once the mount is there. Milliseconds."""
    point.mkdir(parents=True, exist_ok=True)

    def run() -> None:
        flocon("mount", image, point, "--daemonize")
        if not os.path.ismount(point):
            raise RuntimeError(f"flocon returned, but {point.name} is not a mount")

    return timed(run)[1]


def unmount_images(points: Sequence[Path]) -> float:
    """`flocon umount` returns once each image is complete and alone: only then is it safe to read it again."""

    def run() -> None:
        for point in points:
            if os.path.ismount(point):
                flocon("umount", point)

    return timed(run)[1]


PIDS_REASON = "the container's pids limit is"  # in the reason of a stop at the pids limit
FULL_STACK = 1000  # up to this many images, every one must mount: a shortfall is a failed run


def mount_images(pairs: Sequence[tuple[Path, Path]]) -> tuple[list[float], str]:
    """Mount the images one by one. Stops when the container is short of memory, or a mount fails: the reason is
    returned with the times of the mounts that were done."""
    times: list[float] = []
    for image, point in pairs:
        pressure = memory_pressure()
        if pressure:
            return times, pressure
        try:
            times.append(mount_flocon(image, point))
        except (RuntimeError, subprocess.TimeoutExpired) as error:
            reason = f"mount {len(times) + 1} failed: {error}"
            if "os error 11" in str(error):  # EAGAIN: a thread could not be started, so the pids limit was reached
                reason += f" ({PIDS_REASON} {pids_max()})"
            return times, reason
    return times, ""


def stop_is_a_limit(reason: str) -> bool:
    """A stop that a limit of the container caused: its memory, or its pids limit. Any other failure is a bug."""
    return reason.startswith("memory:") or PIDS_REASON in reason


def mount_check(count: int, mounted: int, stopped: str) -> tuple[bool, str]:
    """Every image of `count` is mounted. Above FULL_STACK, a stop is accepted only when a limit of the container
    caused it: that is a measured limit, and it is reported as one."""
    if mounted == count:
        return True, f"{mounted} mounted"
    if count > FULL_STACK and stop_is_a_limit(stopped):
        return True, f"stopped at {mounted} of {count}: {stopped}"
    return False, f"{mounted} of {count} mounted, stop: {stopped or 'none given'}"


def levels_for(mounted: int, limit: int) -> int:
    """Overlay levels of a stack of `mounted` images: one overlay takes `limit` of them, a bigger stack takes two."""
    return 1 if mounted <= limit else 2


def group_by_mounted(runs: Sequence[dict[str, Any]]) -> dict[int, list[dict[str, Any]]]:
    """The runs of one count, grouped by how many images each one mounted. A median is taken within a group only:
    runs that mounted different stacks are different measurements."""
    groups: dict[int, list[dict[str, Any]]] = {}
    for run in runs:
        groups.setdefault(run["mounted"], []).append(run)
    return groups


def write_package(point: Path, index: int) -> None:
    for path, size in plan(index):
        target = point / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content(index, path, size))


def write_big(point: Path) -> None:
    for mib in BIG_MIB:
        with (point / f"{mib}MiB.bin").open("wb") as handle:
            for _ in range(mib):
                handle.write(os.urandom(1 << 20))


def build_flocon(root: Path, index: int) -> float:
    """One image of package `index`: mkfs, mount, write, and the umount that completes it. Seconds."""
    image, point = image_path(root, index), point_path(root, index)
    image.parent.mkdir(parents=True, exist_ok=True)

    def build() -> None:
        flocon("mkfs", image)
        mount_flocon(image, point)
        try:
            write_package(point, index)
        finally:
            flocon("umount", point)

    return timed(build)[1] / 1000


def build_big(root: Path) -> float:
    image, point = root / "big.flocon", root / "big-point"

    def build() -> None:
        flocon("mkfs", image)
        mount_flocon(image, point)
        try:
            write_big(point)
        finally:
            flocon("umount", point)

    return timed(build)[1] / 1000


# --- The images of the directory comparison ----------------------------------------------------------


def plan(index: int) -> list[tuple[str, int]]:
    """The files of image `index`: (path in the image, size). Each image is drawn on its own, so the images of a
    stack of 10 are the first 10 of a stack of 1,000."""
    rng = random.Random(f"plan/{index}")
    count = min(FILES_MAX, max(1, round(rng.lognormvariate(math.log(FILES_MEDIAN), 0.9))))
    files = [
        (
            f"usr/share/pkgs/{index:05}/f{number:03}",
            min(SIZE_MAX, max(1, round(rng.lognormvariate(math.log(SIZE_MEDIAN), 1.5)))),
        )
        for number in range(count)
    ]
    files += [(f"{SHARED_DIR}/tool-{index:05}-{slot}", rng.randint(2048, 65536)) for slot in range(2)]
    files.append((f"{SHARED_LIBS}/libcommon-{index % SHARED_NAMES:02}.so", SHARED_SIZE))
    return files


def content(index: int, path: str, size: int) -> bytes:
    return random.Random(f"{index}/{path}").randbytes(size)


def image_size(index: int) -> int:
    return sum(size for _, size in plan(index))


def build_layer(layers: Path, index: int) -> None:
    base = layers / f"{index:05}"
    for path, size in plan(index):
        target = base / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content(index, path, size))


def bin_file(index: int, slot: int) -> tuple[str, bytes]:
    """The file tool-<index>-<slot>: its path in the image, and its content."""
    path = f"{SHARED_DIR}/tool-{index:05}-{slot}"
    return path, content(index, path, dict(plan(index))[path])


def bin_paths(lowers: Sequence[Path]) -> list[Path]:
    """The files of the shared directory that the walk reads, in each layer of the stack."""
    paths = []
    for index, lower in enumerate(lowers):
        paths += [lower / bin_file(index, slot)[0] for slot in (0, 1)]
    return paths


# --- Measuring ----------------------------------------------------------------------------------


def timed(function: Callable[..., Any], *args: Any) -> tuple[Any, float]:
    start = time.perf_counter()
    value = function(*args)
    return value, (time.perf_counter() - start) * 1000


def per_item_us(paths: Sequence[Path], action: Callable[[Path], Any]) -> float:
    start = time.perf_counter()
    for path in paths:
        action(path)
    return (time.perf_counter() - start) * 1e6 / len(paths)


def read(path: Path) -> bytes:
    with path.open("rb") as handle:
        return handle.read()


def write_byte(path: Path, offset: int, value: bytes) -> None:
    with path.open("r+b") as handle:
        handle.seek(offset)
        handle.write(value)


def read_last(path: Path) -> bytes:
    size = path.stat().st_size
    with path.open("rb") as handle:
        handle.seek(size - 1)
        return handle.read(1)


def run_command(*command: str | Path) -> None:
    subprocess.run([str(part) for part in command], check=True)


def drop_caches(paths: Iterable[Path]) -> None:
    """Drop the page cache of these files, after the writes are on the disk. The dentries of the underlying file
    system stay cached: a process cannot drop those from a container."""
    os.sync()
    for path in paths:
        fd = os.open(path, os.O_RDONLY)
        try:
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        finally:
            os.close(fd)


def disk_used(path: Path) -> int:
    """Bytes in use on the disk that holds `path`, after the writes so far. A shared block adds nothing here."""
    os.sync()
    status = os.statvfs(path)
    return (status.f_blocks - status.f_bfree) * status.f_frsize


def fs_type(path: Path) -> str:
    best, kind = "", "unknown"
    for line in Path("/proc/mounts").read_text().splitlines():
        _, point, fstype, *_ = line.split()
        inside = str(path) == point or str(path).startswith(point.rstrip("/") + "/")
        if inside and len(point) > len(best):
            best, kind = point, fstype
    return kind


def reflink_supported(root: Path) -> bool:
    source, target = root / "reflink-source", root / "reflink-target"
    source.write_bytes(b"x" * 4096)
    done = subprocess.run(["cp", "--reflink=always", str(source), str(target)], capture_output=True)
    for path in (source, target):
        path.unlink(missing_ok=True)
    return done.returncode == 0


def regular_files(path: Path) -> list[os.stat_result]:
    """The stat of each regular file under `path`, or of `path` itself when it is one file."""
    if not path.exists():
        return []
    if path.is_file():
        return [path.lstat()]
    found = []
    for dirpath, _, filenames in os.walk(path):
        for name in filenames:
            status = os.lstat(os.path.join(dirpath, name))
            if stat.S_ISREG(status.st_mode):
                found.append(status)
    return found


def apparent(path: Path) -> int:
    """The size of the data in the files under `path`: what a copy moves."""
    return sum(status.st_size for status in regular_files(path))


def allocated(path: Path) -> int:
    """The bytes the file system allocated to those files. XFS allocates ahead for a file still being written."""
    return sum(status.st_blocks * 512 for status in regular_files(path))


def cgroup_memory() -> dict[str, int | None]:
    """The container's own memory, from its cgroup: `anon` (processes, the daemons), `kernel` (slab, dentries, inodes)
    and `file` (page cache). The host's numbers would be noise: other things run there."""
    cgroup = Path("/sys/fs/cgroup")
    stat: dict[str, int] = {}
    for line in (cgroup / "memory.stat").read_text().splitlines():
        key, _, value = line.partition(" ")
        stat[key] = int(value)
    limit = (cgroup / "memory.max").read_text().strip()
    return {
        "anon": stat["anon"], "kernel": stat["kernel"], "file": stat["file"],
        "limit": None if limit == "max" else int(limit),
    }  # fmt: skip


def memory_pressure() -> str:
    """The reason to stop mounting, or an empty string: anonymous and kernel memory near the container's limit."""
    memory = cgroup_memory()
    limit = memory["limit"]
    if limit is None:
        return ""
    used = memory["anon"] + memory["kernel"]  # type: ignore[operator]
    if used > MEMORY_STOP * limit:
        return (
            f"memory: anonymous and kernel memory reached {used / MIB:.0f} MiB, {MEMORY_STOP:.0%} of the"
            f" container's {limit / MIB:.0f} MiB"
        )
    return ""


def flocon_daemons() -> list[int]:
    """The processes that serve a mount: `flocon mount` in the background, one per mounted image."""
    pids = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            argv = (entry / "cmdline").read_bytes().split(b"\0")
        except OSError:
            continue
        if argv and argv[0] == os.fsencode(FLOCON) and b"mount" in argv:
            pids.append(int(entry.name))
    return pids


def pids_max() -> str:
    """The container's limit on processes and threads, as the cgroup says it."""
    return (Path("/sys/fs/cgroup") / "pids.max").read_text().strip()


def daemon_memory(pids: Sequence[int]) -> dict[str, int]:
    """Proportional memory of the daemons: their own pages, and the shared ones divided among the users. And their
    threads, which the pids limit counts."""
    pss = rss = threads = counted = 0
    for pid in pids:
        try:
            rollup = Path(f"/proc/{pid}/smaps_rollup").read_text()
            status = Path(f"/proc/{pid}/status").read_text()
        except OSError:
            continue  # it ended meanwhile
        counted += 1
        pss += int(next(line for line in rollup.splitlines() if line.startswith("Pss:")).split()[1])
        rss += int(next(line for line in status.splitlines() if line.startswith("VmRSS:")).split()[1])
        threads += int(next(line for line in status.splitlines() if line.startswith("Threads:")).split()[1])
    return {"count": len(pids), "measured": counted, "pss_kib": pss, "rss_kib": rss, "threads": threads}


def make_probe_dirs(root: Path) -> list[Path]:
    dirs = [root / "probe" / f"{index:05}" for index in range(STACK_MAX_LAYERS)]
    for directory in dirs:
        directory.mkdir(parents=True, exist_ok=True)
    return dirs


def probe_limits(dirs: Sequence[Path], mnt: Path) -> tuple[dict[str, Any], Callable[[int], str]]:
    """How many layers one overlay takes, with each mount option. Empty directories: only the count matters here."""
    cache: dict[int, str] = {}

    def refusal(count: int) -> str:
        if count not in cache:
            try:
                mount_overlay(mnt, dirs[:count])
            except MountError as error:
                cache[count] = str(error)
            else:
                unmount(mnt)
                cache[count] = ""
        return cache[count]

    limit = largest(lambda count: refusal(count) == "", STACK_MAX_LAYERS)
    legacy_cache: dict[int, str] = {}

    def legacy_refusal(count: int) -> str:
        if count not in legacy_cache:
            try:
                mount_option(mnt, dirs[:count])
            except MountError as error:
                legacy_cache[count] = str(error)
            else:
                unmount(mnt)
                legacy_cache[count] = ""
        return legacy_cache[count]

    legacy_limit = largest(lambda count: legacy_refusal(count) == "", STACK_MAX_LAYERS)
    info = {
        "lowerdir_plus": {
            "max_layers": limit,
            "ceiling": STACK_MAX_LAYERS,
            "refusal_above": refusal(limit + 1) if limit < STACK_MAX_LAYERS else "",
        },
        "mount_option": {
            "max_layers": legacy_limit,
            "option_bytes": len(option_string(dirs[:legacy_limit])),
            "refusal_above": legacy_refusal(legacy_limit + 1) if legacy_limit < STACK_MAX_LAYERS else "",
        },
    }
    return info, refusal


def walk(mnt: Path, count: int, unit: str, repeat: int, checks: Checks, run: dict[str, Any]) -> None:
    """Straight after the stack is mounted: the first access to a top and a bottom file, then the shared directory.
    Its memory is read after the first access, so that the first access is not charged with it."""
    top_path, top_expected = bin_file(0, 0)
    bottom_path, bottom_expected = bin_file(count - 1, 1)

    def first_access() -> tuple[bool, bool]:
        return read(mnt / top_path) == top_expected, read(mnt / bottom_path) == bottom_expected

    (top_ok, bottom_ok), run["first_access_ms"] = timed(first_access)
    run["memory_after_first"] = cgroup_memory()
    shared = mnt / SHARED_DIR
    names, run["readdir_ms"] = timed(lambda: sorted(os.listdir(shared)))
    sample = random.Random(7).sample(names, min(SAMPLE, len(names)))
    paths = [shared / name for name in sample]
    run["stat_first_us"] = per_item_us(paths, os.stat)
    run["stat_second_us"] = per_item_us(paths, os.stat)
    run["read_first_us"] = per_item_us(paths, read)
    run["read_second_us"] = per_item_us(paths, read)
    run["memory_after_walk"] = cgroup_memory()
    if repeat == 0:
        checks.add(
            f"{count} {unit}: {SHARED_DIR} lists two files per {unit[:-1]}",
            len(names) == 2 * count,
            f"{len(names)} names",
        )
        checks.add(
            f"{count} {unit}: the first access reads the top and the bottom {unit[:-1]}",
            top_ok and bottom_ok,
            f"top {top_ok}, bottom {bottom_ok}",
        )
        differ = 0
        for index in range(min(SHARED_NAMES, count)):
            path = f"{SHARED_LIBS}/libcommon-{index:02}.so"
            if read(mnt / path) != content(index, path, SHARED_SIZE):
                differ += 1
        checks.add(
            f"{count} {unit}: a duplicate file is the one of the top {unit[:-1]}", differ == 0, f"{differ} differ"
        )


def directory_cycle(
    count: int, lowers: Sequence[Path], root: Path, mnt: Path, limit: int, repeat: int, checks: Checks
) -> dict[str, Any]:
    """The comparison: directories, mounted as layers. Cold data: their page cache is dropped first."""
    drop_caches(bin_paths(lowers))
    run: dict[str, Any] = {"memory_before": cgroup_memory()}
    middles, mount_ms = timed(mount_stack, lowers, mnt, root / "middles", limit)
    run["mount_ms"] = mount_ms
    try:
        walk(mnt, count, "layers", repeat, checks, run)
        run["usable_ms"] = mount_ms + run["first_access_ms"]
    finally:
        _, run["unmount_ms"] = timed(unmount_stack, mnt, middles)
    return run


def flocon_cycle(
    count: int,
    root: Path,
    mnt: Path,
    limit: int,
    repeat: int,
    checks: Checks,
    extras: bool,
    writable: bool,
    reflink: bool,
) -> dict[str, Any]:
    """One measurement of the stack of Flocon images: mount the images, stack them, walk, unmount. With `extras`, the
    writable layers are measured too, while the images are still mounted."""
    pairs = [(image_path(root, index), point_path(root, index)) for index in range(count)]
    drop_caches([image for image, _ in pairs])
    run: dict[str, Any] = {"memory_before": cgroup_memory()}
    times, stopped = mount_images(pairs)
    points = [point for _, point in pairs[: len(times)]]
    run.update(
        mounted=len(points),
        stopped=stopped,
        mount_images_ms=sum(times),
        mount_image_median_ms=statistics.median(times) if times else 0.0,
    )
    ok, detail = mount_check(count, len(points), stopped)
    checks.add_once(
        f"{count} images: all mounted, or above {FULL_STACK:,} the stop is a limit of the container (memory or pids)",
        ok, detail,
    )  # fmt: skip
    try:
        if not points:
            raise RuntimeError(f"no image could be mounted: {stopped}")
        daemons = flocon_daemons()
        if repeat == 0:
            checks.add(
                f"{len(points)} images: one daemon per mounted image",
                len(daemons) == len(points),
                f"{len(daemons)} daemons",
            )
        run["daemons_after_mount"] = daemon_memory(daemons)
        middles, stack_ms = timed(mount_stack, points, mnt, root / "middles", limit)
        run["mount_stack_ms"] = stack_ms
        try:
            walk(mnt, len(points), "images", repeat, checks, run)
            run["usable_ms"] = sum(times) + stack_ms + run["first_access_ms"]
        finally:
            _, run["unmount_stack_ms"] = timed(unmount_stack, mnt, middles)
        run["daemons_after_walk"] = daemon_memory(flocon_daemons())
        if extras:
            run["empty"] = measure_empty(len(points), points, root, mnt, limit, 1)
        if writable:
            run["writable"] = measure_writable(len(points), points, root, mnt, limit, reflink, checks)
    finally:
        run["unmount_images_ms"] = unmount_images(points)
    return run


def measure_empty(
    count: int, lowers: Sequence[Path], root: Path, mnt: Path, limit: int, repeats: int
) -> list[dict[str, float]]:
    """A new writable layer over the stack: a directory and a mount. Nothing is copied. The stack stays mounted."""
    tops, middles = mount_middles(lowers, root / "middles", limit)
    rows = []
    try:
        for repeat in range(repeats):
            layer = root / "empty" / str(repeat)

            def create(layer: Path = layer) -> None:
                (layer / "upper").mkdir(parents=True)
                (layer / "work").mkdir()
                mount_overlay(mnt, tops, layer / "upper", layer / "work")

            _, create_ms = timed(create)
            _, unmount_ms = timed(unmount, mnt)
            run_command("rm", "-rf", layer)
            rows.append({"create_ms": create_ms, "unmount_ms": unmount_ms})
    finally:
        unmount_all(list(reversed(middles)))
    return rows


def measure_writable(
    count: int, lowers: Sequence[Path], root: Path, mnt: Path, limit: int, reflink: bool, checks: Checks
) -> dict[str, Any]:
    tops, middles = mount_middles(lowers, root / "middles", limit)
    try:
        return writable_layer(count, tops, root, mnt, reflink, checks)
    finally:
        unmount_all(list(reversed(middles)))


def writable_layer(
    count: int, tops: Sequence[Path], root: Path, mnt: Path, reflink: bool, checks: Checks
) -> dict[str, Any]:
    """Changes in a writable layer, its clones, and their deletion. Each clone is forced to a real copy, and, where the
    file system shares blocks, also made as a reflink. The disk is read after a sync: what a step adds to it, not the
    size of the files."""
    layer = root / "writable"
    upper, work = layer / "upper", layer / "work"
    upper.mkdir(parents=True)
    work.mkdir()
    mount_overlay(mnt, tops, upper, work)
    try:
        names = sorted(os.listdir(mnt / SHARED_DIR))
        chosen = random.Random(11).sample(names, min(CHANGES, len(names)))
        paths = [mnt / SHARED_DIR / name for name in chosen]
        # Every name is looked up before the copy-up is timed: a first lookup goes through the layers and their
        # daemons, and was most of the time of the changes. Flocon's entries do not expire, so it is not repeated.
        _, lookup_ms = timed(lambda: [os.stat(path) for path in paths])
        before = disk_used(root)
        # A new first byte: a real change of each file, which the copy-up takes with it.
        _, change_ms = timed(lambda: [write_byte(path, 0, b"Z") for path in paths])
    finally:
        _, layer_unmount_ms = timed(unmount, mnt)
    changed_disk = disk_used(root) - before
    changed = apparent(upper)
    clones = []
    kinds = [("copy", "--reflink=never")] + ([("reflink", "--reflink=always")] if reflink else [])
    for kind, flag in kinds:
        clone, clone_work, trash = root / f"clone-{kind}", root / f"clone-{kind}-work", root / f"trash-{kind}"
        before = disk_used(root)
        _, clone_ms = timed(run_command, "cp", "-a", flag, upper, clone)
        row: dict[str, Any] = {
            "kind": kind,
            "clone_ms": clone_ms,
            "disk_bytes": disk_used(root) - before,
            "data_bytes": apparent(clone),
        }
        checks.add(f"the {kind} clone has the same file sizes as its layer", row["data_bytes"] == changed)
        if kind == "copy":
            clone_work.mkdir()
            _, row["mount_ms"] = timed(mount_overlay, mnt, tops, clone, clone_work)
            try:
                reads_back = (mnt / SHARED_DIR / chosen[0]).read_bytes()[:1] == b"Z"
                checks.add("the copy clone is a writable layer: a change reads back", reads_back)
            finally:
                _, row["unmount_ms"] = timed(unmount, mnt)
        trash.mkdir()
        moves = [(clone, trash / "layer")] + ([(clone_work, trash / "work")] if clone_work.exists() else [])
        _, row["rename_ms"] = timed(lambda: [os.rename(source, target) for source, target in moves])
        before = disk_used(root)
        _, row["cleanup_ms"] = timed(run_command, "rm", "-rf", trash)
        row["freed_bytes"] = before - disk_used(root)
        clones.append(row)
    before = disk_used(root)
    _, inplace_ms = timed(run_command, "rm", "-rf", layer)
    return {
        "layers": count,
        "changes": len(chosen),
        "lookup_ms": lookup_ms,
        "change_ms": change_ms,
        "change_disk_bytes": changed_disk,
        "changed_bytes": changed,
        "layer_unmount_ms": layer_unmount_ms,
        "clones": clones,
        "delete_in_place_ms": inplace_ms,
        "delete_in_place_freed_bytes": before - disk_used(root),
    }


def measure_large(root: Path, mnt: Path, reflink: bool, checks: Checks) -> dict[str, Any]:
    """What a change to a large file copies. The big file is one Flocon image, under an overlay. The copy-up is seen on
    the disk, and a metadata-only copy-up (metacopy) by a chmod, where the kernel has it."""
    big_point = root / "big-point"
    upper, work = root / "big" / "upper", root / "big" / "work"
    upper.mkdir(parents=True)
    work.mkdir()
    rows = []
    mount_flocon(root / "big.flocon", big_point)
    try:
        mount_overlay(mnt, [big_point], upper, work)
        try:
            for mib in BIG_MIB:
                name, size = f"{mib}MiB.bin", mib << 20
                last = read_last(mnt / name)
                before = disk_used(root)
                _, copy_ms = timed(write_byte, mnt / name, size - 1, last)
                disk_bytes = disk_used(root) - before
                kept = read_last(mnt / name) == last and (mnt / name).stat().st_size == size
                checks.add(f"{mib} MiB: the copy-up keeps the size and the last byte", kept)
                _, rewrite_ms = timed(write_byte, mnt / name, size - 1, last)
                rows.append({
                    "mib": mib, "size": size, "copy_ms": copy_ms, "disk_bytes": disk_bytes,
                    "allocated_bytes": allocated(upper / name), "rewrite_ms": rewrite_ms,
                    "shared": disk_bytes < size // 2,
                })  # fmt: skip
        finally:
            unmount(mnt)
        metacopy: dict[str, Any] = {"tried": []}
        for number, options in enumerate((["metacopy=on"], ["redirect_dir=on", "metacopy=on"])):
            meta_upper, meta_work = root / "meta" / str(number) / "upper", root / "meta" / str(number) / "work"
            meta_upper.mkdir(parents=True)
            meta_work.mkdir()
            try:
                mount_overlay(mnt, [big_point], meta_upper, meta_work, options=options)
            except MountError as error:
                metacopy["tried"].append({"options": options, "refusal": str(error)})
                continue
            try:
                name = f"{BIG_MIB[-1]}MiB.bin"
                before = disk_used(root)
                _, chmod_ms = timed(os.chmod, mnt / name, 0o640)
                chmod_disk = disk_used(root) - before
                checks.add(
                    "metacopy: a chmod adds at most 64 KiB to the disk",
                    chmod_disk <= METACOPY_NO_DATA,
                    f"{chmod_disk} bytes",
                )
                last = read_last(mnt / name)
                before = disk_used(root)
                _, write_ms = timed(write_byte, mnt / name, (BIG_MIB[-1] << 20) - 1, last)
                metacopy.update({
                    "options": options,
                    "chmod_ms": chmod_ms,
                    "chmod_disk_bytes": chmod_disk,
                    "write_ms": write_ms,
                    "write_disk_bytes": disk_used(root) - before,
                })  # fmt: skip
            finally:
                unmount(mnt)
            break
    finally:
        unmount_images([big_point])
    return {"files": rows, "metacopy": metacopy, "reflink": reflink}


# --- The run ------------------------------------------------------------------------------------


def repeats_for(count: int, asked: int) -> int:
    """A stack of more than 1,000 images takes minutes per mount: it is measured once."""
    return asked if count <= 1000 else 1


def run_stack(spec: dict[str, Any], out: Path) -> dict[str, Any]:
    root = SCRATCH / "stack"
    mnt = root / "mnt"
    mnt.mkdir(parents=True)
    checks = Checks()
    result: dict[str, Any] = {
        "backend": "flocon", "workload": "stack", "accel": "host", "status": "failed", "error": "",
        "limits": {}, "filesystem": {}, "flocon": [], "directories": [], "large": {}, "checks": [],
    }  # fmt: skip
    try:
        cgroup_memory()  # the container must be a cgroup v2 one: its memory is what the report counts
        dirs = make_probe_dirs(root)
        limits, refusal = probe_limits(dirs, mnt)
        limits["pids_max"] = pids_max()
        result["limits"] = limits
        limit = limits["lowerdir_plus"]["max_layers"]
        if limit < 1:
            raise RuntimeError("not even one layer can be mounted")
        reflink = reflink_supported(root)
        result["filesystem"] = {"type": fs_type(root), "reflink": reflink}
        requested = sorted(set(spec["layers"]))
        # The limit of one overlay is a row of its own: it is the stack a single overlay takes.
        measured = sorted(set(requested) | {limit})
        writable_count = ([count for count in measured if count <= WRITABLE_MAX] or measured[:1])[-1]
        layers = root / "layers"
        lowers = [layers / f"{index:05}" for index in range(measured[-1])]
        built_layers = built_images = 0
        layers_s = images_s = 0.0
        for count in measured:
            while built_layers < count:
                _, took = timed(build_layer, layers, built_layers)
                layers_s += took / 1000
                built_layers += 1
            while built_images < count:
                images_s += build_flocon(root, built_images)
                built_images += 1
            os.sync()
            asked = spec["repeat"]
            flocon_runs = []
            for repeat in range(repeats_for(count, asked)):
                flocon_runs.append(
                    flocon_cycle(
                        count, root, mnt, limit, repeat, checks,
                        extras=repeat == 0, writable=count == writable_count, reflink=reflink,
                    )
                )  # fmt: skip
            # One row per distinct number of mounted images: the label and the levels are that number's, and a median
            # never mixes two stacks.
            images_mib = sum(os.stat(image_path(root, i)).st_blocks * 512 for i in range(count)) / MIB
            for mounted, group in group_by_mounted(flocon_runs).items():
                row: dict[str, Any] = {
                    "requested": count,
                    "mounted": mounted,
                    "levels": levels_for(mounted, limit),
                    "images_written_s": images_s,
                    "images_mib": images_mib,
                    "runs": [{k: v for k, v in run.items() if k not in ("empty", "writable")} for run in group],
                    "stopped": group[0]["stopped"],
                }
                # The empty layer is measured on the first repeat only. The writable one is measured on every repeat of
                # its count, and the last one of the group is reported.
                for run in group:
                    for key in ("empty", "writable"):
                        if key in run:
                            row[key] = run[key]
                result["flocon"].append(row)
            directory_runs = []
            for repeat in range(repeats_for(count, asked)):
                directory_runs.append(directory_cycle(count, lowers[:count], root, mnt, limit, repeat, checks))
            result["directories"].append({
                "requested": count,
                "levels": 1 if count <= limit else 2,
                "layers_written_s": layers_s,
                "runs": directory_runs,
            })  # fmt: skip
        result["build"] = {"big_image_s": build_big(root)}
        result["large"] = measure_large(root, mnt, reflink, checks)
        result["status"] = "ok" if checks.all_ok() else "failed"
    except Exception as error:  # the report must still say what happened
        result["error"] = f"{type(error).__name__}: {error}"
        (out / "logs" / f"{spec['id']}.traceback").write_text(traceback.format_exc())
    finally:
        result["checks"] = checks.items
    return result
