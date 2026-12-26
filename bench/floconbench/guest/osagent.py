"""Full-OS test, inside the booted Debian. Runs as a systemd service.

Phase `install`: check the boot, apt-get install, create a database, then load
it until the runner kills the machine. Phase `verify`: after the kill, check
that nothing acknowledged was lost, then shut down.
"""

from __future__ import annotations

import hashlib
import itertools
import os
import subprocess
import sys
import threading
import time
import traceback
from collections.abc import Callable, Iterable
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent.parent))

from floconbench.guest.channel import Channel  # noqa: E402
from floconbench.guest.workloads.packages import real_changes  # noqa: E402

PG_CLIENTS = 3
LEDGER = Path("/var/lib/flocon-ledger")
PG_DATA = Path("/var/lib/postgresql/17/main")
PG_BIN = Path("/usr/lib/postgresql/17/bin")
APT = ["apt-get", "-y", "-q", "--no-install-recommends"]
SETTLED = "SELECT 1"


class Agent:
    def __init__(self, channel: Channel) -> None:
        self.channel = channel

    def step(self, name: str, action: Callable[[], str]) -> bool:
        """Run one step and report it. A failure does not hide the next ones."""
        start = time.monotonic()
        try:
            detail, ok = action(), True
        except Exception as error:
            traceback.print_exc()
            detail, ok = f"{type(error).__name__}: {error}", False
        self.channel.send(
            "step", name=name, ok=ok, detail=detail[-1500:], seconds=time.monotonic() - start
        )
        return ok


def run(command: list[str | Path], user: str | None = None, check: bool = True) -> str:
    done = subprocess.run(
        [str(part) for part in command],
        user=user,
        group=user,
        extra_groups=[] if user else None,
        cwd="/",
        env={**os.environ, "DEBIAN_FRONTEND": "noninteractive", "LC_ALL": "C.UTF-8"},
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
    )
    if check and done.returncode != 0:
        raise RuntimeError(f"{command[0]} exited {done.returncode}: {done.stdout[-1200:]}")
    return done.stdout


def sql(query: str, database: str = "bench") -> str:
    command: list[str | Path] = ["psql", "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1"]
    return run([*command, "-c", query, database], user="postgres").strip()


# --- Both phases --------------------------------------------------------------


def booted() -> str:
    """systemd reached multi-user with nothing failed."""
    state = run(["systemctl", "is-system-running", "--wait"], check=False).strip()
    run(["systemctl", "is-active", "multi-user.target"])
    failed = run(["systemctl", "list-units", "--failed", "--plain", "--no-legend"]).strip()
    if state != "running" or failed:
        raise RuntimeError(f"system is {state}, failed units: {failed}")
    root = next(
        line for line in Path("/proc/mounts").read_text().splitlines() if line.split()[1] == "/"
    )
    startup = run(["systemd-analyze", "time"]).splitlines()[0]
    return f"{state}, no failed unit, root: {root}. {startup}"


def wait_for_postgres() -> str:
    deadline = time.monotonic() + 1200
    while True:
        try:
            sql(SETTLED, "postgres")
            return sql("SHOW data_checksums", "postgres")
        except RuntimeError:
            if time.monotonic() > deadline:
                raise
            time.sleep(1)


# --- Phase 1: install and load ------------------------------------------------


def install_packages() -> str:
    run([*APT, "update"])
    run([*APT, "install", "postgresql-17", "debsums", "hello", "sqlite3", "git"])
    installed = run(["dpkg-query", "-W", "-f", "${db:Status-Abbrev}\n"]).split("\n")
    return f"{run(['hello']).strip()} ({sum(1 for s in installed if s.startswith('ii'))} packages)"


def create_database() -> str:
    checksums = wait_for_postgres()
    if checksums != "on":
        raise RuntimeError("the cluster has no data checksums")
    if sql("SHOW fsync", "postgres") != "on" or sql("SHOW synchronous_commit", "postgres") != "on":
        raise RuntimeError("PostgreSQL is not durable, the test would prove nothing")
    run(["createdb", "bench"], user="postgres")
    run([PG_BIN / "pgbench", "-i", "-q", "-s", "1", "bench"], user="postgres")
    sql(
        "CREATE TABLE ledger (client int, seq int, body text NOT NULL, PRIMARY KEY (client, seq));"
        "CREATE INDEX ON ledger (body)"
    )
    LEDGER.mkdir()
    return "pgbench scale 1 and ledger table"


def body(client: str, seq: int) -> str:
    return hashlib.sha256(f"{client}/{seq}".encode()).hexdigest() * 4


def pg_ledger(channel: Channel, number: int) -> None:
    """Commit rows one by one, telling the runner once each COMMIT has returned."""
    client = f"pg{number}"
    command = ["stdbuf", "-oL", "psql", "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1", "bench"]
    with subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, user="postgres", cwd="/"
    ) as psql:
        assert psql.stdin and psql.stdout
        for seq in itertools.count(1):
            psql.stdin.write(
                f"BEGIN;\nINSERT INTO ledger VALUES ({number}, {seq}, '{body(client, seq)}');\n"
                f"COMMIT;\n\\echo {seq}\n"
            )
            psql.stdin.flush()
            if psql.stdout.readline().strip() != str(seq):
                channel.send(
                    "step", name=f"ledger {client}", ok=False, detail="psql died", seconds=0
                )
                return
            channel.send("ack", client=client, seq=seq)


def file_ledger(channel: Channel) -> None:
    """The write, fsync, rename, fsync-the-directory idiom, one file at a time."""
    directory = os.open(LEDGER, os.O_RDONLY | os.O_DIRECTORY)
    for seq in itertools.count(1):
        temporary = LEDGER / "next.tmp"
        with open(temporary, "w") as handle:
            handle.write(body("file", seq))
            handle.flush()
            os.fsync(handle.fileno())
        temporary.rename(LEDGER / f"{seq:08}")
        os.fsync(directory)
        channel.send("ack", client="file", seq=seq)
        time.sleep(0.05)


def load(channel: Channel) -> None:
    """Never returns: the machine is killed under it."""
    threads = [threading.Thread(target=pg_ledger, args=(channel, n)) for n in range(PG_CLIENTS)]
    threads.append(threading.Thread(target=file_ledger, args=(channel,)))
    for thread in threads:
        thread.start()
    channel.send("load-started", clients=[*(f"pg{n}" for n in range(PG_CLIENTS)), "file"])
    pgbench: list[str | Path] = [PG_BIN / "pgbench", "-n", "-c", "2", "-T", "86400", "bench"]
    output = run(pgbench, user="postgres", check=False)
    channel.send("step", name="pgbench load", ok=False, detail=f"ended early: {output}", seconds=0)


# --- Phase 2: verify ----------------------------------------------------------


def summary(rows: Iterable[tuple[int, bool]]) -> dict[str, int]:
    """Length of the unbroken 1..n prefix, highest number, and corrupt entries."""
    present = dict(rows)
    prefix = next(n for n in itertools.count(1) if n not in present) - 1
    return {
        "contiguous": prefix,
        "highest": max(present, default=0),
        "corrupt": sum(1 for good in present.values() if not good),
    }


def ledgers(channel: Channel) -> str:
    # Read the table itself: a damaged index must not hide or invent rows.
    query = "SET enable_indexscan=off; SET enable_bitmapscan=off; SET enable_indexonlyscan=off;"
    rows: dict[str, list[tuple[int, bool]]] = {f"pg{n}": [] for n in range(PG_CLIENTS)}
    for line in sql(f"{query} SELECT client, seq, body FROM ledger").splitlines():
        number, seq, text = line.split("|")
        rows[f"pg{number}"].append((int(seq), text == body(f"pg{number}", int(seq))))
    rows["file"] = [
        (int(path.name), path.read_text() == body("file", int(path.name)))
        for path in LEDGER.iterdir()
        if path.name != "next.tmp"
    ]
    found = {client: summary(entries) for client, entries in rows.items()}
    channel.send("ledgers", found=found)
    return ", ".join(f"{client} {entry['highest']}" for client, entry in found.items())


def balances() -> str:
    totals = sql(
        "SELECT (SELECT sum(abalance) FROM pgbench_accounts), (SELECT sum(tbalance) FROM"
        " pgbench_tellers), (SELECT sum(bbalance) FROM pgbench_branches),"
        " (SELECT coalesce(sum(delta), 0) FROM pgbench_history)"
    )
    if len(set(totals.split("|"))) != 1:
        raise RuntimeError(f"TPC-B balances differ: {totals}")
    return f"all equal to {totals.split('|')[0]}"


def amcheck() -> str:
    options: list[str | Path] = ["--all", "--install-missing", "--heapallindexed", "--parent-check"]
    output = run([PG_BIN / "pg_amcheck", *options], user="postgres")
    if output.strip():
        raise RuntimeError(output)
    return "clean"


def checksums() -> str:
    run(["systemctl", "stop", "postgresql@17-main.service"])
    output = run([PG_BIN / "pg_checksums", "--check", "-D", PG_DATA], user="postgres")
    return " ".join(
        line for line in output.splitlines() if "Blocks scanned" in line or "Bad" in line
    )


def packages() -> str:
    changed = run(["dpkg", "--verify"], check=False)
    if real_changes(changed):
        raise RuntimeError(f"dpkg --verify: {changed}")
    if audit := run(["dpkg", "--audit"], check=False).strip():
        raise RuntimeError(f"dpkg --audit: {audit}")
    run(["apt-get", "check"])
    # debsums reads every file; -s only prints what is wrong.
    bad = run(["debsums", "-s"], check=False).strip()
    if bad:
        raise RuntimeError(f"debsums: {bad}")
    return "dpkg --verify, dpkg --audit, apt-get check and debsums are clean"


def still_works() -> str:
    """The recovered system takes changes: remove and reinstall a package."""
    run([*APT, "purge", "hello"])
    run([*APT, "install", "hello"])
    return run(["hello"]).strip()


def main() -> None:
    words = Path("/proc/cmdline").read_text().split()
    phase = next(word.split("=")[1] for word in words if word.startswith("flocon.phase="))
    channel = Channel.open_guest()
    agent = Agent(channel)
    good = agent.step(f"{phase}: boot to multi-user", booted)
    if phase == "install":
        good = agent.step("apt-get install", install_packages) and good
        good = agent.step("create database", create_database) and good
        if good:
            load(channel)
        channel.send("abort")
        return
    if agent.step("PostgreSQL recovers", wait_for_postgres):
        agent.step("read the ledgers", lambda: ledgers(channel))
        agent.step("TPC-B balances", balances)
        agent.step("pg_amcheck", amcheck)
        agent.step("pg_checksums", checksums)
    agent.step("package files", packages)
    agent.step("system still takes changes", still_works)
    agent.step("no failed unit at the end", booted)
    channel.send("verified")
    run(["systemctl", "poweroff"])


if __name__ == "__main__":
    main()
