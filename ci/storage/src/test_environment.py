"""Check the shell fixture's configuration and real process lifecycle."""

import json
import os
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "e2e.sh"


class EnvironmentTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.state = Path(temporary.name).resolve()
        (self.state / "logs").mkdir()
        self.env = {**os.environ, "FLAME_STORAGE_E2E_DIR": str(self.state)}

    def run_fixture(self, *args):
        return subprocess.check_output(["bash", str(SCRIPT), *map(str, args)],
                                       env=self.env, text=True, stderr=subprocess.PIPE)

    def test_cluster_modes_keep_controller_faults_out_of_node_endpoints(self):
        for mode in ("lifecycle", "host", "cri", "transfers"):
            with self.subTest(mode=mode):
                cluster = json.loads(self.run_fixture("cluster-config", mode))["cluster"]
                socket = "proxy.sock" if mode == "lifecycle" else "socket/csi.sock"
                self.assertEqual(cluster["volumes"]["nfs"], {
                    "endpoint": f"unix://{self.state}/{socket}",
                    "parameters": {"server": "127.0.0.1", "share": f"{self.state}/export",
                                   "onDelete": "delete", "mountPermissions": "0777"},
                })
                self.assertEqual(cluster["executors"]["volumes"]["nfs"],
                                 f"unix://{self.state}/socket/csi.sock")
                self.assertEqual(cluster["executors"]["shims"], ["cri" if mode == "cri" else "host"])
                self.assertEqual(cluster["advertise"], "10.250.0.1" if mode == "cri" else "127.0.0.1")

    def test_manager_can_stop_restart_and_clean_a_stale_pid(self):
        binary = self.state / "manager"
        binary.write_text("#!/bin/sh\n"
                          "printf '%s' \"$FLAME_HOME\" > \"$FLAME_HOME.env\"\n"
                          "trap 'exit 0' TERM\nwhile :; do sleep 0.1; done\n")
        binary.chmod(0o755)
        self.addCleanup(lambda: self.run_fixture("manager-stop"))
        for _ in range(2):
            self.run_fixture("manager-start", binary, "host")
            pid = int((self.state / "session-manager.pid").read_text())
            os.kill(pid, 0)
            deadline = time.monotonic() + 5
            while not (self.state / "home.env").exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertEqual((self.state / "home.env").read_text(), str(self.state / "home"))
            self.run_fixture("manager-stop")
            self.assertFalse((self.state / "session-manager.pid").exists())
        self.run_fixture("manager-stop")

    def test_cleanup_unmounts_duplicate_publications_once_and_leaves_other_targets(self):
        tools = self.state / "bin"
        tools.mkdir()
        commands = {
            "findmnt": '#!/bin/sh\nprintf "%s\\n" '
            '"$FLAME_STORAGE_E2E_DIR/runtime-volumes/foc-a/cache/targets/id/files" '
            '"$FLAME_STORAGE_E2E_DIR/runtime-volumes/foc-a/cache/targets/id/files" '
            '"/unrelated/cache/targets/id/files"\n',
            "sudo": '#!/bin/sh\n[ "$1" = umount ] || exit 3\n'
            'log="$FLAME_STORAGE_E2E_DIR/unmounted"\n'
            'if grep -Fxq "$2" "$log" 2>/dev/null; then exit 32; fi\n'
            'printf "%s\\n" "$2" >> "$log"\n',
            "docker": "#!/bin/sh\nexit 1\n",
            "mountpoint": "#!/bin/sh\nexit 1\n",
        }
        for name, content in commands.items():
            executable = tools / name
            executable.write_text(content)
            executable.chmod(0o755)
        (self.state / "fixture-created").touch()
        self.env["PATH"] = str(tools) + os.pathsep + self.env["PATH"]
        self.run_fixture("cleanup")
        self.assertEqual((self.state / "unmounted").read_text().splitlines(), [
            str(self.state / "runtime-volumes/foc-a/cache/targets/id/files"),
        ])


if __name__ == "__main__":
    unittest.main()
