"""The logic that decides what is a regression, a loss, or a refusal.

Run with `uv run --no-project python -m unittest discover -s bench/tests`.
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from floconbench.compare import compare, refusal
from floconbench.guest.osagent import summary
from floconbench.inner.ostest import lost_transactions
from floconbench.report import render
from floconbench.session import order
from floconbench.stats import Sample, judge


def results(values: list[float], accel: str = "kvm", profile: str = "smoke") -> dict[str, Any]:
    environment = {
        "date": "2026-01-01", "cpu": "x", "cpus": 8, "host_kernel": "6", "storage_fs": "xfs rw",
        "container_limits": {"cpus": 2, "memory": "3g"}, "guest": {"memory_mib": 1280, "cpus": 2},
        "docker_images": {}, "flocon_commit": None, "flocon_sha256": None, "suite_commit": "a",
        "suite_dirty": False,
    }  # fmt: skip
    runs = [
        {
            "backend": "flocon", "workload": "fio", "accel": accel, "status": "ok", "notes": [],
            "metrics": [{"name": "iops", "unit": "IOPS", "better": "higher", "value": value}],
            "storage": {"peak_anon_kib": 1024}, "disk_bytes": 2**20, "load_average": 1.0,
        }
        for value in values
    ]  # fmt: skip
    parameters = {"backends": ["flocon"], "profile": profile, "repeat": len(values)}
    return {"schema": 1, "environment": environment, "parameters": parameters, "runs": runs}


class Judge(unittest.TestCase):
    def verdict(self, base: list[float], new: list[float], better: str = "higher") -> str:
        return judge(Sample.of(base), Sample.of(new), better).verdict

    def test_clear_change_in_both_directions(self) -> None:
        self.assertEqual(self.verdict([100, 101, 102], [70, 71, 72]), "REGRESSION")
        self.assertEqual(self.verdict([100, 101, 102], [140, 141, 142]), "improved")
        self.assertEqual(self.verdict([100, 101, 102], [140, 141, 142], "lower"), "REGRESSION")

    def test_small_change_is_the_same(self) -> None:
        self.assertEqual(self.verdict([100, 101, 102], [98, 99, 100]), "same")

    def test_noise_is_not_a_regression(self) -> None:
        self.assertEqual(self.verdict([60, 100, 140], [50, 80, 120]), "too noisy to tell")

    def test_too_few_runs_prove_nothing(self) -> None:
        self.assertEqual(self.verdict([100], [10]), "needs 3 runs")


class Compare(unittest.TestCase):
    def test_refuses_tcg_against_kvm_and_other_profiles(self) -> None:
        self.assertIsNotNone(refusal(results([1], "tcg"), results([1], "kvm")))
        self.assertIsNotNone(refusal(results([1]), results([1], profile="full")))
        self.assertIsNone(refusal(results([1]), results([1])))

    def test_regression_is_reported(self) -> None:
        text, worse = compare(results([100, 101, 102]), results([50, 51, 52]), 0.05)
        self.assertTrue(worse)
        self.assertIn("REGRESSION", text)

    def test_new_failure_is_worse(self) -> None:
        broken = results([100, 101, 102])
        for run in broken["runs"]:
            run.update(status="failed", error="wrong checksum", metrics=[])
        text, worse = compare(results([100, 101, 102]), broken, 0.05)
        self.assertTrue(worse)
        self.assertIn("BROKEN", text)


class Report(unittest.TestCase):
    def test_failed_run_shows_no_number(self) -> None:
        data = results([1234567.0])
        data["runs"][0].update(status="failed", error="wrong checksum")
        text = render(data)
        self.assertNotIn("1,234,567", text)
        self.assertIn("wrong checksum", text)

    def test_tcg_is_loud(self) -> None:
        self.assertIn("nothing about the speed", render(results([1.0], "tcg")))


class Ledger(unittest.TestCase):
    def found(self, *numbers: int, corrupt: int = 0) -> dict[str, dict[str, int]]:
        return {"pg0": summary([(number, number != corrupt) for number in numbers])}

    def test_everything_there(self) -> None:
        self.assertEqual(lost_transactions({"pg0": 3}, self.found(1, 2, 3)), [])

    def test_commit_the_kill_kept_silent(self) -> None:
        self.assertEqual(lost_transactions({"pg0": 3}, self.found(1, 2, 3, 4)), [])

    def test_lost_tail_hole_corruption_and_missing_client(self) -> None:
        self.assertTrue(lost_transactions({"pg0": 3}, self.found(1, 2)))
        self.assertTrue(lost_transactions({"pg0": 3}, self.found(1, 3)))
        self.assertTrue(lost_transactions({"pg0": 2}, self.found(1, 2, 4)))
        self.assertTrue(lost_transactions({"pg0": 3}, self.found(1, 2, 3, corrupt=2)))
        self.assertTrue(lost_transactions({"pg0": 1}, {}))


class Order(unittest.TestCase):
    def test_each_backend_goes_first_in_turn(self) -> None:
        plan = list(order(["a", "b", "c"], ["w"], 3))
        self.assertEqual([backend for _, _, backend in plan], list("abcbcacab"))


if __name__ == "__main__":
    unittest.main()
