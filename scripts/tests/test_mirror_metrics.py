"""Exercise the mirror helper on both imported and locally recorded transcripts."""
import json
from pathlib import Path
import runpy
import subprocess
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / ".claude/plugins/minutes/skills/minutes-mirror/scripts/mirror_metrics.py"
mirror = runpy.run_path(str(HELPER))


class MirrorMetricsTests(unittest.TestCase):
    def test_imported_turns(self):
        turns = mirror["parse_turns"](
            "小林(00:01:22): 我来交付。\n补充一行。\nAlex Lee (01:02:03)：收到。",
            {"小林"},
        )
        self.assertEqual(turns, [
            dict(speaker="小林", time="00:01:22", text="我来交付。 补充一行。", is_self=True),
            dict(speaker="Alex Lee", time="01:02:03", text="收到。", is_self=False),
        ])

    def test_existing_markers_and_continuations(self):
        turns = mirror["parse_turns"](
            "[Alex Lee 0:00] Hello\n**Bo** 1:23: Hi\n"
            "Review (12:30): agenda\nNote (00:72:00): typo\n(00:12:34): no name",
            {"alex lee"},
        )
        self.assertEqual([t["speaker"] for t in turns], ["Alex Lee", "Bo"])
        self.assertTrue(turns[0]["is_self"])
        self.assertEqual(turns[1]["text"],
                         "Hi Review (12:30): agenda Note (00:72:00): typo (00:12:34): no name")

    def test_imported_transcript_cli(self):
        result = subprocess.run(
            [sys.executable, "-X", "utf8", str(HELPER), "-", "--self", "小林"],
            input="## Transcript\n小林(00:01:22): 好。\n小周(00:02:02): 可以。\n",
            capture_output=True, encoding="utf-8", timeout=10,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        metrics = json.loads(result.stdout)
        self.assertEqual(metrics["self_turn_count"], 1)
        self.assertEqual(metrics["other_turn_count"], 1)
        self.assertEqual(set(metrics["speakers"]), {"小林", "小周"})


if __name__ == "__main__":
    unittest.main()
