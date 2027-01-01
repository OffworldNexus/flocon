"""The write-cost measurement with the image already in the host's page cache (issue #124).

A step that starts with the image out of the cache reads it from the disk once, and that warm-up
is then in the step's time and counters. The cached variant asks the host to read the image back
before each step.

Run with `uv run --no-project python -m unittest discover -s bench/tests`.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

BENCH = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(BENCH))

from floconbench.config import WORKLOADS as CONFIGURED
from floconbench.guest.context import Context
from floconbench.guest.workloads import WORKLOADS, writecost
from floconbench.inner.backends import Virtiofsd

STEPS = ("randwrite_4k_qd1", "randwrite_4k_qd32", "randwrite_4k_fdatasync")


class Recorder:
    """The host's side of the channel: it keeps what the guest asked for, in order."""

    def __init__(self) -> None:
        self.asked: list[str] = []

    def send(self, *_: Any, **__: Any) -> None:
        pass

    def request(self, what: str, **fields: Any) -> dict[str, Any]:
        self.asked.append(f"{what} {fields['name']}" if "name" in fields else what)
        return {}


class Guest(Context):
    def drop_caches(self) -> None:
        self.channel.request("drop")


def fake_fio(*_: Any) -> dict[str, Any]:
    write = {"iops": 1.0, "total_ios": 1, "clat_ns": {"percentile": {"99.000000": 1000}}}
    return {"error": 0, "write": write}


def asked_by(workload: str) -> list[str]:
    host = Recorder()
    with (
        mock.patch.object(writecost, "_fio", fake_fio),
        mock.patch.object(writecost, "supports_direct", lambda _: True),
    ):
        WORKLOADS[workload](Guest(Path("/nowhere"), "smoke", host, False))  # type: ignore[arg-type]
    return host.asked


class CachedImage(unittest.TestCase):
    def test_each_step_starts_with_the_image_read_back_into_the_cache(self) -> None:
        self.assertIn("small-writes-cached", CONFIGURED)
        asked = asked_by("small-writes-cached")
        for step in STEPS:
            begin = asked.index(f"mark {step}:begin")
            self.assertEqual(asked[begin - 1], "warm", asked)

    def test_the_published_workload_starts_its_steps_cold(self) -> None:
        asked = asked_by("small-writes")
        self.assertNotIn("warm", asked)
        self.assertEqual(asked[asked.index(f"mark {STEPS[0]}:begin") - 1], "drop")

    def test_warming_reads_every_byte_of_the_storage(self) -> None:
        with tempfile.TemporaryDirectory() as scratch:
            backend = type("Stored", (Virtiofsd,), {"name": "stored"})(Path(scratch), Path(scratch))
            (backend.store / "image").write_bytes(b"x" * (3 << 20))
            (backend.store / "deeper").mkdir()
            (backend.store / "deeper" / "image-wal").write_bytes(b"y" * 100)
            self.assertEqual(backend.warm(), (3 << 20) + 100)


class Report(unittest.TestCase):
    def test_cached_runs_are_reported_apart_with_what_they_read_by_system_calls(self) -> None:
        spec = importlib.util.spec_from_file_location("write_cost", BENCH / "write-cost.py")
        assert spec is not None and spec.loader is not None
        report = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(report)

        def run(workload: str, rchar: int) -> dict[str, Any]:
            phase = {"seconds": 1.0, "cpu_seconds": 0.5, "rchar": rchar, "read_bytes": 0}
            return {
                "backend": "flocon",
                "workload": workload,
                "status": "ok",
                "metrics": [{"name": "randwrite_4k_qd1_ops", "value": 10}],
                "storage": {"phases": {"randwrite_4k_qd1": phase}},
            }

        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch, "results.json")
            runs = [run("small-writes", 81_920), run("small-writes-cached", 40_960)]
            path.write_text(json.dumps({"profile": "standard", "runs": runs}))
            with contextlib.redirect_stdout(io.StringIO()) as out:
                report.main([path])
        rows = [row for row in out.getvalue().splitlines() if "| randwrite_4k_qd1 |" in row]
        rows = [row for row in rows if row.startswith("| flocon")]
        self.assertEqual(len(rows), 2, out.getvalue())
        self.assertIn("| flocon |", rows[0])
        self.assertIn("8,192.0", rows[0])
        self.assertIn("| flocon, image cached |", rows[1])
        self.assertIn("4,096.0", rows[1])
        # Each run has the counters of its own steps: none is missing them.
        self.assertNotIn("no step counters", out.getvalue())


if __name__ == "__main__":
    unittest.main()
