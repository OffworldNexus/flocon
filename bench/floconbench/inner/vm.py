"""One QEMU virtual machine: direct kernel boot, serial console, agent port."""

from __future__ import annotations

import fcntl
import json
import os
import socket
import subprocess
import time
from collections.abc import Iterator
from pathlib import Path
from typing import Any

from .backends import KERNEL_GENERIC, Backend

KERNELS = Path("/kernel")
GUEST_IMAGE = Path("/guest/rootfs.ext4")
KVM_GET_API_VERSION = 0xAE00


class GuestTimeout(Exception):
    pass


def accelerator() -> str:
    """`kvm` only when the device really answers."""
    try:
        fd = os.open("/dev/kvm", os.O_RDWR)
    except OSError:
        return "tcg"
    try:
        return "kvm" if fcntl.ioctl(fd, KVM_GET_API_VERSION) == 12 else "tcg"
    except OSError:
        return "tcg"
    finally:
        os.close(fd)


class Link:
    """Runner side of the agent channel: JSON lines over a Unix socket."""

    def __init__(self, link: socket.socket) -> None:
        self._socket = link
        self._buffer = b""

    def messages(self, timeout: float) -> Iterator[dict[str, Any]]:
        """Yield messages until the peer leaves. The timeout covers them all."""
        deadline = time.monotonic() + timeout
        while True:
            while b"\n" in self._buffer:
                line, self._buffer = self._buffer.split(b"\n", 1)
                yield json.loads(line)
            left = deadline - time.monotonic()
            if left <= 0:
                raise GuestTimeout(f"no end after {timeout:.0f} s")
            self._socket.settimeout(left)
            try:
                chunk = self._socket.recv(65536)
            except TimeoutError:
                continue
            except ConnectionResetError:
                return
            if not chunk:
                return
            self._buffer += chunk

    def reply(self, **fields: Any) -> None:
        self._socket.sendall((json.dumps(fields) + "\n").encode())

    def close(self) -> None:
        self._socket.close()


class Vm:
    def __init__(
        self,
        backend: Backend,
        parameters: dict[str, str],
        *,
        memory_mib: int,
        cpus: int,
        console: Path,
        agent_disk: Path,
        kernel: str | None = None,
        boot_from_test: bool = False,
    ) -> None:
        self.accel = accelerator()
        self.console = console
        self.kernel = KERNEL_GENERIC if KERNEL_GENERIC in (kernel, backend.kernel) else "cloud"
        self._port = Path("/run/agent.sock")
        self._port.unlink(missing_ok=True)
        base = [
            "-drive", f"id=root,if=none,file={GUEST_IMAGE},format=raw,snapshot=on",
            "-device", "virtio-blk-pci,drive=root,serial=flocon-root",
        ]  # fmt: skip
        if boot_from_test:
            # The storage under test is the root: first disk, or virtio-fs tag.
            disks = backend.qemu_args()
            source = "/dev/vda" if backend.fstype == "ext4" else backend.source
            root = [f"root={source}", f"rootfstype={backend.fstype}", "rw"]
            if backend.options:
                root.append(f"rootflags={backend.options}")
        else:
            disks = base + backend.qemu_args()
            root = ["root=/dev/vda", "rootfstype=ext4", "rw", "init=/sbin/flocon-init"]
        words = [
            "console=ttyS0", "noresume", "panic=-1", "loglevel=4", "net.ifnames=0", *root,
            *(f"flocon.{key}={value}" for key, value in parameters.items()),
        ]  # fmt: skip
        if boot_from_test:
            words += [
                "systemd.default_timeout_start_sec=1200", "systemd.default_device_timeout_sec=1200",
                "systemd.service_watchdogs=0",
            ]  # fmt: skip
        # AVX makes TCG slower, not faster: give it an older CPU.
        speed = (
            ["-accel", "kvm", "-cpu", "host"]
            if self.accel == "kvm"
            else ["-accel", "tcg,thread=multi,tb-size=256", "-cpu", "Nehalem"]
        )
        self.command = [
            "qemu-system-x86_64", "-name", "flocon-bench,debug-threads=on",
            "-nodefaults", "-no-user-config", "-display", "none", "-no-reboot",
            "-machine", "q35,memory-backend=ram", *speed,
            "-object", f"memory-backend-memfd,id=ram,size={memory_mib}M,share=on",
            "-m", f"{memory_mib}M", "-smp", str(cpus),
            "-kernel", f"{KERNELS}/vmlinuz-{self.kernel}",
            "-initrd", f"{KERNELS}/initrd-{self.kernel}",
            "-append", " ".join(words),
            "-serial", f"file:{console}",
            *disks,
            "-drive", f"id=agent,if=none,file={agent_disk},format=raw,readonly=on",
            "-device", "virtio-blk-pci,drive=agent,serial=flocon-agent",
            "-device", "virtio-serial-pci",
            "-chardev", f"socket,id=agentport,path={self._port},server=on,wait=on",
            "-device", "virtserialport,chardev=agentport,name=flocon.agent",
            "-device", "virtio-rng-pci",
        ]  # fmt: skip
        self.process: subprocess.Popen[bytes] | None = None

    def start(self) -> Link:
        with open(self.console.with_suffix(".qemu.log"), "ab") as log:
            self.process = subprocess.Popen(self.command, stdout=log, stderr=log)
        # QEMU waits for this connection before it runs the guest.
        deadline = time.monotonic() + 60
        while True:
            link = socket.socket(socket.AF_UNIX)
            try:
                link.connect(str(self._port))
                return Link(link)
            except OSError:
                link.close()
                if self.process.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError(f"QEMU did not start: {self.errors()}") from None
                time.sleep(0.1)

    def wait(self, timeout: float) -> int:
        assert self.process is not None
        try:
            return self.process.wait(timeout)
        except subprocess.TimeoutExpired:
            raise GuestTimeout(f"the guest did not power off in {timeout:.0f} s") from None

    def kill(self) -> None:
        if self.process is not None and self.process.poll() is None:
            self.process.kill()
            self.process.wait()

    def errors(self) -> str:
        return tail(self.console.with_suffix(".qemu.log"), 800)


def tail(path: Path, size: int) -> str:
    try:
        return path.read_bytes()[-size:].decode(errors="replace")
    except OSError:
        return ""
