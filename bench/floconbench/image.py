"""`bench/run image`: the Docker images, and the guest disk made from them."""

from __future__ import annotations

import subprocess

from .config import CONTAINER_PREFIX, GUEST_IMAGE, SUITE, TOOLS_IMAGE, USERLAND_IMAGE
from .docker import Limits, image_id


def build(limits: Limits) -> None:
    for target, tag in (("guest", USERLAND_IMAGE), ("tools", TOOLS_IMAGE)):
        subprocess.run(
            ["nice", "-n19", "docker", "build", "--target", target, "-t", tag, SUITE / "docker"],
            check=True,
        )
    export_guest(limits)


def export_guest(limits: Limits) -> None:
    """Turn the guest container image into an ext4 disk image."""
    GUEST_IMAGE.parent.mkdir(parents=True, exist_ok=True)
    source = f"{CONTAINER_PREFIX}export"
    subprocess.run(
        ["docker", "create", "--name", source, USERLAND_IMAGE],
        check=True,
        stdout=subprocess.DEVNULL,
    )
    try:
        with subprocess.Popen(["docker", "export", source], stdout=subprocess.PIPE) as tar:
            subprocess.run(
                ["docker", "run", "--rm", "-i", "--name", f"{CONTAINER_PREFIX}mkfs",
                 "--cpus", str(limits.cpus), "--memory", limits.memory, "--network", "none",
                 "-v", f"{GUEST_IMAGE.parent}:/guest", TOOLS_IMAGE, "sh", "-c",
                 "set -e; rm -f /guest/new.ext4; truncate -s 4G /guest/new.ext4;"
                 " nice -n19 mke2fs -q -F -t ext4 -m 0 -O ^has_journal -d - /guest/new.ext4;"
                 " chmod 644 /guest/new.ext4; mv /guest/new.ext4 /guest/rootfs.ext4"],
                stdin=tar.stdout,
                check=True,
            )  # fmt: skip
        if tar.returncode != 0:
            raise SystemExit("docker export failed")
    finally:
        subprocess.run(["docker", "rm", source], check=False, stdout=subprocess.DEVNULL)
    (GUEST_IMAGE.parent / "image-id").write_text(f"{image_id(USERLAND_IMAGE)}\n")
    used = GUEST_IMAGE.stat().st_blocks * 512 / 2**20
    print(f"{GUEST_IMAGE}: {used:.0f} MiB on disk")


def require_userland() -> None:
    """A stack needs no VM: only the userland image."""
    if not image_id(USERLAND_IMAGE):
        raise SystemExit(f"the Docker image {USERLAND_IMAGE} is missing, run `bench/run image`")


def require_built(needs_guest_disk: bool) -> None:
    if not image_id(TOOLS_IMAGE) or not image_id(USERLAND_IMAGE):
        raise SystemExit("the Docker images are missing, run `bench/run image`")
    if needs_guest_disk and not GUEST_IMAGE.exists():
        raise SystemExit("the guest image is missing, run `bench/run image`")
