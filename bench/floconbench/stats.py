"""Small-sample statistics: medians, spread, and when a change is real."""

from __future__ import annotations

import math
import statistics
from collections.abc import Sequence
from dataclasses import dataclass

# Expected range of n normal samples, in standard deviations. With so few
# repeats, range / d2 estimates sigma about as well as the usual formula.
D2 = {2: 1.128, 3: 1.693, 4: 2.059, 5: 2.326, 6: 2.534, 7: 2.704, 8: 2.847, 9: 2.970, 10: 3.078}


@dataclass(frozen=True)
class Sample:
    values: tuple[float, ...]

    @classmethod
    def of(cls, values: Sequence[float]) -> Sample:
        return cls(tuple(values))

    @property
    def count(self) -> int:
        return len(self.values)

    @property
    def median(self) -> float:
        return statistics.median(self.values)

    @property
    def spread(self) -> float | None:
        """(max - min) / median: what the reader sees. None for a single run."""
        if self.count < 2 or self.median == 0:
            return None
        return (max(self.values) - min(self.values)) / abs(self.median)

    @property
    def relative_error(self) -> float:
        """Standard error of the median, relative to it."""
        if self.count < 2 or self.median == 0:
            return math.inf
        if self.count in D2:
            sigma = (max(self.values) - min(self.values)) / D2[self.count]
        else:
            sigma = statistics.stdev(self.values)
        return 1.2533 * sigma / math.sqrt(self.count) / abs(self.median)


@dataclass(frozen=True)
class Change:
    ratio: float  # new median / base median
    threshold: float  # relative change needed to be believed
    verdict: str


MIN_CHANGE = 0.05
MIN_RUNS = 3


def judge(base: Sample, new: Sample, better: str, min_change: float = MIN_CHANGE) -> Change:
    """A change counts when it is large enough, larger than three standard
    errors, and when the two sets of runs do not overlap at all."""
    if base.median == 0:
        return Change(math.nan, math.inf, "no base value")
    ratio = new.median / base.median
    threshold = max(min_change, 3 * math.hypot(base.relative_error, new.relative_error))
    if min(base.count, new.count) < MIN_RUNS:
        return Change(ratio, threshold, f"needs {MIN_RUNS} runs")
    disjoint = max(base.values) < min(new.values) or max(new.values) < min(base.values)
    if abs(ratio - 1) <= threshold or not disjoint:
        # Quiet data that did not move is a result; noisy data is not.
        return Change(ratio, threshold, "same" if threshold <= 0.15 else "too noisy to tell")
    improved = (ratio > 1) == (better == "higher")
    return Change(ratio, threshold, "improved" if improved else "REGRESSION")
