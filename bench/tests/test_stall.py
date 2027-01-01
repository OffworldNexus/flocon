"""The figures of `bench/run slow-disk`: what a window of timed operations says, and the disk that the guest sets up.

Run with `uv run --no-project python -m unittest discover -s bench/tests`.
"""

from __future__ import annotations

import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from floconbench import stall
from floconbench.guest import slowdisk


class Window(unittest.TestCase):
    def test_changes_are_counted_by_the_second_they_complete_in(self) -> None:
        ops = [("write", 0.0, 0.5, 4096), ("write", 1.0, 1.5, 4096), ("write", 1.4, 1.6, 4096)]
        figures = stall.summarize(ops, 0.0, 3.0)
        self.assertEqual(figures["classes"]["write"]["per_s"], [1, 2, 0, 0])
        self.assertEqual(figures["classes"]["write"]["n"], 3)

    def test_the_longest_gap_has_no_change_in_it_and_reads_do_not_end_it(self) -> None:
        ops = [
            ("write", 0.0, 1.0, 4096),  # done at 1 s
            ("read", 2.0, 3.0, 4096),  # a read: not a change, so the gap goes on
            ("create", 4.0, 5.0, 0),  # done at 5 s
        ]
        figures = stall.summarize(ops, 0.0, 6.0)
        self.assertEqual(figures["longest_gap_s"], 4.0)
        self.assertEqual(figures["longest_gap_from_s"], 1.0)

    def test_the_longest_wait_is_the_slowest_change_and_names_it(self) -> None:
        ops = [("tiny", 0.0, 0.002, 1), ("create", 1.0, 3.0, 0), ("read", 0.0, 9.0, 4096)]
        figures = stall.summarize(ops, 0.0, 10.0)
        self.assertEqual(figures["longest_wait_ms"], 2000.0)
        self.assertEqual(figures["longest_wait_kind"], "create")

    def test_percentiles_of_a_hundred_waits(self) -> None:
        ops = [("write", 0.0, i / 1000, 4096) for i in range(1, 101)]
        cls = stall.summarize(ops, 0.0, 1.0)["classes"]["write"]
        self.assertEqual(cls["p50_ms"], 51.0)
        self.assertEqual(cls["p99_ms"], 100.0)
        self.assertEqual(cls["max_ms"], 100.0)

    def test_a_window_without_operations_has_no_gap_to_report_as_a_wait(self) -> None:
        figures = stall.summarize([], 0.0, 2.0)
        self.assertEqual(figures["longest_wait_ms"], 0.0)
        self.assertEqual(figures["longest_gap_s"], 2.0)


class Disk(unittest.TestCase):
    def test_a_flush_costs_time_and_reads_and_writes_do_not(self) -> None:
        # dm-delay takes three groups: reads, writes, flushes. Only the last one is delayed.
        table = stall.delay_table(1000, "/dev/vdc", 4)
        self.assertEqual(table, "0 1000 delay /dev/vdc 0 0 /dev/vdc 0 0 /dev/vdc 0 4")

    def test_the_cgroup_limits_bytes_written_per_second(self) -> None:
        self.assertEqual(stall.io_max_line("253:0", 50_000_000), "253:0 wbps=50000000")

    def test_no_limit_lifts_the_one_of_before(self) -> None:
        self.assertEqual(stall.io_max_line("253:0", 0), "253:0 wbps=max")


class Tiny(unittest.TestCase):
    def test_a_one_byte_write_is_not_kept_in_the_cache_of_the_kernel(self) -> None:
        # Only a direct write reaches the file system when it is made. The calls to the kernel are what is faked.
        flags: dict[int, int] = {}
        written: list[int] = []
        real_open = os.open
        run = slowdisk.Run()

        def opened(path: str, how: int, *mode: int) -> int:
            fd = real_open(path, how & ~os.O_DIRECT, *mode)
            flags[fd] = how
            return fd

        def pwrite(fd: int, data: bytes, _offset: int) -> int:
            written.append(flags[fd] & os.O_DIRECT)
            run.stop.set()
            return len(data)

        with tempfile.TemporaryDirectory() as directory:
            (Path(directory) / "a").touch()
            with (
                mock.patch.object(slowdisk, "MNT", Path(directory)),
                mock.patch("os.open", opened),
                mock.patch("os.pwrite", pwrite),
                mock.patch("os.setxattr"),
            ):
                slowdisk.tiny(run, 0, 1024)
        self.assertEqual(written, [os.O_DIRECT])


def session(*runs: dict, **more: object) -> dict:
    return {
        "environment": {"flocon_commit": "abc", "suite_commit": "def", "flocon_sha256": None},
        "parameters": {"seconds": 3, "disk": "50 MB/s"},
        "before": stall.machine([1.0, 2.0, 3.0], 1000, 8, 3, 0),
        "after": stall.machine([1.0, 2.0, 3.0], 900, 8, 3, 0),
        "runs": list(runs),
        **more,
    }


def measured(workload: str, ops: list, end: float) -> dict:
    return {
        "workload": workload, "status": "ok", "stall": stall.summarize(ops, 0.0, end), "load_average": 1.0,
        "in_image_s": 2.0, "check": "clean", "log_mib": [0], "disk": {"write_mb_s": 49.5, "flush_p50_ms": 4.2},
    }  # fmt: skip


class Series(unittest.TestCase):
    def test_the_light_writer_has_a_series_of_its_own(self) -> None:
        ops = [("heavy", 0.0, 0.5, 1), ("heavy", 0.0, 0.6, 1), ("light", 0.0, 1.5, 1)]
        text = stall.render(session(measured("light-heavy", ops, 2.5)))
        self.assertIn("The light writer alone:\n\n```\n0 1 0\n```", text)

    def test_a_window_that_ran_over_says_so(self) -> None:
        text = stall.render(session(measured("tiny-creates", [("tiny", 2.0, 9.5, 1)], 9.5)))
        self.assertIn("told to stop at 3 s; the last operation returned at 9.5 s", text)

    def test_code_that_was_not_committed_is_named_with_its_content(self) -> None:
        text = stall.render(session(uncommitted={"bench/floconbench/stall.py": "0123abc"}))
        self.assertIn("bench/floconbench/stall.py `0123abc`", text)


class Report(unittest.TestCase):
    def test_the_report_says_what_the_disk_did_and_how_long_the_log_was(self) -> None:
        figures = stall.summarize([("write", 0.0, 0.5, 4096)], 0.0, 3.0)
        run = {
            "workload": "steady", "status": "ok", "stall": figures, "load_average": 1.0, "in_image_s": 2.0,
            "check": "clean", "log_mib": [1, 256, 0], "disk": {"write_mb_s": 49.5, "flush_p50_ms": 4.2},
            "notes": ["a read transaction was held from 20 s to 40 s"],
        }  # fmt: skip
        doc = {
            "environment": {"flocon_commit": "abc", "suite_commit": "def", "flocon_sha256": None},
            "parameters": {"seconds": 30, "disk": "50 MB/s"},
            "before": stall.machine([1.0, 2.0, 3.0], 1000, 8, 3, 0),
            "after": stall.machine([1.0, 2.0, 3.0], 900, 8, 3, 0),
            "runs": [run],
        }
        text = stall.render(doc)
        self.assertIn("49.5 MB/s", text)
        self.assertIn("4.2 ms", text)
        self.assertIn("1 256 0", text)  # the log file, second by second
        self.assertIn("held from 20 s to 40 s", text)  # without it, the series of the outside reader says nothing

    def test_a_failed_scenario_has_no_figures_and_says_why(self) -> None:
        doc = {
            "environment": {"flocon_commit": "abc", "suite_commit": "def", "flocon_sha256": None},
            "parameters": {"seconds": 30, "disk": "50 MB/s"},
            "before": stall.machine([1.0, 2.0, 3.0], 1000, 8, 3, 0),
            "after": stall.machine([1.0, 2.0, 3.0], 900, 8, 3, 0),
            "runs": [{"workload": "steady", "status": "failed", "error": "no mount", "load_average": 1.0}],
        }
        text = stall.render(doc)
        self.assertIn("**failed**: no mount", text)
        self.assertNotIn("## Over time\n\n**steady**", text)


if __name__ == "__main__":
    unittest.main()
