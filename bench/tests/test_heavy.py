"""A benchmark runs under bin/heavy: the binary under test can be replaced by another worktree's build while it waits.

Run with `uv run --no-project python -m unittest discover -s bench/tests`.
"""

from __future__ import annotations

import os
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from floconbench import cli

ROOT = Path(__file__).resolve().parents[2]


class UnderHeavy(unittest.TestCase):
    def test_reruns_itself_under_bin_heavy_with_the_same_arguments(self) -> None:
        argv = ["bench/run", "bench", "--backends", "flocon", "--out", "rel/dir"]
        with (
            mock.patch.dict(os.environ, {}, clear=False),
            mock.patch.object(cli.os, "execv") as execv,
            mock.patch.object(sys, "argv", argv),
        ):
            os.environ.pop("FLOCON_HEAVY_HELD", None)
            cli.under_heavy()
        execv.assert_called_once()
        heavy, call = execv.call_args.args
        self.assertEqual(heavy, ROOT / "bin" / "heavy")
        self.assertEqual(call[0], str(ROOT / "bin" / "heavy"))
        self.assertEqual(call[1], sys.executable)
        self.assertEqual(call[2], str(ROOT / "bench" / "run"))
        self.assertEqual(call[3:], argv[1:])

    def test_a_held_lock_is_not_taken_again(self) -> None:
        with (
            mock.patch.dict(os.environ, {"FLOCON_HEAVY_HELD": "1"}),
            mock.patch.object(cli.os, "execv") as execv,
        ):
            cli.under_heavy()
        execv.assert_not_called()


if __name__ == "__main__":
    unittest.main()
