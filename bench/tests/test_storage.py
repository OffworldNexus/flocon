"""The storage rows of a results file: the size on disk and the blocks of the image.

Run with `uv run --no-project python -m unittest discover -s bench/tests`.
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from floconbench.results import resources


def run(**extra: Any) -> dict[str, Any]:
    return {
        "backend": "flocon",
        "workload": "appends",
        "status": "ok",
        "storage": {},
        **extra,
    }


class BlockRows(unittest.TestCase):
    def test_the_block_count_is_a_storage_row_judged_lower_is_better(self) -> None:
        found = resources({"runs": [run(disk_bytes=2**20, blocks=300)]})
        rows = {key.metric: series for key, series in found.items()}
        self.assertEqual(rows["final blocks"].unit, "blocks")
        self.assertEqual(rows["final blocks"].better, "lower")
        self.assertEqual(rows["final blocks"].sample.values, (300.0,))

    def test_a_backend_without_an_image_has_no_block_row(self) -> None:
        found = resources({"runs": [run(disk_bytes=2**20, blocks=None)]})
        self.assertNotIn("final blocks", {key.metric for key in found})


if __name__ == "__main__":
    unittest.main()
