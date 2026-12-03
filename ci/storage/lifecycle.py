"""Real NFS CSI lifecycle acceptance through the native Session Manager frontend.

The proxy forwards opaque CSI protobufs to the official driver. It drops replies
only after the real operation commits, so recovery exercises uncertain results.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import subprocess
import threading
import time
from collections.abc import Callable
from pathlib import Path
from typing import TypeVar

import grpc
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import frontend_pb2_grpc
from flamepy.proto import types_pb2 as types

T = TypeVar("T")


class LostReplyProxy(grpc.GenericRpcHandler):
    """Pass real CSI RPCs through, losing exactly one Create and Delete reply."""

    def __init__(self, endpoint: str):
        self.channel = grpc.insecure_channel(endpoint)
        self.lock = threading.Lock()
        self.committed = {
            name: threading.Event() for name in ("CreateVolume", "DeleteVolume")
        }
        self.release = {name: threading.Event() for name in self.committed}

    def service(self, handler_call_details):
        method = handler_call_details.method
        if not method.startswith(("/csi.v1.Identity/", "/csi.v1.Controller/")):
            return None
        return grpc.unary_unary_rpc_method_handler(
            lambda request, context: self.forward(method, request, context)
        )

    def forward(
        self, method: str, request: bytes, context: grpc.ServicerContext
    ) -> bytes:
        operation = method.rsplit("/", 1)[-1]
        # Keep duplicate in-flight reconciliation from bypassing fault injection.
        with self.lock:
            if (
                operation in self.committed
                and self.committed[operation].is_set()
                and not self.release[operation].is_set()
            ):
                context.abort(
                    grpc.StatusCode.UNAVAILABLE, f"holding {operation} recovery for E2E"
                )
            try:
                response = self.channel.unary_unary(method)(request, timeout=20)
            except grpc.RpcError as error:
                context.abort(error.code(), error.details())
            if operation in self.committed and not self.committed[operation].is_set():
                self.committed[operation].set()
                context.abort(
                    grpc.StatusCode.UNAVAILABLE,
                    f"injected lost {operation} response after backend commit",
                )
            return response

    def close(self):
        self.channel.close()


def eventually(
    description: str,
    operation: Callable[[], T],
    predicate: Callable[[T], bool],
    timeout: float = 90,
) -> T:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            last = operation()
            if predicate(last):
                return last
        except grpc.RpcError as error:
            if error.code() not in (
                grpc.StatusCode.UNAVAILABLE,
                grpc.StatusCode.DEADLINE_EXCEEDED,
            ):
                raise
            last = str(error)
        time.sleep(0.25)
    raise AssertionError(f"Timed out waiting for {description}: {last}")


def expect_error(operation: Callable[[], object], code: grpc.StatusCode | None = None):
    try:
        operation()
    except grpc.RpcError as error:
        if code is not None:
            assert error.code() == code, (error.code(), error.details())
        return
    raise AssertionError(f"Expected RPC failure ({code})")


class SessionManager:
    def __init__(self, binary: Path, state: Path):
        self.binary = binary
        self.state = state
        self.process: subprocess.Popen | None = None
        self.log = None

    def start(self):
        assert self.process is None
        self.log = (self.state / "logs/session-manager.log").open("ab")
        self.process = subprocess.Popen(
            [str(self.binary), "--config", str(self.state / "cluster.yaml")],
            cwd=self.state,
            env={
                **os.environ,
                "FLAME_HOME": str(self.state / "home"),
                "RUST_LOG": "info",
            },
            stdout=self.log,
            stderr=subprocess.STDOUT,
        )
        (self.state / "session-manager.pid").write_text(str(self.process.pid))

    def stop(self):
        if self.process is None:
            return
        self.process.terminate()
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=10)
        self.process = None
        self.log.close()
        self.log = None
        (self.state / "session-manager.pid").unlink(missing_ok=True)

    def ready(self, channel):
        eventually(
            "frontend readiness",
            lambda: frontend_pb2_grpc.FrontendStub(channel).ListVolumes(
                frontend.ListVolumesRequest(), timeout=3
            ),
            lambda _: True,
            timeout=30,
        )
        assert self.process is not None and self.process.poll() is None, (
            "Session Manager exited"
        )


def write_config(state: Path):
    # JSON scalars/maps are valid YAML; quoting also handles arbitrary absolute paths.
    config = {
        "cluster": {
            "name": "storage-e2e",
            "endpoint": "https://127.0.0.1:18080",
            "advertise": "127.0.0.1",
            "storage": f"fs://{state}/metadata",
            "volumes": {"nfs": f"unix://{state}/proxy.sock"},
            "tls": {
                name: str(state / "certs" / filename)
                for name, filename in (
                    ("cert_file", "server.crt"),
                    ("key_file", "server.key"),
                    ("ca_file", "ca.crt"),
                )
            },
        }
    }
    (state / "cluster.yaml").write_text(json.dumps(config, indent=2))


def run(binary: Path, state: Path):
    assert binary.is_file(), binary
    assert (state / "socket/csi.sock").is_socket(), "Run ci/storage/e2e.sh setup first"
    write_config(state)
    proxy = LostReplyProxy(f"unix://{state}/socket/csi.sock")
    server = grpc.server(concurrent.futures.ThreadPoolExecutor(max_workers=8))
    server.add_generic_rpc_handlers((proxy,))
    assert server.add_insecure_port(f"unix://{state}/proxy.sock") != 0
    server.start()
    ca = (state / "certs/ca.crt").read_bytes()
    credentials = grpc.ssl_channel_credentials(root_certificates=ca)
    manager = SessionManager(binary, state)
    try:
        with grpc.secure_channel("127.0.0.1:18080", credentials) as channel:
            api = frontend_pb2_grpc.FrontendStub(channel)
            manager.start()
            manager.ready(channel)
            assert not api.ListVolumes(
                frontend.ListVolumesRequest(), timeout=10
            ).volumes
            attributes = types.VolumeAttributes(
                name="Workspace",
                driver="nfs",
                parameters={
                    "server": "127.0.0.1",
                    "share": str(state / "export"),
                    "onDelete": "delete",
                },
            )
            create = frontend.CreateVolumeRequest(attributes=attributes)
            accepted = api.CreateVolume(create, timeout=30)
            assert accepted.state == types.VOLUME_STATE_PROVISIONING, accepted
            assert accepted.id and accepted.attributes.name == "workspace", accepted
            original_id = accepted.id
            assert api.CreateVolume(create, timeout=30).id == original_id
            assert proxy.committed["CreateVolume"].wait(timeout=60), (
                "CSI CreateVolume did not commit"
            )
            pending = eventually(
                "lost CreateVolume reply diagnostic",
                lambda: api.GetVolume(
                    frontend.GetVolumeRequest(name="WORKSPACE"), timeout=10
                ),
                lambda volume: bool(volume.events),
            )
            assert pending.state in (
                types.VOLUME_STATE_PROVISIONING,
                types.VOLUME_STATE_FAILED,
            ), pending
            assert pending.id == original_id, pending
            assert pending.attributes.name == "workspace", pending
            assert pending.events, (
                "Lost CSI reply must produce a durable lifecycle event"
            )
            assert (state / "export" / original_id).is_dir(), (
                "CSI did not create the real NFS subdirectory"
            )
            assert sorted(path.name for path in (state / "export").iterdir()) == [
                original_id
            ]

            # The completed backend side effect survives a server restart;
            # retries must reuse the UUID and must not allocate a second directory.
            manager.stop()
            manager.start()
            manager.ready(channel)
            recovered = api.GetVolume(
                frontend.GetVolumeRequest(name="workspace"), timeout=10
            )
            assert recovered.id == original_id and recovered.events, recovered
            proxy.release["CreateVolume"].set()
            ready = eventually(
                "provisioning after lost reply and restart",
                lambda: api.GetVolume(
                    frontend.GetVolumeRequest(name="workspace"), timeout=10
                ),
                lambda volume: volume.state == types.VOLUME_STATE_READY,
            )
            assert (
                ready.id == original_id
                and ready.driver_name == "nfs.csi.k8s.io"
                and ready.volume_handle
            ), ready
            assert sorted(path.name for path in (state / "export").iterdir()) == [
                original_id
            ]
            retried = api.CreateVolume(create, timeout=30)
            assert (
                retried.id == original_id
                and retried.volume_handle == ready.volume_handle
            )
            changed = types.VolumeAttributes()
            changed.CopyFrom(attributes)
            changed.read_only = True
            expect_error(
                lambda: api.CreateVolume(
                    frontend.CreateVolumeRequest(attributes=changed), timeout=30
                ),
                grpc.StatusCode.ALREADY_EXISTS,
            )
            listed = api.ListVolumes(
                frontend.ListVolumesRequest(names=["WORKSPACE"]), timeout=10
            )
            assert [volume.id for volume in listed.volumes] == [original_id], listed

            accepted_delete = api.DeleteVolume(
                frontend.DeleteVolumeRequest(name="WORKSPACE"), timeout=30
            )
            assert accepted_delete.return_code == 0, accepted_delete
            assert proxy.committed["DeleteVolume"].wait(timeout=60), (
                "CSI DeleteVolume did not commit"
            )
            deleting = eventually(
                "lost DeleteVolume reply diagnostic",
                lambda: api.GetVolume(
                    frontend.GetVolumeRequest(name="workspace"), timeout=10
                ),
                lambda volume: any(event.code == 2002 for event in volume.events),
            )
            assert (
                deleting.id == original_id
                and deleting.state == types.VOLUME_STATE_DELETING
            ), deleting
            assert not (state / "export" / original_id).exists(), (
                "CSI did not delete the NFS subdirectory"
            )
            manager.stop()
            manager.start()
            manager.ready(channel)
            proxy.release["DeleteVolume"].set()

            def absent():
                try:
                    api.GetVolume(
                        frontend.GetVolumeRequest(name="workspace"), timeout=10
                    )
                except grpc.RpcError as error:
                    if error.code() == grpc.StatusCode.NOT_FOUND:
                        return True
                    raise
                return False

            eventually(
                "deletion reconciliation after lost reply and restart", absent, bool
            )
            api.DeleteVolume(frontend.DeleteVolumeRequest(name="workspace"), timeout=10)
            assert not api.ListVolumes(
                frontend.ListVolumesRequest(), timeout=10
            ).volumes
            replacement = api.CreateVolume(create, timeout=30)
            assert (
                replacement.state == types.VOLUME_STATE_PROVISIONING
                and replacement.id != original_id
            ), replacement
            replacement_ready = eventually(
                "replacement provisioning",
                lambda: api.GetVolume(
                    frontend.GetVolumeRequest(name="workspace"), timeout=10
                ),
                lambda volume: volume.state == types.VOLUME_STATE_READY,
            )
            assert replacement_ready.id == replacement.id, replacement_ready
            assert all(
                "injected lost" not in event.message for event in replacement.events
            )
            api.DeleteVolume(frontend.DeleteVolumeRequest(name="workspace"), timeout=30)
            eventually("replacement deletion", absent, bool)
            assert not list((state / "export").iterdir()), (
                "Backend NFS directories leaked"
            )
            print(
                "PASS: frontend TLS, real NFS CSI CRUD, aliases/conflicts, lost replies, restart recovery and deletion",
                flush=True,
            )
    finally:
        manager.stop()
        server.stop(grace=1).wait(timeout=5)
        proxy.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--state", type=Path, required=True)
    args = parser.parse_args()
    run(args.binary.resolve(), args.state.resolve())


if __name__ == "__main__":
    main()
