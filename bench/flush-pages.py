#!/usr/bin/env python3
"""Which pages a 4 KiB write followed by a flush writes to disk, and which table or index owns each (issue #186).

Each operation writes 4 KiB at a 4 KiB-aligned offset of a file on a Flocon mount, then calls `fdatasync`: the flush
commits the write and syncs the log. The mount is made by the binary under test (`FLOCON_BIN`), so the operations are
the product's own.

Pages are read from the log, `<image>-wal`: every frame of the log is one page that a commit wrote, and its header
gives the page number (the WAL format of SQLite, which Flocon's image is). Each new frame is named by the table or
index that owns the page at that time, from the `dbstat` virtual table, read through a read-only connection after the
operation. A page that `dbstat` does not list is a pointer-map page (auto_vacuum is on) or a free-list page.

The log is copied back into the image by a checkpoint. A checkpoint writes each page of a log generation (the log
between two restarts) once, so the copy-back of a generation is the distinct pages of its frames. Its cost is
amortised over the operations of the generation, as in steady state. The last generation is copied back by the
unmount, after the last operation, and is counted too. The bytes the daemon wrote during the operations are printed
beside the bytes attributed to the log's pages and to copy-back: they differ, and the difference is not modelled.

Two workloads:

- `new`: 4 KiB at random offsets of a sparse 1 GiB file. Each write adds a block row, as `small-writes` does.
- `overwrite`: 4 KiB at random offsets of a 32 MiB file whose 4 KiB blocks were written first, at every other slot so
  that the kernel does not merge them. Each write replaces the data of an existing block.

Reproduce (the binary built by `cargo build --release` in the worktree; the scratch directory is under /tmp/opencode):

    bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon uv run --no-project python bench/flush-pages.py --scenario new --ops 6000 --out bench/results/186-new.json'
    bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon uv run --no-project python bench/flush-pages.py --scenario overwrite --ops 6000 --out bench/results/186-overwrite.json'

The checkpoint of a generation starts at 16384 pages of log (`WAL_SOFT` in `src/store/mod.rs`), so 6000 operations of
about 4 to 5 pages reach one copy-back. Fewer operations print no copy-back figure that is worth reading.

The script prints a Markdown table (per object: log pages per operation, copy-back pages per operation, total) and
writes the raw figures to `--out`.
"""

from __future__ import annotations

import argparse
import collections
import json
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
NEW_SLOTS = (1 << 30) // PAGE
OVERWRITE_SLOTS = (32 << 20) // PAGE
SCRATCH = Path("/tmp/opencode")


def run(log: Path, *args: str | Path) -> None:
    """Runs one command of the binary. Its output goes to a file: a daemonized mount keeps what it inherits."""
    with log.open("ab") as out:
        done = subprocess.run([str(a) for a in args], stdout=out, stderr=subprocess.STDOUT)
    if done.returncode != 0:
        tail = log.read_text(errors="replace").strip().splitlines()[-5:]
        raise SystemExit(f"{' '.join(str(a) for a in args)} failed ({done.returncode}): " + " | ".join(tail))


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
        # (page, operation or None for the prefill, category) of the open generation, in log order.
        self.frames: list[tuple[int, int | None, str]] = []
        self.finished: list[dict[str, Any]] = []
        # The 4 KiB pages of the log that the frames of the last call lie on: a frame is 4120 bytes, so a page
        # that is only partly filled is written again by the next flush.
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
        new = []
        start = WAL_HEADER + len(self.frames) * FRAME
        end = start + (last + 1) * FRAME
        self.touched = (end - 1) // PAGE - start // PAGE + 1
        for page, _ in frames[: last + 1]:
            cat = category(page, objects)
            self.frames.append((page, op, cat))
            new.append((page, cat))
        return new

    def finish(self, closed_by: str) -> None:
        """The generation is over, so each of its pages was copied back once: the distinct pages of its frames.

        `closed_by` is "restart" when the next operation started a new log, and "unmount" for the generation that
        the unmount copies back (its checkpoint on close), after the last operation.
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
            }
        )


def write_bytes(pid: int) -> int:
    for line in Path(f"/proc/{pid}/io").read_text().splitlines():
        key, value = line.split(":")
        if key == "write_bytes":
            return int(value)
    raise SystemExit(f"no write_bytes for process {pid}")


def find_pid(binary: Path, image: Path, mount_point: Path) -> int:
    """The daemonized mount: its command line names the binary, the image and the mount point."""
    wanted = [str(image).encode(), str(mount_point).encode(), b"mount"]
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            argv = Path(f"/proc/{entry}/cmdline").read_bytes().split(b"\0")
        except OSError:
            continue
        if all(w in argv for w in wanted) and b"--daemonize" in argv:
            return int(entry)
    raise SystemExit("the mount is not running")


def measure(args: argparse.Namespace, image: Path, mount_point: Path, pid: int) -> dict[str, Any]:
    rng = random.Random(args.seed)
    block = os.urandom(PAGE)
    path = mount_point / "file"
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o644)
    log = Log(image)
    if args.scenario == "new":
        slots = rng.sample(range(NEW_SLOTS), args.ops)
    else:
        # Every other slot: each 4 KiB write is a block of its own, as no neighbour is dirty at the flush.
        for slot in range(0, OVERWRITE_SLOTS, 2):
            os.pwrite(fd, block, slot * PAGE)
        os.fdatasync(fd)
        slots = [2 * rng.randrange(OVERWRITE_SLOTS // 2) for _ in range(args.ops)]
    log.observe(None)
    before = write_bytes(pid)
    records: list[list[tuple[int, str]]] = []
    touched: list[int] = []
    started = time.monotonic()
    for op, slot in enumerate(slots):
        os.pwrite(fd, block, slot * PAGE)
        os.fdatasync(fd)
        records.append(log.observe(op))
        touched.append(log.touched)
    seconds = time.monotonic() - started
    written = write_bytes(pid) - before
    os.close(fd)
    # The unmount that follows copies the open generation back: its pages are counted from here.
    if log.frames:
        log.finish("unmount")
    return {
        "scenario": args.scenario,
        "ops": args.ops,
        "seconds": seconds,
        "process_write_bytes": written,
        "log_pages_touched": touched,
        "records": [[[page, cat] for page, cat in r] for r in records],
        "generations": log.finished,
    }


def summarise(data: dict[str, Any], commit: str, version: str) -> str:
    ops = data["ops"]
    log: collections.Counter[str] = collections.Counter()
    for record in data["records"]:
        for _, cat in record:
            log[cat] += 1
    done = data["generations"]
    copy: collections.Counter[str] = collections.Counter()
    done_ops = 0
    for gen in done:
        copy.update(gen["copyback"])
        done_ops += gen["ops"]
    # Copy-back per op is over the operations of the generations it was copied for: all of them, since the last
    # generation is copied back by the unmount.
    restarts = sum(1 for gen in done if gen["closed_by"] == "restart")
    frames = sum(log.values())
    copied = sum(copy.values())
    lines = [
        f"Scenario `{data['scenario']}`, {ops} operations of 4 KiB and fdatasync, commit `{commit}`, {version}.",
        "",
        "| Object, kind | Log pages per op | Copy-back pages per op | Total pages per op |",
        "| --- | ---: | ---: | ---: |",
    ]
    cats = sorted(set(log) | set(copy), key=lambda c: -(log[c] / ops + (copy[c] / done_ops if done_ops else 0)))
    for cat in cats:
        copy_cell = f"{copy[cat] / done_ops:.2f}" if done_ops else "-"
        total = log[cat] / ops + (copy[cat] / done_ops if done_ops else 0)
        lines.append(f"| {cat} | {log[cat] / ops:.2f} | {copy_cell} | {total:.2f} |")
    copy_total = copied / done_ops if done_ops else 0.0
    copy_cell = f"{copy_total:.2f}" if done_ops else "-"
    lines.append(
        f"| **All** | **{frames / ops:.2f}** | **{copy_cell}** | **{frames / ops + copy_total:.2f}** |"
    )
    touched = sum(data["log_pages_touched"]) / ops
    lines += [
        "",
        f"Log frames per op: {frames / ops:.2f}, {frames * FRAME / ops:,.0f} bytes. "
        f"The log's pages touched per op: {touched:.2f}, {touched * PAGE:,.0f} bytes.",
        f"Copy-back: {len(done)} generation(s), {restarts} ended by a restart and the last by the unmount, "
        f"covering {done_ops} operations: {copy_total:.2f} pages per op, {copy_total * PAGE:,.0f} bytes.",
        f"Bytes the daemon wrote per op, measured: {data['process_write_bytes'] / ops:,.0f}. "
        f"Log pages touched plus copy-back, per op: {touched * PAGE + copy_total * PAGE:,.0f}. "
        "The gap is not explained by these two (the block layer's writeback of partly written pages is "
        "not modelled).",
        f"Time: {data['seconds']:.1f} s, {data['seconds'] / ops * 1000:.2f} ms per operation.",
    ]
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--scenario", choices=("new", "overwrite"), required=True)
    parser.add_argument("--ops", type=int, default=6000)
    parser.add_argument("--seed", type=int, default=186)
    parser.add_argument("--binary", default=os.environ.get("FLOCON_BIN", ""), help="default $FLOCON_BIN")
    parser.add_argument("--out", type=Path, help="where to write the raw figures (JSON)")
    args = parser.parse_args()
    if not args.binary:
        raise SystemExit("set FLOCON_BIN to the release binary, or pass --binary")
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
        run(log, binary, "mount", image, mount_point, "--daemonize")
        pid = find_pid(binary, image, mount_point)
        try:
            data = measure(args, image, mount_point, pid)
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
