"""Wire-format and configuration regression checks; real NFS runs in CI."""

import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import types_pb2 as types
from runtime_transfers import application_spec, session_request


class RuntimeTransferProtocolTest(unittest.TestCase):
    def test_flmbox_application_serializes_typed_environments(self):
        state = Path('/tmp/storage state')
        binary = Path('/tmp/build/flmbox')
        spec = types.ApplicationSpec.FromString(
            application_spec(state, binary).SerializeToString()
        )
        self.assertEqual(spec.shim, types.Host)
        self.assertEqual(spec.command, str(binary))
        self.assertEqual(list(spec.arguments), ['-d'])
        self.assertEqual([(e.name, e.value) for e in spec.environments], [
            ('FLMBOX_CONF', str(state / 'flame-sandbox.yaml')),
        ])
        self.assertEqual(spec.max_instances, 1)
        self.assertEqual(spec.delay_release, 5)
        self.assertFalse(spec.HasField('image'))

    def test_host_application_runs_retained_service(self):
        spec = types.ApplicationSpec.FromString(
            application_spec(Path('/tmp/storage')).SerializeToString()
        )
        self.assertEqual(spec.shim, types.Host)
        self.assertEqual(spec.command, sys.executable)
        self.assertEqual(list(spec.arguments), [
            str(Path(__file__).with_name('transfer_service.py').resolve()),
        ])
        self.assertFalse(spec.environments)

    def test_session_mount_is_serialized_without_a_fabricated_source(self):
        request = frontend.CreateSessionRequest.FromString(
            session_request('phase5-volume').SerializeToString()
        )
        self.assertTrue(request.session_id)
        self.assertEqual(request.session.application, 'transfer-host')
        self.assertEqual(request.session.max_instances, 1)
        self.assertEqual(list(request.session.volumes), ['phase5-volume'])
        mount = request.session.volumes['phase5-volume']
        self.assertEqual(mount.mount_path, '/workspace')
        self.assertFalse(mount.read_only)
        self.assertFalse(mount.HasField('source'))
        self.assertNotEqual(request.session_id, session_request('phase5-volume').session_id)

    def test_local_registry_http_mirror_and_private_state(self):
        state = Path('/tmp/storage state')
        config = json.loads(subprocess.check_output([
            "bash", str(Path(__file__).resolve().parents[1] / "e2e.sh"), "sandbox-config",
        ], env={**os.environ, "FLAME_STORAGE_E2E_DIR": str(state)}, text=True))['sandbox']
        self.assertEqual(config['state_dir'], str(state / 'flmbox'))
        self.assertEqual(config['runtime'], {'platform': 'systrap'})
        self.assertEqual(config['images']['registries'], {
            'localhost:5000': {'mirrors': [{'endpoint': 'http://localhost:5000'}]},
        })


if __name__ == '__main__':
    unittest.main()
