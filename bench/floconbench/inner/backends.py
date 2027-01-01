"""Storage backends: how to create, serve, crash and check each one.

`durability` states what a guest fsync does on the host. It is a claim about the
settings below; `bench/run durability` measures it.
"""

from __future__ import annotations

import os
import shutil
import signal
import subprocess
import time
from abc import ABC, abstractmethod
from pathlib import Path

TAG = "flocon-test"
KERNEL_CLOUD, KERNEL_GENERIC = "cloud", "generic"


class Backend(ABC):
    name: str
    durability: str
    cache: str
    kernel = KERNEL_CLOUD
    fstype = "virtiofs"
    source = TAG
    options = ""

    def __init__(self, scratch: Path, logs: Path) -> None:
        self.store = scratch / "store"
        self.store.mkdir()
        self.run = Path("/run")
        self.logs = logs
        self.daemon: subprocess.Popen[bytes] | None = None

    def create(self, size: str) -> None:  # noqa: B027
        """Create the empty file system, for backends that need one."""

    def start(self) -> None:  # noqa: B027
        """Start the storage daemon, for backends that have one."""

    @abstractmethod
    def qemu_args(self) -> list[str]:
        """QEMU devices that give the storage to the guest."""

    def check(self) -> str:
        """Check the storage offline. Raises when it is damaged."""
        return "no offline check for this backend"

    def blocks(self) -> int | None:
        """Rows of the block table, once the daemon has stopped. None without an image."""
        return None

    def disk_bytes(self) -> int:
        """Space really used on the host, from allocated blocks."""
        seen: set[int] = set()
        total = 0
        for directory, names, files in os.walk(self.store):
            for name in [*names, *files]:
                info = os.lstat(os.path.join(directory, name))
                if info.st_ino not in seen:
                    seen.add(info.st_ino)
                    total += info.st_blocks * 512
        return total

    def evict(self) -> None:
        """Drop the host page cache of the storage. Needs no privilege, skips
        dirty and mapped pages."""
        for directory, _, files in os.walk(self.store):
            for name in files:
                try:
                    fd = os.open(
                        os.path.join(directory, name), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
                    )
                except OSError:
                    continue
                try:
                    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
                except OSError:
                    pass
                finally:
                    os.close(fd)

    def warm(self) -> int:
        """Read the storage into the host page cache, and say how many bytes. The cache is
        charged to the container: a limit too low for it would drop pages again, which the
        step's `read_bytes` shows."""
        total = 0
        for directory, _, files in os.walk(self.store):
            for name in files:
                with open(os.path.join(directory, name), "rb", buffering=0) as file:
                    while chunk := file.read(1 << 20):
                        total += len(chunk)
        return total

    def spawn(self, command: list[str | Path], ready: Path | None) -> None:
        with open(self.logs.with_suffix(".daemon.log"), "ab") as log:
            self.daemon = subprocess.Popen([str(part) for part in command], stdout=log, stderr=log)
        deadline = time.monotonic() + 60
        while ready is not None and not ready.exists():
            if self.daemon.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(f"daemon did not start, see {self.logs.name}.daemon.log")
            time.sleep(0.05)

    def stop(self, timeout: float = 120) -> str:
        """Stop the daemon cleanly. Most leave by themselves with the guest."""
        if self.daemon is None:
            return "no daemon"
        daemon, self.daemon = self.daemon, None
        try:
            code = daemon.wait(5)
            how = "left with the guest"
        except subprocess.TimeoutExpired:
            daemon.send_signal(signal.SIGTERM)
            how = "stopped by SIGTERM"
            try:
                code = daemon.wait(timeout)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
                raise RuntimeError(f"the daemon ignored SIGTERM for {timeout:.0f} s") from None
        if code not in (0, -signal.SIGTERM, 128 + signal.SIGTERM):
            raise RuntimeError(f"the daemon {how} with status {code}")
        return f"{how}, status {code}"

    def kill(self) -> None:
        if self.daemon is not None:
            self.daemon.kill()
            self.daemon.wait()
            self.daemon = None


class VhostUserBackend(Backend):
    """A vhost-user-fs daemon behind a Unix socket."""

    @property
    def socket(self) -> Path:
        return self.run / "fs.sock"

    def qemu_args(self) -> list[str]:
        return [
            "-chardev", f"socket,id=fs,path={self.socket}",
            "-device", f"vhost-user-fs-pci,chardev=fs,tag={TAG},queue-size=1024",
        ]  # fmt: skip


class Flocon(VhostUserBackend):
    name = "flocon"
    cache = "decided by Flocon"
    durability = "decided by Flocon: a guest fsync must commit and sync the SQLite file"
    binary = Path("/opt/flocon")

    @property
    def image(self) -> Path:
        return self.store / "image.flocon"

    def create(self, size: str) -> None:
        subprocess.run([self.binary, "mkfs", self.image], check=True)

    def start(self) -> None:
        self.socket.unlink(missing_ok=True)
        self.spawn(
            [self.binary, "virtiofs", self.image, self.socket, "--log-level", "warn"], self.socket
        )

    def check(self) -> str:
        return flocon_check(self.image)

    def blocks(self) -> int | None:
        return flocon_blocks(self.image)


class Virtiofsd(VhostUserBackend):
    flags: tuple[str, ...]

    def start(self) -> None:
        self.socket.unlink(missing_ok=True)
        # The container is the sandbox: namespaces need privileges it lacks.
        self.spawn(
            ["/usr/libexec/virtiofsd", "--shared-dir", self.store, "--socket-path", self.socket,
             "--sandbox", "none", "--xattr", "--inode-file-handles=never", *self.flags],
            self.socket,
        )  # fmt: skip


class VirtiofsdAuto(Virtiofsd):
    name = "virtiofsd-auto"
    flags = ("--cache", "auto")
    cache = "guest cache=auto, no writeback; host page cache"
    durability = "yes: FUSE_FSYNC becomes fsync(2) on the host file"


class VirtiofsdAlways(Virtiofsd):
    name = "virtiofsd-always"
    flags = ("--cache", "always", "--writeback")
    cache = "guest cache=always with writeback; host page cache"
    durability = "yes: the guest writes back dirty pages, then FUSE_FSYNC becomes fsync(2)"


class Plan9(Backend):
    name = "9p"
    kernel = KERNEL_GENERIC
    fstype = "9p"
    options = "trans=virtio,version=9p2000.L,msize=512000,cache=mmap"
    cache = "guest cache=mmap; host page cache"
    durability = "yes: Tfsync becomes fsync(2) in QEMU on the host file"

    def qemu_args(self) -> list[str]:
        return [
            "-fsdev", f"local,id=fs,path={self.store},security_model=passthrough,multidevs=remap",
            "-device", f"virtio-9p-pci,fsdev=fs,mount_tag={TAG}",
        ]  # fmt: skip


class Block(Backend):
    """ext4 on a virtio-blk disk. cache=none is O_DIRECT, flushes are passed on."""

    fstype = "ext4"
    source = "/dev/disk/flocon-test"
    cache = "guest ext4 page cache; host O_DIRECT (cache=none)"
    durability = "yes: ext4 barriers become virtio flushes, then fdatasync(2) on the image"
    format: str

    @property
    def image(self) -> Path:
        return self.store / f"disk.{self.format}"

    def qemu_args(self) -> list[str]:
        drive = f"id=fs,if=none,file={self.image},format={self.format},cache=none,aio=threads"
        return [
            "-drive", drive,
            "-device", "virtio-blk-pci,drive=fs,serial=flocon-test",
        ]  # fmt: skip


MKE2FS = ["mke2fs", "-q", "-F", "-t", "ext4", "-E", "lazy_itable_init=0,lazy_journal_init=0"]


class BlkRaw(Block):
    name = "blk-raw"
    format = "raw"

    def create(self, size: str) -> None:
        subprocess.run(["truncate", "-s", size, self.image], check=True)
        subprocess.run([*MKE2FS, self.image], check=True)

    def check(self) -> str:
        return fsck(self.image)


class BlkQcow2(Block):
    name = "blk-qcow2"
    format = "qcow2"

    def create(self, size: str) -> None:
        raw = self.store.parent / "template.raw"
        subprocess.run(["truncate", "-s", size, raw], check=True)
        subprocess.run([*MKE2FS, raw], check=True)
        subprocess.run(["qemu-img", "convert", "-O", "qcow2", raw, self.image], check=True)
        raw.unlink()

    def check(self) -> str:
        subprocess.run(["qemu-img", "check", "-q", self.image], check=True)
        raw = self.store.parent / "check.raw"
        subprocess.run(["qemu-img", "convert", "-O", "raw", self.image, raw], check=True)
        try:
            return "qemu-img check is clean, " + fsck(raw)
        finally:
            raw.unlink()


class HostBackend(Backend):
    """No VM: the workload runs in the container, on MOUNT."""

    mount = Path("/mnt/test")

    def qemu_args(self) -> list[str]:
        raise NotImplementedError("host backends have no VM")


class HostNative(HostBackend):
    name = "host-native"
    cache = "host page cache"
    durability = "yes: fsync(2) on the host file system itself"

    def start(self) -> None:
        subprocess.run(["mount", "--bind", self.store, self.mount], check=True)

    def stop(self, timeout: float = 120) -> str:
        subprocess.run(["umount", self.mount], check=True)
        return "unmounted"


class HostFlocon(HostBackend):
    name = "host-flocon"
    cache = "decided by Flocon"
    durability = Flocon.durability
    binary = Flocon.binary

    @property
    def image(self) -> Path:
        return self.store / "image.flocon"

    def create(self, size: str) -> None:
        subprocess.run([self.binary, "mkfs", self.image], check=True)

    def start(self) -> None:
        self.spawn([self.binary, "mount", self.image, self.mount, "--log-level", "warn"], None)
        assert self.daemon is not None
        deadline = time.monotonic() + 60
        while not os.path.ismount(self.mount):
            if self.daemon.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("flocon did not mount, see the daemon log")
            time.sleep(0.05)

    def check(self) -> str:
        return flocon_check(self.image)

    def blocks(self) -> int | None:
        return flocon_blocks(self.image)


BACKENDS: dict[str, type[Backend]] = {
    cls.name: cls
    for cls in (
        Flocon, VirtiofsdAuto, VirtiofsdAlways, Plan9, BlkRaw, BlkQcow2, HostFlocon, HostNative
    )
}  # fmt: skip


def flocon_check(image: Path) -> str:
    """The file is sound SQLite, and sound Flocon for binaries that can tell."""
    done = subprocess.run(
        ["sqlite3", image, "PRAGMA integrity_check; PRAGMA foreign_key_check;"],
        capture_output=True,
        text=True,
    )
    if done.returncode != 0 or done.stdout.strip() != "ok":
        raise RuntimeError(f"SQLite integrity_check: {done.stdout[:500]}{done.stderr[:500]}")
    helped = subprocess.run([Flocon.binary, "check", "--help"], capture_output=True)
    if helped.returncode != 0:
        return "SQLite integrity_check is ok, this binary has no `flocon check`"
    done = subprocess.run([Flocon.binary, "check", image], capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"flocon check: {done.stdout[:800]}{done.stderr[:800]}")
    return "SQLite integrity_check and flocon check are clean"


def flocon_blocks(image: Path) -> int:
    """How many blocks the image holds. A write adds the blocks it stores, cut at 1 MiB; an
    overwrite in place adds none."""
    done = subprocess.run(
        ["sqlite3", image, "select count(*) from block"], capture_output=True, text=True
    )
    if done.returncode != 0:
        raise RuntimeError(f"sqlite3 block count: {done.stderr[:500]}")
    return int(done.stdout)


def fsck(image: Path) -> str:
    done = subprocess.run(["e2fsck", "-f", "-n", image], capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"e2fsck: {done.stdout[-800:]}")
    return "e2fsck is clean"


def remove_store(backend: Backend) -> None:
    shutil.rmtree(backend.store, ignore_errors=True)
