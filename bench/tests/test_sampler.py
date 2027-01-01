"""The per-step counters of the storage process: what a step of a workload costs, between two marks.

Run with `uv run --no-project python -m unittest discover -s bench/tests`.
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from floconbench.inner.sampler import Sampler


def mark(time: float, cpu: float, wchar: int, write_bytes: int) -> dict[str, float]:
    return {
        "time": time,
        "cpu": cpu,
        "wchar": wchar,
        "write_bytes": write_bytes,
        "syscw": 0,
        "ctx_voluntary": 0,
        "ctx_involuntary": 0,
    }


class Phases(unittest.TestCase):
    def test_a_step_reports_its_seconds_cpu_and_counter_deltas(self) -> None:
        sampler = Sampler(None)
        sampler.marks = {
            "randwrite:begin": mark(10.0, 2.0, 1_000, 4_000),
            "randwrite:end": mark(40.0, 5.0, 9_000, 20_000),
        }
        found = sampler.phases()
        self.assertEqual(found["randwrite"]["seconds"], 30.0)
        self.assertEqual(found["randwrite"]["cpu_seconds"], 3.0)
        self.assertEqual(found["randwrite"]["wchar"], 8_000)
        self.assertEqual(found["randwrite"]["write_bytes"], 16_000)

    def test_a_step_without_its_end_mark_is_left_out(self) -> None:
        sampler = Sampler(None)
        sampler.marks = {"fdatasync:begin": mark(1.0, 0.0, 0, 0)}
        self.assertEqual(sampler.phases(), {})

    def test_steps_are_kept_apart(self) -> None:
        sampler = Sampler(None)
        sampler.marks = {
            "large:begin": mark(0.0, 0.0, 0, 0),
            "large:end": mark(8.0, 1.0, 100, 200),
            "qd1:begin": mark(9.0, 1.0, 100, 200),
            "qd1:end": mark(19.0, 4.0, 300, 600),
        }
        found = sampler.phases()
        self.assertEqual(sorted(found), ["large", "qd1"])
        self.assertEqual(found["large"]["write_bytes"], 200)
        self.assertEqual(found["qd1"]["write_bytes"], 400)


if __name__ == "__main__":
    unittest.main()
