"""Command line of the suite."""

from __future__ import annotations

import argparse
import datetime
import json
import os
import sys
from pathlib import Path
from typing import Any

from . import environment, image, slowdisk, stack_report, stall
from .compare import REFUSED, compare, refusal
from .config import (
    BACKENDS,
    FLOCON_BACKENDS,
    HOST_BACKENDS,
    PROBE,
    SLOW_DISK_FREE_GIB,
    STACK_FREE_GIB,
    STACK_MAX_LAYERS,
    SUITE,
    VM_BACKENDS,
    WORKLOADS,
)  # fmt: skip
from .docker import Limits, flocon_binary, run_spec
from .report import table
from .results import SCHEMA, load
from .session import Session, check_free, check_space, warn_without_kvm


def counts(text: str) -> list[int]:
    try:
        values = [int(part) for part in text.split(",")]
    except ValueError as error:
        raise argparse.ArgumentTypeError(f"not a list of counts: {text}") from error
    if any(not 1 <= value <= STACK_MAX_LAYERS for value in values):
        raise argparse.ArgumentTypeError(f"the counts go from 1 to {STACK_MAX_LAYERS}")
    return sorted(set(values))


def names(allowed: tuple[str, ...]):  # type: ignore[no-untyped-def]
    def parse(text: str) -> list[str]:
        if text == "all":
            return list(allowed)
        chosen = list(dict.fromkeys(text.split(",")))
        if unknown := [name for name in chosen if name not in allowed]:
            raise argparse.ArgumentTypeError(
                f"unknown: {', '.join(unknown)} (of {', '.join(allowed)})"
            )
        return chosen

    return parse


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(
        prog="bench/run", description="Flocon tests and benchmarks in VMs"
    )
    limits = argparse.ArgumentParser(add_help=False)
    limits.add_argument("--cpus", type=float, default=2, help="CPUs of the container")
    limits.add_argument("--memory", default="3g", help="memory of the container")
    vm = argparse.ArgumentParser(add_help=False, parents=[limits])
    vm.add_argument("--guest-memory", type=int, default=1280, metavar="MIB")
    vm.add_argument("--guest-cpus", type=int, default=2)
    vm.add_argument(
        "--kernel", choices=("auto", "generic"), default="auto",
        help="auto: Debian's cloud kernel, but the generic one for 9p, which cloud lacks",
    )  # fmt: skip
    vm.add_argument("--out", type=Path, help="directory of the results")
    commands = root.add_subparsers(dest="command", required=True)

    commands.add_parser("image", parents=[limits], help="build the Docker images and the guest")

    bench = commands.add_parser("bench", parents=[vm], help="run workloads on backends")
    bench.add_argument(
        "--backends", type=names(BACKENDS), default=["flocon", "virtiofsd-auto", "blk-raw"]
    )
    bench.add_argument("--workloads", type=names(WORKLOADS), default=list(WORKLOADS))
    bench.add_argument("--profile", choices=("smoke", "standard", "full"), default="smoke")
    bench.add_argument("--repeat", type=int, default=1)
    bench.add_argument(
        "--sabotage", action="store_true",
        help="corrupt a file in small-files, to see that the suite notices",
    )  # fmt: skip

    durability = commands.add_parser(
        "durability", parents=[vm], help="count the host fsyncs that guest fsyncs cause"
    )
    durability.add_argument("--backends", type=names(VM_BACKENDS), default=list(VM_BACKENDS))

    differ = commands.add_parser("compare", help="compare two results.json")
    differ.add_argument("base", type=Path)
    differ.add_argument("new", type=Path)
    differ.add_argument("--min-change", type=float, default=0.05, help="ignore smaller changes")

    os_test = commands.add_parser(
        "os-test", parents=[vm], help="Debian on the storage, killed and checked"
    )
    os_test.add_argument("--backend", choices=VM_BACKENDS, default="flocon")
    os_test.add_argument(
        "--kill-after-acks", type=int, default=50, help="commits per client before the kill"
    )
    os_test.add_argument("--kill-after-seconds", type=float, default=20)

    stack = commands.add_parser(
        "stack", parents=[limits],
        help="stack package-sized images with overlayfs and measure it (no VM)",
    )  # fmt: skip
    stack.add_argument(
        "--layers", type=counts, default=[10, 100, 1000, STACK_MAX_LAYERS],
        help="layers of the stacks asked for; above the limit of overlayfs, the limit itself is measured",
    )  # fmt: skip
    stack.add_argument("--repeat", type=int, default=3, help="mounts of each measurement")
    stack.add_argument(
        "--pids-limit", type=int,
        help="processes and threads of the container; the default of the host applies when unset. A daemon runs several"
        " threads: a host default that is low stops the mounts before the memory does",
    )  # fmt: skip
    stack.add_argument("--out", type=Path, help="directory of the results")

    # Its own limits, not `limits`: the guest is bigger, to hold the dirty pages of a machine that is not short.
    slow = commands.add_parser(
        "slow-disk",
        help="writes on a disk slower than the cache: writes per second and the longest wait, in five scenarios",
    )  # fmt: skip
    slow.add_argument("--cpus", type=float, default=4, help="CPUs of the container")
    slow.add_argument("--memory", default="6g", help="memory of the container")
    slow.add_argument("--guest-memory", type=int, default=4096, metavar="MIB")
    slow.add_argument("--guest-cpus", type=int, default=4)
    slow.add_argument(
        "--scenarios", type=names(tuple(stall.SCENARIOS)), default=list(stall.SCENARIOS),
        help="which of: " + ", ".join(stall.SCENARIOS),
    )  # fmt: skip
    slow.add_argument("--seconds", type=int, default=60, help="length of each window, after the files are written")
    slow.add_argument("--write-mb-s", type=float, default=50, help="limit on what Flocon writes; 0: no limit")
    slow.add_argument("--flush-ms", type=int, default=4, help="what each flush of the disk costs")
    slow.add_argument("--out", type=Path, help="directory of the results")
    return root


def under_heavy() -> None:
    """Run this command again under bin/heavy, which takes the machine's one lock and claims the target directory.

    The binary under test is read from FLOCON_BIN, and another worktree's build can replace it while a benchmark
    waits; so the run is made under the same lock as the build that produced the binary. The re-run replaces this
    process, so the exit status and the arguments, which may be relative, are the caller's.
    """
    if os.environ.get("FLOCON_HEAVY_HELD") == "1":
        return
    root = Path(__file__).resolve().parents[2]
    heavy = root / "bin" / "heavy"
    os.execv(heavy, [str(heavy), sys.executable, str(root / "bench" / "run"), *sys.argv[1:]])


def main() -> int:
    args = parser().parse_args()
    if args.command != "compare":
        under_heavy()
    if args.command == "image":
        check_space("smoke")
        image.build(Limits(args.cpus, args.memory))
        return 0
    if args.command == "compare":
        return run_compare(args)
    if args.command == "stack":
        return run_stack(args)
    if args.command == "slow-disk":
        return run_slow_disk(args)

    backends = [args.backend] if args.command == "os-test" else args.backends
    if any(name in FLOCON_BACKENDS for name in backends):
        flocon_binary()
    image.require_built(any(name not in HOST_BACKENDS for name in backends))
    check_space(getattr(args, "profile", "smoke"))
    warn_without_kvm(backends)
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    out = args.out or SUITE / "results" / f"{stamp}-{args.command}"
    options = {
        "kernel": args.kernel, "guest_memory": args.guest_memory, "guest_cpus": args.guest_cpus,
    }  # fmt: skip
    session = Session(out, Limits(args.cpus, args.memory), options)
    if args.command == "bench":
        ok = session.bench(backends, args.workloads, args.profile, args.repeat, args.sabotage)
        print((out / "report.md").read_text())
    elif args.command == "durability":
        ok = run_durability(session, backends)
    else:
        ok = run_os_test(session, args)
    warn_without_kvm(backends)
    return 0 if ok else 1


def run_stack(args: argparse.Namespace) -> int:
    """Stacks of package-sized images, in one container with the userland image: see inner/stack.py."""
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    out = (args.out or SUITE / "results" / f"{stamp}-stack").resolve()
    if (out / "stack.json").exists():
        raise SystemExit(f"{out} already has a stack result")
    (out / "logs").mkdir(parents=True, exist_ok=True)
    image.require_userland()
    flocon_binary()  # the binary under test: its mount is the thing measured
    check_free(STACK_FREE_GIB, "`bench/run stack`")
    limits = Limits(args.cpus, args.memory)
    spec = {
        "id": "stack", "kind": "stack", "backend": "flocon", "workload": "stack",
        "uid": os.getuid(), "gid": os.getgid(), "layers": args.layers, "repeat": args.repeat,
        "pids_limit": args.pids_limit,
    }  # fmt: skip
    load_average = os.getloadavg()[0]
    status = run_spec(spec, out, SUITE, limits)
    path = out / "stack.json"
    if path.exists():
        result: dict[str, Any] = json.loads(path.read_text())
    else:
        result = {
            "backend": "flocon", "workload": "stack", "status": "failed",
            "error": f"the container gave no result: status {status}",
        }  # fmt: skip
    result["load_average"] = load_average
    alone = {"schema": SCHEMA, "environment": environment.collect(limits, {}), **result}
    path.write_text(json.dumps(alone, indent=1) + "\n")
    text = stack_report.render(alone)
    (out / "stack.md").write_text(text + "\n")
    print(text)
    return 0 if result["status"] == "ok" else 1


def run_slow_disk(args: argparse.Namespace) -> int:
    """Writes on a slow disk, in five scenarios, one VM each: see slowdisk.py and guest/slowdisk.py."""
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    out = (args.out or SUITE / "results" / f"{stamp}-slow-disk").resolve()
    image.require_built(needs_guest_disk=True)
    flocon_binary()  # the binary under test goes into the guest
    check_free(SLOW_DISK_FREE_GIB, "`bench/run slow-disk`")
    if args.seconds < 6:
        raise SystemExit("--seconds must be at least 6: the outside reader holds its transaction for a third of it")
    warn_without_kvm(["guest-flocon"])
    ok = slowdisk.run(
        out, Limits(args.cpus, args.memory), args.scenarios, seconds=args.seconds, write_mb_s=args.write_mb_s,
        flush_ms=args.flush_ms, guest_memory=args.guest_memory, guest_cpus=args.guest_cpus,
    )  # fmt: skip
    return 0 if ok else 1


def run_compare(args: argparse.Namespace) -> int:
    base, new = load(args.base), load(args.new)
    if reason := refusal(base, new):
        print(f"refusing to compare: {reason}", file=sys.stderr)
        return REFUSED
    text, worse = compare(base, new, args.min_change)
    print(text)
    return 1 if worse else 0


def run_durability(session: Session, backends: list[str]) -> bool:
    rows, ok = [], True
    for backend in backends:
        spec = session.spec(
            "bench", f"durability-{backend}", backend, PROBE, profile="smoke", timeout=300
        )
        result = session.execute(spec)
        syncs = [metric["value"] for metric in result["metrics"]]  # fsync, fdatasync, syncfs
        if syncs:
            durable = min(syncs[:2]) >= 1
            verdict = "yes" if durable else "**NO**"
        else:
            durable, verdict = False, f"failed: {result['error']}"
        ok = ok and durable
        rows.append([backend, *([f"{value:.2f}" for value in syncs] or ["-"] * 3), verdict])
    header = ["Backend", "Host syncs per guest fsync", "per fdatasync", "per syncfs", "Durable"]
    text = "\n".join(table(header, rows))
    (session.out / "durability.md").write_text(text)
    print(text)
    return ok


def run_os_test(session: Session, args: argparse.Namespace) -> bool:
    more = {"kill_after_acks": args.kill_after_acks, "kill_after_seconds": args.kill_after_seconds}
    result = session.execute(
        session.spec("os-test", f"os-test-{args.backend}", args.backend, "os-test", **more)
    )
    text = os_report(result)
    (session.out / f"os-test-{args.backend}.md").write_text(text)
    print(text)
    return bool(result["status"] == "ok")


def os_report(result: dict[str, Any]) -> str:
    rows = [
        [step["name"], "ok" if step["ok"] else "**FAIL**", f"{step['seconds']:.0f}",
         " ".join(step["detail"].split())[:300]]
        for step in result.get("steps", [])
    ]  # fmt: skip
    lines = [
        f"# Full-OS test on `{result['backend']}`: {result['status']}",
        "",
        f"accel: {result['accel']}",
        "",
    ]
    if error := result.get("error"):
        lines += [error, ""]
    return "\n".join([*lines, *table(["Step", "Result", "Seconds", "Detail"], rows)])
