"""Exercise fault injection over real gRPC; the required CI run supplies NFS."""

import concurrent.futures
import json
import tempfile
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import grpc
from runtime_transfers import runtime_mounts_clean
from transfers import (
    NodeFaults,
    cancelled_upload,
    fixtures,
    publication_source,
)


class NodeFaultsTest(unittest.TestCase):
    def setUp(self):
        self.forwarded = []
        upstream = grpc.server(concurrent.futures.ThreadPoolExecutor(max_workers=2))

        def echo(request, context):
            self.forwarded.append(request)
            if request == b"upstream failure":
                context.abort(grpc.StatusCode.NOT_FOUND, "missing publication")
            return b"real upstream:" + request

        class Upstream(grpc.GenericRpcHandler):
            def service(self, details):
                return grpc.unary_unary_rpc_method_handler(echo)

        upstream.add_generic_rpc_handlers((Upstream(),))
        port = upstream.add_insecure_port("127.0.0.1:0")
        upstream.start()
        self.addCleanup(lambda: upstream.stop(0).wait())
        self.proxy = NodeFaults(f"127.0.0.1:{port}")
        self.addCleanup(self.proxy.channel.close)
        server = grpc.server(concurrent.futures.ThreadPoolExecutor(max_workers=2))
        server.add_generic_rpc_handlers((self.proxy,))
        port = server.add_insecure_port("127.0.0.1:0")
        server.start()
        self.addCleanup(lambda: server.stop(0).wait())
        self.channel = grpc.insecure_channel(f"127.0.0.1:{port}")
        self.addCleanup(self.channel.close)

    def test_unpublish_failure_keeps_upstream_untouched_then_retry_forwards(self):
        operation = self.channel.unary_unary("/csi.v1.Node/NodeUnpublishVolume")
        self.proxy.block.set()
        with self.assertRaises(grpc.RpcError) as raised:
            operation(b"publication", timeout=5)
        self.assertEqual(raised.exception.code(), grpc.StatusCode.UNAVAILABLE)
        self.assertTrue(self.proxy.attempted.is_set())
        self.assertEqual(self.forwarded, [])
        self.proxy.block.clear()
        self.assertEqual(operation(b"publication", timeout=5), b"real upstream:publication")
        self.assertEqual(self.forwarded, [b"publication"])

    def test_identity_and_publish_forward_while_unpublish_is_blocked(self):
        self.proxy.block.set()
        for method in ("/csi.v1.Identity/GetPluginInfo", "/csi.v1.Node/NodePublishVolume"):
            self.assertEqual(self.channel.unary_unary(method)(b"wire", timeout=5),
                             b"real upstream:wire")
        self.assertFalse(self.proxy.attempted.is_set())

    def test_upstream_status_and_details_survive_forwarding(self):
        with self.assertRaises(grpc.RpcError) as raised:
            self.channel.unary_unary("/csi.v1.Node/NodePublishVolume")(
                b"upstream failure", timeout=5,
            )
        self.assertEqual(raised.exception.code(), grpc.StatusCode.NOT_FOUND)
        self.assertEqual(raised.exception.details(), "missing publication")

    def test_controller_methods_are_not_intercepted(self):
        self.assertIsNone(self.proxy.service(SimpleNamespace(
            method="/csi.v1.Controller/DeleteVolume",
        )))


class FixtureDataTest(unittest.TestCase):
    def test_staging_observation_uses_the_matching_published_mount(self):
        with tempfile.TemporaryDirectory() as directory:
            journal = Path(directory) / "journal.json"
            journal.write_text(json.dumps([
                {"volume": {"id": "old"}, "mount": {"source": "/old"}},
                {"volume": {"id": "current"}, "mount": {"source": "/nfs-client"}},
            ]))
            self.assertEqual(publication_source([journal], "current"), Path("/nfs-client"))

    def test_runtime_cleanup_preserves_independent_foc_publications(self):
        root = Path("/tmp/storage/runtime-volumes")
        cache_mounts = "\n".join([
            str(root),
            str(root / "foc-a/cache/targets/volume"),
            str(root / "foc-b/cache/targets/volume"),
            str(root / "host/targets-other/volume"),
        ])
        with patch("runtime_transfers.subprocess.check_output", return_value=cache_mounts):
            self.assertTrue(runtime_mounts_clean(root))
        for target in (root / "host/targets", root / "host/targets/executor/volume"):
            with self.subTest(target=target), patch(
                "runtime_transfers.subprocess.check_output",
                return_value=cache_mounts + "\n" + str(target),
            ):
                self.assertFalse(runtime_mounts_clean(root))

    def test_shared_sdk_fixtures_cover_empty_binary_and_multichunk_payloads(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "files"
            values = fixtures(root)
            self.assertEqual(values["empty.bin"], b"")
            self.assertEqual(values["binary.bin"], bytes(range(256)))
            self.assertGreater(len(values["large.bin"]), 3 * 1024 * 1024)
            self.assertEqual(set(root.iterdir()), {root / name for name in values})
            for name, data in values.items():
                self.assertEqual((root / name).read_bytes(), data)


class PendingUploadTest(unittest.TestCase):
    def test_cancellation_observes_remote_cleanup_before_releasing_producer(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "python-binary.bin").write_bytes(bytes(range(256)))
            staging = root / ".flame-upload-test"
            staging.mkdir()
            (staging / "upload").write_bytes(b"cancelled replacemen")
            cancelled = threading.Event()
            release = threading.Event()

            def cancel():
                cancelled.set()
                return True

            def observe(pattern):
                if cancelled.is_set():
                    # Simulate observing remote cleanup after the cancellation.
                    # The producer must still be blocked at this boundary.
                    self.assertFalse(release.is_set())
                    (staging / "upload").unlink()
                    staging.rmdir()
                return root.glob(pattern)

            with patch("transfers.pending_upload", return_value=(SimpleNamespace(cancel=cancel), release)):
                cancelled_upload(None, "workspace", root, SimpleNamespace(glob=observe))
            self.assertTrue(cancelled.is_set())
            self.assertTrue(release.is_set())


if __name__ == "__main__":
    unittest.main()
