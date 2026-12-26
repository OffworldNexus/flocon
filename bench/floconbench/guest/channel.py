"""Link between the guest and the runner: one JSON object per line.

In a VM this is a virtio-serial port, on the host backends a Unix socket. The
runner only speaks when spoken to, so a request is a line out and a line in.
"""

from __future__ import annotations

import glob
import json
import os
import socket
import threading
from typing import Any

PORT_NAME = "flocon.agent"


class Channel:
    def __init__(self, fd: int) -> None:
        self._fd = fd
        self._lock = threading.Lock()
        self._buffer = b""

    @classmethod
    def open_guest(cls) -> Channel:
        for name_file in glob.glob("/sys/class/virtio-ports/*/name"):
            with open(name_file) as handle:
                if handle.read().strip() == PORT_NAME:
                    device = os.path.basename(os.path.dirname(name_file))
                    return cls(os.open(f"/dev/{device}", os.O_RDWR))
        raise RuntimeError("virtio-serial port not found")

    @classmethod
    def open_socket(cls, path: str) -> Channel:
        link = socket.socket(socket.AF_UNIX)
        link.connect(path)
        return cls(link.detach())

    def send(self, kind: str, **fields: Any) -> None:
        data = (json.dumps({"type": kind, **fields}) + "\n").encode()
        with self._lock:
            while data:
                data = data[os.write(self._fd, data) :]

    def request(self, what: str, **fields: Any) -> dict[str, Any]:
        self.send("request", what=what, **fields)
        while b"\n" not in self._buffer:
            chunk = os.read(self._fd, 65536)
            if not chunk:
                raise RuntimeError("the runner closed the channel")
            self._buffer += chunk
        line, self._buffer = self._buffer.split(b"\n", 1)
        reply: dict[str, Any] = json.loads(line)
        return reply
