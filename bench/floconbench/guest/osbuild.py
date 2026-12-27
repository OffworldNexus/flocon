"""Full-OS test, step 0: write a Debian root into the file system under test."""

from __future__ import annotations

import hashlib
import os
import shutil
from pathlib import Path

from .context import Context
from .workloads.sourcetree import archive_digests

ROOT_TAR = Path("/srv/osroot.tar.zst")

LAUNCHER = """#!/bin/sh
# Unpack the agent from its read-only disk and run it.
mkdir -p /run/agent
for disk in /sys/block/vd*; do
    if [ "$(cat "$disk/serial" 2>/dev/null)" = flocon-agent ]; then
        tar -xf "/dev/${disk##*/}" -C /run/agent
    fi
done
exec python3 /run/agent/floconbench/guest/osagent.py
"""

UNIT = """[Unit]
Description=Flocon full-OS test agent

[Service]
Type=exec
ExecStart=/usr/local/sbin/flocon-agent
StandardOutput=journal+console
StandardError=journal+console

[Install]
WantedBy=multi-user.target
"""


def run(ctx: Context) -> None:
    root = ctx.root
    with ctx.timed("unpack_root", flush=True):
        ctx.run(["tar", "--zstd", "--xattrs", "-xpf", ROOT_TAR, "-C", root])
    ctx.drop_caches()
    expected = archive_digests(ROOT_TAR)
    with ctx.timed("read_root_cold"):
        wrong = [name for name, digest in expected.items() if sha256(root / name) != digest]
    ctx.check(not wrong, "every file of the root has the right content", str(wrong[:5]))
    ctx.note(f"{len(expected)} regular files in the root")

    shutil.copytree("/srv/repo", root / "srv/repo", dirs_exist_ok=True)
    write(root / "usr/local/sbin/flocon-agent", LAUNCHER, 0o755)
    write(root / "etc/systemd/system/flocon-agent.service", UNIT)
    wants = root / "etc/systemd/system/multi-user.target.wants"
    wants.mkdir(parents=True, exist_ok=True)
    (wants / "flocon-agent.service").symlink_to("/etc/systemd/system/flocon-agent.service")

    source, fstype, options = next(
        (parts[0], parts[2], parts[3])
        for parts in (line.split() for line in Path("/proc/mounts").read_text().splitlines())
        if parts[1] == str(root)
    )
    if source.startswith("/dev/"):
        source = "/dev/vda"  # the only other disk of the booted system is the agent's
    write(root / "etc/fstab", f"{source} / {fstype} {options} 0 0\n")
    write(root / "etc/hostname", "flocon-os\n")
    write(root / "etc/hosts", "127.0.0.1 localhost flocon-os\n")
    # A set machine-id: first-boot presets are not what is tested here.
    write(root / "etc/machine-id", hashlib.md5(b"flocon-os").hexdigest() + "\n", 0o444)
    # A persistent journal keeps shared writable mappings on the root.
    (root / "var/log/journal").mkdir(parents=True, exist_ok=True)

    for old in (root / "etc/apt/sources.list.d").iterdir():
        old.unlink()
    write(root / "etc/apt/sources.list", "deb [trusted=yes] file:/srv/repo ./\n")
    write(
        root / "etc/postgresql-common/createcluster.d/checksums.conf",
        "initdb_options = '--data-checksums'\n",
    )


def write(path: Path, text: str, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.unlink(missing_ok=True)
    path.write_text(text)
    os.chmod(path, mode)


def sha256(path: Path) -> str:
    with open(path, "rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()
