"""Real SDK file transfers consumed by Host services and runsc sandboxes.

Called by transfers.py after its TLS frontend, NFS and cache gateway are ready.
This module never substitutes a local directory or mocked runtime for CSI.
"""

from __future__ import annotations

import subprocess
import sys
import uuid
from pathlib import Path

import grpc
from flamepy import FlameError
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import frontend_pb2_grpc
from flamepy.proto import types_pb2 as types
from lifecycle import assert_process_alive, eventually, expect_error, invoke_fixture
from mounts import journals_clean, task

SEED = b"phase5-seed\x00\xff"


def application_spec(state: Path, flmbox: Path | None = None) -> types.ApplicationSpec:
    """Build the real wire spec, including repeated Environment messages."""
    return types.ApplicationSpec(
        shim=types.Host,
        command=str(flmbox) if flmbox is not None else sys.executable,
        arguments=["-d"] if flmbox is not None else [
            str(Path(__file__).with_name("transfer_service.py").resolve())
        ],
        environments=[types.Environment(
            name="FLMBOX_CONF", value=str(state / "flame-sandbox.yaml")
        )] if flmbox is not None else [],
        max_instances=1,
        delay_release=5,
    )


def session_request(volume_name: str) -> frontend.CreateSessionRequest:
    return frontend.CreateSessionRequest(
        session_id=str(uuid.uuid4()),
        session=types.SessionSpec(
            application="transfer-host", max_instances=1,
            volumes={volume_name: types.VolumeMount(mount_path="/workspace")},
        ),
    )


def runtime_mounts_clean(root: Path) -> bool:
    # Both services use Host executors. The sibling FOC publication roots remain
    # mounted while their independent file handles are healthy and reusable.
    targets = str(root / "host" / "targets")
    mounted = subprocess.check_output(["findmnt", "-rn", "-o", "TARGET"], text=True)
    return not any(
        line == targets or line.startswith(targets + "/")
        for line in mounted.splitlines()
    )


def exercise_runtimes(
    state: Path, worker: Path, flmbox: Path, image: str,
    volume_name: str, volume_id: str,
) -> None:
    # Import after the caller has configured the SDK's connection and cache TLS.
    from flamepy.agent import Sandbox
    from flamepy.core.types import VolumeMount

    root = state / "runtime-volumes"
    ca = (state / "certs/ca.crt").read_bytes()
    sessions = []
    sandboxes = []
    registered = []
    try:
        with grpc.secure_channel(
            "127.0.0.1:18080", grpc.ssl_channel_credentials(root_certificates=ca)
        ) as channel:
            api = frontend_pb2_grpc.FrontendStub(channel)
            for name, spec in (
                ("flmbox", application_spec(state, flmbox)),
                ("transfer-host", application_spec(state)),
            ):
                api.RegisterApplication(frontend.RegisterApplicationRequest(
                    name=name, application=spec,
                ), timeout=10)
                registered.append(name)
            invoke_fixture(state, "worker-start", worker, "transfers")
            sandbox = Sandbox.create(
                image=image, volumes={volume_name: VolumeMount(mount_path="/workspace")}
            )
            sandboxes.append(sandbox)
            handle = sandbox.volumes[volume_name]
            seed = state / "runtime-seed.bin"
            seed.write_bytes(SEED)
            handle.put_file(seed, "runtime.bin")
            result = sandbox.submit_code(
                "from pathlib import Path\n"
                "p = Path('/workspace/runtime.bin')\n"
                f"assert p.read_bytes() == {SEED!r}\n"
                "p.write_bytes(p.read_bytes()[::-1] + b'|sandbox')\n",
                timeout=30,
            ).result(timeout=120)
            assert result.ok, (result.stdout_text(), result.stderr_text())
            expected = SEED[::-1] + b"|sandbox"
            downloaded = state / "runtime-result.bin"
            handle.get_file("runtime.bin", downloaded)
            assert downloaded.read_bytes() == expected
            assert (state / "export" / volume_id / "runtime.bin").read_bytes() == expected
            expect_error(lambda: api.DeleteVolume(
                frontend.DeleteVolumeRequest(name=volume_name), timeout=10,
            ))
            connected = Sandbox.connect(sandbox.id)
            sandboxes.append(connected)
            restored = connected.volumes[volume_name]
            assert restored.mount_path == "/workspace" and not restored.read_only
            restored.get_file("runtime.bin", downloaded, overwrite=True)
            assert downloaded.read_bytes() == expected
            connected.close()
            sandbox.close()
            # Handles have their own file API lifetime after session closure.
            handle.get_file("runtime.bin", downloaded, overwrite=True)
            assert downloaded.read_bytes() == expected

            readonly = Sandbox.create(image=image, volumes={
                volume_name: VolumeMount(mount_path="/workspace", read_only=True),
            })
            sandboxes.append(readonly)
            ro_handle = readonly.volumes[volume_name]
            assert ro_handle.read_only
            # The mount flag does not downgrade the independent volume file API.
            seed.write_bytes(b"via-file-api")
            ro_handle.put_file(seed, "runtime.bin", overwrite=True)
            result = readonly.submit_code(
                "import errno\nfrom pathlib import Path\n"
                "p = Path('/workspace/runtime.bin')\n"
                "assert p.read_bytes() == b'via-file-api'\n"
                "try:\n    p.write_bytes(b'forbidden')\n"
                "except OSError as error:\n    assert error.errno == errno.EROFS, error\n"
                "else:\n    raise AssertionError('read-only sandbox accepted a write')\n",
                timeout=30,
            ).result(timeout=120)
            assert result.ok, (result.stdout_text(), result.stderr_text())
            readonly.close()

            first = api.CreateSession(session_request(volume_name), timeout=10)
            sessions.append(first)
            identity = task(api, first, "transform", "via-file-api")
            assert identity["enters"] == 1, identity
            second = api.CreateSession(session_request(volume_name), timeout=10)
            sessions.append(second)
            api.CloseSession(frontend.CloseSessionRequest(
                session_id=first.metadata.id,
            ), timeout=10)
            reused = task(api, second, "transform", "via-file-api|host")
            assert reused == {**identity, "enters": 2}, (identity, reused)
            handle.get_file("runtime.bin", downloaded, overwrite=True)
            assert downloaded.read_bytes() == b"via-file-api|host|host"
            api.CloseSession(frontend.CloseSessionRequest(
                session_id=second.metadata.id,
            ), timeout=10)
            eventually("runtime CSI journal cleanup", lambda: journals_clean(root / "host"), bool)
            eventually("runtime mount cleanup", lambda: runtime_mounts_clean(root), bool)
            for name in registered:
                eventually(
                    "authoritative runtime volume reservation cleanup",
                    lambda name=name: api.ListExecutors(
                        frontend.ListExecutorsRequest(application=name), timeout=5,
                    ),
                    lambda page: all(not executor.status.volumes for executor in page.executors),
                )
            assert (state / "export" / volume_id).is_dir(), "runtime test deleted parent fixture"
            assert_process_alive(state, "executor-manager")
            for name in registered:
                api.UnregisterApplication(frontend.UnregisterApplicationRequest(name=name), timeout=10)
            registered.clear()
            print("PASS: SDK transfers consumed by real runsc and retained Host services; RO and cleanup", flush=True)
    finally:
        # The caller owns SM; always retire this worker while SM is still alive.
        for sandbox in sandboxes:
            try:
                sandbox.close()
            except (FlameError, grpc.RpcError) as error:
                print(f"Sandbox cleanup failed for {sandbox.id}: {error}", file=sys.stderr)
        with grpc.secure_channel(
            "127.0.0.1:18080", grpc.ssl_channel_credentials(root_certificates=ca)
        ) as channel:
            api = frontend_pb2_grpc.FrontendStub(channel)
            for session in sessions:
                try:
                    api.CloseSession(frontend.CloseSessionRequest(
                        session_id=session.metadata.id,
                    ), timeout=5)
                except grpc.RpcError as error:
                    print(
                        f"Session cleanup failed for {session.metadata.id}: {error}",
                        file=sys.stderr,
                    )
        invoke_fixture(state, "worker-stop")
