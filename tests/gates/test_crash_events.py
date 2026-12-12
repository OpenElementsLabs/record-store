"""REC-CRASH must require an event for every acknowledged change, not one per key."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from crash_consistency import unmatched_changes  # noqa: E402

FIRST = "11111111-1111-4111-8111-111111111111"
SECOND = "22222222-2222-4222-8222-222222222222"
ACKNOWLEDGED = [("committed", "target", FIRST), ("committed", "target", SECOND)]
CREATED = {"type": "object.created", "bucket": "committed", "object": "target", "version_id": FIRST}
UPDATED = {"type": "object.updated", "bucket": "committed", "object": "target", "version_id": SECOND}


class UnmatchedChanges(unittest.TestCase):
    def test_every_change_with_its_event_passes(self) -> None:
        self.assertEqual(unmatched_changes(ACKNOWLEDGED, [CREATED, UPDATED]), [])

    def test_a_lost_overwrite_event_is_not_covered_by_the_earlier_one(self) -> None:
        # The per-key check this replaced accepted this: the key has an event,
        # but only for the write before the overwrite.
        self.assertEqual(unmatched_changes(ACKNOWLEDGED, [CREATED]), [f"committed/target@{SECOND}"])


if __name__ == "__main__":
    unittest.main()
