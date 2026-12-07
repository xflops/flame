"""Validate mount fixture application messages before privileged NFS acceptance."""

import sys
import unittest
from pathlib import Path

from flamepy.proto import types_pb2 as types
from mounts import application_spec


class MountApplicationSpecTest(unittest.TestCase):
    def test_host_and_cri_application_specs_roundtrip_with_environment(self):
        image = "localhost:5000/flame-storage-service:test"
        for shim in ("host", "cri"):
            with self.subTest(shim=shim):
                spec = types.ApplicationSpec.FromString(
                    application_spec(shim, image).SerializeToString()
                )
                self.assertEqual(
                    [(entry.name, entry.value) for entry in spec.environments],
                    [("FLAME_STORAGE_MOUNT_MODE", shim)],
                )
                self.assertEqual(spec.shim, types.Cri if shim == "cri" else types.Host)
                self.assertEqual(
                    spec.command, "python" if shim == "cri" else sys.executable
                )
                self.assertEqual(
                    list(spec.arguments),
                    [
                        "/opt/flame-storage/mount_service.py"
                        if shim == "cri"
                        else str(Path(__file__).with_name("mount_service.py"))
                    ],
                )
                self.assertEqual(spec.HasField("image"), shim == "cri")
                if shim == "cri":
                    self.assertEqual(spec.image, image)
                self.assertEqual(spec.max_instances, 1)
                self.assertEqual(spec.delay_release, 5)


if __name__ == "__main__":
    unittest.main()
