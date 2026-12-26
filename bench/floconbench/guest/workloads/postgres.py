"""PostgreSQL: initdb, pgbench load, TPC-B-like, read only, checkpoint, VACUUM."""

from __future__ import annotations

import re
from pathlib import Path

from ..context import Context

BIN = Path("/usr/lib/postgresql/17/bin")
SOCKETS = Path("/tmp/pg")


def run(ctx: Context) -> None:
    scale = ctx.pick(1, 20, 100)
    seconds = ctx.pick(15, 60, 300)
    clients = ctx.pick(2, 8, 16)
    data = ctx.root / "pgdata"
    data.mkdir()
    ctx.run(["chown", "postgres:postgres", data])
    SOCKETS.mkdir(exist_ok=True)
    ctx.run(["chown", "postgres:postgres", SOCKETS])

    def pg(*command: str | Path) -> str:
        return ctx.run(
            [BIN / str(command[0]), *command[1:]], user="postgres", env={"PGHOST": str(SOCKETS)}
        )

    def sql(query: str) -> str:
        return pg(
            "psql", "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-c", query, "bench"
        ).strip()

    with ctx.timed("initdb", flush=True):
        pg("initdb", "--data-checksums", "--auth=trust", "-D", data)
    with open(data / "postgresql.conf", "a") as conf:
        conf.write(
            "listen_addresses = ''\n"
            f"unix_socket_directories = '{SOCKETS}'\n"
            "fsync = on\nsynchronous_commit = on\nfull_page_writes = on\n"
            "shared_buffers = 128MB\nmax_wal_size = 1GB\ncheckpoint_timeout = 1h\nautovacuum = off\n"
        )

    log = SOCKETS / "server.log"
    pg("pg_ctl", "-D", data, "-l", log, "-w", "-t", "900", "start")
    try:
        ctx.metric("wal_sync_latency", wal_sync_latency(pg, data), "us", "lower")
        pg("createdb", "bench")
        with ctx.timed("pgbench_init"):
            pg("pgbench", "-i", "-q", "-s", str(scale), "bench")
            sql("CHECKPOINT")

        written = pg("pgbench", "-n", "-c", str(clients), "-j", "2", "-T", str(seconds), "bench")
        ctx.metric("tpcb", tps(written), "tps", "higher")
        ctx.metric("tpcb_latency", latency(written), "ms", "lower")
        ctx.check(failed_transactions(written) == 0, "no failed TPC-B transaction", written[-400:])
        with ctx.timed("checkpoint"):
            sql("CHECKPOINT")
        with ctx.timed("vacuum"):
            sql("VACUUM (FULL, ANALYZE)")

        # Restart so that shared buffers are cold as well.
        pg("pg_ctl", "-D", data, "-m", "fast", "-w", "-t", "900", "stop")
        ctx.drop_caches()
        with ctx.timed("restart_cold"):
            pg("pg_ctl", "-D", data, "-l", log, "-w", "-t", "900", "start")
        with ctx.timed("scan_cold"):
            sql("SELECT sum(abalance) FROM pgbench_accounts")
        read = pg("pgbench", "-n", "-S", "-c", str(clients), "-j", "2", "-T", str(seconds), "bench")
        ctx.metric("read_only", tps(read), "tps", "higher")

        # The four totals of TPC-B only agree if no write was lost.
        totals = sql(
            "SELECT (SELECT sum(abalance) FROM pgbench_accounts),"
            " (SELECT sum(tbalance) FROM pgbench_tellers),"
            " (SELECT sum(bbalance) FROM pgbench_branches),"
            " (SELECT coalesce(sum(delta), 0) FROM pgbench_history),"
            " (SELECT count(*) FROM pgbench_history)"
        ).split("|")
        ctx.check(len(set(totals[:4])) == 1, "TPC-B balances agree", str(totals))
        done = int(re.search(r"actually processed: (\d+)", written).group(1))  # type: ignore[union-attr]
        ctx.check(
            int(totals[4]) == done, "every transaction is in the history", f"{totals[4]} != {done}"
        )
        pg("pg_amcheck", "--install-missing", "--heapallindexed", "--parent-check", "bench")
        ctx.check(True, "pg_amcheck is clean")
    except BaseException:
        ctx.log(log.read_text(errors="replace")[-2000:])
        raise
    finally:
        pg("pg_ctl", "-D", data, "-m", "fast", "-w", "-t", "900", "stop")
    ctx.drop_caches()
    pg("pg_checksums", "--check", "-D", data)
    ctx.check(True, "pg_checksums is clean")


def tps(output: str) -> float:
    return float(re.search(r"tps = ([\d.]+)", output).group(1))  # type: ignore[union-attr]


def latency(output: str) -> float:
    return float(re.search(r"latency average = ([\d.]+) ms", output).group(1))  # type: ignore[union-attr]


def failed_transactions(output: str) -> int:
    found = re.search(r"number of failed transactions: (\d+)", output)
    return int(found.group(1)) if found else 0


def wal_sync_latency(pg, data: Path) -> float:  # type: ignore[no-untyped-def]
    """Cost of one 8 kB WAL flush with fdatasync, the default on Linux."""
    output = pg("pg_test_fsync", "-s", "1", "-f", data / "fsync.probe")
    found = re.search(r"fdatasync\s+[\d.]+ ops/sec\s+([\d.]+) usecs/op", output)
    if not found:
        raise RuntimeError(f"unexpected pg_test_fsync output: {output[:500]}")
    return float(found.group(1))
