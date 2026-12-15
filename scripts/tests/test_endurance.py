"""Exercise the nightly Flame endurance checks without starting Docker."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parents[2] / "testing/system/longevity"


class EnduranceTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.current = self.root / "current"

    def write_reports(
        self,
        directory,
        *,
        count=7,
        rate=100,
        tail=20,
        degrade=False,
        growth=False,
        restart=False,
    ):
        directory.mkdir(exist_ok=True)
        with (directory / "resources.jsonl").open("w") as stream:
            for index in range(count):
                late = index >= 4
                slow = late and degrade
                result = {
                    "tasks_per_sec": rate / 3 if slow else rate,
                    "latency": {"p99_ms": tail * 3 if slow else tail},
                }
                report = {
                    "config": {"sessions": 4, "tasks_per_session": 100},
                    "rounds": [result],
                }
                (directory / f"burst-{index:04d}.json").write_text(json.dumps(report))
                sample = {
                    str(n): {
                        "started": "start",
                        "rss_kib": 128,
                        "fds": 10,
                        "processes": 2,
                    }
                    for n in range(5)
                }
                if late and growth:
                    sample["2"].update(rss_kib=300000, fds=100, processes=20)
                if late and restart:
                    sample["3"]["started"] = "restart"
                print(json.dumps(sample), file=stream)

    def check(self, *args, success=True):
        result = subprocess.run(
            [sys.executable, HERE / "trends.py", "check", self.current, *args],
            check=False,
            text=True,
            capture_output=True,
            timeout=10,
        )
        self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
        return result

    def test_baseline_and_historical_regression(self):
        self.write_reports(self.current)
        self.check()
        previous = self.root / "previous"
        self.write_reports(previous, rate=300, tail=5)
        result = self.check("--baseline", previous, success=False)
        self.assertEqual(result.stdout.count("FAIL"), 2)
        self.assertIn("previous run", result.stdout)

    def test_sustained_growth_and_slowdown_are_reported_together(self):
        self.write_reports(self.current, degrade=True, growth=True)
        self.check(success=False)
        rows = json.loads((self.current / "trends.json").read_text())
        self.assertEqual(
            {row["metric"] for row in rows if not row["passed"]},
            {"2/rss_kib", "2/fds", "2/processes", "tasks_per_sec", "p99_ms"},
        )

    def test_restarts_and_incomplete_samples_fail(self):
        self.write_reports(self.current, restart=True)
        self.assertIn("restarted", self.check(success=False).stderr)
        (self.current / "resources.jsonl").write_text("")
        self.assertIn("one resource sample", self.check(success=False).stderr)

    def test_short_run_does_not_pass_without_evidence(self):
        self.write_reports(self.current, count=6)
        self.assertIn("at least seven", self.check(success=False).stderr)

    def test_sample_sums_processes_and_descriptors(self):
        for pid in ("1", "2"):
            process = self.root / pid
            (process / "fd").mkdir(parents=True)
            (process / "fd/0").touch()
            (process / "status").write_text("Name:\tmanager\nVmRSS:\t  1024 kB\n")
        output = subprocess.check_output(
            ["bash", HERE / "sample.sh", self.root], text=True
        )
        self.assertEqual(output.strip(), "2048 2 2")
