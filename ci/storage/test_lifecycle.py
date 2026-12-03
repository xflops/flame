"""Check that the E2E fault proxy loses committed replies rather than skipping CSI."""

import concurrent.futures
import unittest

import grpc
from lifecycle import LostReplyProxy


class LostReplyProxyTest(unittest.TestCase):
    def test_commit_once_block_retries_then_resume_for_both_operations(self):
        calls = []
        backend = grpc.server(concurrent.futures.ThreadPoolExecutor(max_workers=2))

        def handle(request, _context):
            calls.append(request)
            return b"committed:" + request

        backend.add_generic_rpc_handlers(
            (
                grpc.method_handlers_generic_handler(
                    "csi.v1.Controller",
                    {
                        name: grpc.unary_unary_rpc_method_handler(handle)
                        for name in ("CreateVolume", "DeleteVolume")
                    },
                ),
            )
        )
        backend_port = backend.add_insecure_port("127.0.0.1:0")
        backend.start()
        proxy = LostReplyProxy(f"127.0.0.1:{backend_port}")
        server = grpc.server(concurrent.futures.ThreadPoolExecutor(max_workers=2))
        server.add_generic_rpc_handlers((proxy,))
        proxy_port = server.add_insecure_port("127.0.0.1:0")
        server.start()
        try:
            with grpc.insecure_channel(f"127.0.0.1:{proxy_port}") as channel:
                for operation in ("CreateVolume", "DeleteVolume"):
                    with self.subTest(operation=operation):
                        invoke = channel.unary_unary(f"/csi.v1.Controller/{operation}")
                        request = operation.encode()
                        with self.assertRaises(grpc.RpcError) as error:
                            invoke(request, timeout=5)
                        self.assertEqual(
                            error.exception.code(), grpc.StatusCode.UNAVAILABLE
                        )
                        self.assertIn("after backend commit", error.exception.details())
                        self.assertEqual(calls.count(request), 1)
                        self.assertTrue(proxy.committed[operation].is_set())
                        with self.assertRaises(grpc.RpcError) as error:
                            invoke(request, timeout=5)
                        self.assertEqual(
                            error.exception.code(), grpc.StatusCode.UNAVAILABLE
                        )
                        self.assertEqual(
                            calls.count(request),
                            1,
                            "retry reached CSI before restart assertions",
                        )
                        proxy.release[operation].set()
                        self.assertEqual(
                            invoke(request, timeout=5), b"committed:" + request
                        )
                        self.assertEqual(calls.count(request), 2)
        finally:
            server.stop(grace=0).wait(timeout=5)
            backend.stop(grace=0).wait(timeout=5)
            proxy.close()


if __name__ == "__main__":
    unittest.main()
