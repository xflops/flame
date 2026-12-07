"""Check shell CRI cleanup ownership and failure behavior without a runtime."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "cri.sh"


class CriCleanupTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.state = Path(temporary.name)
        self.journals = self.state / "runtime-volumes/cri/journals"
        self.journals.mkdir(parents=True)
        (self.journals / "executor-a.json").write_text("[]")
        (self.state / "bin").mkdir()
        cli = self.state / "bin/crictl"
        cli.write_text("""#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$*" >> "$STATE/commands"
while [[ "$1" == --* ]]; do shift 2; done
case "$1" in
    pods)
        if [[ -f "$STATE/missing" ]]; then printf '{"items":[]}';
        else cat "$STATE/pods.json"; fi ;;
    stopp|rmp)
        if [[ "${MOCK_FAILURE:-}" == missing ]]; then touch "$STATE/missing"; exit 1; fi
        if [[ "${MOCK_FAILURE:-}" == present ]]; then exit 1; fi ;;
    *) exit 2 ;;
esac
""")
        cli.chmod(0o755)

    def run_cleanup(self, pods, failure=""):
        (self.state / "pods.json").write_text(json.dumps({"items": pods}))
        return subprocess.run(
            ["bash", "-c", '''set -euo pipefail
sudo() { "$@"; }
timeout() { shift; "$@"; }
source "$1"
cleanup_cri
''', "test-cri-cleanup", str(SCRIPT)],
            env={**os.environ, "STATE": str(self.state), "MOCK_FAILURE": failure},
            capture_output=True, text=True, timeout=10, check=False,
        )

    def commands(self):
        path = self.state / "commands"
        return path.read_text().splitlines() if path.exists() else []

    @staticmethod
    def pod(identifier, executor="executor-a", manager="executor-manager"):
        return {"id": identifier, "labels": {
            "io.xflops.flame.managed-by": manager,
            "io.xflops.flame.executor-id": executor,
        }}

    def test_only_journal_owned_matching_labels_are_stopped_then_removed(self):
        result = self.run_cleanup([
            self.pod("owned"), self.pod("another-executor", executor="executor-b"),
            self.pod("foreign", manager="another-manager"),
        ])
        self.assertEqual(result.returncode, 0, result.stderr)
        commands = self.commands()
        self.assertIn("--label io.xflops.flame.executor-id=executor-a", commands[0])
        self.assertIn("--label io.xflops.flame.managed-by=executor-manager", commands[0])
        self.assertTrue(commands[1].endswith("stopp owned"), commands)
        self.assertTrue(commands[2].endswith("rmp owned"), commands)
        self.assertEqual(len(commands), 3)

    def test_all_journals_are_validated_before_any_runtime_calls(self):
        (self.journals / "executor-z.json").write_text("{}")
        result = self.run_cleanup([self.pod("owned")])
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.commands())

    def test_failed_stop_cannot_be_ignored_while_consumer_remains(self):
        result = self.run_cleanup([self.pod("owned")], failure="present")
        self.assertNotEqual(result.returncode, 0)
        commands = self.commands()
        self.assertTrue(any(command.endswith("stopp owned") for command in commands))
        self.assertFalse(any(command.endswith("rmp owned") for command in commands))

    def test_concurrent_removal_is_confirmed_after_failed_operations(self):
        result = self.run_cleanup([self.pod("owned")], failure="missing")
        self.assertEqual(result.returncode, 0, result.stderr)
        commands = self.commands()
        self.assertTrue(any(command.endswith("rmp owned") for command in commands))
        self.assertEqual(sum(" pods " in command for command in commands), 3)


if __name__ == "__main__":
    unittest.main()
