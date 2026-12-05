"""Real NodePublish, Host passthrough and CRI container-creation mount acceptance."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import uuid
from pathlib import Path

import grpc
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import frontend_pb2_grpc
from flamepy.proto import types_pb2 as types
from lifecycle import SessionManager, eventually, expect_error, write_config


def journals_clean(root: Path) -> bool:
    journals = list((root / "journals").glob("*.json"))
    return bool(journals) and all(not json.loads(path.read_text()) for path in journals)


def task(api, session, operation, value):
    created = api.CreateTask(
        frontend.CreateTaskRequest(
            task=types.TaskSpec(
                session_id=session.metadata.id,
                input=json.dumps({"operation": operation, "value": value}).encode(),
            )
        ),
        timeout=10,
    )
    result = eventually(
        "volume task completion",
        lambda: api.GetTask(
            frontend.GetTaskRequest(
                session_id=session.metadata.id,
                task_id=created.metadata.id,
            ),
            timeout=5,
        ),
        lambda result: (
            result.status.state in (types.Succeed, types.Failed, types.Cancelled)
        ),
    )
    assert result.status.state == types.Succeed, result
    return json.loads(result.spec.output)


def run(binary: Path, worker: Path, state: Path, shim: str, image: str):
    assert os.geteuid() == 0, "NodePublish acceptance requires root/mount privileges"
    cri = shim == "cri"
    root = state / "runtime-volumes"
    journal_root = root / shim
    frontend_address = "10.250.0.1:18080" if cri else "127.0.0.1:18080"
    write_config(state)
    config_path = state / "cluster.yaml"
    config = json.loads(config_path.read_text())
    endpoint = f"unix://{state}/socket/csi.sock"
    if cri:
        config["cluster"]["endpoint"] = f"https://{frontend_address}"
        config["cluster"]["advertise"] = "10.250.0.1"
    config["cluster"]["volumes"] = {"nfs": endpoint}
    config["cluster"]["executors"] = {
        "shims": [shim],
        "devices": [],
        "volumes": {"nfs": endpoint},
    }
    config_path.write_text(json.dumps(config, indent=2))
    (state / "python-bin").write_text(sys.executable)
    manager = SessionManager(binary, state)
    process = None
    log = (state / f"logs/mount-{shim}-executor-manager.log").open("ab")
    sessions = []
    try:
        credentials = grpc.ssl_channel_credentials(
            root_certificates=(state / "certs/ca.crt").read_bytes()
        )
        with grpc.secure_channel(frontend_address, credentials) as channel:
            api = frontend_pb2_grpc.FrontendStub(channel)
            manager.start()
            manager.ready(channel)
            volumes = []
            for name in ("mount-a", "mount-b"):
                volume = api.CreateVolume(
                    frontend.CreateVolumeRequest(
                        attributes=types.VolumeAttributes(
                            name=name,
                            driver="nfs",
                            parameters={
                                "server": "127.0.0.1",
                                "share": str(state / "export"),
                                "onDelete": "delete",
                                "mountPermissions": "0777",
                            },
                        ),
                    ),
                    timeout=10,
                )
                volumes.append(
                    eventually(
                        "ready volume",
                        lambda name=name: api.GetVolume(
                            frontend.GetVolumeRequest(name=name),
                            timeout=5,
                        ),
                        lambda volume: volume.state == types.VOLUME_STATE_READY,
                    )
                )
                assert volumes[-1].id == volume.id
            # Seed the second backend directly, then verify it through an RO mount.
            (state / "export" / volumes[1].id / "marker").write_text("second")
            api.RegisterApplication(
                frontend.RegisterApplicationRequest(
                    name="mount-service",
                    application=types.ApplicationSpec(
                        shim=types.Cri if cri else types.Host,
                        image=image if cri else None,
                        command="python" if cri else sys.executable,
                        arguments=[
                            "/opt/flame-storage/mount_service.py"
                            if cri
                            else str(Path(__file__).with_name("mount_service.py"))
                        ],
                        environments={"FLAME_STORAGE_MOUNT_MODE": shim},
                        max_instances=1,
                        delay_release=5,
                    ),
                ),
                timeout=10,
            )
            process = subprocess.Popen(
                [str(worker), "--config", str(config_path)],
                cwd=state,
                env={
                    **os.environ,
                    "FLAME_HOME": str(state / "home"),
                    "FLAME_VOLUME_ROOT": str(root),
                    "FLAME_SOCKET_DIR": str(state / "shim"),
                    "RUST_LOG": "info",
                },
                stdout=log,
                stderr=subprocess.STDOUT,
            )
            (state / "executor-manager.pid").write_text(str(process.pid))

            def session(name, destination, read_only):
                value = api.CreateSession(
                    frontend.CreateSessionRequest(
                        session_id=str(uuid.uuid4()),
                        session=types.SessionSpec(
                            application="mount-service",
                            max_instances=1,
                            volumes={
                                name: types.VolumeMount(
                                    mount_path=destination, read_only=read_only
                                )
                            },
                        ),
                    ),
                    timeout=10,
                )
                sessions.append(value)
                return value

            first = session("mount-a", "/mnt/flame-storage-a", False)
            identity = task(api, first, "write", "first")
            assert identity["enters"] == 1, identity
            assert (state / "export" / volumes[0].id / "marker").read_text() == "first"
            expect_error(
                lambda: api.DeleteVolume(
                    frontend.DeleteVolumeRequest(name="mount-a"),
                    timeout=10,
                )
            )
            if cri:
                # Runtime mounts are fixed at creation: the identical map may
                # reuse this service, while a changed map needs a new container.
                same = session("mount-a", "/mnt/flame-storage-a", False)
                api.CloseSession(
                    frontend.CloseSessionRequest(session_id=first.metadata.id),
                    timeout=10,
                )
                reused = task(api, same, "write", "reused")
                assert reused == {**identity, "enters": 2}, (identity, reused)
                first = same
            second = session("mount-b", "/mnt/flame-storage-b", True)
            api.CloseSession(
                frontend.CloseSessionRequest(session_id=first.metadata.id), timeout=10
            )
            rebound = task(api, second, "read-only", "second")
            if cri:
                assert rebound["instance"] != identity["instance"], (identity, rebound)
                assert rebound["enters"] == 1, rebound
            else:
                assert rebound == {**identity, "enters": 2}, (identity, rebound)
            assert not (state / "export" / volumes[1].id / "forbidden").exists()
            assert any(
                json.loads(path.read_text())
                for path in (journal_root / "journals").glob("*.json")
            )
            api.CloseSession(
                frontend.CloseSessionRequest(session_id=second.metadata.id), timeout=10
            )
            if cri:
                # Session closure alone does not retire a retained container's
                # creation-time mounts or its authoritative use reservation.
                expect_error(
                    lambda: api.DeleteVolume(
                        frontend.DeleteVolumeRequest(name="mount-b"), timeout=10
                    )
                )
            eventually(
                "confirmed local mount cleanup",
                lambda: journals_clean(journal_root),
                bool,
            )
            eventually(
                "authoritative executor cleanup acknowledgement",
                lambda: api.ListExecutors(
                    frontend.ListExecutorsRequest(application="mount-service"),
                    timeout=5,
                ),
                lambda page: all(
                    not executor.status.volumes for executor in page.executors
                ),
            )
            mounted = subprocess.check_output(
                ["findmnt", "-rn", "-o", "TARGET"], text=True
            )
            assert not any(
                line.startswith(str(journal_root / "targets") + "/")
                for line in mounted.splitlines()
            ), mounted
            for volume in volumes:
                api.DeleteVolume(
                    frontend.DeleteVolumeRequest(name=volume.attributes.name),
                    timeout=10,
                )
            eventually(
                "backend deletion after confirmed cleanup",
                lambda: api.ListVolumes(
                    frontend.ListVolumesRequest(names=["mount-a", "mount-b"]), timeout=5
                ),
                lambda page: not page.volumes,
            )
            assert not list((state / "export").iterdir()), (
                "runtime test leaked backend data"
            )
            if not cri:
                eventually(
                    "service process termination",
                    lambda: Path(f"/proc/{identity['pid']}").exists(),
                    lambda exists: not exists,
                )
            api.UnregisterApplication(
                frontend.UnregisterApplicationRequest(name="mount-service"), timeout=10
            )
            assert process.poll() is None, "FEM exited during volume test"
            print(
                f"PASS: real NFS NodePublish, {shim} retained-service reuse, "
                "RO enforcement and confirmed cleanup",
                flush=True,
            )
    finally:
        # Stop the worker before SM; shell cleanup handles interrupted test processes.
        if process is not None:
            process.terminate()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=10)
        (state / "executor-manager.pid").unlink(missing_ok=True)
        manager.stop()
        log.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--worker", required=True, type=Path)
    parser.add_argument("--state", required=True, type=Path)
    parser.add_argument("--shim", choices=["host", "cri"], default="host")
    parser.add_argument("--image", default="localhost:5000/flame-storage-service:ci")
    args = parser.parse_args()
    run(
        args.binary.resolve(),
        args.worker.resolve(),
        args.state.resolve(),
        args.shim,
        args.image,
    )
