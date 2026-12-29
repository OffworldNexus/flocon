"""Packages: unpack a Debian root, then dpkg-install local .debs inside it."""

from __future__ import annotations

import subprocess
from pathlib import Path

from ..context import Context

ROOT_TAR = "/srv/osroot.tar.zst"
REPO = Path("/srv/repo")
SMALL = ("hello_", "sqlite3_", "libsqlite3-0_", "libreadline8t64_", "readline-common_")


def run(ctx: Context) -> None:
    root = ctx.root / "root"
    root.mkdir()
    with ctx.timed("unpack_root", flush=True):
        ctx.run(["tar", "--zstd", "--xattrs", "-xpf", ROOT_TAR, "-C", root])

    debs = sorted(REPO.glob("*.deb"))
    if ctx.profile == "smoke":
        debs = [deb for deb in debs if deb.name.startswith(SMALL)]
    pool = root / "pool"
    pool.mkdir()
    for special in ("proc", "dev"):
        ctx.run(["mount", "--rbind", f"/{special}", root / special])
    ctx.run(["mount", "--bind", REPO, pool])
    try:
        # Services must not start in the chroot.
        policy = root / "usr/sbin/policy-rc.d"
        policy.write_text("#!/bin/sh\nexit 101\n")
        policy.chmod(0o755)
        with ctx.timed("dpkg_install", flush=True):
            # Host backends: the container sets TMPDIR=/scratch, which the chroot does not have, and the
            # ssl-cert postinst fails in mktemp. The VM has no TMPDIR, so its postinsts use /tmp: so do we.
            ctx.run(
                ["chroot", root, "dpkg", "-i", *(f"/pool/{deb.name}" for deb in debs)],
                env={"DEBIAN_FRONTEND": "noninteractive", "TMPDIR": "/tmp"},
            )
        ctx.note(f"{len(debs)} packages installed")
        ctx.drop_caches()
        with ctx.timed("dpkg_verify_cold"):
            changed = ctx.run(["chroot", root, "dpkg", "--verify"])
        ctx.check(not real_changes(changed), "dpkg --verify is clean", changed[:800])
        audit = ctx.run(["chroot", root, "dpkg", "--audit"])
        ctx.check(not audit.strip(), "dpkg --audit is clean", audit[:800])
    finally:
        for special in ("pool", "dev", "proc"):
            subprocess.run(["umount", "-R", "-l", str(root / special)], check=False)


def real_changes(verify_output: str) -> list[str]:
    """Drop conffiles (`c`), which maintainer scripts and images do edit."""
    lines = (line for line in verify_output.splitlines() if line.strip())
    return [line for line in lines if " c /etc/" not in line]
