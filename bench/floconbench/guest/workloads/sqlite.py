"""SQLite as an application: durable commits in both journal modes, then scans."""

from __future__ import annotations

import hashlib
import sqlite3
import time

from ..context import Context


def payload(index: int) -> str:
    return hashlib.sha256(str(index).encode()).hexdigest() * 3


def run(ctx: Context) -> None:
    commits = ctx.pick(100, 2000, 10000)
    bulk = ctx.pick(5000, 200000, 2000000)
    for journal in ("wal", "delete"):
        path = ctx.root / f"{journal}.db"
        db = sqlite3.connect(path, isolation_level=None)
        mode = db.execute(f"PRAGMA journal_mode={journal}").fetchone()[0]
        ctx.check(mode == journal, f"journal mode {journal} is accepted", str(mode))
        db.execute("PRAGMA synchronous=FULL")
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")

        start = time.monotonic()
        for index in range(commits):
            db.execute("INSERT INTO t VALUES (?, ?)", (index, payload(index)))
        ctx.rate(f"commit_{journal}", commits, time.monotonic() - start, "commits/s")

        rows = [(index, payload(index)) for index in range(commits, commits + bulk)]
        start = time.monotonic()
        db.execute("BEGIN")
        db.executemany("INSERT INTO t VALUES (?, ?)", rows)
        db.execute("COMMIT")
        ctx.rate(f"bulk_{journal}", bulk, time.monotonic() - start, "rows/s")
        del rows
        db.close()

        ctx.drop_caches()
        db = sqlite3.connect(path)
        with ctx.timed(f"scan_cold_{journal}"):
            count, size = db.execute("SELECT count(*), sum(length(body)) FROM t").fetchone()
        total = commits + bulk
        ctx.check((count, size) == (total, total * 192), f"{journal}: row count", f"{count} {size}")
        wrong = sum(
            1 for index, body in db.execute("SELECT id, body FROM t") if body != payload(index)
        )
        ctx.check(wrong == 0, f"{journal}: row contents", f"{wrong} wrong rows")
        verdict = db.execute("PRAGMA integrity_check").fetchone()[0]
        ctx.check(verdict == "ok", f"{journal}: integrity_check", verdict)
        db.close()
