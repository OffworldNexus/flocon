#!/usr/bin/env python3
"""Which pages a 4 KiB write followed by a flush writes to disk, and which table or index owns each (issue #186).

Each operation writes `--size` bytes (4 KiB by default) at a 4 KiB-aligned offset of a file on a Flocon mount, then
calls `fdatasync`: the flush commits the write and syncs the log. The mount is made by the binary under test
(`FLOCON_BIN`), so the operations are the product's own.

Pages come from the log, `<image>-wal`: each frame of the log is one page image that a commit wrote, and its header
gives the page number (the WAL format of SQLite, which Flocon's image is). Each new frame is named by the table or
index that owns the page at that time, from the `dbstat` virtual table, read through a read-only connection after the
operation. A page that `dbstat` does not list is a pointer-map page (auto_vacuum is on) or a free-list page.

A frame is 4120 bytes, so the log's last page is only partly filled at a flush, and the next flush writes it again. The
pages written per operation are therefore the log pages the frames of the operation touch, plus the copy-back.

The log is copied back into the image by a checkpoint. A checkpoint writes each page of a log generation (the log
between two restarts) once, so the copy-back of a generation is the distinct pages of its frames. A generation closed by
a restart is copied back inside the measured window. The last generation is copied back by the unmount, after the last
operation: it is counted in the per-operation table, and it is not in the bytes measured during the window.

Three workloads, each on a fresh image that is unmounted after its setup, so that the window starts with no log:

- `sparse`: 4 KiB at random offsets of a sparse 1 GiB file. Each write adds a block row.
- `filled`: as `small-writes` in bench/floconbench/guest/workloads/writecost.py: the 1 GiB file is filled with 1 MiB
  writes and synced, then 4 KiB writes at random offsets overwrite stored bytes.
- `overwrite`: 4 KiB at random offsets of a 32 MiB file whose 4 KiB blocks were written at every other slot first, so
  that the kernel does not merge them. Each write replaces the data of one block.

`--size 3584 --direct` writes 3584 bytes with O_DIRECT: a block that fits a leaf page, with no overflow page. Without
`--direct`, a buffered write that does not extend the file reaches the daemon as a whole 4 KiB page, so a smaller size
measures nothing new. `--direct` needs a size that is a multiple of 512.

Reproduce (on a worktree of develop; the scratch directory is under /tmp/opencode):

    bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon uv run --no-project python bench/flush-pages.py --scenario filled --ops 6000 --out bench/results/186-filled.json'

The same with `--scenario sparse` and `--scenario overwrite` (6000 operations each), and with
`--scenario sparse --size 3584 --direct`. The checkpoint of a generation starts at 16384 pages of log (`WAL_SOFT` in
`src/store/mod.rs`): 6000 operations of `sparse` and `filled` write about 36000 and 24000 pages, so their log restarts,
and `overwrite` (about 3 pages per operation) restarts once as well.

The script prints Markdown: per object, the log images, the copy-back and the pages written per operation; the
bytes measured against those attributed; and estimates of group commit and of longer checkpoint intervals, from the
recorded page sets. The raw figures go to `--out`.
"""

from __future__ import annotations

import argparse
import collections
import json
import mmap
import os
import random
import shutil
import sqlite3
import struct
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any

PAGE = 4096
WAL_HEADER = 32
FRAME_HEADER = 24
FRAME = FRAME_HEADER + PAGE
# A pointer-map page follows every PAGE / 5 + 1 pages, starting at page 2 (auto_vacuum is on in Flocon's images).
PTRMAP_PERIOD = PAGE // 5 + 1
GIB = 1 << 30
SLOTS = GIB // PAGE
FILL = 1 << 20
OVERWRITE_SLOTS = (32 << 20) // PAGE
SCRATCH = Path("/tmp/opencode")


def run(log: Path, *args: str | Path) -> None:
    """Runs one command of the binary. Its output goes to a file: a daemonized mount keeps what it inherits."""
    with log.open("ab") as out:
        done = subprocess.run([str(a) for a in args], stdout=out, stderr=subprocess.STDOUT)
    if done.returncode != 0:
        tail = log.read_text(errors="replace").strip().splitlines()[-5:]
        raise SystemExit(f"{' '.join(str(a) for a in args)} failed ({done.returncode}): " + " | ".join(tail))


def mount(binary: Path, image: Path, mount_point: Path, log: Path) -> int:
    run(log, binary, "mount", image, mount_point, "--daemonize")
    return find_pid(image, mount_point)


def find_pid(image: Path, mount_point: Path) -> int:
    """The daemonized mount: its command line names the image and the mount point."""
    wanted = [str(image).encode(), str(mount_point).encode(), b"mount", b"--daemonize"]
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            argv = Path(f"/proc/{entry}/cmdline").read_bytes().split(b"\0")
        except OSError:
            continue
        if all(w in argv for w in wanted):
            return int(entry)
    raise SystemExit("the mount is not running")


def write_bytes(pid: int) -> int:
    for line in Path(f"/proc/{pid}/io").read_text().splitlines():
        key, value = line.split(":")
        if key == "write_bytes":
            return int(value)
    raise SystemExit(f"no write_bytes for process {pid}")


def layout(image: Path) -> dict[int, tuple[str, str]]:
    """Page number → (object, kind) as `dbstat` reads them now, through a read-only connection."""
    conn = sqlite3.connect(image.as_uri() + "?mode=ro", uri=True)
    try:
        return {
            page: (name, kind)
            for page, name, kind in conn.execute("select pageno, name, pagetype from dbstat")
        }
    finally:
        conn.close()


def category(page: int, objects: dict[int, tuple[str, str]]) -> str:
    if page in objects:
        name, kind = objects[page]
        return f"{name}, {kind}"
    if page >= 2 and (page - 2) % PTRMAP_PERIOD == 0:
        return "pointer map"
    return "free list or unused"


class Log:
    """The log of an image, read after each operation. Frames are kept per generation."""

    def __init__(self, image: Path) -> None:
        self.image = image
        self.wal = Path(f"{image}-wal")
        self.salt: tuple[int, int] | None = None
        # (page, operation or None for the setup, category) of the open generation, in log order.
        self.frames: list[tuple[int, int | None, str]] = []
        self.finished: list[dict[str, Any]] = []
        # The pages that the frames of the last call lie on: the last one is partly filled, and is written again.
        self.touched = 0

    def observe(self, op: int | None) -> list[tuple[int, str]]:
        """Reads the frames that a commit has added since the last call, and returns them."""
        self.touched = 0
        try:
            fd = os.open(self.wal, os.O_RDONLY)
        except FileNotFoundError:
            return []
        try:
            head = os.pread(fd, WAL_HEADER, 0)
            if len(head) < WAL_HEADER:
                return []
            _, _, page_size, _, s1, s2, _, _ = struct.unpack(">8I", head)
            if page_size != PAGE:
                raise SystemExit(f"the log holds pages of {page_size} bytes, not {PAGE}")
            salt = (s1, s2)
            if salt != self.salt:
                # A restart: the log starts over, after a checkpoint that copied every page of the old one back.
                if self.salt is not None:
                    self.finish("restart")
                self.salt = salt
                self.frames = []
            frames: list[tuple[int, int]] = []
            index = len(self.frames)
            while True:
                header = os.pread(fd, FRAME_HEADER, WAL_HEADER + index * FRAME)
                if len(header) < FRAME_HEADER:
                    break
                page, commit, f1, f2 = struct.unpack(">4I", header[:16])
                if (f1, f2) != salt:
                    break
                frames.append((page, commit))
                index += 1
        finally:
            os.close(fd)
        # Only whole transactions count: a frame after the last commit is not yet part of the log.
        last = max((i for i, (_, commit) in enumerate(frames) if commit), default=None)
        if last is None:
            return []
        objects = layout(self.image)
        start = WAL_HEADER + len(self.frames) * FRAME
        end = start + (last + 1) * FRAME
        self.touched = (end - 1) // PAGE - start // PAGE + 1
        new = []
        for page, _ in frames[: last + 1]:
            cat = category(page, objects)
            self.frames.append((page, op, cat))
            new.append((page, cat))
        return new

    def finish(self, closed_by: str) -> None:
        """The generation is over, so each of its pages was copied back once: the distinct pages of its frames.

        `closed_by` is "restart" when the next operation started a new log, and "unmount" for the generation that
        the unmount copies back, after the last operation.
        """
        latest: dict[int, tuple[int | None, str]] = {}
        window_pages: set[int] = set()
        window_ops: set[int] = set()
        window_frames = 0
        for page, op, cat in self.frames:
            latest[page] = (op, cat)
            if op is not None:
                window_pages.add(page)
                window_ops.add(op)
                window_frames += 1
        copy = collections.Counter(cat for page, (_, cat) in latest.items() if page in window_pages)
        self.finished.append(
            {
                "closed_by": closed_by,
                "frames": window_frames,
                "ops": len(window_ops),
                "copyback": dict(copy),
                "pages_written_back": sum(copy.values()),
                "pages": sorted(window_pages),
            }
        )


def prepare(path: Path, args: argparse.Namespace, rng: random.Random) -> list[int]:
    """Makes the file as the workload starts, and returns the slot of each measured write."""
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o644)
    try:
        if args.scenario == "sparse":
            return rng.sample(range(SLOTS), args.ops)
        if args.scenario == "filled":
            chunk = rng.randbytes(FILL)
            for offset in range(0, GIB, FILL):
                os.pwrite(fd, chunk, offset)
            os.fdatasync(fd)
            return rng.sample(range(SLOTS), args.ops)
        block = rng.randbytes(PAGE)
        for slot in range(0, OVERWRITE_SLOTS, 2):
            os.pwrite(fd, block, slot * PAGE)
        os.fdatasync(fd)
        return [2 * rng.randrange(OVERWRITE_SLOTS // 2) for _ in range(args.ops)]
    finally:
        os.close(fd)


def measure(
    args: argparse.Namespace, image: Path, mount_point: Path, pid: int, slots: list[int]
) -> dict[str, Any]:
    block = random.Random(args.seed).randbytes(PAGE)[: args.size]
    # A buffered write that does not extend the file reaches the daemon as a whole page: the kernel writes the page
    # back, not the bytes written. `--direct` sends the exact size, from a page-aligned buffer (O_DIRECT).
    flags = os.O_RDWR | (os.O_DIRECT if args.direct else 0)
    fd = os.open(mount_point / "file", flags)
    aligned = mmap.mmap(-1, PAGE)
    aligned[: len(block)] = block
    log = Log(image)
    log.observe(None)
    before = write_bytes(pid)
    records: list[list[tuple[int, str]]] = []
    touched: list[int] = []
    started = time.monotonic()
    for op, slot in enumerate(slots):
        if args.direct:
            os.pwritev(fd, [memoryview(aligned)[: args.size]], slot * PAGE)
        else:
            os.pwrite(fd, block, slot * PAGE)
        os.fdatasync(fd)
        records.append(log.observe(op))
        touched.append(log.touched)
    seconds = time.monotonic() - started
    written = write_bytes(pid) - before
    os.close(fd)
    aligned.close()
    # The unmount that follows copies the open generation back: its pages are counted from here.
    if log.frames:
        log.finish("unmount")
    return {
        "scenario": args.scenario,
        "size": args.size,
        "direct": args.direct,
        "ops": args.ops,
        "seconds": seconds,
        "process_write_bytes": written,
        "log_pages_touched": touched,
        "records": [[[page, cat] for page, cat in r] for r in records],
        "generations": log.finished,
    }


def batches(records: list[list[tuple[int, str]]], size: int) -> float:
    """Log images per operation when `size` consecutive operations share one commit: each page once per commit."""
    count = len(records) // size
    images = 0
    for b in range(count):
        pages: set[int] = set()
        for record in records[b * size : (b + 1) * size]:
            pages.update(page for page, _ in record)
        images += len(pages)
    return images / (count * size) if count else float("nan")


def window_copyback(records: list[list[tuple[int, str]]], length: int) -> float:
    """Copy-back pages per operation when a generation covers `length` consecutive operations."""
    count = len(records) // length
    pages = 0
    for w in range(count):
        seen: set[int] = set()
        for record in records[w * length : (w + 1) * length]:
            seen.update(page for page, _ in record)
        pages += len(seen)
    return pages / (count * length) if count else float("nan")


def summarise(data: dict[str, Any], commit: str, version: str) -> str:
    ops = data["ops"]
    records = [[(page, cat) for page, cat in r] for r in data["records"]]
    images: collections.Counter[str] = collections.Counter()
    for record in records:
        images.update(cat for _, cat in record)
    total_images = sum(images.values())
    touched = sum(data["log_pages_touched"])
    tail = touched - total_images
    copy: collections.Counter[str] = collections.Counter()
    for gen in data["generations"]:
        copy.update(gen["copyback"])
    copy_total = sum(copy.values())
    restart_pages = sum(g["pages_written_back"] for g in data["generations"] if g["closed_by"] == "restart")
    unmount_pages = sum(g["pages_written_back"] for g in data["generations"] if g["closed_by"] == "unmount")
    expected = (touched + restart_pages) * PAGE
    measured = data["process_write_bytes"]

    lines = [
        f"Workload `{data['scenario']}`, {data['size']} bytes per write{' (O_DIRECT)' if data['direct'] else ''} "
        f"and fdatasync, {ops} operations, "
        f"commit `{commit}`, {version}.",
        "",
        "| Object, kind | Log images per op | Copy-back per op | Pages written per op |",
        "| --- | ---: | ---: | ---: |",
    ]
    for cat in sorted(set(images) | set(copy), key=lambda c: -(images[c] + copy[c])):
        lines.append(
            f"| {cat} | {images[cat] / ops:.2f} | {copy[cat] / ops:.2f} | {(images[cat] + copy[cat]) / ops:.2f} |"
        )
    lines += [
        f"| log page rewritten by the flush (partly filled; not a table page) | - | - | {tail / ops:.2f} |",
        f"| **All** | **{total_images / ops:.2f}** | **{copy_total / ops:.2f}** "
        f"| **{(touched + copy_total) / ops:.2f}** |",
        "",
        f"Pages written per op: {touched / ops:.2f} log pages touched plus {copy_total / ops:.2f} copy-back = "
        f"{(touched + copy_total) / ops:.2f} pages, {(touched + copy_total) * PAGE / ops:,.0f} bytes. "
        f"Log images per op: {total_images / ops:.2f}, {total_images * FRAME / ops:,.0f} bytes.",
        f"Bytes the daemon wrote per op in the window, measured: {measured / ops:,.0f}. Expected from the log pages "
        f"touched and the copy-back of the generations closed by a restart: {expected / ops:,.0f}. "
        f"Difference: {(measured - expected) / measured * 100:+.1f}% of the measured bytes. Not explained by this "
        "model: the copy-back written by the unmount is after the window and is in neither figure.",
        f"Copy-back written by the unmount after the window, not in the measured bytes: "
        f"{unmount_pages / ops:.2f} pages per op.",
        f"Time: {data['seconds']:.1f} s, {data['seconds'] / ops * 1000:.1f} ms per operation (shared disk, "
        "idle I/O priority: not a figure).",
    ]

    # Estimates: a commit that several writers share, and a generation that covers more operations. Both come from
    # the recorded page sets of this run; neither was timed.
    lines += ["", "Estimate: log images per op if k consecutive writes shared one commit (only writers that wait "
              "together can do that; a single writer with one flush per write cannot):", ""]
    lines += ["| k | Log images per op |", "| ---: | ---: |"]
    for k in (1, 2, 4, 8, 16):
        lines.append(f"| {k} | {batches(records, k):.2f} |")
    lines += ["", "Estimate: copy-back pages per op if a generation covered L consecutive operations "
              "(this run has copy-back from the generations of its own length):", ""]
    lines += ["| L | Copy-back per op |", "| ---: | ---: |"]
    for length in sorted({n for n in (1000, 2000, ops // 2, ops) if 0 < n <= ops}):
        lines.append(f"| {length} | {window_copyback(records, length):.2f} |")
    sets = [set(g["pages"]) for g in data["generations"] if g["pages"]]
    repeats = sum(len(s) for s in sets) - len(set().union(*sets)) if sets else 0
    lines += [
        "",
        f"Copy-back of a page that two generations both wrote back, the most that a longer checkpoint interval "
        f"can save within this run: {repeats / ops:.2f} pages per op.",
    ]
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--scenario", choices=("sparse", "filled", "overwrite"), required=True)
    parser.add_argument("--size", type=int, default=PAGE, help="bytes per write, at most 4096")
    parser.add_argument(
        "--direct", action="store_true", help="O_DIRECT: the daemon gets exactly --size bytes (a multiple of 512)"
    )
    parser.add_argument("--ops", type=int, default=6000)
    parser.add_argument("--seed", type=int, default=186)
    parser.add_argument("--binary", default=os.environ.get("FLOCON_BIN", ""), help="default $FLOCON_BIN")
    parser.add_argument("--out", type=Path, help="where to write the raw figures (JSON)")
    args = parser.parse_args()
    if not args.binary:
        raise SystemExit("set FLOCON_BIN to the release binary, or pass --binary")
    if not 0 < args.size <= PAGE:
        raise SystemExit("--size must be between 1 and 4096")
    if args.direct and args.size % 512:
        raise SystemExit("--direct needs --size to be a multiple of 512")
    binary = Path(args.binary).resolve()
    here = Path(__file__).resolve().parent
    commit = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"], cwd=here, capture_output=True, text=True
    ).stdout.strip()
    version = subprocess.run([str(binary), "--version"], capture_output=True, text=True).stdout.strip()

    SCRATCH.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="flush-pages-", dir=SCRATCH)).resolve()
    log = work / "flocon.log"
    try:
        image = work / "image"
        mount_point = work / "mnt"
        mount_point.mkdir()
        run(log, binary, "mkfs", image, "--uid", os.getuid(), "--gid", os.getgid())
        # Setup, then unmount: the log is copied back, so the measured window starts with no log.
        pid = mount(binary, image, mount_point, log)
        try:
            slots = prepare(mount_point / "file", args, random.Random(args.seed))
        finally:
            run(log, binary, "umount", mount_point)
        pid = mount(binary, image, mount_point, log)
        try:
            data = measure(args, image, mount_point, pid, slots)
        finally:
            # Unmounting waits until the log is copied back: the image is then complete.
            run(log, binary, "umount", mount_point)
        run(log, binary, "check", image)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print(summarise(data, commit, version))
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps({"commit": commit, "version": version, **data}, indent=1))


if __name__ == "__main__":
    main()
